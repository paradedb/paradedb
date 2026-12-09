-- A paging query with a string paging token, at the beginning of the dataset.
SELECT
    id, post_id, user_id, user_display_name, text, score, creation_date
FROM
    comments
WHERE
    id @@@ pdb.all()
    AND user_display_name >= (SELECT value FROM stackoverflow_schema_metadata WHERE name = 'comments-user-display-name-min')
ORDER BY
    user_display_name
LIMIT 100;
