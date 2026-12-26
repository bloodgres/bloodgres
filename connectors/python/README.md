# Bloodgres Python Connector

Official zero-dependency Python 3.10+ connector for **Bloodgres** (pure-stdlib PostgreSQL v3.0 wire client + subprocess manager + FastAPI / SQLAlchemy 2 / Django / pytest integrations).

## Quick Start

```python
from bloodgres import Bloodgres

with Bloodgres.in_memory(db="app") as bg:
    with bg.connect() as conn:
        conn.execute("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT)")
        conn.execute("INSERT INTO items (name) VALUES ('espresso')")
        print(conn.query("SELECT id, name FROM items").dicts())

    # Drop-in URLs for SQLAlchemy 2 & Django:
    sa_sync = bg.sqlalchemy_url("psycopg")
    sa_async = bg.sqlalchemy_url("asyncpg")
    django_cfg = bg.django_db_config()
```
