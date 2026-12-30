CREATE EXTENSION IF NOT EXISTS pg_search;

CREATE INDEX guide_jobs_idx ON guide_jobs USING paradedb (
  id,
  (title::pdb.unicode_words('pnorms=true')),
  (title::pdb.edge_ngram(2, 10, 'alias=title_prefix')),
  (description::pdb.unicode_words('pnorms=true')),
  (location::pdb.literal),
  (department::pdb.literal),
  (employment_type::pdb.literal),
  is_open, salary
);
