from bloodgres import Bloodgres
from sqlalchemy import create_engine, text

with Bloodgres.in_memory(db="app") as bg:
    # Zero-dependency client that ships with the connector:
    with bg.connect() as conn:
        conn.execute("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT)")

    # SQLAlchemy 2 on psycopg 3. Use bg.sqlalchemy_url("asyncpg") for an AsyncEngine.
    engine = create_engine(bg.sqlalchemy_url("psycopg"))
    with engine.begin() as conn:
        conn.execute(text("INSERT INTO items (name) VALUES (:n)"), {"n": "espresso"})
        print(conn.execute(text("SELECT id, name FROM items")).all())
    engine.dispose()

    # Django: DATABASES = {"default": bg.django_db_config()}
