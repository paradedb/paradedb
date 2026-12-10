CREATE TABLE range_relation (
    id INTEGER PRIMARY KEY,
    weight_range INT4RANGE
);

INSERT INTO range_relation VALUES (1, '[1,5)'), (2, '[3,9)'), (3, '[10,20)');

CREATE INDEX range_relation_idx ON range_relation
USING paradedb (id, weight_range) WITH (key_field = 'id');

-- A view and a BEGIN ATOMIC body keep the type by OID.
-- pg_dump writes them with `paradedb.rangerelation`.
CREATE VIEW range_relation_view AS
SELECT id FROM range_relation
WHERE weight_range @@@ pdb.range_term('(3, 9]'::int4range, 'Intersects');

CREATE FUNCTION range_relation_atomic() RETURNS integer[]
LANGUAGE sql
BEGIN ATOMIC
    SELECT array_agg(id ORDER BY id) FROM range_relation
    WHERE weight_range @@@ pdb.range_term('(3, 9]'::int4range, 'Intersects');
END;

-- A string body looks the name up when it runs.
CREATE FUNCTION range_relation_text() RETURNS text
LANGUAGE sql AS $$ SELECT 'Within'::paradedb.rangerelation::text $$;

CREATE TABLE range_relation_column (relation paradedb.rangerelation);
INSERT INTO range_relation_column VALUES ('Contains'), ('Within');
