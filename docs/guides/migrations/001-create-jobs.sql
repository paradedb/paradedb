CREATE TABLE guide_jobs (
  id integer PRIMARY KEY,
  title text NOT NULL,
  description text NOT NULL,
  location text NOT NULL,
  department text NOT NULL,
  employment_type text NOT NULL,
  is_open boolean NOT NULL,
  salary integer NOT NULL
);
