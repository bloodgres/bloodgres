from bloodgres import Bloodgres

# Starts `bloodgres serve` for you and stops it when the block ends.
with Bloodgres.in_memory(db="app") as bg:
    with bg.connect() as conn:
        conn.execute("CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT)")
        conn.execute("INSERT INTO notes (body) VALUES ('hello from Bloodgres')")
        print(conn.query("SELECT id, body FROM notes").dicts())

    # The same server, through the drivers you already use:
    engine_url = bg.sqlalchemy_url("psycopg")  # SQLAlchemy 2: use_native_hstore=False
    django_db = bg.django_db_config()          # Django DATABASES["default"]
