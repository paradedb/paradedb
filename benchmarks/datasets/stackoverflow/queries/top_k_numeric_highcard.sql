SELECT id, title, body, tags, score, answer_count, accepted_answer_id, creation_date FROM stackoverflow_posts WHERE body ||| 'javascript' AND tags ||| 'python' ORDER BY creation_date LIMIT 10;
