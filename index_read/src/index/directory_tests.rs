// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.
#![allow(unsafe_op_in_unsafe_fn)]

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use tantivy::index::SegmentId;
    use tantivy::postings::Postings;

    use crate::index::mvcc::{MutableChunkBounds, MvccSatisfies, SegmentView, SegmentViewDocs};
    use crate::index::reader::index::SearchIndexReader;
    use crate::postgres::rel::PgSearchRelation;
    use crate::postgres::storage::block::SegmentMetaEntryContent;
    use crate::postgres::storage::metadata::MetaPage;
    use crate::postgres::storage::mutable_cache::{self, MAX_CHUNKS_PER_SEGMENT};
    use crate::postgres::test_support::parallel_state_for_view;

    #[pg_test]
    fn empty_reader_holds_admission_until_replay_pins_drop() {
        Spi::run(
            "CREATE TABLE empty_view (id bigint, body text);
             CREATE INDEX empty_view_idx ON empty_view USING paradedb (id, body);",
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'empty_view_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let index = PgSearchRelation::open(oid);
        let held = || {
            Spi::get_one::<bool>(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE pid = pg_backend_pid()
             AND locktype = 'page' AND mode = 'ShareLock' AND granted
             AND relation = 'empty_view_idx'::regclass)",
            )
            .unwrap()
            .unwrap()
        };
        assert!(!held());
        let reader = SearchIndexReader::empty(&index, MvccSatisfies::Snapshot).unwrap();
        assert!(reader.segment_ids().is_empty());
        let other = reader.clone();
        drop(reader);
        assert!(held());
        let pins = other.segment_pins();
        drop(other);
        assert!(held());
        drop(pins);
        assert!(!held());
    }

    #[pg_test]
    unsafe fn test_segment_view_replays_invalidated_toast_cache() {
        Spi::run(
            "CREATE EXTENSION IF NOT EXISTS dblink;
             SET paradedb.enable_mutable_segment_cache = on;
             SELECT dblink_connect('toast_replay', format('host=%L port=%s dbname=%L user=%L',
                 split_part(current_setting('unix_socket_directories'), ',', 1),
                 current_setting('port'), current_database(), current_user));
             SELECT dblink_exec('toast_replay', $$
                 SET paradedb.enable_mutable_segment_cache = on;
                 SET paradedb.global_mutable_segment_rows = -1;
                 DROP TABLE IF EXISTS toast_replay;
                 CREATE TABLE toast_replay(id int PRIMARY KEY, body text)
                     WITH (autovacuum_enabled=false, toast.autovacuum_enabled=false);
                 ALTER TABLE toast_replay ALTER COLUMN body SET STORAGE EXTERNAL;
                 CREATE INDEX toast_replay_idx ON toast_replay USING paradedb(id, body)
                     WITH (mutable_segment_rows=1000, layer_sizes='0', background_layer_sizes='0');
                 INSERT INTO toast_replay VALUES (1, repeat('alpha token ', 1000)),
                                                (2, repeat('zulu token ', 1000));
             $$);
             SELECT * FROM dblink('toast_replay',
                 $$SELECT count(*) FROM toast_replay WHERE body ||| 'token'$$) AS warmed(n bigint);
             SELECT dblink_exec('toast_replay', 'DELETE FROM toast_replay WHERE id=1');",
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>(
            "SELECT oid FROM dblink('toast_replay', 'SELECT ''toast_replay_idx''::regclass::oid') AS idx(oid oid)",
        ).unwrap().unwrap();
        pg_sys::PushActiveSnapshot(pg_sys::GetLatestSnapshot());
        let indexrel = PgSearchRelation::open(oid);
        let origin = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).unwrap();
        let segment = &origin.segment_readers()[0];
        let field = segment.schema().get_field("body").unwrap();
        let expected = segment
            .inverted_index(field)
            .unwrap()
            .terms()
            .term_ord(b"zulu")
            .unwrap();
        let view = origin.segment_view_for_parallel_workers();
        assert!(view.entries()[0].mutable_generation.is_some());
        let pins = origin.segment_pins();
        let shared = parallel_state_for_view(view.clone());
        assert_eq!((*shared).segment_view(), view);

        // Reproduce a merge invalidating the cache between the leader and worker opens.
        mutable_cache::invalidate_index(pg_sys::MyDatabaseId, oid);
        let replay = SearchIndexReader::empty(
            &indexrel,
            MvccSatisfies::ParallelWorker((*shared).segment_view()),
        )
        .unwrap();
        drop(origin);
        drop(pins);
        assert_eq!(
            replay.segment_readers()[0]
                .inverted_index(field)
                .unwrap()
                .terms()
                .term_ord(b"zulu")
                .unwrap(),
            expected
        );
        drop(replay);

        let fresh = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).unwrap();
        assert_ne!(
            fresh.segment_readers()[0]
                .inverted_index(field)
                .unwrap()
                .terms()
                .term_ord(b"zulu")
                .unwrap(),
            expected,
            "the cache miss must really produce a different dictionary"
        );
        drop((fresh, indexrel));
        pg_sys::PopActiveSnapshot();
        Spi::run(
            "SELECT dblink_exec('toast_replay', 'DROP TABLE toast_replay');
                  SELECT dblink_disconnect('toast_replay');",
        )
        .unwrap();
    }

    #[pg_test]
    fn bitmap_postings_counts_preserve_visibility() {
        Spi::run(
            "CREATE TABLE bitmap_counts (id bigint, data text);
            INSERT INTO bitmap_counts SELECT i,
                concat_ws(' ', CASE WHEN i % 2 = 0 THEN 'a' END,
                    CASE WHEN i % 3 = 0 THEN 'b' END, CASE WHEN i % 7 = 0 THEN 'c' END, 'all')
                FROM generate_series(0, 2302) i;
            CREATE INDEX bitmap_counts_idx ON bitmap_counts USING paradedb
                (id, (data::pdb.simple));",
        )
        .unwrap();
        let index_oid = Spi::get_one::<pg_sys::Oid>("SELECT 'bitmap_counts_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(index_oid);
        let reader = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).unwrap();
        for segment in reader.segment_readers() {
            let field = segment.schema().get_field("data").unwrap();
            let inverted = segment.inverted_index(field).unwrap();
            let info = inverted
                .get_term_info(&tantivy::Term::from_field_text(field, "a"))
                .unwrap()
                .unwrap();
            assert!(info.bitmap_offset.is_some());
            assert!(
                inverted
                    .read_bitmap_from_terminfo(&info, segment.max_doc())
                    .unwrap()
                    .is_some()
            );
        }
        drop(reader);
        let verify = || {
            for enabled in [false, true] {
                Spi::run(if enabled {
                    "SET LOCAL paradedb.enable_bitmap_postings = on"
                } else {
                    "SET LOCAL paradedb.enable_bitmap_postings = off"
                })
                .unwrap();
                for (query, predicate) in [
                    ("a OR b", "data LIKE 'a %' OR data LIKE '%b%'"),
                    ("a AND b", "data LIKE 'a %' AND data LIKE '%b%'"),
                    (
                        "(a OR b) -c",
                        "(data LIKE 'a %' OR data LIKE '%b%') AND data NOT LIKE '%c%'",
                    ),
                ] {
                    let expected = Spi::get_one::<i64>(&format!("SELECT count(*) FROM bitmap_counts WHERE ({predicate}) AND id BETWEEN 100 AND 2100")).unwrap();
                    let actual = Spi::get_one::<i64>(&format!("SELECT count(*) FROM bitmap_counts WHERE data @@@ '{query}' AND id BETWEEN 100 AND 2100")).unwrap();
                    assert_eq!(actual, expected, "{query}, bitmap={enabled}");
                }
            }
        };
        verify();
        Spi::run(
            "DELETE FROM bitmap_counts WHERE id % 11 = 0;
            UPDATE bitmap_counts SET data = 'b all' WHERE id % 13 = 0;",
        )
        .unwrap();
        verify();
    }

    #[pg_test]
    unsafe fn test_list_meta_entries() {
        Spi::run("CREATE TABLE t (id SERIAL, data TEXT);").unwrap();
        Spi::run("INSERT INTO t (data) VALUES ('test');").unwrap();
        Spi::run(
            "CREATE INDEX t_idx ON t USING paradedb \
             (id, data, (data::pdb.simple('alias=with_pnorms', 'pnorms=true')))",
        )
        .unwrap();
        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);
        let linked_list = MetaPage::open(&indexrel).segment_metas();
        let mut listed_files = unsafe { linked_list.list(None) };
        assert_eq!(listed_files.len(), 1);
        let entry = listed_files.pop().unwrap();
        let SegmentMetaEntryContent::Immutable(entry) = entry.content else {
            todo!("test_list_meta_entries");
        };
        assert!(entry.field_norms.is_some());
        assert!(entry.posting_norms.is_some());
        assert!(entry.fast_fields.is_some());
        assert!(entry.postings.is_some());
        assert!(entry.positions.is_some());
        assert!(entry.terms.is_some());
        assert!(entry.delete.is_none());

        let reader = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).unwrap();
        for segment in reader.segment_readers() {
            let schema = segment.schema();
            let plain = schema.get_field("data").unwrap();
            let enabled = schema.get_field("with_pnorms").unwrap();
            for (field, pnorms) in [(plain, false), (enabled, true)] {
                let postings = segment
                    .inverted_index(field)
                    .unwrap()
                    .read_postings(
                        &tantivy::Term::from_field_text(field, "test"),
                        tantivy::schema::IndexRecordOption::WithFreqs,
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(postings.fieldnorm_id().is_some(), pnorms);
            }
            assert!(segment.get_fieldnorms_reader(enabled).is_ok());
        }
    }

    /// A reader replaying a [`SegmentView`] must expose the view's ordinal order and, for a
    /// mutable segment, the document set the view's origin materialized, even after the
    /// segment's log has grown. This is what keeps packed `DocAddress`es comparable across
    /// the readers a JoinScan opens in different processes.
    #[pg_test]
    unsafe fn test_segment_view_replays_origin_reader() {
        Spi::run("CREATE TABLE t (id SERIAL8, data TEXT);").unwrap();
        // Two immutable segments of unequal size, then a small batch that lands in the
        // mutable segment.
        Spi::run("SET paradedb.global_mutable_segment_rows = 0;").unwrap();
        Spi::run(
            "CREATE INDEX t_idx ON t USING paradedb (id, data) \
             WITH (layer_sizes = '0', background_layer_sizes = '0')",
        )
        .unwrap();
        Spi::run("INSERT INTO t (data) SELECT 'a' FROM generate_series(1, 30);").unwrap();
        Spi::run("INSERT INTO t (data) SELECT 'b' FROM generate_series(1, 10);").unwrap();
        Spi::run("RESET paradedb.global_mutable_segment_rows;").unwrap();
        Spi::run("INSERT INTO t (data) SELECT 'c' FROM generate_series(1, 5);").unwrap();

        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);

        let materialize = |reader: &SearchIndexReader| {
            for segment in reader.segment_readers() {
                let field = segment.schema().get_field("data").unwrap();
                segment.inverted_index(field).unwrap();
            }
        };
        let origin =
            SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).expect("open origin");
        materialize(&origin);
        let view = origin.segment_view_for_parallel_workers();
        assert_eq!(view.len(), 3);
        let mutable: Vec<_> = view
            .entries()
            .iter()
            .filter(|e| e.mutable_bound().is_some())
            .collect();
        assert_eq!(mutable.len(), 1, "one mutable segment expected");
        assert_eq!(mutable[0].max_doc(), 5);
        let origin_ids: Vec<_> = origin
            .segment_readers()
            .iter()
            .map(|r| r.segment_id())
            .collect();

        assert_eq!(
            Spi::get_one::<i64>("SELECT count(*) FROM t WHERE data ||| 'c'").unwrap(),
            Some(5)
        );

        // The mutable segment's log grows past the captured view.
        Spi::run("INSERT INTO t (data) SELECT 'd' FROM generate_series(1, 3);").unwrap();
        let fresh =
            SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).expect("open fresh");
        materialize(&fresh);
        let fresh_view = fresh.segment_view_for_parallel_workers();
        let fresh_mutable = fresh_view
            .entries()
            .iter()
            .filter(|entry| entry.source_id() == mutable[0].source_id())
            .collect::<Vec<_>>();
        assert_eq!(
            fresh_mutable
                .iter()
                .map(|entry| entry.max_doc())
                .sum::<u32>(),
            8,
            "a plain snapshot sees the new rows"
        );
        if crate::gucs::enable_mutable_segment_cache() {
            assert_eq!(fresh_mutable.len(), 2, "reuse the prefix and add a tail");
            let initial_chunks = fresh_mutable.len();
            let tail = fresh_mutable
                .into_iter()
                .find(|entry| {
                    matches!(entry.docs, SegmentViewDocs::MutableChunk(range)
                        if range.start == mutable[0].max_doc())
                })
                .expect("uncached tail")
                .clone();
            let tail = SegmentView::new(vec![tail]);
            let replay = SearchIndexReader::empty(&indexrel, MvccSatisfies::ParallelWorker(tail))
                .expect("replay a worker assigned only the uncached tail");
            assert_eq!(replay.segment_readers().len(), 1);
            assert_eq!(replay.segment_readers()[0].max_doc(), 3);

            const LARGE_BATCH: u32 = 10;
            for expected_chunks in initial_chunks + 1..=MAX_CHUNKS_PER_SEGMENT {
                Spi::run(&format!(
                    "INSERT INTO t (data) SELECT 'e' FROM generate_series(1, {LARGE_BATCH});"
                ))
                .unwrap();
                let reader = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot)
                    .expect("fill the chunk budget");
                materialize(&reader);
                assert_eq!(
                    reader
                        .segment_view()
                        .entries()
                        .iter()
                        .filter(|entry| entry.source_id() == mutable[0].source_id())
                        .count(),
                    expected_chunks,
                );
            }
            Spi::run(&format!(
                "INSERT INTO t (data) SELECT 'e' FROM generate_series(1, {LARGE_BATCH});"
            ))
            .unwrap();
            let combined = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot)
                .expect("open combined");
            materialize(&combined);
            let combined_view = combined.segment_view_for_parallel_workers();
            let combined_mutable = combined_view
                .entries()
                .iter()
                .filter(|entry| entry.source_id() == mutable[0].source_id())
                .collect::<Vec<_>>();
            assert_eq!(
                combined_mutable.len(),
                MAX_CHUNKS_PER_SEGMENT,
                "coalesce only when exceeding the budget"
            );
            assert!(combined_mutable.iter().any(|entry| {
                matches!(entry.docs, SegmentViewDocs::MutableChunk(range)
                    if range == MutableChunkBounds { start: 0, end: 8 })
            }));
            assert_eq!(
                combined_mutable
                    .iter()
                    .map(|entry| entry.max_doc())
                    .sum::<u32>(),
                8 + (MAX_CHUNKS_PER_SEGMENT as u32 - 1) * LARGE_BATCH,
            );
            let replay =
                SearchIndexReader::empty(&indexrel, MvccSatisfies::ParallelWorker(combined_view))
                    .expect("replay the coalesced view");
            materialize(&replay);
            assert_eq!(replay.segment_ids(), combined.segment_ids());
            for (expected, actual) in combined
                .segment_readers()
                .iter()
                .zip(replay.segment_readers())
            {
                assert_eq!(actual.max_doc(), expected.max_doc());
            }
        }

        // A replaying reader sees what the origin saw.
        let replay = SearchIndexReader::empty(&indexrel, MvccSatisfies::ParallelWorker(view))
            .expect("open replay");
        materialize(&replay);
        let replay_ids: Vec<_> = replay
            .segment_readers()
            .iter()
            .map(|r| r.segment_id())
            .collect();
        assert_eq!(replay_ids, origin_ids, "ordinal order replays the origin");
        for (o, r) in origin
            .segment_readers()
            .iter()
            .zip(replay.segment_readers())
        {
            assert_eq!(
                o.max_doc(),
                r.max_doc(),
                "segment {} doc space",
                o.segment_id()
            );
        }
    }

    /// A parallel scan publishes its segment view before any participant reads from it, and a
    /// merge can retire those segments while the claims for them are still outstanding. Two
    /// things then keep a participant able to resolve its claims, and this test pins both: the
    /// replay itself, because a plain [`MvccSatisfies::Snapshot`] open lists only what is
    /// undeleted at that moment, and the origin reader's pins, because a retired segment reads
    /// as recyclable the moment nothing holds them.
    #[pg_test]
    unsafe fn test_segment_view_replays_retired_segments() {
        // `target_segment_count = 1` keeps the merge policy engaged and `layer_sizes` puts a
        // foreground layer in reach, so the merge below is synchronous with the insert that
        // triggers it. No background layers keeps the background merger out of it.
        Spi::run(
            "CREATE TABLE t (id BIGINT PRIMARY KEY, title TEXT NOT NULL);
             CREATE INDEX t_idx ON t USING paradedb (id, title)
             WITH (target_segment_count = 1, layer_sizes = '1kb', background_layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO t SELECT g, 'silver dragon ' || g FROM generate_series(1, 10) g;
             SET paradedb.global_mutable_segment_rows = 10000;
             INSERT INTO t SELECT g, 'mutable ' || g FROM generate_series(11, 15) g;
             RESET paradedb.global_mutable_segment_rows;",
        )
        .expect("fixture setup");
        pg_sys::CommandCounterIncrement();

        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);

        let origin =
            SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).expect("open origin");
        let view = origin.segment_view_for_parallel_workers();
        let published = view.ids().collect::<Vec<_>>();
        assert_eq!(published.len(), 2, "one sealed and one mutable segment");

        // What a scan keeps when it replaces its reader: the reader goes, its pins stay.
        let pins = origin.segment_pins();
        let admission = std::sync::Arc::downgrade(&origin.cleanup_admission());
        drop(origin);
        assert!(
            admission.upgrade().is_some(),
            "pins retain cleanup admission"
        );

        // A mutable segment is mergeable once the index stops collecting rows into one, and it
        // is then a merge candidate on its own. This insert creates a segment, so its cleanup
        // runs the foreground merge that retires the published ones.
        Spi::run(
            "SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO t SELECT g, 'quiet river ' || g FROM generate_series(16, 25) g;
             RESET paradedb.global_mutable_segment_rows;",
        )
        .expect("merge trigger");
        pg_sys::CommandCounterIncrement();

        let fresh =
            SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).expect("open fresh");
        let live = fresh.segment_ids();
        let retired = published
            .iter()
            .filter(|id| !live.contains(id))
            .collect::<Vec<_>>();
        assert!(
            !retired.is_empty(),
            "the merge must retire at least one published segment: published={published:?}, live={live:?}"
        );

        let replay = SearchIndexReader::empty(&indexrel, MvccSatisfies::ParallelWorker(view))
            .expect("open replay");
        assert_eq!(
            replay.segment_ids(),
            published,
            "the published view still resolves every segment it pinned"
        );
        drop(replay);

        // The pins are load-bearing, not belt and braces: with nothing holding them the same
        // entries report recyclable, and a replay drops a recyclable segment.
        assert_eq!(count_recyclable(&retired), 0, "held pins block recycling");
        drop(pins);
        assert!(admission.upgrade().is_none(), "last pin releases admission");
        assert_eq!(
            count_recyclable(&retired),
            retired.len() as i64,
            "released pins let every retired segment become recyclable"
        );
    }

    fn count_recyclable(segment_ids: &[&SegmentId]) -> i64 {
        let list = segment_ids
            .iter()
            .map(|id| format!("'{}'", id.short_uuid_string()))
            .collect::<Vec<_>>()
            .join(",");
        Spi::get_one(&format!(
            "SELECT count(*) FROM pdb.index_info('t_idx', show_invisible => true) \
             WHERE recyclable AND segno IN ({list})"
        ))
        .expect("spi should succeed")
        .unwrap()
    }
}
