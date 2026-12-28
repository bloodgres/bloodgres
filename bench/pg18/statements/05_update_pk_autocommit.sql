\set id random(1, 20000)
UPDATE items SET qty = qty + 1 WHERE id = :id;
