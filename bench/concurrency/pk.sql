-- One client per database reads one row by its primary key.
\set id random(1, 20000)
SELECT name, qty FROM items WHERE id = :id;
