SET plpgsql.check_asserts = on;

INSERT INTO stopword_one VALUES (3, 'the bird');
INSERT INTO stopword_two VALUES (3, 'the bird', 'the fish');
INSERT INTO stopword_two_swapped VALUES (3, 'the bird', 'the fish');

DO $$
BEGIN
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_one WHERE body ||| 'the'
    ) = ARRAY[1, 3], 'stopword_one must search every word until REINDEX';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_one WHERE body ### 'the cat'
    ) = ARRAY[1], 'stopword_one phrases must match the indexed positions';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_two WHERE a ||| 'the'
    ) = ARRAY[1, 3], 'stopword_two.a must search every word until REINDEX';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_two WHERE b ||| 'the'
    ) = ARRAY[1, 3], 'stopword_two.b must search every word';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_two_swapped WHERE a ||| 'the'
    ) = ARRAY[1, 3], 'stopword_two_swapped.a must search every word';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_two_swapped WHERE b ||| 'the'
    ) = ARRAY[1, 3], 'stopword_two_swapped.b must search every word until REINDEX';
END;
$$;

REINDEX INDEX stopword_one_idx;

DO $$
BEGIN
    ASSERT NOT EXISTS (
        SELECT 1 FROM stopword_one WHERE body ||| 'the'
    ), 'after REINDEX, stopword_one must remove the stopword';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM stopword_one WHERE body ||| 'cat'
    ) = ARRAY[1, 2], 'after REINDEX, stopword_one must still find the other words';
END;
$$;
