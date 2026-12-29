\pset format unaligned
CREATE TABLE self_join_items (id int PRIMARY KEY, body text, category text);
INSERT INTO self_join_items VALUES
    (1, 'mechanical keyboard', 'electronics'),
    (2, 'wireless mouse', 'electronics'),
    (3, 'keyboard stand', 'accessories');
CREATE INDEX self_join_items_idx ON self_join_items USING paradedb (id, body);

-- Eliminating the self-join must project the score only once.
SELECT id, pdb.score(id) FROM self_join_items a
WHERE body ||| 'keyboard' AND EXISTS (SELECT FROM self_join_items b WHERE b.id = a.id)
ORDER BY id;

SET paradedb.planner_warnings = off;
SELECT a.id, pdb.score(a.id) FROM self_join_items a JOIN self_join_items b ON a.id = b.id
WHERE a.category = 'electronics' AND b.body === 'keyboard' ORDER BY a.id;
RESET paradedb.planner_warnings;
DROP TABLE self_join_items;
