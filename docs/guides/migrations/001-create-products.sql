CREATE TABLE guide_products (
  id integer PRIMARY KEY,
  title text NOT NULL,
  description text NOT NULL,
  category text NOT NULL,
  in_stock boolean NOT NULL,
  rating integer NOT NULL
);
