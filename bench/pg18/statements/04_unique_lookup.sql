\set id random(1, 20000)
SELECT id, name FROM items WHERE firm_id = 1 AND code = 'c' || :id;
