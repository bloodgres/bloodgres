-- A scan of the whole table with a filter: nothing but CPU work in the engine.
\set q random(0, 99)
SELECT count(*), sum(price) FROM items WHERE qty = :q AND name LIKE 'name 1%';
