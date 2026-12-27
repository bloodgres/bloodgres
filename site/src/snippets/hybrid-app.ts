import { Bloodgres } from "@bloodgres/bloodgres";

// In the browser, on the edge or in a test: the same SQL, no server.
export function search(db: Bloodgres, embedding: number[], words: string, filter: object) {
  return db.query(
    `SELECT id, title, embedding <=> $1::vector AS distance
       FROM articles
      WHERE meta @> $3::jsonb
        AND search @@ plainto_tsquery('english', $2)
      ORDER BY embedding <=> $1::vector
      LIMIT 10`,
    [JSON.stringify(embedding), words, JSON.stringify(filter)],
  ).rows;
}

// search(db, [0.2, 0.8, 0.1, 0.0], "index", { lang: "en" })
//   -> [{ id: 2, title: "Vector search in SQL", distance: 0.0134... }]
