"""Idiomatic examples for Bloodgres with FastAPI, SQLAlchemy 2, and Django.

1. FastAPI (`bloodgres_lifespan` + `Depends(get_db)`):
     pip install "bloodgres[fastapi]"
     uvicorn examples.fastapi_app:app --reload

2. SQLAlchemy 2 (sync `psycopg` and async `asyncpg` engines):
     pip install "bloodgres[sqlalchemy,psycopg,asyncpg]"
     python -c "from examples.fastapi_app import sqlalchemy_sync_example; sqlalchemy_sync_example()"

3. Django `DATABASES` settings:
     pip install "bloodgres[django]"
     See `django_settings_example()` below.
"""

from __future__ import annotations

from typing import Any

from bloodgres import Bloodgres, Connection, bloodgres_lifespan, get_db


# --- 1. FastAPI application (zero-boilerplate embedded PostgreSQL + pgvector) ---

def _init_schema(bg: Bloodgres) -> None:
    with bg.connect() as conn:
        conn.execute(
            """
            CREATE EXTENSION IF NOT EXISTS vector;
            CREATE TABLE IF NOT EXISTS notes (
                id BIGSERIAL PRIMARY KEY,
                title TEXT NOT NULL,
                tags JSONB NOT NULL DEFAULT '[]'::jsonb,
                embedding vector(3)
            );
            CREATE INDEX IF NOT EXISTS notes_emb_hnsw
                ON notes USING hnsw (embedding vector_cosine_ops);
            """
        )


def create_app() -> Any:
    """Create a FastAPI app wired to Bloodgres via `bloodgres_lifespan` and `get_db`."""
    from fastapi import Depends, FastAPI

    app = FastAPI(
        title="Bloodgres Notes API",
        lifespan=bloodgres_lifespan(db="app", on_startup=_init_schema),
    )

    @app.post("/notes")
    def create_note(title: str, conn: Connection = Depends(get_db)) -> dict[str, Any]:
        # Note: `bloodgres.wire.Connection` uses Simple Query; for untrusted user input
        # in production, prefer parameterized queries via SQLAlchemy 2 / psycopg / asyncpg.
        safe_title = title.replace("'", "''")
        res = conn.query(
            f"INSERT INTO notes (title) VALUES ('{safe_title}') RETURNING id, title"
        )
        row = res.dicts()[0]
        return {"id": int(row["id"] or 0), "title": row["title"]}

    @app.get("/notes")
    def list_notes(conn: Connection = Depends(get_db)) -> list[dict[str, Any]]:
        return conn.query("SELECT id, title, tags FROM notes ORDER BY id").dicts()

    return app


# --- 2. SQLAlchemy 2 (sync psycopg 3 + async asyncpg) ---

def sqlalchemy_sync_example() -> None:
    """Connect SQLAlchemy 2 (psycopg 3) to an embedded Bloodgres instance."""
    from sqlalchemy import create_engine, text

    with Bloodgres.in_memory(db="app") as bg:
        engine = create_engine(bg.sqlalchemy_url(driver="psycopg"))
        with engine.begin() as conn:
            conn.execute(text("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT)"))
            conn.execute(text("INSERT INTO items (name) VALUES (:n)"), {"n": "espresso"})
            rows = conn.execute(text("SELECT id, name FROM items")).all()
            print("SQLAlchemy sync rows:", rows)
        engine.dispose()


async def sqlalchemy_async_example() -> None:
    """Connect SQLAlchemy 2 AsyncEngine (asyncpg) to an embedded Bloodgres instance."""
    from sqlalchemy import text
    from sqlalchemy.ext.asyncio import create_async_engine

    async with Bloodgres.in_memory(db="app") as bg:
        engine = create_async_engine(bg.sqlalchemy_url(driver="asyncpg"))
        async with engine.begin() as conn:
            await conn.execute(text("CREATE TABLE metrics (id BIGSERIAL PRIMARY KEY, v INT)"))
            await conn.execute(text("INSERT INTO metrics (v) VALUES (:v)"), {"v": 42})
            val = (await conn.execute(text("SELECT v FROM metrics"))).scalar_one()
            print("SQLAlchemy async scalar:", val)
        await engine.dispose()


# --- 3. Django `settings.py` configuration ---

def django_settings_example(data_dir: str = "./storage/bloodgres") -> dict[str, Any]:
    """Return a Django `DATABASES` dict backed by a durable Bloodgres directory."""
    bg = Bloodgres.open(data_dir, db="app")
    return {
        "DATABASES": {
            "default": bg.django_db_config(),
        },
        "_bloodgres": bg,  # Call `bg.close()` on process shutdown
    }
