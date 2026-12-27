// db.worker.ts: a dedicated worker gets the fastest OPFS backend (synchronous access handles).
import { openOpfs } from "@bloodgres/bloodgres/opfs";

const db = await openOpfs("notes.bloodgres");

db.exec(`
  CREATE TABLE IF NOT EXISTS notes (
    id      BIGSERIAL PRIMARY KEY,
    body    TEXT NOT NULL,
    created TIMESTAMPTZ NOT NULL DEFAULT now(),
    search  tsvector GENERATED ALWAYS AS (to_tsvector('english', body)) STORED
  );
  CREATE INDEX IF NOT EXISTS notes_search ON notes USING gin (search);
`);

self.onmessage = async ({ data }) => {
  if (data.type === "add") {
    db.query("INSERT INTO notes (body) VALUES ($1)", [data.body]);
    await db.save(); // durable before we answer; survives reloads and offline restarts
    self.postMessage({ type: "saved" });
  }
  if (data.type === "search") {
    const { rows } = db.query(
      `SELECT id, body FROM notes
        WHERE search @@ plainto_tsquery('english', $1)
        ORDER BY created DESC LIMIT 20`,
      [data.words],
    );
    self.postMessage({ type: "results", rows });
  }
};

self.postMessage({ type: "ready", restored: db.restored });
