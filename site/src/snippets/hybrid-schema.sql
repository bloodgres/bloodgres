CREATE EXTENSION IF NOT EXISTS vector;

CREATE TABLE articles (
  id        BIGSERIAL PRIMARY KEY,
  title     TEXT NOT NULL,
  body      TEXT NOT NULL,
  meta      JSONB NOT NULL DEFAULT '{}',
  embedding vector(4) NOT NULL,   -- use your model's dimension, such as 1536
  search    tsvector GENERATED ALWAYS AS (to_tsvector('english', title || ' ' || body)) STORED
);

CREATE INDEX articles_hnsw ON articles USING hnsw (embedding vector_cosine_ops);
CREATE INDEX articles_fts  ON articles USING gin (search);
CREATE INDEX articles_meta ON articles USING gin (meta jsonb_path_ops);

INSERT INTO articles (title, body, meta, embedding) VALUES
  ('Branching test databases',
   'Copy-on-write snapshots make every test start from a migrated database.',
   '{"lang": "en", "tags": ["testing", "ci"]}', '[0.9, 0.1, 0.0, 0.2]'),
  ('Vector search in SQL',
   'An HNSW index answers nearest-neighbour queries without a second system.',
   '{"lang": "en", "tags": ["ai", "search"]}', '[0.1, 0.9, 0.2, 0.0]'),
  ('Row-level security',
   'Policies filter every query by tenant, so application code cannot forget to.',
   '{"lang": "en", "tags": ["security"]}', '[0.0, 0.2, 0.9, 0.1]');
