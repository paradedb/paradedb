SET plpgsql.check_asserts = on;

-- Row 3 goes into an immutable segment and row 4 into a mutable one.
SET paradedb.global_mutable_segment_rows = 0;
INSERT INTO stopword_one VALUES (3, 'the bird');
INSERT INTO stopword_two VALUES (3, 'the bird', 'the fish');
INSERT INTO stopword_two_swapped VALUES (3, 'the bird', 'the fish');
INSERT INTO stopword_unicode VALUES (3, 'the bird');
SET paradedb.global_mutable_segment_rows = 1000;
INSERT INTO stopword_one VALUES (4, 'the cow');
INSERT INTO stopword_two VALUES (4, 'the cow', 'the pig');
INSERT INTO stopword_two_swapped VALUES (4, 'the cow', 'the pig');
INSERT INTO stopword_unicode VALUES (4, 'the cow');

DO $$
BEGIN
    ASSERT EXISTS (
        SELECT 1 FROM pdb.index_info('stopword_one_idx') WHERE mutable
    ), 'stopword_one must have a mutable segment';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_one WHERE body ||| 'the'
    ) = ARRAY[1, 3, 4], 'stopword_one must search every word until REINDEX';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_one WHERE body ### 'the cat'
    ) = ARRAY[1], 'stopword_one phrases must match the indexed positions';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_two WHERE a ||| 'the'
    ) = ARRAY[1, 3, 4], 'stopword_two.a must search every word until REINDEX';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_two WHERE b ||| 'the'
    ) = ARRAY[1, 3, 4], 'stopword_two.b must search every word';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_two_swapped WHERE a ||| 'the'
    ) = ARRAY[1, 3, 4], 'stopword_two_swapped.a must search every word';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_two_swapped WHERE b ||| 'the'
    ) = ARRAY[1, 3, 4], 'stopword_two_swapped.b must search every word until REINDEX';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_unicode WHERE c ||| 'the'
    ) = ARRAY[1, 3, 4], 'stopword_unicode must search every word until REINDEX';
END;
$$;

RESET paradedb.global_mutable_segment_rows;
REINDEX INDEX stopword_one_idx;
REINDEX INDEX stopword_unicode_idx;

-- `|||` drops the stopword from the query too, so check the index with a term query.
DO $$
BEGIN
    ASSERT NOT EXISTS (
        SELECT 1 FROM stopword_one WHERE body === 'the'
    ), 'after REINDEX, stopword_one must not hold the stopword';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_one WHERE body ||| 'cat'
    ) = ARRAY[1, 2], 'after REINDEX, stopword_one must still find the other words';
    ASSERT NOT EXISTS (
        SELECT 1 FROM stopword_unicode WHERE c === 'the'
    ), 'after REINDEX, stopword_unicode must not hold the stopword';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_unicode WHERE c ||| 'cat'
    ) = ARRAY[1, 2], 'after REINDEX, stopword_unicode must still find the other words';
END;
$$;
