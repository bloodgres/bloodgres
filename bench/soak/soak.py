#!/usr/bin/env python3
"""Synthetic long-lived server soak driver for Bloodgres issue #8.

Plays consecutive runs of a multi-database, multi-worker integration test suite
against a single `bloodgres serve --memory` process over PostgreSQL wire protocol
v3.0 (extended protocol + prepared statements), measuring wall time, throughput,
VmRSS, and VmHWM per run.
"""

import argparse
import os
import re
import socket
import struct
import sys
import threading
import time
import urllib.parse


# ---------------------------------------------------------------------------
# Minimal PostgreSQL v3.0 wire protocol client (TCP cleartext & UDS trust)
# ---------------------------------------------------------------------------

class PgError(Exception):
    def __init__(self, code, message):
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


class PgConn:
    def __init__(self, url, timeout=60.0):
        parsed = urllib.parse.urlparse(url)
        qs = urllib.parse.parse_qs(parsed.query)
        self.user = urllib.parse.unquote(parsed.username or "postgres")
        self.password = urllib.parse.unquote(parsed.password or "")
        self.database = urllib.parse.unquote((parsed.path or "/postgres").lstrip("/") or "postgres")
        self.port = parsed.port or 5432
        self.host = parsed.hostname or "127.0.0.1"
        uds_dir = qs.get("host", [None])[0]

        if uds_dir and uds_dir.startswith("/"):
            sock_path = os.path.join(uds_dir, f".s.PGSQL.{self.port}")
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.sock.settimeout(timeout)
            self.sock.connect(sock_path)
        else:
            self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            self.sock.settimeout(timeout)
            self.sock.connect((self.host, self.port))

        self.buf = bytearray()
        self.closed = False
        self.tx_status = b"I"
        self.pid = 0
        self.secret = 0
        self._startup()

    def _recv_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError("server closed connection")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def _read_msg(self):
        hdr = self._recv_exact(5)
        tag = hdr[0:1]
        length = struct.unpack("!I", hdr[1:5])[0]
        body = self._recv_exact(length - 4)
        return tag, body

    def _send(self, data):
        self.sock.sendall(data)

    @staticmethod
    def _parse_error(body):
        code = "?????"
        msg = ""
        i = 0
        n = len(body)
        while i < n and body[i] != 0:
            ftype = chr(body[i])
            j = body.find(b"\x00", i + 1)
            if j < 0:
                break
            val = body[i + 1 : j].decode("utf-8", errors="replace")
            if ftype == "C":
                code = val
            elif ftype == "M":
                msg = val
            i = j + 1
        return PgError(code, msg)

    def _startup(self):
        params = (
            b"user\x00" + self.user.encode() + b"\x00"
            + b"database\x00" + self.database.encode() + b"\x00"
            + b"application_name\x00soak\x00\x00"
        )
        pkt = struct.pack("!II", 8 + len(params), 196608) + params
        self._send(pkt)
        while True:
            tag, body = self._read_msg()
            if tag == b"R":
                auth_type = struct.unpack("!I", body[:4])[0]
                if auth_type == 0:
                    continue
                elif auth_type == 3:
                    pw = self.password.encode() + b"\x00"
                    self._send(b"p" + struct.pack("!I", 4 + len(pw)) + pw)
                else:
                    raise RuntimeError(f"unsupported auth type {auth_type}")
            elif tag == b"K":
                self.pid, self.secret = struct.unpack("!ii", body[:8])
            elif tag == b"Z":
                self.tx_status = body[:1]
                return
            elif tag == b"E":
                raise self._parse_error(body)

    def simple(self, sql):
        payload = sql.encode() + b"\x00"
        self._send(b"Q" + struct.pack("!I", 4 + len(payload)) + payload)
        rows = []
        err = None
        while True:
            tag, body = self._read_msg()
            if tag == b"D":
                rows.append(self._decode_row(body))
            elif tag == b"E":
                err = self._parse_error(body)
            elif tag == b"Z":
                self.tx_status = body[:1]
                break
        if err is not None:
            raise err
        return rows

    @staticmethod
    def _decode_row(body):
        ncols = struct.unpack("!H", body[:2])[0]
        off = 2
        row = []
        for _ in range(ncols):
            flen = struct.unpack("!i", body[off : off + 4])[0]
            off += 4
            if flen < 0:
                row.append(None)
            else:
                row.append(body[off : off + flen].decode("utf-8", errors="replace"))
                off += flen
        return row

    @staticmethod
    def _msg(tag, body):
        return tag + struct.pack("!I", 4 + len(body)) + body

    def prepare(self, name, sql, param_oids=()):
        body = (
            name.encode() + b"\x00"
            + sql.encode() + b"\x00"
            + struct.pack("!H", len(param_oids))
            + b"".join(struct.pack("!I", oid) for oid in param_oids)
        )
        desc = b"S" + name.encode() + b"\x00"
        self._send(self._msg(b"P", body) + self._msg(b"D", desc) + self._msg(b"S", b""))
        err = None
        while True:
            tag, mbody = self._read_msg()
            if tag == b"E":
                err = self._parse_error(mbody)
            elif tag == b"Z":
                self.tx_status = mbody[:1]
                break
        if err is not None:
            raise err

    def exec_prepared(self, name, params=(), max_rows=0, portal="", close_portal=False):
        parts = [portal.encode() + b"\x00", name.encode() + b"\x00"]
        # 0 param format codes => all text
        parts.append(struct.pack("!H", 0))
        parts.append(struct.pack("!H", len(params)))
        for p in params:
            if p is None:
                parts.append(struct.pack("!i", -1))
            else:
                b = str(p).encode()
                parts.append(struct.pack("!i", len(b)) + b)
        # 0 result format codes => all text
        parts.append(struct.pack("!H", 0))
        bind_msg = self._msg(b"B", b"".join(parts))
        exec_msg = self._msg(b"E", portal.encode() + b"\x00" + struct.pack("!I", max_rows))
        close_msg = self._msg(b"C", b"P" + portal.encode() + b"\x00") if close_portal else b""
        sync_msg = self._msg(b"S", b"")
        self._send(bind_msg + exec_msg + close_msg + sync_msg)

        rows = []
        err = None
        suspended = False
        while True:
            tag, mbody = self._read_msg()
            if tag == b"D":
                rows.append(self._decode_row(mbody))
            elif tag == b"s":
                suspended = True
            elif tag == b"E":
                err = self._parse_error(mbody)
            elif tag == b"Z":
                self.tx_status = mbody[:1]
                break
        if err is not None:
            raise err
        return rows, suspended

    def close_stmt(self, name):
        self._send(self._msg(b"C", b"S" + name.encode() + b"\x00") + self._msg(b"S", b""))
        err = None
        while True:
            tag, mbody = self._read_msg()
            if tag == b"E":
                err = self._parse_error(mbody)
            elif tag == b"Z":
                self.tx_status = mbody[:1]
                break
        if err is not None:
            raise err

    def close(self, clean=True):
        if self.closed:
            return
        self.closed = True
        try:
            if clean:
                self._send(b"X\x00\x00\x00\x04")
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------
# Process memory inspection (/proc/<pid>)
# ---------------------------------------------------------------------------

def read_proc_mem(pid):
    rss_kib = 0
    hwm_kib = 0
    with open(f"/proc/{pid}/status", "r") as f:
        for line in f:
            if line.startswith("VmRSS:"):
                rss_kib = int(line.split()[1])
            elif line.startswith("VmHWM:"):
                hwm_kib = int(line.split()[1])
    anon_kib = 0
    try:
        with open(f"/proc/{pid}/smaps_rollup", "r") as f:
            for line in f:
                if line.startswith("Anonymous:"):
                    anon_kib = int(line.split()[1])
                    break
    except OSError:
        pass
    vmas = 0
    try:
        with open(f"/proc/{pid}/maps", "r") as f:
            for _ in f:
                vmas += 1
    except OSError:
        pass
    return rss_kib / 1024.0, hwm_kib / 1024.0, anon_kib / 1024.0, vmas


class MemSampler:
    """Background /proc/<pid> sampler tracking peak RSS, Anonymous, and VMA count during a run."""
    def __init__(self, pid, interval=0.2):
        self.pid = pid
        self.interval = interval
        self.stop_ev = threading.Event()
        self.peak_rss = 0.0
        self.peak_anon = 0.0
        self.peak_vmas = 0
        self.th = threading.Thread(target=self._loop, daemon=True)

    def start(self):
        self.th.start()

    def _loop(self):
        while not self.stop_ev.is_set():
            try:
                rss, _, anon, vmas = read_proc_mem(self.pid)
                if rss > self.peak_rss:
                    self.peak_rss = rss
                if anon > self.peak_anon:
                    self.peak_anon = anon
                if vmas > self.peak_vmas:
                    self.peak_vmas = vmas
            except OSError:
                break
            self.stop_ev.wait(self.interval)

    def stop(self):
        self.stop_ev.set()
        self.th.join(timeout=2.0)


# ---------------------------------------------------------------------------
# Schema, seeding, and synthetic test cases
# ---------------------------------------------------------------------------

MIGRATIONS = [
    """
    CREATE TYPE soak_status AS ENUM ('draft', 'pending', 'published', 'archived');
    """,
    """
    CREATE TABLE users (
        id bigserial PRIMARY KEY,
        email text NOT NULL UNIQUE,
        name text NOT NULL,
        role text NOT NULL DEFAULT 'member',
        settings jsonb NOT NULL DEFAULT '{}',
        created_at timestamptz NOT NULL DEFAULT now(),
        updated_at timestamptz
    );
    """,
    """
    CREATE TABLE sessions (
        id bigserial PRIMARY KEY,
        user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        token text NOT NULL UNIQUE,
        expires_at timestamptz NOT NULL
    );
    """,
    """
    CREATE TABLE posts (
        id bigserial PRIMARY KEY,
        user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        title text NOT NULL,
        body text NOT NULL,
        status text NOT NULL DEFAULT 'draft',
        views int NOT NULL DEFAULT 0,
        meta jsonb NOT NULL DEFAULT '{}',
        embedding vector(4),
        published_at timestamptz,
        created_at timestamptz NOT NULL DEFAULT now()
    );
    CREATE INDEX posts_user_idx ON posts (user_id);
    CREATE INDEX posts_status_idx ON posts (status, published_at);
    CREATE INDEX posts_meta_gin ON posts USING gin (meta);
    CREATE INDEX posts_emb_hnsw ON posts USING hnsw (embedding vector_cosine_ops);
    """,
    """
    CREATE TABLE tags (
        id bigserial PRIMARY KEY,
        name text NOT NULL UNIQUE
    );
    CREATE TABLE post_tags (
        post_id bigint NOT NULL REFERENCES posts (id) ON DELETE CASCADE,
        tag_id bigint NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
        PRIMARY KEY (post_id, tag_id)
    );
    """,
    """
    CREATE TABLE comments (
        id bigserial PRIMARY KEY,
        post_id bigint NOT NULL REFERENCES posts (id) ON DELETE CASCADE,
        user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        body text NOT NULL,
        created_at timestamptz NOT NULL DEFAULT now()
    );
    CREATE INDEX comments_post_idx ON comments (post_id);
    CREATE INDEX comments_user_idx ON comments (user_id);
    """,
    """
    CREATE TABLE ledger_items (
        id bigserial PRIMARY KEY,
        user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
        code text NOT NULL UNIQUE,
        amount numeric(12, 2) NOT NULL,
        memo text NOT NULL
    );
    CREATE INDEX ledger_items_user_idx ON ledger_items (user_id);
    """,
    """
    CREATE OR REPLACE FUNCTION soak_touch_count(n int) RETURNS int LANGUAGE plpgsql AS $$
    BEGIN
        RETURN n + 1;
    END;
    $$;
    """,
    """
    CREATE OR REPLACE VIEW published_posts AS
    SELECT p.id, p.user_id, p.title, p.views, u.name AS author_name
    FROM posts p JOIN users u ON u.id = p.user_id
    WHERE p.status = 'published';
    """,
]

DROP_ALL_SQL = """
DROP VIEW IF EXISTS published_posts CASCADE;
DROP FUNCTION IF EXISTS soak_touch_count(int) CASCADE;
DROP TABLE IF EXISTS ledger_items, comments, post_tags, tags, posts, sessions, users CASCADE;
DROP TYPE IF EXISTS soak_status CASCADE;
"""

TRUNCATE_ALL_SQL = """
TRUNCATE ledger_items, comments, post_tags, tags, posts, sessions, users RESTART IDENTITY CASCADE;
"""

SEED_SQL = """
INSERT INTO users (email, name)
SELECT 'seed' || g || '@x.test', 'Seed User ' || g
FROM generate_series(1, 200) g;

INSERT INTO tags (name)
SELECT 'tag' || g FROM generate_series(1, 20) g;

INSERT INTO posts (user_id, title, body, status, views, meta, embedding)
SELECT
    1 + g % 200,
    'Seed Post ' || g,
    'Body text for seed post ' || g || ' ' || repeat('x', 40),
    CASE WHEN g % 3 = 0 THEN 'published' ELSE 'draft' END,
    g % 500,
    ('{"cat": "c' || (g % 10) || '", "n": ' || g || '}')::jsonb,
    ('[' || ((g % 10) * 0.1) || ',' || (((g + 3) % 10) * 0.1) || ',0.5,0.5]')::vector
FROM generate_series(1, 600) g;

INSERT INTO post_tags (post_id, tag_id)
SELECT g, 1 + g % 20 FROM generate_series(1, 600) g;

INSERT INTO comments (post_id, user_id, body)
SELECT 1 + g % 600, 1 + g % 200, 'Seed comment ' || g
FROM generate_series(1, 1200) g;

INSERT INTO ledger_items (user_id, code, amount, memo)
SELECT 1 + g % 200, 'SEED-' || g, g * 1.25, 'seed memo ' || g
FROM generate_series(1, 400) g;

ANALYZE;
"""


def url_for_db(base_url, db, user=None):
    parsed = urllib.parse.urlparse(base_url)
    netloc = parsed.netloc
    if user is not None:
        if "@" in netloc:
            userinfo, hostport = netloc.split("@", 1)
            if ":" in userinfo:
                _, pw = userinfo.split(":", 1)
                netloc = f"{urllib.parse.quote(user)}:{pw}@{hostport}"
            else:
                netloc = f"{urllib.parse.quote(user)}@{hostport}"
        else:
            netloc = f"{urllib.parse.quote(user)}@{netloc}"
    return urllib.parse.urlunparse((parsed.scheme, netloc, "/" + db, parsed.params, parsed.query, parsed.fragment))


def setup_db_schema(db_url, wide_schema=False):
    conn = PgConn(db_url)
    try:
        for mig in MIGRATIONS:
            conn.simple(mig)
        if wide_schema:
            for wi in range(1, 16):
                conn.simple(
                    f"CREATE TABLE IF NOT EXISTS wide_ext_{wi} ("
                    f"id bigserial PRIMARY KEY, user_id bigint REFERENCES users(id) ON DELETE CASCADE, "
                    f"k text NOT NULL, v int NOT NULL DEFAULT 0, meta jsonb NOT NULL DEFAULT '{{}}');"
                    f"CREATE INDEX IF NOT EXISTS wide_ext_{wi}_k_idx ON wide_ext_{wi} (k);"
                )
        conn.simple(SEED_SQL)
    finally:
        conn.close(clean=True)


def reset_databases(base_url, admin_url, dbs, mode, user, extensions, wide_schema=False):
    if mode == "none":
        return
    if mode == "truncate":
        for db in dbs:
            conn = PgConn(url_for_db(base_url, db))
            try:
                conn.simple(TRUNCATE_ALL_SQL)
                conn.simple(SEED_SQL)
            finally:
                conn.close(clean=True)
    elif mode == "drop-tables":
        for db in dbs:
            conn = PgConn(url_for_db(base_url, db))
            try:
                if wide_schema:
                    for wi in range(1, 16):
                        conn.simple(f"DROP TABLE IF EXISTS wide_ext_{wi} CASCADE")
                conn.simple(DROP_ALL_SQL)
                for mig in MIGRATIONS:
                    conn.simple(mig)
                if wide_schema:
                    for wi in range(1, 16):
                        conn.simple(
                            f"CREATE TABLE IF NOT EXISTS wide_ext_{wi} ("
                            f"id bigserial PRIMARY KEY, user_id bigint REFERENCES users(id) ON DELETE CASCADE, "
                            f"k text NOT NULL, v int NOT NULL DEFAULT 0, meta jsonb NOT NULL DEFAULT '{{}}');"
                            f"CREATE INDEX IF NOT EXISTS wide_ext_{wi}_k_idx ON wide_ext_{wi} (k);"
                        )
                conn.simple(SEED_SQL)
            finally:
                conn.close(clean=True)
    elif mode == "drop-db":
        adm = PgConn(url_for_db(admin_url, "postgres", user="postgres"))
        try:
            for db in dbs:
                adm.simple(f'DROP DATABASE IF EXISTS "{db}"')
                adm.simple(f'CREATE DATABASE "{db}"')
        finally:
            adm.close(clean=True)
        for db in dbs:
            db_adm = PgConn(url_for_db(admin_url, db, user="postgres"))
            try:
                for ext in extensions:
                    db_adm.simple(f'CREATE EXTENSION IF NOT EXISTS "{ext}"')
                if user and user != "postgres":
                    db_adm.simple(f'GRANT ALL ON SCHEMA public TO "{user}"')
            finally:
                db_adm.close(clean=True)
            setup_db_schema(url_for_db(base_url, db), wide_schema=wide_schema)
    else:
        raise ValueError(f"unknown reset mode: {mode}")


def _prepare_suite(conn):
    conn.prepare("s_begin", "BEGIN")
    conn.prepare("s_rollback", "ROLLBACK")
    conn.prepare("s_ins_user", "INSERT INTO users (email, name, settings) VALUES ($1, $2, $3::jsonb) RETURNING id")
    conn.prepare("s_ins_sess", "INSERT INTO sessions (user_id, token, expires_at) VALUES ($1::bigint, $2, now() + interval '1 hour')")
    conn.prepare("s_sel_user", "SELECT id, email, name, role FROM users WHERE email = $1")
    conn.prepare(
        "s_ins_post",
        "INSERT INTO posts (user_id, title, body, status, meta, embedding) "
        "VALUES ($1::bigint, $2, $3, $4, $5::jsonb, $6::vector) RETURNING id",
    )
    conn.prepare("s_upd_post", "UPDATE posts SET status = 'published', views = views + 1, published_at = now() WHERE id = $1::bigint")
    conn.prepare("s_ins_comment", "INSERT INTO comments (post_id, user_id, body) VALUES ($1::bigint, $2::bigint, $3)")
    conn.prepare(
        "s_join",
        "SELECT p.id, p.title, count(c.id) FROM posts p "
        "LEFT JOIN comments c ON c.post_id = p.id "
        "WHERE p.user_id = $1::bigint GROUP BY p.id, p.title ORDER BY p.id LIMIT 20",
    )
    conn.prepare("s_del_post", "DELETE FROM posts WHERE id = $1::bigint")
    conn.prepare("s_vec", "SELECT id FROM posts WHERE embedding IS NOT NULL ORDER BY embedding <=> $1::vector LIMIT 3")


def run_one_test(db_url, run_idx, worker_idx, test_idx, bulk_every, ddl_every, abrupt_every, bulk_rows, pooled_conn=None):
    """Simulate one integration test on a fresh or pooled connection using extended protocol."""
    uid_tag = f"r{run_idx}_w{worker_idx}_t{test_idx}"
    is_bulk = bulk_every > 0 and (test_idx % bulk_every == bulk_every - 1)
    is_ddl = ddl_every > 0 and (test_idx % ddl_every == 2)
    is_abrupt = abrupt_every > 0 and (test_idx % abrupt_every == abrupt_every - 1)
    seed_user = 1 + ((test_idx * 7 + worker_idx * 31) % 200)

    owns_conn = pooled_conn is None or is_abrupt
    conn = PgConn(db_url) if owns_conn else pooled_conn
    clean_close = True
    try:
        if owns_conn:
            _prepare_suite(conn)

        conn.exec_prepared("s_begin")

        rows, _ = conn.exec_prepared("s_ins_user", (f"{uid_tag}@soak.test", f"User {uid_tag}", '{"theme":"dark"}'))
        uid = int(rows[0][0])
        conn.exec_prepared("s_ins_sess", (uid, f"tok_{uid_tag}"))
        urows, _ = conn.exec_prepared("s_sel_user", (f"{uid_tag}@soak.test",))
        assert len(urows) == 1 and int(urows[0][0]) == uid

        p1 = int(
            conn.exec_prepared(
                "s_ins_post",
                (uid, f"First {uid_tag}", "Hello body " + uid_tag, "draft", '{"tag":"a"}', "[0.2,0.4,0.6,0.8]"),
            )[0][0][0]
        )
        p2 = int(
            conn.exec_prepared(
                "s_ins_post",
                (uid, f"Second {uid_tag}", "Second body " + uid_tag, "draft", '{"tag":"b"}', "[0.8,0.6,0.4,0.2]"),
            )[0][0][0]
        )
        conn.exec_prepared("s_upd_post", (p1,))
        conn.exec_prepared("s_ins_comment", (p1, seed_user, f"Comment on {uid_tag}"))
        conn.exec_prepared("s_ins_comment", (p2, seed_user, f"Comment 2 on {uid_tag}"))
        jrows, _ = conn.exec_prepared("s_join", (uid,))
        assert len(jrows) == 2

        # Savepoint + rollback to savepoint
        conn.simple("SAVEPOINT sp1")
        conn.exec_prepared("s_del_post", (p2,))
        conn.simple("ROLLBACK TO SAVEPOINT sp1")
        conn.simple("RELEASE SAVEPOINT sp1")

        # Vector query + view + function
        conn.exec_prepared("s_vec", ("[0.2,0.4,0.6,0.8]",))
        conn.simple("SELECT soak_touch_count(count(*)::int) FROM published_posts WHERE views > 100")

        if is_ddl:
            # Transactional DDL inside DO block, rolled back with the test
            conn.simple(
                "DO $$ BEGIN "
                "ALTER TABLE posts ALTER COLUMN status SET DEFAULT 'pending'; "
                "ALTER TABLE posts ALTER COLUMN status SET DEFAULT 'draft'; "
                "END $$;"
            )
            conn.simple(f"CREATE TABLE tmp_{uid_tag} (id serial PRIMARY KEY, v text NOT NULL)")
            conn.simple(f"INSERT INTO tmp_{uid_tag} (v) SELECT 'v' || g FROM generate_series(1, 20) g")

        if is_bulk:
            # Periodic 5,000-row batch rolled back at end of test
            conn.prepare(
                "s_bulk",
                "INSERT INTO ledger_items (user_id, code, amount, memo) "
                "SELECT 1 + g % 200, $1 || g, g * 1.5, 'bulk ' || g "
                "FROM generate_series(1, $2::int) g",
            )
            conn.exec_prepared("s_bulk", (f"B_{uid_tag}_", bulk_rows))

        if is_abrupt:
            # Abrupt disconnect modes rotating across:
            # 0: mid-active transaction (uncommitted writes)
            # 1: mid-failed transaction (25P02 aborted state)
            # 2: suspended row-limited portal inside open transaction
            kind = (test_idx // abrupt_every) % 3
            if kind == 1:
                try:
                    conn.exec_prepared("s_ins_user", (f"{uid_tag}@soak.test", "dup", "{}"))
                except PgError:
                    pass
            elif kind == 2:
                conn.prepare("s_scan_some", "SELECT id, title FROM posts ORDER BY id")
                conn.exec_prepared("s_scan_some", (), max_rows=1, portal="p_susp", close_portal=False)
            clean_close = False
            conn.close(clean=False)
            return

        conn.exec_prepared("s_del_post", (p2,))
        conn.exec_prepared("s_rollback")
        if is_bulk and not owns_conn:
            conn.close_stmt("s_bulk")
    finally:
        if owns_conn:
            conn.close(clean=clean_close)


def worker_loop(db_url, run_idx, worker_idx, n_tests, bulk_every, ddl_every, abrupt_every, bulk_rows, pool_size, errors):
    pool = []
    try:
        for _ in range(pool_size):
            c = PgConn(db_url)
            _prepare_suite(c)
            pool.append(c)
        for t in range(n_tests):
            pc = pool[t % pool_size] if pool_size > 0 else None
            run_one_test(db_url, run_idx, worker_idx, t, bulk_every, ddl_every, abrupt_every, bulk_rows, pooled_conn=pc)
    except Exception as exc:
        errors.append((worker_idx, exc))
    finally:
        for c in pool:
            c.close(clean=True)


def main():
    ap = argparse.ArgumentParser(description="Long-lived Bloodgres soak driver")
    ap.add_argument("--url", required=True, help="Primary client connection URL (TCP or UDS)")
    ap.add_argument("--admin-url", default=None, help="Superuser connection URL (for drop-db reset)")
    ap.add_argument("--pid", type=int, required=True, help="Server PID for /proc memory sampling")
    ap.add_argument("--dbs", default="soak_1,soak_2,soak_3", help="Comma-separated database names")
    ap.add_argument("--user", default="app", help="Client role name")
    ap.add_argument("--extensions", default="vector,unaccent,pg_trgm", help="Comma-separated extensions")
    ap.add_argument("--reset", choices=["none", "truncate", "drop-tables", "drop-db"], default="none")
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--tests-per-db", type=int, default=200)
    ap.add_argument("--bulk-every", type=int, default=40)
    ap.add_argument("--bulk-rows", type=int, default=5000)
    ap.add_argument("--ddl-every", type=int, default=10)
    ap.add_argument("--abrupt-every", type=int, default=12)
    ap.add_argument("--no-drain", action="store_true", help="Keep persistent idle connections open across all runs (never drain to 0 sessions)")
    ap.add_argument("--pool-size", type=int, default=0, help="Reuse N persistent pooled connections per worker instead of reconnecting per test")
    ap.add_argument("--wide-schema", action="store_true", help="Add 15 extra indexed tables per DB to stress catalog retention")
    ap.add_argument("--max-slowdown-pct", type=float, default=15.0)
    ap.add_argument("--max-rss-growth-pct", type=float, default=15.0)
    ap.add_argument("--rss-slack-mib", type=float, default=6.0)
    ap.add_argument("--no-fail", action="store_true", help="Report only; always exit 0 unless SQL/protocol error")
    args = ap.parse_args()

    dbs = [d.strip() for d in args.dbs.split(",") if d.strip()]
    exts = [e.strip() for e in args.extensions.split(",") if e.strip()]
    admin_url = args.admin_url or args.url

    # Initial schema + seed on all databases
    for db in dbs:
        setup_db_schema(url_for_db(args.url, db), wide_schema=args.wide_schema)
    hold_conns = []
    if args.no_drain and args.reset != "drop-db":
        # Keep one idle session open on every DB across all runs so the server never drains to 0 sessions.
        for db in dbs:
            hc = PgConn(url_for_db(args.url, db))
            hc.simple("SELECT 1")
            hold_conns.append(hc)
    time.sleep(0.3)
    rss0, hwm0, anon0, vmas0 = read_proc_mem(args.pid)
    print(f"setup: reset={args.reset} dbs={len(dbs)} tests/run={args.tests_per_db * len(dbs)} "
          f"no_drain={args.no_drain} pool={args.pool_size} wide={args.wide_schema} "
          f"RSS={rss0:.1f} MiB HWM={hwm0:.1f} MiB Anon={anon0:.1f} MiB VMAs={vmas0}", flush=True)
    print(f"{'run':>3} {'wall_s':>8} {'tests/s':>9} {'rss_pre':>9} {'rss_end':>9} {'peak_rss':>9} {'hwm':>9} {'anon':>9} {'vmas':>6}", flush=True)

    run_times = []
    run_rss = []
    total_tests = args.tests_per_db * len(dbs)

    try:
        for run_idx in range(1, args.runs + 1):
            if run_idx > 1:
                reset_databases(args.url, admin_url, dbs, args.reset, args.user, exts, wide_schema=args.wide_schema)
                time.sleep(0.2)
            rss_pre, _, _, _ = read_proc_mem(args.pid)

            sampler = MemSampler(args.pid)
            sampler.start()
            t0 = time.monotonic()
            errors = []
            threads = []
            for wi, db in enumerate(dbs):
                th = threading.Thread(
                    target=worker_loop,
                    args=(
                        url_for_db(args.url, db),
                        run_idx,
                        wi,
                        args.tests_per_db,
                        args.bulk_every,
                        args.ddl_every,
                        args.abrupt_every,
                        args.bulk_rows,
                        args.pool_size,
                        errors,
                    ),
                )
                th.start()
                threads.append(th)
            for th in threads:
                th.join()
            wall = time.monotonic() - t0
            sampler.stop()

            if errors:
                for wi, exc in errors:
                    print(f"ERROR worker {wi} in run {run_idx}: {exc}", file=sys.stderr)
                sys.exit(2)

            # Wait briefly so server session threads finish closing & releasing SessionBox
            if not args.no_drain:
                time.sleep(0.4)
            else:
                time.sleep(0.1)
            rss_end, hwm_end, anon_end, vmas_end = read_proc_mem(args.pid)
            peak_rss = max(sampler.peak_rss, rss_end)
            tps = total_tests / wall if wall > 0 else 0.0
            run_times.append(wall)
            run_rss.append(rss_end)
            print(f"{run_idx:>3} {wall:>8.2f} {tps:>9.1f} {rss_pre:>9.1f} {rss_end:>9.1f} {peak_rss:>9.1f} {hwm_end:>9.1f} {anon_end:>9.1f} {vmas_end:>6}", flush=True)
    finally:
        for hc in hold_conns:
            hc.close(clean=True)

    # Verify live row counts are untouched on every DB after all rollbacks
    for db in dbs:
        c = PgConn(url_for_db(args.url, db))
        try:
            u = int(c.simple("SELECT count(*) FROM users")[0][0])
            p = int(c.simple("SELECT count(*) FROM posts")[0][0])
            l = int(c.simple("SELECT count(*) FROM ledger_items")[0][0])
            if (u, p, l) != (200, 600, 400):
                print(f"ERROR db {db}: unexpected row counts after rollbacks: users={u} posts={p} ledger={l}", file=sys.stderr)
                sys.exit(2)
        finally:
            c.close(clean=True)

    time.sleep(0.3)
    rss_final, hwm_final, anon_final, vmas_final = read_proc_mem(args.pid)
    slowdown_pct = (run_times[-1] / run_times[0] - 1.0) * 100.0 if run_times[0] > 0 else 0.0
    rss_growth_pct = (run_rss[-1] / run_rss[0] - 1.0) * 100.0 if run_rss[0] > 0 else 0.0
    rss_delta_mib = run_rss[-1] - run_rss[0]
    print(
        f"summary: slowdown={slowdown_pct:+.1f}% (run1={run_times[0]:.2f}s run{args.runs}={run_times[-1]:.2f}s) "
        f"rss_growth={rss_growth_pct:+.1f}% ({rss_delta_mib:+.1f} MiB, setup={rss0:.1f} run1={run_rss[0]:.1f} "
        f"run{args.runs}={run_rss[-1]:.1f} final={rss_final:.1f} HWM={hwm_final:.1f} VMAs={vmas_final})",
        flush=True,
    )

    if args.no_fail:
        return
    failed = False
    if slowdown_pct > args.max_slowdown_pct:
        print(f"FAIL: last run slowed by {slowdown_pct:.1f}% (limit {args.max_slowdown_pct:.1f}%)", file=sys.stderr)
        failed = True
    # Check memory did not keep climbing significantly beyond run 1 (or steadily after run 2)
    rss_limit = max(run_rss[0] * (1.0 + args.max_rss_growth_pct / 100.0), run_rss[0] + args.rss_slack_mib)
    if run_rss[-1] > rss_limit:
        print(
            f"FAIL: RSS climbed from {run_rss[0]:.1f} MiB to {run_rss[-1]:.1f} MiB "
            f"(limit {rss_limit:.1f} MiB)",
            file=sys.stderr,
        )
        failed = True
    elif len(run_rss) >= 4:
        late_limit = max(run_rss[1] * (1.0 + args.max_rss_growth_pct / 100.0), run_rss[1] + 3.5)
        if run_rss[-1] > late_limit:
            print(
                f"FAIL: RSS kept climbing from run 2 ({run_rss[1]:.1f} MiB) to run {len(run_rss)} "
                f"({run_rss[-1]:.1f} MiB, limit {late_limit:.1f} MiB)",
                file=sys.stderr,
            )
            failed = True
    if failed:
        sys.exit(1)


if __name__ == "__main__":
    main()
