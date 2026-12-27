CREATE TABLE accounts (id TEXT PRIMARY KEY, owner TEXT NOT NULL);

-- Append-only: a balance is the sum of an account's entries, never a stored number.
CREATE TABLE entries (
  id          BIGSERIAL PRIMARY KEY,
  account_id  TEXT NOT NULL REFERENCES accounts (id),
  amount      NUMERIC(18, 2) NOT NULL,   -- exact decimal arithmetic, no floating point
  transfer_id UUID NOT NULL,
  at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX entries_account ON entries (account_id);

INSERT INTO accounts VALUES ('alice', 'Alice'), ('bob', 'Bob'), ('carol', 'Carol');
INSERT INTO entries (account_id, amount, transfer_id)
VALUES ('alice', 100.00, gen_random_uuid());
