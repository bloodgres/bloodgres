import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
db.exec(`
  CREATE TABLE jobs (id BIGSERIAL PRIMARY KEY, state TEXT NOT NULL DEFAULT 'queued');
  INSERT INTO jobs (state) VALUES ('queued'), ('queued');
`);

// Two connections to one database, each with its own transaction.
const a = db.openSession();
const b = db.openSession();
const claim = "SELECT id FROM jobs WHERE state = 'queued' ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1";

a.exec("BEGIN");
b.exec("BEGIN");
a.query(claim).rows; // [{ id: 1 }]
b.query(claim).rows; // [{ id: 2 }]  row 1 is locked by a, so b skips it
a.exec("COMMIT");
b.exec("COMMIT");

a.close();
b.close();
