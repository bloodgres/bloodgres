from fastapi import Depends, FastAPI
from bloodgres import Bloodgres, Connection, bloodgres_lifespan, get_db


def init_schema(bg: Bloodgres) -> None:
    with bg.connect() as conn:
        conn.execute("CREATE TABLE IF NOT EXISTS notes (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL)")


# The database starts with the app and stops with it.
app = FastAPI(lifespan=bloodgres_lifespan(db="app", on_startup=init_schema))


@app.get("/notes")
def list_notes(conn: Connection = Depends(get_db)):
    return conn.query("SELECT id, title FROM notes ORDER BY id").dicts()
