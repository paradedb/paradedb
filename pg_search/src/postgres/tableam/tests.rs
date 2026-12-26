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

use pgrx::itemptr::item_pointer_get_both;
use pgrx::pg_sys::{self, ItemPointer, ItemPointerData, Oid, Relation, Snapshot};
use pgrx::{name_data_to_str, pg_extern};
use std::cell::{Cell, RefCell};

thread_local! {
    pub(super) static DISCOVERIES: Cell<usize> = const { Cell::new(0) };
    static TARGET: Cell<Oid> = const { Cell::new(pg_sys::InvalidOid) };
    static EVENTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

#[pg_extern(schema = "pdb")]
fn test_heap_events(target: Oid) -> Vec<String> {
    TARGET.set(target);
    EVENTS.take()
}

unsafe fn observing(index: Relation) -> bool {
    TARGET.get() == (*(*index).rd_index).indrelid
}

pub(super) unsafe fn retired(index: Relation, tid: ItemPointerData) {
    if observing(index) {
        let name = name_data_to_str(&(*(*index).rd_rel).relname);
        let (block, offset) = item_pointer_get_both(tid);
        EVENTS.with_borrow_mut(|events| events.push(format!("{name} retire ({block},{offset})")));
    }
}

pub(super) unsafe fn validate(
    index: Relation,
    root: ItemPointer,
    snapshot: Snapshot,
    missing: bool,
) {
    if !observing(index) {
        return;
    }
    assert!(!snapshot.is_null());
    let (block, offset) = item_pointer_get_both(*root);
    let status = if missing { "missing" } else { "present" };
    EVENTS.with_borrow_mut(|events| events.push(format!("{status} ({block},{offset})")));
}

pub(super) unsafe fn validation_complete(index: Relation, _snapshot: Snapshot) {
    if observing(index) {
        EVENTS.with_borrow_mut(|events| events.push("validated".into()));
    }
}

#[pgrx::pg_schema]
mod tests {
    use super::DISCOVERIES;
    use pgrx::{Spi, pg_test};

    #[pg_test]
    fn heap_skips_untracked_writes() {
        DISCOVERIES.set(0);
        Spi::run(
            "CREATE TABLE untracked (id int) USING paradedb_heap;
             INSERT INTO untracked VALUES (1), (2);
             UPDATE untracked SET id = id + 1;
             DELETE FROM untracked;
             CREATE TEMP TABLE local_only (id int PRIMARY KEY) USING paradedb_heap;
             INSERT INTO local_only VALUES (1);
             DELETE FROM local_only;",
        )
        .unwrap();
        assert_eq!(DISCOVERIES.take(), 0);

        Spi::run(
            "ALTER TABLE untracked ADD PRIMARY KEY (id);
             INSERT INTO untracked VALUES (1), (2) ON CONFLICT DO NOTHING;
             UPDATE untracked SET id = id + 2;
             DELETE FROM untracked;",
        )
        .unwrap();
        assert_eq!(DISCOVERIES.take(), 1);
    }

    #[pg_test]
    fn heap_index_readiness() {
        Spi::run(
            "CREATE TABLE readiness (id int PRIMARY KEY, body text) USING paradedb_heap;
             CREATE INDEX ready_idx ON readiness USING paradedb (id, body);
             INSERT INTO readiness VALUES (1, 'building'), (2, 'validating'), (3, 'dropping');
             SELECT pdb.test_heap_events('readiness'::regclass);
             UPDATE pg_index SET indisvalid = false, indisready = false
               WHERE indexrelid = 'ready_idx'::regclass;
             DELETE FROM readiness WHERE id = 1;
             UPDATE pg_index SET indisready = true WHERE indexrelid = 'ready_idx'::regclass;
             DELETE FROM readiness WHERE id = 2;
             UPDATE pg_index SET indisready = false, indislive = false
               WHERE indexrelid = 'ready_idx'::regclass;
             DELETE FROM readiness;",
        )
        .unwrap();
        assert_eq!(super::EVENTS.take(), ["ready_idx retire (0,2)"]);
    }

    #[pg_test]
    fn heap_mutation_events() {
        Spi::run(
            "CREATE TABLE changes (id int PRIMARY KEY, body text, extra int) USING paradedb_heap;
             SELECT pdb.test_heap_events('changes'::regclass);
             INSERT INTO changes VALUES (1, 'first');
             CREATE INDEX search_changes ON changes USING paradedb (id, body);
             UPDATE changes SET extra = 1;
             UPDATE changes SET body = 'second';
             UPDATE changes SET extra = 2;
             DELETE FROM changes;
             INSERT INTO changes VALUES (2, 'next') ON CONFLICT DO NOTHING;
             DROP INDEX search_changes;
             DELETE FROM changes;",
        )
        .unwrap();
        assert_eq!(
            super::EVENTS.take(),
            ["search_changes retire (0,1)", "search_changes retire (0,3)",]
        );
    }
}
