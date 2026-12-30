CREATE EXTENSION IF NOT EXISTS pg_search;

CREATE INDEX guide_products_idx ON guide_products USING paradedb (
  id,
  (title::pdb.unicode_words('pnorms=true')),
  (title::pdb.edge_ngram(2, 10, 'alias=title_prefix')),
  (description::pdb.unicode_words('pnorms=true')),
  (category::pdb.literal),
  in_stock, rating
);
