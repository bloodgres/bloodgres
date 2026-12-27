import { Bloodgres } from "@bloodgres/bloodgres";

// One WebAssembly module with zero imports: browsers, Node 18+, Deno, edge workers.
const db = await Bloodgres.create();

db.exec(`
  CREATE EXTENSION IF NOT EXISTS vector;
  CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, title TEXT, embedding vector(4));
  CREATE INDEX docs_emb ON docs USING hnsw (embedding vector_cosine_ops);
`);
db.query("INSERT INTO docs (title, embedding) VALUES ($1, $2::vector)", ["Napa", "[1,0,0,0]"]);

const { rows } = db.query(
  "SELECT title FROM docs ORDER BY embedding <=> $1::vector LIMIT 5",
  ["[0.9,0.1,0,0]"],
);
console.log(rows); // [{ title: "Napa" }]
