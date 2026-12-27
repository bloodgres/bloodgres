# pip install -e "connectors/python[pytest]" registers these fixtures automatically.
# `bloodgres_conn` is a connection to a fresh in-memory server made for this one test.

def test_orders_are_isolated(bloodgres_conn):
    bloodgres_conn.execute("CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, total INT)")
    bloodgres_conn.execute("INSERT INTO orders (total) VALUES (42)")
    assert bloodgres_conn.query("SELECT total FROM orders").dicts() == [{"total": "42"}]


def test_with_your_own_driver(bloodgres_url):
    import psycopg

    with psycopg.connect(bloodgres_url) as conn:
        assert conn.execute("SELECT 1 + 1").fetchone() == (2,)
