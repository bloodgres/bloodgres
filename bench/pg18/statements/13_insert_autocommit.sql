\set c random(1, 2000000000)
INSERT INTO items (firm_id, code, name, qty, price) VALUES (3, 'y' || :c, 'n', 1, 1.0) ON CONFLICT DO NOTHING;
