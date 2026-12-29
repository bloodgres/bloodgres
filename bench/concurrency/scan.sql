-- A scan of the whole table with a filter: nothing but CPU work in the engine. (PostgreSQL 18 would find
-- `qty = :q` by skipping through items_firm_qty_idx.)
\set q random(0, 99)
SELECT count(*), sum(price) FROM items WHERE qty + 0 = :q AND name LIKE 'name 1%';
