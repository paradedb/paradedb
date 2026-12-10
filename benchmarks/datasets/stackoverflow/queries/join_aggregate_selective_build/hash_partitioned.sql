-- Default join planning: the planner picks the join mode
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT users.id, COUNT(*)
FROM users JOIN badges ON badges.user_id = users.id
WHERE users.about_me ||| 'java' AND badges.name ||| 'student teacher editor supporter scholar commentator'
GROUP BY users.id
ORDER BY COUNT(*) DESC, users.id
LIMIT 20;
