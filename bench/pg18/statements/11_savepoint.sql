\set id random(1, 20000)
BEGIN;
SAVEPOINT s;
UPDATE items SET qty = qty + 1 WHERE id = :id;
ROLLBACK TO SAVEPOINT s;
COMMIT;
