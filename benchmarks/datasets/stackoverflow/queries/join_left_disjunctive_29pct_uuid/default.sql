SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    p.id,
    p.title,
    p.creation_date
FROM stackoverflow_posts p
LEFT JOIN users u ON u.user_uuid = p.owner_user_uuid
WHERE (
    p.title ||| 'code developer software engineer web programming work years'
    OR u.about_me ||| 'code developer software engineer web programming work years'
    OR u.display_name ||| 'code developer software engineer web programming work years'
)
  AND p.creation_date >= '2015-01-01'
ORDER BY
    p.creation_date DESC
LIMIT 20;
