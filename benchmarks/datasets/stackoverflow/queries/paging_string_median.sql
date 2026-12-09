-- A paging query with a string paging token, roughly halfway through the dataset.
-- @cache_sensitive
SELECT
    id, post_id, user_id, user_display_name, text, score, creation_date
FROM
    comments
WHERE
    id @@@ pdb.all()
    AND user_display_name >= (SELECT value FROM stackoverflow_schema_metadata WHERE name = 'comments-user-display-name-median')
ORDER BY
    user_display_name
LIMIT 100;
