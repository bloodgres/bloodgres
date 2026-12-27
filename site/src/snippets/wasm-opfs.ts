import { openOpfs } from "@bloodgres/bloodgres/opfs";

// Opens app.bloodgres in the Origin Private File System, or starts a fresh database.
const db = await openOpfs("app.bloodgres");
console.log(db.restored); // false on the first visit, true afterwards

db.exec("CREATE TABLE IF NOT EXISTS notes (id BIGSERIAL PRIMARY KEY, body TEXT)");
db.query("INSERT INTO notes (body) VALUES ($1)", ["saved in OPFS"]);

// Write a checksummed snapshot. Concurrent save() calls are queued, never interleaved.
const bytesWritten = await db.save();

// Flush one last snapshot on the way out.
await db.close({ save: true });
