SELECT _id, title
FROM cohere_wiki
WHERE text @@@ current_setting('cohere.titles_1pct')
ORDER BY emb <=> $1::vector(1024)
LIMIT 10
