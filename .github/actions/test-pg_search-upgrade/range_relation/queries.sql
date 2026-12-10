SET plpgsql.check_asserts = on;

DO $$
BEGIN
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM range_relation_view
    ) = ARRAY[1, 2], 'the view must search the range field';
    ASSERT range_relation_atomic() = ARRAY[1, 2], 'the BEGIN ATOMIC function must search the range field';
    ASSERT range_relation_text() = 'Within', 'paradedb.rangerelation must resolve in a string body';
    ASSERT (
        SELECT array_agg(relation::text ORDER BY relation) FROM range_relation_column
    ) = ARRAY['Contains', 'Within'], 'the paradedb.rangerelation column must keep its rows';
    ASSERT (
        SELECT array_agg(id ORDER BY id) FROM range_relation
        WHERE weight_range @@@ pdb.range_term('(3, 9]'::int4range, 'Intersects'::paradedb.rangerelation)
    ) = ARRAY[1, 2], 'pdb.range_term must accept paradedb.rangerelation';
END;
$$;
