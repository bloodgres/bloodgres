-- Two transfers of 80 from an account holding 100, at the same time.

-- session A                                   -- session B
BEGIN ISOLATION LEVEL SERIALIZABLE;            BEGIN ISOLATION LEVEL SERIALIZABLE;
SELECT sum(amount) FROM entries                SELECT sum(amount) FROM entries
 WHERE account_id = 'alice';   -- 100.00        WHERE account_id = 'alice';   -- 100.00
INSERT INTO entries (...) VALUES               INSERT INTO entries (...) VALUES
  ('alice', -80, ...), ('bob', 80, ...);         ('alice', -80, ...), ('carol', 80, ...);
COMMIT;   -- ok                                COMMIT;
                                               -- ERROR 40001: could not serialize access
                                               -- due to read/write dependencies among
                                               -- transactions

-- B retries, now reads 20.00, and is refused by the application: insufficient funds.
-- Under the default READ COMMITTED both commits succeed and alice ends at -60.00.
