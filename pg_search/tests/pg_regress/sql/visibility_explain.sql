\i common/common_setup.sql

CREATE TABLE visibility_stats_docs(id int PRIMARY KEY, title text, padding text)
    WITH (autovacuum_enabled = false, fillfactor = 70);
INSERT INTO visibility_stats_docs
    SELECT id, 'database', repeat('x', 600) FROM generate_series(1, 10000) id;
CREATE INDEX visibility_stats_idx ON visibility_stats_docs USING paradedb(id, title)
    WITH (sort_by = 'ctid ASC NULLS FIRST', mutable_segment_rows = 0,
          target_segment_count = 2, layer_sizes = '10TB', background_layer_sizes = '0');
INSERT INTO visibility_stats_docs
    SELECT id, 'database', repeat('x', 600) FROM generate_series(10001, 20000) id;

-- Check counters without depending on exact segment or heap-page counts.
CREATE FUNCTION check_visibility_stats(phase text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    query text := $q$SELECT count(*) FROM visibility_stats_docs WHERE title === 'database'$q$;
    plan jsonb;
    visibility jsonb;
    parallelism jsonb;
    expected_enabled jsonb;
    expected_totals bigint[];
    skipped bigint;
    checked bigint;
    total bigint;
    required bigint;
    workers int;
    worker_limit int;
    requested int;
    launched int;
    leader boolean;
    setup_cost float8;
    actual_count bigint;
    expected_count bigint;
    enabled boolean;
    include_doc_count boolean;
    line text;
    labels text[] := '{}';
BEGIN
    EXECUTE 'EXPLAIN (FORMAT JSON) ' || query INTO plan;
    ASSERT NOT (plan #> '{0,Plan}') ? 'Visibility';
    ASSERT NOT (plan #> '{0,Plan}') ? 'Parallelism';
    FOR workers, worker_limit, leader, setup_cost, include_doc_count IN
        SELECT * FROM (VALUES (0), (1), (4)) w(n), (VALUES (1), (4)) cap(n),
            (VALUES (false), (true)) l(participates), (VALUES (0::float8), (1e9)) c(setup),
            (VALUES (false), (true)) d(include_doc_count)
    LOOP
        PERFORM set_config('paradedb.add_doc_count_to_aggs', include_doc_count::text, true);
        PERFORM set_config('max_parallel_workers_per_gather', workers::text, true);
        PERFORM set_config('max_parallel_workers', worker_limit::text, true);
        PERFORM set_config('parallel_leader_participation', leader::text, true);
        PERFORM set_config('parallel_setup_cost', setup_cost::text, true);
        PERFORM set_config('parallel_tuple_cost', '0.1', true);
        FOREACH enabled IN ARRAY ARRAY[false, true] LOOP
            PERFORM set_config('paradedb.enable_visibility_map_shortcuts', enabled::text, true);
            EXECUTE 'EXPLAIN (ANALYZE, FORMAT JSON) ' || query INTO plan;
            parallelism := plan #> '{0,Plan,Parallelism}';
            requested := (parallelism ->> 'Workers Requested')::int;
            launched := (parallelism ->> 'Workers Launched')::int;
            ASSERT requested BETWEEN 0 AND least(workers, worker_limit,
                current_setting('max_worker_processes')::int);
            ASSERT launched BETWEEN 0 AND requested;
            IF phase = 'dirty' OR workers = 0 THEN
                ASSERT parallelism ->> 'Worker Selection' = 'Per-segment';
                ASSERT NOT parallelism ? 'Estimated Query Work';
                ASSERT NOT parallelism ? 'Parallel Threshold';
            ELSE
                ASSERT parallelism ->> 'Worker Selection' = 'Cost model';
                ASSERT jsonb_typeof(parallelism -> 'Estimated Query Work') = 'number';
                ASSERT jsonb_typeof(parallelism -> 'Parallel Threshold') = 'number';
                ASSERT (requested > 0) =
                    ((parallelism ->> 'Estimated Query Work')::float8 >
                     (parallelism ->> 'Parallel Threshold')::float8);
                ASSERT (requested > 0) = (setup_cost = 0);
                IF requested > 0 THEN
                    ASSERT abs((parallelism ->> 'Parallel Threshold')::float8 -
                        (setup_cost + requested * 0.1)) < 0.01;
                END IF;
                IF phase <> 'dirty' AND setup_cost = 0 AND leader AND workers = 1 AND worker_limit >= 1 THEN
                    ASSERT requested = 1;
                END IF;
            END IF;
            SELECT count(*) INTO actual_count FROM visibility_stats_docs
                WHERE title === 'database' AND id <= 1234;
            SELECT count(*) INTO expected_count FROM visibility_stats_docs
                WHERE title = 'database' AND id <= 1234;
            ASSERT actual_count = expected_count;
            SELECT count(*) INTO actual_count FROM visibility_stats_docs
                WHERE title === 'missing';
            ASSERT actual_count = 0;
            SELECT count(*) INTO actual_count FROM visibility_stats_docs
                WHERE id @@@ pdb.all();
            SELECT count(*) INTO expected_count FROM visibility_stats_docs;
            ASSERT actual_count = expected_count;
            visibility := plan #> '{0,Plan,Visibility}';
            skipped := (visibility ->> 'Segments Skipped')::bigint;
            checked := (visibility ->> 'Segments Checked')::bigint;
            total := (visibility ->> 'Blocks Total')::bigint;
            required := (visibility ->> 'Blocks Requiring Checks')::bigint;
            ASSERT skipped IS NOT NULL AND checked IS NOT NULL
                AND total IS NOT NULL AND required IS NOT NULL;
            ASSERT skipped + checked >= 2 AND total > 0;
            ASSERT total = pg_relation_size('visibility_stats_docs') / current_setting('block_size')::bigint;
            IF NOT enabled THEN
                ASSERT skipped = 0 AND required = total;
            ELSIF phase = 'dirty' THEN
                ASSERT skipped = 0 AND required >= total;
            ELSIF phase = 'visible' THEN
                ASSERT checked = 0 AND required = 0;
            ELSE
                ASSERT checked > 0 AND required > 0 AND required < total;
            END IF;
            IF expected_totals IS NULL THEN
                expected_totals := ARRAY[skipped + checked, total];
            ELSE
                ASSERT expected_totals = ARRAY[skipped + checked, total];
            END IF;
            IF enabled THEN
                IF expected_enabled IS NULL THEN
                    expected_enabled := visibility;
                ELSE
                    ASSERT expected_enabled = visibility;
                END IF;
            END IF;
        END LOOP;
    END LOOP;
    FOR line IN EXECUTE 'EXPLAIN (ANALYZE) ' || query LOOP
        labels := array_append(labels, split_part(trim(line), ':', 1));
    END LOOP;
    ASSERT labels @> ARRAY['Visibility', 'Segments Skipped', 'Segments Checked',
                           'Blocks Total', 'Blocks Requiring Checks', 'Parallelism',
                           'Workers Requested', 'Workers Launched', 'Worker Selection'];
    EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, FORMAT JSON) ' || query INTO plan;
    parallelism := plan #> '{0,Plan,Parallelism}';
    ASSERT parallelism ? 'Worker Selection';
    ASSERT NOT parallelism ? 'Estimated Query Work';
    ASSERT NOT parallelism ? 'Parallel Threshold';
END;
$$;

SELECT check_visibility_stats('dirty');
VACUUM (INDEX_CLEANUP ON) visibility_stats_docs;
SELECT check_visibility_stats('visible');
UPDATE visibility_stats_docs SET padding = 'changed' WHERE id % 97 = 0;
SELECT check_visibility_stats('mixed');
-- A sparse update segment must not add its min/max span to either counter.
UPDATE visibility_stats_docs SET title = title WHERE id % 41 = 0;
SELECT check_visibility_stats('mixed');

-- Sparse segments check matches lazily, even when the VM is entirely visible.
CREATE FUNCTION check_sparse_visibility_stats() RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    plan jsonb;
    actual bigint;
    expected bigint;
BEGIN
    EXECUTE $q$EXPLAIN (ANALYZE, FORMAT JSON)
        SELECT count(*) FROM visibility_stats_docs
        WHERE title === 'database' AND id IN (1, 20000)$q$ INTO plan;
    ASSERT (plan #>> '{0,Plan,Visibility,Blocks Total}')::bigint =
        pg_relation_size('visibility_stats_docs') / current_setting('block_size')::bigint;
    ASSERT (plan #>> '{0,Plan,Visibility,Segments Skipped}')::bigint = 0;
    ASSERT (plan #>> '{0,Plan,Visibility,Blocks Requiring Checks}')::bigint =
        (plan #>> '{0,Plan,Visibility,Blocks Total}')::bigint;
    SELECT count(*) INTO actual FROM visibility_stats_docs
        WHERE title === 'database' AND id IN (1, 20000);
    SELECT count(*) INTO expected FROM visibility_stats_docs
        WHERE title = 'database' AND id IN (1, 20000);
    ASSERT actual = expected;
END;
$$;
DROP INDEX visibility_stats_idx;
VACUUM visibility_stats_docs;
UPDATE visibility_stats_docs SET padding = 'dirty blocks' WHERE id IN (1, 10000, 20000);
CREATE INDEX visibility_stats_idx ON visibility_stats_docs USING paradedb(id, title)
    WITH (sort_by = 'ctid ASC NULLS FIRST', mutable_segment_rows = 0, target_segment_count = 1)
    WHERE id IN (1, 20000);
SELECT check_sparse_visibility_stats();
VACUUM visibility_stats_docs;
SELECT check_sparse_visibility_stats();
DROP INDEX visibility_stats_idx;
CREATE INDEX visibility_stats_idx ON visibility_stats_docs USING paradedb(id, title)
    WITH (sort_by = 'id ASC NULLS FIRST', mutable_segment_rows = 0, target_segment_count = 1)
    WHERE id IN (1, 20000);
SELECT check_sparse_visibility_stats();
DELETE FROM visibility_stats_docs WHERE id = 1;
SELECT check_sparse_visibility_stats();
DROP FUNCTION check_sparse_visibility_stats();

-- Stale visibility map warning: fires once per query when >=50% of scanned blocks
-- and >= paradedb.visibility_map_warning_threshold blocks are dirty.
DROP INDEX visibility_stats_idx;
CREATE INDEX visibility_stats_idx ON visibility_stats_docs USING paradedb(id, title)
    WITH (sort_by = 'ctid ASC NULLS FIRST', mutable_segment_rows = 0,
          target_segment_count = 2, layer_sizes = '10TB', background_layer_sizes = '0');
VACUUM visibility_stats_docs;
SET paradedb.visibility_map_warning_threshold = 100;
-- Clean visibility map: no warning.
SELECT count(*) FROM visibility_stats_docs WHERE title === 'database';
-- Dirty the majority of blocks across both segments: warns once per statement.
UPDATE visibility_stats_docs SET padding = 'stale' WHERE id % 5 = 0;
SELECT count(*) FROM visibility_stats_docs WHERE title === 'database';
-- Suppressed when paradedb.planner_warnings = 'off'.
SET paradedb.planner_warnings = 'off';
SELECT count(*) FROM visibility_stats_docs WHERE title === 'database';
RESET paradedb.planner_warnings;
-- Silenced again after VACUUM refreshes the visibility map.
VACUUM visibility_stats_docs;
SELECT count(*) FROM visibility_stats_docs WHERE title === 'database';
RESET paradedb.visibility_map_warning_threshold;

DROP FUNCTION check_visibility_stats(text);
DROP TABLE visibility_stats_docs;
\i common/common_cleanup.sql
