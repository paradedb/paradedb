SET plpgsql.check_asserts = on;

INSERT INTO stopword_synonyms VALUES ('running shoes, trainers');

DO $$
BEGIN
    ASSERT (
        SELECT alternatives FROM pdb.synonym_expansion('stopword_synonyms_idx', 'sofa')
    ) = ARRAY['couch', 'sofa'], 'a rule indexed before the upgrade must still expand';
    ASSERT (
        SELECT alternatives FROM pdb.synonym_expansion('stopword_synonyms_idx', 'running shoes')
        WHERE position = 0
    ) = ARRAY['running shoes', 'trainers'], 'a rule indexed after the upgrade must keep its two-word key';
END;
$$;
