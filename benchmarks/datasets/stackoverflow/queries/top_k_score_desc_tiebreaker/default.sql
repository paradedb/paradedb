SELECT id, title, body, tags, score, answer_count, accepted_answer_id, creation_date, pdb.score(id) FROM stackoverflow_posts WHERE body ||| 'javascript' ORDER BY pdb.score(id) DESC, id LIMIT 10;
