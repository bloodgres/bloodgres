\set q random(0, 99)
SELECT count(*) FROM items WHERE qty = :q;
