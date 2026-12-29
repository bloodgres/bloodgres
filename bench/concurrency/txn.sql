-- What a test of an application does: write, read, roll back.
\set id random(1, 20000)
\set c random(100000, 9999999)
BEGIN;
INSERT INTO items (firm_id, code, name, qty, price) VALUES (2, 'x' || :c, 'n', 1, 1.0) ON CONFLICT DO NOTHING;
UPDATE items SET qty = qty + 1 WHERE id = :id;
SELECT count(*) FROM items WHERE firm_id = 1 AND qty = 5;
ROLLBACK;
