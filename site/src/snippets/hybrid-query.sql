-- Meaning and keywords, each ranked on its own, then fused with reciprocal rank fusion.
WITH semantic AS (
  SELECT id, row_number() OVER (ORDER BY embedding <=> '[0.2, 0.8, 0.1, 0.0]'::vector) AS pos
  FROM articles
  WHERE meta @> '{"lang": "en"}'::jsonb
  ORDER BY embedding <=> '[0.2, 0.8, 0.1, 0.0]'::vector
  LIMIT 20
),
lexical AS (
  SELECT id,
         row_number() OVER (
           ORDER BY ts_rank(search, plainto_tsquery('english', 'nearest neighbour index')) DESC
         ) AS pos
  FROM articles
  WHERE search @@ plainto_tsquery('english', 'nearest neighbour index')
    AND meta @> '{"lang": "en"}'::jsonb
  LIMIT 20
)
SELECT a.id, a.title, a.meta->'tags' AS tags,
       round(coalesce(1.0 / (60 + s.pos), 0) + coalesce(1.0 / (60 + l.pos), 0), 5) AS score
FROM articles a
LEFT JOIN semantic s ON s.id = a.id
LEFT JOIN lexical  l ON l.id = a.id
WHERE s.id IS NOT NULL OR l.id IS NOT NULL
ORDER BY score DESC, a.id
LIMIT 5;
