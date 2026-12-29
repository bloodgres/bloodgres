-- The table of the statements, and one for each control: `big` with what the window of that statement
-- computes in place of v. What takes PostgreSQL seconds, 5, 6 and 12, is replaced by values like it.
DROP TABLE IF EXISTS big;
CREATE TABLE big (id int PRIMARY KEY, g int, v int, n numeric(12,2), f float8, d date);
INSERT INTO big SELECT i, i % 50, ((i::bigint * 7919) % 1000 - 300)::int, ((i::bigint * 104729) % 1000000) / 100.0, ((i * 31) % 997) / 7.0, date '2020-01-01' + (i % 1500) FROM generate_series(1, 100000) i;
DROP TABLE IF EXISTS answers;
CREATE TABLE answers AS SELECT id,
  sum(v) OVER last1000 AS s1, count(*) OVER last1000 AS s2, avg(v) OVER last1000 AS s3,
  sum(n) OVER last1000 AS s4, v AS s5, n AS s6,
  sum(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN 10 PRECEDING AND 10 FOLLOWING) AS s7,
  sum(v) OVER (PARTITION BY g ORDER BY id) AS s8,
  sum(v) OVER (ORDER BY d RANGE BETWEEN '7 days' PRECEDING AND CURRENT ROW) AS s9,
  row_number() OVER (PARTITION BY g ORDER BY v, id) AS s10,
  first_value(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN 5 PRECEDING AND 5 FOLLOWING) AS s11,
  sum(v) OVER last1000 - v AS s12
FROM big WINDOW last1000 AS (ORDER BY id ROWS BETWEEN 999 PRECEDING AND CURRENT ROW);
DROP TABLE IF EXISTS answer1;
CREATE TABLE answer1 AS SELECT b.id, b.g, a.s1 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer2;
CREATE TABLE answer2 AS SELECT b.id, b.g, a.s2 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer3;
CREATE TABLE answer3 AS SELECT b.id, b.g, a.s3 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer4;
CREATE TABLE answer4 AS SELECT b.id, b.g, a.s4 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer5;
CREATE TABLE answer5 AS SELECT b.id, b.g, a.s5 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer6;
CREATE TABLE answer6 AS SELECT b.id, b.g, a.s6 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer7;
CREATE TABLE answer7 AS SELECT b.id, b.g, a.s7 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer8;
CREATE TABLE answer8 AS SELECT b.id, b.g, a.s8 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer9;
CREATE TABLE answer9 AS SELECT b.id, b.g, a.s9 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer10;
CREATE TABLE answer10 AS SELECT b.id, b.g, a.s10 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer11;
CREATE TABLE answer11 AS SELECT b.id, b.g, a.s11 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE IF EXISTS answer12;
CREATE TABLE answer12 AS SELECT b.id, b.g, a.s12 AS s, b.n, b.f, b.d FROM big b JOIN answers a ON a.id = b.id ORDER BY b.id;
DROP TABLE answers;
ANALYZE;
