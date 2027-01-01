"""Live integration test suite for the zero-dependency Bloodgres Python connector.

Run with:
    BLOODGRES_BIN=/path/to/bloodgres python3 -m unittest discover -s tests -v
"""

from __future__ import annotations

import asyncio
import os
import tempfile
import types
import unittest
from pathlib import Path
from urllib.parse import parse_qs, urlparse

from bloodgres import (
    Bloodgres,
    BloodgresError,
    Connection,
    bloodgres_lifespan,
    find_binary,
    get_db,
)


def _resolve_test_bin() -> Path:
    env = os.environ.get("BLOODGRES_BIN")
    if env and Path(env).is_file():
        return Path(env)
    return find_binary()


class BloodgresConnectorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.bin_path = _resolve_test_bin()

    def test_tcp_auth_and_rejects_wrong_password(self) -> None:
        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            self.assertTrue(bg.is_running)
            self.assertGreater(bg.port, 0)
            self.assertGreaterEqual(len(bg.password), 32)
            self.assertIn(bg.password, bg.tcp_url)

            # Valid TCP password authentication succeeds
            with bg.connect(transport="tcp") as conn:
                self.assertNotEqual(conn.backend_pid, 0)
                self.assertNotEqual(conn.backend_secret, 0)
                res = conn.query("SELECT 1 + 2 AS total, current_database()")
                self.assertEqual(res.columns[0].name, "total")
                self.assertEqual(res.scalar(), "3")
                self.assertEqual(res[0][1], "app")

            # Direct connect_url over TCP also works
            with Connection.connect_url(bg.tcp_url) as conn2:
                self.assertEqual(conn2.query("SELECT 'tcp-ok'").scalar(), "tcp-ok")

            # Wrong password must fail with PostgreSQL SQLSTATE 28P01
            with self.assertRaises(BloodgresError) as ctx:
                Connection.connect_tcp(
                    "127.0.0.1",
                    bg.port,
                    "app",
                    user="postgres",
                    password="wrong-password-123",
                )
            self.assertEqual(ctx.exception.sqlstate, "28P01")

    def test_uds_connection_and_multi_db(self) -> None:
        if not hasattr(__import__("socket"), "AF_UNIX"):
            self.skipTest("AF_UNIX unavailable on this platform")

        with Bloodgres.in_memory(
            db="app", dbs=["analytics"], bin_path=self.bin_path
        ) as bg:
            self.assertIsNotNone(bg.uds_url)
            self.assertIsNotNone(bg.socket_dir)
            self.assertEqual(bg.database_url, bg.uds_url)

            with bg.connect(transport="uds") as conn:
                conn.execute("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, label TEXT)")
                tag = conn.execute("INSERT INTO items (label) VALUES ('from-uds')")
                self.assertEqual(tag, "INSERT 0 1")
                res = conn.query("SELECT id, label FROM items")
                self.assertEqual(res.rowcount, 1)
                self.assertEqual(res.dicts(), [{"id": "1", "label": "from-uds"}])

            # Secondary pre-created database via connect_url
            analytics_url = bg.url("analytics", transport="uds")
            with Connection.connect_url(analytics_url) as aconn:
                self.assertEqual(
                    aconn.query("SELECT current_database()").scalar(), "analytics"
                )

    def test_transactions_and_sqlstate_errors(self) -> None:
        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            with bg.connect() as conn:
                conn.execute(
                    """
                    CREATE TABLE ledger (
                        id INT PRIMARY KEY,
                        amount INT NOT NULL CHECK (amount >= 0)
                    )
                    """
                )
                # Committed transaction
                conn.execute("BEGIN")
                conn.execute("INSERT INTO ledger VALUES (1, 100)")
                conn.execute("COMMIT")
                self.assertEqual(conn.tx_status, "I")

                # Rolled-back transaction
                conn.execute("BEGIN")
                conn.execute("INSERT INTO ledger VALUES (2, 200)")
                self.assertEqual(conn.tx_status, "T")
                conn.execute("ROLLBACK")
                self.assertEqual(conn.query("SELECT count(*) FROM ledger").scalar(), "1")

                # Unique violation (23505) and CHECK violation (23514) keep connection usable
                with self.assertRaises(BloodgresError) as dup:
                    conn.execute("INSERT INTO ledger VALUES (1, 50)")
                self.assertEqual(dup.exception.sqlstate, "23505")

                with self.assertRaises(BloodgresError) as chk:
                    conn.execute("INSERT INTO ledger VALUES (3, -10)")
                self.assertEqual(chk.exception.sqlstate, "23514")

                # Aborted transaction returns 25P02 until ROLLBACK
                conn.execute("BEGIN")
                with self.assertRaises(BloodgresError) as miss:
                    conn.query("SELECT * FROM missing_table_xyz")
                self.assertEqual(miss.exception.sqlstate, "42P01")
                self.assertEqual(conn.tx_status, "E")
                with self.assertRaises(BloodgresError) as aborted:
                    conn.query("SELECT 1")
                self.assertEqual(aborted.exception.sqlstate, "25P02")
                conn.execute("ROLLBACK")
                self.assertEqual(conn.query("SELECT amount FROM ledger WHERE id = 1").scalar(), "100")

    def test_jsonb_and_pgvector_hnsw(self) -> None:
        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            with bg.connect() as conn:
                conn.execute(
                    """
                    CREATE EXTENSION IF NOT EXISTS vector;
                    CREATE TABLE docs (
                        id BIGSERIAL PRIMARY KEY,
                        title TEXT NOT NULL,
                        meta JSONB NOT NULL,
                        note TEXT,
                        embedding vector(4) NOT NULL
                    );
                    CREATE INDEX docs_emb_hnsw
                        ON docs USING hnsw (embedding vector_cosine_ops);
                    INSERT INTO docs (title, meta, note, embedding) VALUES
                        ('alpha', '{"lang":"py","rank":1}', NULL,    '[1,0,0,0]'),
                        ('beta',  '{"lang":"rs","rank":2}', 'hello', '[0,1,0,0]'),
                        ('gamma', '{"lang":"c","rank":3}',  NULL,    '[0,0,1,0]');
                    """
                )

                # JSONB update & containment operator
                conn.execute(
                    "UPDATE docs SET meta = jsonb_set(meta, '{featured}', 'true'::jsonb) "
                    "WHERE title = 'alpha'"
                )
                jres = conn.query(
                    "SELECT title, meta->>'lang', note FROM docs "
                    "WHERE meta @> '{\"featured\":true}'::jsonb"
                )
                self.assertEqual(jres.fetchall(), [("alpha", "py", None)])

                # pgvector HNSW cosine distance ordering
                vres = conn.query(
                    "SELECT title FROM docs "
                    "ORDER BY embedding <=> '[0.95,0.05,0,0]'::vector ASC LIMIT 2"
                )
                self.assertEqual([row[0] for row in vres], ["alpha", "beta"])

    def test_statement_timeout_57014(self) -> None:
        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            with bg.connect() as conn:
                conn.execute("SET statement_timeout = '40ms'")
                with self.assertRaises(BloodgresError) as ctx:
                    conn.query(
                        "WITH RECURSIVE r(n) AS ("
                        "  SELECT 1::bigint UNION ALL SELECT n + 1 FROM r WHERE n < 20000000"
                        ") SELECT count(*) FROM r"
                    )
                self.assertEqual(ctx.exception.sqlstate, "57014")

                # Connection recovers cleanly after statement_timeout
                conn.execute("SET statement_timeout = 0")
                self.assertEqual(conn.query("SELECT 99").scalar(), "99")

    def test_regression_copy_from_stdin_fails_and_connection_goes_on(self) -> None:
        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            with bg.connect() as conn:
                conn.execute("CREATE TABLE tcopy (a INT)")
                for sql in (
                    "COPY tcopy FROM STDIN",
                    "SELECT repeat('x', 10000); COPY tcopy FROM STDIN; SELECT 1",
                ):
                    with self.assertRaises(BloodgresError) as ctx:
                        conn.query(sql)
                    self.assertEqual(ctx.exception.sqlstate, "57014")
                    self.assertEqual(conn.query("SELECT 123 + count(*) FROM tcopy").scalar(), "123")

    def test_skip_locked_concurrent_connections(self) -> None:
        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            with bg.connect() as worker1, bg.connect(transport="tcp") as worker2:
                worker1.execute(
                    """
                    CREATE TABLE jobs (
                        id INT PRIMARY KEY,
                        status TEXT NOT NULL
                    );
                    INSERT INTO jobs VALUES (1, 'queued'), (2, 'queued'), (3, 'queued');
                    """
                )

                # Worker 1 claims job 1 inside an open transaction
                worker1.execute("BEGIN")
                job1 = worker1.query(
                    "SELECT id FROM jobs WHERE status = 'queued' "
                    "ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"
                ).scalar()
                self.assertEqual(job1, "1")

                # Worker 2 must skip locked job 1 and immediately claim job 2
                worker2.execute("BEGIN")
                job2 = worker2.query(
                    "SELECT id FROM jobs WHERE status = 'queued' "
                    "ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"
                ).scalar()
                self.assertEqual(job2, "2")

                worker1.execute("UPDATE jobs SET status = 'done' WHERE id = 1")
                worker2.execute("UPDATE jobs SET status = 'done' WHERE id = 2")
                worker1.execute("COMMIT")
                worker2.execute("COMMIT")

                remaining = worker1.query(
                    "SELECT id FROM jobs WHERE status = 'queued' ORDER BY id"
                ).fetchall()
                self.assertEqual(remaining, [("3",)])

    def test_durable_directory_reopen_and_clean_sigterm(self) -> None:
        with tempfile.TemporaryDirectory(prefix="bloodgres-py-durable-") as tmp:
            data_dir = Path(tmp) / "dbdata"

            bg1 = Bloodgres.open(data_dir, db="app", bin_path=self.bin_path)
            child_pid = bg1.pid
            self.assertIsNotNone(child_pid)
            with bg1.connect() as conn:
                conn.execute("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL)")
                conn.execute("INSERT INTO kv VALUES ('persist', 'yes'), ('count', '42')")
            exit_code = bg1.close()
            self.assertEqual(exit_code, 0)
            self.assertFalse(bg1.is_running)
            # Confirm child was fully reaped (no zombie process left behind)
            if os.name == "posix" and child_pid is not None:
                with self.assertRaises(ProcessLookupError):
                    os.kill(child_pid, 0)
            self.assertTrue((data_dir / "db.bg").is_file())

            # Reopen same directory and verify durability across restarts
            with Bloodgres.open(data_dir, db="app", bin_path=self.bin_path) as bg2:
                with bg2.connect() as conn2:
                    rows = conn2.query("SELECT k, v FROM kv ORDER BY k").fetchall()
                    self.assertEqual(rows, [("count", "42"), ("persist", "yes")])

    def test_large_result_empty_query_and_cancel_request(self) -> None:
        import threading
        import time

        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            with bg.connect(transport="tcp") as conn:
                # Empty query returns cleanly via EmptyQueryResponse ('I')
                empty = conn.query("")
                self.assertEqual(len(empty), 0)

                # Multi-chunk >100 KiB response over TCP
                big = conn.query(
                    "SELECT g, repeat('bloodgres-', 50) FROM generate_series(1, 200) AS g"
                )
                self.assertEqual(len(big), 200)
                self.assertEqual(len(big[0][1] or ""), 500)
                self.assertEqual(big[199][0], "200")

                # Live CancelRequest over a separate TCP socket returns SQLSTATE 57014
                def fire_cancel() -> None:
                    time.sleep(0.03)
                    conn.cancel()

                t = threading.Thread(target=fire_cancel, daemon=True)
                t.start()
                with self.assertRaises(BloodgresError) as ctx:
                    conn.query(
                        "WITH RECURSIVE r(n) AS ("
                        "  SELECT 1::bigint UNION ALL SELECT n + 1 FROM r WHERE n < 20000000"
                        ") SELECT count(*) FROM r"
                    )
                t.join(timeout=5.0)
                self.assertEqual(ctx.exception.sqlstate, "57014")
                self.assertEqual(conn.query("SELECT 'alive'").scalar(), "alive")

    def test_find_binary_and_optional_modules_importable(self) -> None:
        import importlib

        self.assertEqual(find_binary(self.bin_path), self.bin_path.resolve())
        with self.assertRaises(FileNotFoundError):
            find_binary("/nonexistent/path/to/bloodgres")

        # Optional plugin & example modules must import cleanly with zero pip deps
        importlib.import_module("bloodgres.pytest_plugin")
        importlib.import_module("examples.fastapi_app")

    def test_regression_socket_invalidation_on_timeout_and_notices_bound(self) -> None:
        # Regression (#9, #17, #24): socket timeout must invalidate the connection so
        # subsequent queries cannot read stale responses from the timed-out query.
        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            with bg.connect(transport="tcp", timeout=0.05) as conn:
                self.assertEqual(conn.notices.maxlen, 256)
                with self.assertRaises(TimeoutError):
                    conn.query(
                        "WITH RECURSIVE r(n) AS ("
                        "  SELECT 1::bigint UNION ALL SELECT n + 1 FROM r WHERE n < 20000000"
                        ") SELECT count(*) FROM r"
                    )
                with self.assertRaises(BloodgresError) as after:
                    conn.query("SELECT 'must-not-read-stale'")
                self.assertEqual(after.exception.sqlstate, "08003")

            # Validation regressions (#17, #24)
            with self.assertRaises(ValueError):
                Bloodgres.in_memory(db="app", dbs=["bad\x00name"], bin_path=self.bin_path)
            with self.assertRaises(ValueError):
                Bloodgres.in_memory(db="app", startup_timeout=0, bin_path=self.bin_path)

    def test_regression_base_exception_during_startup_reaps_child(self) -> None:
        # Regression (#7): KeyboardInterrupt / CancelledError during startup must clean up child & runtime_dir
        bg = Bloodgres.in_memory(db="app", bin_path=self.bin_path)
        orig_spawn = bg._spawn_and_wait

        def interrupt_mid_start(timeout: float) -> None:
            orig_spawn(timeout)
            raise KeyboardInterrupt("simulated interrupt")

        bg._spawn_and_wait = interrupt_mid_start  # type: ignore[method-assign]
        with self.assertRaises(KeyboardInterrupt):
            bg.start()
        self.assertFalse(bg.is_running)
        self.assertIsNone(bg._runtime_dir)

    def test_regression_async_startup_and_sync_on_startup_do_not_block_loop(self) -> None:
        import time

        async def run_nonblocking() -> None:
            ticks = 0
            done = False

            async def ticker() -> None:
                nonlocal ticks
                while not done:
                    ticks += 1
                    await asyncio.sleep(0.005)

            tick_task = asyncio.create_task(ticker())
            try:
                def slow_sync_hook(bg: Bloodgres) -> None:
                    time.sleep(0.05)
                    with bg.connect() as conn:
                        conn.execute("CREATE TABLE boot_ok (v INT)")

                fake_app = types.SimpleNamespace(state=types.SimpleNamespace())
                lifespan = bloodgres_lifespan(
                    db="app", bin_path=self.bin_path, on_startup=slow_sync_hook
                )
                async with lifespan(fake_app):
                    self.assertGreater(ticks, 2)
                    with fake_app.state.bloodgres.connect() as conn:
                        self.assertEqual(conn.query("SELECT count(*) FROM boot_ok").scalar(), "0")
            finally:
                done = True
                await tick_task

        asyncio.run(run_nonblocking())

    def test_async_context_manager_and_fastapi_helpers(self) -> None:
        async def run_async() -> None:
            async with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
                self.assertTrue(bg.is_running)
                with bg.connect() as conn:
                    self.assertEqual(conn.query("SELECT 7 * 6").scalar(), "42")
            self.assertFalse(bg.is_running)

            # Verify FastAPI lifespan & get_db dependency without needing fastapi installed
            fake_app = types.SimpleNamespace(state=types.SimpleNamespace())
            lifespan = bloodgres_lifespan(db="app", bin_path=self.bin_path)
            async with lifespan(fake_app):
                bg_inst = fake_app.state.bloodgres
                self.assertIsInstance(bg_inst, Bloodgres)
                fake_req = types.SimpleNamespace(app=fake_app)
                dep = get_db(fake_req)
                conn = next(dep)
                try:
                    self.assertEqual(conn.query("SELECT 'fastapi-ok'").scalar(), "fastapi-ok")
                finally:
                    try:
                        next(dep)
                    except StopIteration:
                        pass
            self.assertFalse(fake_app.state.bloodgres.is_running)

        asyncio.run(run_async())

    def test_sqlalchemy_and_django_builders(self) -> None:
        with Bloodgres.in_memory(db="app", bin_path=self.bin_path) as bg:
            # SQLAlchemy 2 psycopg (UDS auto on Unix, TCP explicit)
            sa_psy_auto = bg.sqlalchemy_url("psycopg")
            self.assertTrue(sa_psy_auto.startswith("postgresql+psycopg://"))
            self.assertIn("sslmode=disable", sa_psy_auto)

            sa_psy_tcp = bg.sqlalchemy_url("psycopg", transport="tcp")
            p_psy_tcp = urlparse(sa_psy_tcp)
            self.assertEqual(p_psy_tcp.scheme, "postgresql+psycopg")
            self.assertEqual(p_psy_tcp.hostname, "127.0.0.1")
            self.assertEqual(p_psy_tcp.port, bg.port)
            self.assertEqual(p_psy_tcp.password, bg.password)
            self.assertEqual(p_psy_tcp.path, "/app")
            self.assertEqual(parse_qs(p_psy_tcp.query)["sslmode"], ["disable"])

            # SQLAlchemy 2 asyncpg uses `ssl=disable` (not `sslmode=disable`)
            sa_asyncpg = bg.sqlalchemy_url("asyncpg")
            p_apg = urlparse(sa_asyncpg)
            self.assertEqual(p_apg.scheme, "postgresql+asyncpg")
            self.assertEqual(p_apg.hostname, "127.0.0.1")
            self.assertEqual(p_apg.port, bg.port)
            self.assertEqual(p_apg.password, bg.password)
            self.assertEqual(parse_qs(p_apg.query)["ssl"], ["disable"])
            self.assertNotIn("sslmode", parse_qs(p_apg.query))

            if bg.socket_dir is not None:
                sa_apg_uds = bg.sqlalchemy_url("asyncpg", transport="uds")
                p_apg_uds = urlparse(sa_apg_uds)
                self.assertIsNone(p_apg_uds.hostname)
                self.assertEqual(parse_qs(p_apg_uds.query)["host"], [bg.socket_dir])
                self.assertEqual(parse_qs(p_apg_uds.query)["port"], [str(bg.port)])

            # Django DATABASES['default']
            dj_tcp = bg.django_db_config(transport="tcp")
            self.assertEqual(dj_tcp["ENGINE"], "django.db.backends.postgresql")
            self.assertEqual(dj_tcp["NAME"], "app")
            self.assertEqual(dj_tcp["USER"], "postgres")
            self.assertEqual(dj_tcp["HOST"], "127.0.0.1")
            self.assertEqual(dj_tcp["PORT"], str(bg.port))
            self.assertEqual(dj_tcp["PASSWORD"], bg.password)
            self.assertEqual(dj_tcp["OPTIONS"], {"sslmode": "disable"})

            if bg.socket_dir is not None:
                dj_uds = bg.django_db_config(transport="uds")
                self.assertEqual(dj_uds["HOST"], bg.socket_dir)
                self.assertEqual(dj_uds["PASSWORD"], "")
                self.assertEqual(dj_uds["PORT"], str(bg.port))


if __name__ == "__main__":
    unittest.main()
