\set u random(1, 2000000000)
\set seed random(1, 2000)
BEGIN;
INSERT INTO users (email, name) VALUES ('t' || :u || '@x.test', 'Test User') RETURNING id AS uid \gset
INSERT INTO sessions (user_id, token, expires_at) VALUES (:uid, 'tok' || :u, now() + interval '1 hour');
SELECT id, email, name, role FROM users WHERE email = 't' || :u || '@x.test';
INSERT INTO posts (user_id, title, body) VALUES (:uid, 'First', 'One'), (:uid, 'Second', 'Two'), (:uid, 'Third', 'Three');
SELECT id, title, status FROM posts WHERE user_id = :uid ORDER BY id;
UPDATE posts SET status = 'published', published_at = now() WHERE user_id = :uid AND title = 'First';
INSERT INTO comments (post_id, user_id, body) SELECT p.id, :seed, 'Nice' FROM posts p WHERE p.user_id = :uid;
SELECT p.id, p.title, count(c.id) FROM posts p LEFT JOIN comments c ON c.post_id = p.id WHERE p.user_id = :uid GROUP BY p.id, p.title ORDER BY p.id;
SELECT u.name, p.title FROM posts p JOIN users u ON u.id = p.user_id WHERE p.status = 'published' ORDER BY p.published_at DESC NULLS LAST LIMIT 10;
UPDATE users SET updated_at = now(), settings = '{"theme": "dark"}' WHERE id = :uid;
SELECT count(*) FROM comments WHERE user_id = :seed;
DELETE FROM posts WHERE user_id = :uid AND title = 'Third';
SELECT count(*) FROM posts WHERE user_id = :uid;
ROLLBACK;
