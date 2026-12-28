\set id random(1, 20000)
BEGIN;
UPDATE items SET qty = qty + 1 WHERE id = :id;
ROLLBACK;
