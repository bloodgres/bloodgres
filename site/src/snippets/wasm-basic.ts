import { Bloodgres, BloodgresError } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();

db.exec("CREATE TABLE users (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL UNIQUE)");
db.query("INSERT INTO users (name) VALUES ($1)", ["Ada"]);
db.query("SELECT * FROM users WHERE id = $1", [1]).rows; // [{ id: 1, name: "Ada" }]

// A transaction: committed when the function returns, rolled back when it throws.
await db.transaction((tx) => tx.query("UPDATE users SET name = $1", ["Grace"]));

// Errors carry the PostgreSQL SQLSTATE.
try {
  db.query("INSERT INTO users (name) VALUES ($1)", ["Grace"]);
} catch (err) {
  if (err instanceof BloodgresError) console.log(err.code); // "23505" unique_violation
}

// Copies for tests: each branch is a database of its own.
const seeded = db.snapshot();
const branch = db.branch(seeded);
branch.exec("DELETE FROM users");
branch.close();

// Persistence: checksummed bytes for a file, OPFS or IndexedDB.
const image = db.dumpImage();
db.close();
const again = await Bloodgres.fromImage(image);
