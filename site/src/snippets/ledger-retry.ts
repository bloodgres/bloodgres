import { randomUUID } from "node:crypto";
import { Bloodgres, BloodgresError, type BloodgresSession } from "@bloodgres/bloodgres";

function transfer(s: BloodgresSession, from: string, to: string, amount: number) {
  s.exec("BEGIN ISOLATION LEVEL SERIALIZABLE");
  const { rows } = s.query(
    "SELECT coalesce(sum(amount), 0) AS balance FROM entries WHERE account_id = $1",
    [from],
  );
  if (Number(rows[0].balance) < amount) {
    s.exec("ROLLBACK");
    throw new Error("insufficient funds");
  }
  s.query(
    `INSERT INTO entries (account_id, amount, transfer_id)
     VALUES ($1, -$3::numeric, $4::uuid), ($2, $3::numeric, $4::uuid)`,
    [from, to, amount.toFixed(2), randomUUID()],
  );
}

// Serialization failures are not bugs: roll back and run the whole transaction again.
export function transferWithRetry(db: Bloodgres, from: string, to: string, amount: number) {
  const s = db.openSession();
  try {
    for (let attempt = 1; ; attempt++) {
      try {
        transfer(s, from, to, amount);
        s.exec("COMMIT");
        return;
      } catch (err) {
        if (!(err instanceof BloodgresError) || err.code !== "40001" || attempt === 5) throw err;
        s.exec("ROLLBACK");
      }
    }
  } finally {
    s.close();
  }
}
