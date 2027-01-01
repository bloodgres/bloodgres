from bloodgres import Bloodgres
from sqlalchemy import create_engine, text

with Bloodgres.in_memory(db="app") as bg:
    # Zero-dependency client that ships with the connector:
    with bg.connect() as conn:
        conn.execute("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT)")

    # SQLAlchemy 2 on psycopg 3. Its hstore lookup calls to_regtype(), which Bloodgres does not
    # have, so turn it off. For an AsyncEngine, use bg.sqlalchemy_url("asyncpg").
    engine = create_engine(bg.sqlalchemy_url("psycopg"), use_native_hstore=False)
    with engine.begin() as conn:
        conn.execute(text("INSERT INTO items (name) VALUES (:n)"), {"n": "espresso"})
        print(conn.execute(text("SELECT id, name FROM items")).all())
    engine.dispose()

    # Django: DATABASES = {"default": bg.django_db_config()}
