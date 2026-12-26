"""Subprocess lifecycle manager & URL/ORM builders for the `bloodgres` CLI binary.

Zero third-party dependencies. Supports both synchronous (`with`) and asynchronous
(`async with`) context managers, `--ready-file` (mode `0600`) startup handshaking,
clean `SIGTERM` shutdown + exit reaping (no zombie processes), and first-class URL
builders for SQLAlchemy 2 (`psycopg`, `asyncpg`, `psycopg2`) and Django.
"""

from __future__ import annotations

import asyncio
import atexit
import os
import shutil
import signal
import subprocess
import tempfile
import time
import weakref
from pathlib import Path
from typing import Any, Literal, Sequence
from urllib.parse import parse_qs, quote, unquote, urlparse

from .wire import Connection

Transport = Literal["auto", "uds", "tcp"]


def find_binary(bin_path: str | os.PathLike[str] | None = None) -> Path:
    """Locate the `bloodgres` CLI binary.

    Resolution order:
      1. Explicit `bin_path` argument
      2. `BLOODGRES_BIN` environment variable
      3. `bloodgres` on `PATH`
      4. `target/release/bloodgres` or `target/debug/bloodgres` in enclosing repo directories
    """
    if bin_path is not None:
        p = Path(bin_path).expanduser()
        if p.is_file():
            return p.resolve()
        raise FileNotFoundError(f"bloodgres binary not found at explicit path: {p}")

    env_bin = os.environ.get("BLOODGRES_BIN")
    if env_bin:
        p = Path(env_bin).expanduser()
        if p.is_file():
            return p.resolve()
        raise FileNotFoundError(f"BLOODGRES_BIN points to non-existent file: {p}")

    on_path = shutil.which("bloodgres")
    if on_path:
        return Path(on_path).resolve()

    exe_name = "bloodgres.exe" if os.name == "nt" else "bloodgres"
    roots = [Path(__file__).resolve().parent, Path.cwd().resolve()]
    visited: set[Path] = set()
    for start in roots:
        for parent in (start, *start.parents):
            if parent in visited:
                continue
            visited.add(parent)
            for rel in (
                Path("target") / "release" / exe_name,
                Path("target") / "debug" / exe_name,
            ):
                candidate = parent / rel
                if candidate.is_file():
                    return candidate

    raise FileNotFoundError(
        "could not locate the `bloodgres` CLI binary; set BLOODGRES_BIN, add `bloodgres` "
        "to PATH, or build it with `cargo build --release --bin bloodgres`"
    )


def _percent_encode_segment(value: str) -> str:
    return quote(value, safe="-_.~")


def _cleanup_instance(ref: weakref.ReferenceType[Bloodgres]) -> None:
    inst = ref()
    if inst is not None:
        try:
            inst.close()
        except Exception:
            pass


class Bloodgres:
    """Managed Bloodgres database server process with sync and async context support."""

    def __init__(
        self,
        *,
        data_dir: Path | None,
        db: str = "app",
        dbs: Sequence[str] | None = None,
        bin_path: str | os.PathLike[str] | None = None,
        startup_timeout: float = 10.0,
    ) -> None:
        if not db or "\x00" in db:
            raise ValueError("db name must be non-empty and must not contain NUL")
        self._bin_path = find_binary(bin_path)
        self._data_dir = Path(data_dir).resolve() if data_dir is not None else None
        self._db = db
        self._all_dbs: list[str] = [db]
        if dbs:
            for name in dbs:
                if name and name not in self._all_dbs:
                    self._all_dbs.append(name)

        self._runtime_dir = Path(tempfile.mkdtemp(prefix="bloodgres-py-"))
        if os.name == "posix":
            os.chmod(self._runtime_dir, 0o700)
        self._ready_file = self._runtime_dir / "ready.env"
        self._stderr_path = self._runtime_dir / "stderr.log"
        self._stderr_file = open(self._stderr_path, "wb")
        self._proc: subprocess.Popen[bytes] | None = None
        self._closed = False

        self._uds_url: str | None = None
        self._tcp_url: str = ""
        self._database_url: str = ""
        self._port: int = 0
        self._password: str = ""
        self._socket_dir: str | None = None

        try:
            self._start(startup_timeout)
        except Exception:
            self.close()
            raise

        self._atexit_cb = lambda ref=weakref.ref(self): _cleanup_instance(ref)
        atexit.register(self._atexit_cb)

    @classmethod
    def in_memory(
        cls,
        db: str = "app",
        *,
        dbs: Sequence[str] | None = None,
        bin_path: str | os.PathLike[str] | None = None,
        startup_timeout: float = 10.0,
    ) -> Bloodgres:
        """Start an isolated in-memory Bloodgres server."""
        return cls(
            data_dir=None,
            db=db,
            dbs=dbs,
            bin_path=bin_path,
            startup_timeout=startup_timeout,
        )

    @classmethod
    def open(
        cls,
        data_dir: str | os.PathLike[str],
        db: str = "app",
        *,
        dbs: Sequence[str] | None = None,
        bin_path: str | os.PathLike[str] | None = None,
        startup_timeout: float = 10.0,
    ) -> Bloodgres:
        """Start a durable disk-backed Bloodgres server on `data_dir`."""
        return cls(
            data_dir=Path(data_dir),
            db=db,
            dbs=dbs,
            bin_path=bin_path,
            startup_timeout=startup_timeout,
        )

    def _start(self, startup_timeout: float) -> None:
        cmd: list[str] = [str(self._bin_path), "serve"]
        if self._data_dir is None:
            cmd.append("--memory")
        else:
            cmd.extend(["--dir", str(self._data_dir)])
        for name in self._all_dbs:
            cmd.extend(["--db", name])
        cmd.extend(["--ready-file", str(self._ready_file)])

        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=self._stderr_file,
        )

        deadline = time.monotonic() + startup_timeout
        raw_env: str | None = None
        while time.monotonic() < deadline:
            if self._ready_file.is_file():
                try:
                    content = self._ready_file.read_text(encoding="utf-8")
                except OSError:
                    content = ""
                if "PORT=" in content and "TCP_URL=" in content:
                    raw_env = content
                    break
            rc = self._proc.poll()
            if rc is not None:
                err_text = self._read_stderr()
                raise RuntimeError(
                    f"bloodgres serve exited prematurely with status {rc}: {err_text.strip()}"
                )
            time.sleep(0.01)

        if raw_env is None:
            err_text = self._read_stderr()
            raise TimeoutError(
                f"timed out after {startup_timeout:.1f}s waiting for Bloodgres ready file "
                f"({self._ready_file}): {err_text.strip()}"
            )

        # Remove ready file immediately after reading since it carries the loopback TCP token.
        try:
            self._ready_file.unlink(missing_ok=True)
        except OSError:
            pass

        values: dict[str, str] = {}
        for line in raw_env.splitlines():
            if "=" in line:
                k, v = line.split("=", 1)
                values[k.strip()] = v.strip()

        self._tcp_url = values["TCP_URL"]
        self._database_url = values["DATABASE_URL"]
        self._port = int(values["PORT"])

        parsed_tcp = urlparse(self._tcp_url)
        self._password = unquote(parsed_tcp.password or "")

        raw_uds = values.get("UDS_URL", "")
        parsed_uds = urlparse(raw_uds) if raw_uds else None
        host_qs = parse_qs(parsed_uds.query).get("host", []) if parsed_uds else []
        if host_qs and host_qs[0].startswith("/"):
            self._uds_url = raw_uds
            self._socket_dir = host_qs[0]
        else:
            self._uds_url = None
            self._socket_dir = None

    def _read_stderr(self) -> str:
        try:
            self._stderr_file.flush()
        except Exception:
            pass
        try:
            return self._stderr_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return ""

    # --- Properties ---

    @property
    def database_url(self) -> str:
        """Preferred PostgreSQL connection URL (UDS on Unix, authenticated TCP on Windows)."""
        return self._database_url

    @property
    def tcp_url(self) -> str:
        """Authenticated loopback TCP connection URL (`sslmode=disable`)."""
        return self._tcp_url

    @property
    def uds_url(self) -> str | None:
        """Unix domain socket connection URL (or `None` on platforms without AF_UNIX)."""
        return self._uds_url

    @property
    def port(self) -> int:
        """Ephemeral loopback TCP / `.s.PGSQL.<port>` port."""
        return self._port

    @property
    def password(self) -> str:
        """Per-server random 128-bit password required by loopback TCP clients."""
        return self._password

    @property
    def socket_dir(self) -> str | None:
        """Private `0700` directory containing `.s.PGSQL.<port>` on Unix."""
        return self._socket_dir

    @property
    def db(self) -> str:
        """Primary database name."""
        return self._db

    @property
    def data_dir(self) -> Path | None:
        """Durable data directory, or `None` for in-memory instances."""
        return self._data_dir

    @property
    def pid(self) -> int | None:
        """OS process ID of the running `bloodgres serve` child."""
        return self._proc.pid if self._proc is not None else None

    @property
    def is_running(self) -> bool:
        """Whether the backing `bloodgres serve` process is currently alive."""
        return self._proc is not None and self._proc.poll() is None

    # --- URL & ORM helpers ---

    def _use_uds(self, transport: Transport) -> bool:
        if transport == "tcp":
            return False
        if transport == "uds":
            if self._socket_dir is None:
                raise RuntimeError("Unix domain socket transport is unavailable on this platform")
            return True
        return self._socket_dir is not None

    def url(self, db: str | None = None, *, transport: Transport = "auto") -> str:
        """Build a standard `postgres://` URL for `db` (defaulting to the primary db)."""
        target = _percent_encode_segment(db or self._db)
        if self._use_uds(transport):
            return (
                f"postgres://postgres@localhost:{self._port}/{target}"
                f"?host={self._socket_dir}&sslmode=disable"
            )
        return (
            f"postgres://postgres:{self._password}@127.0.0.1:{self._port}/{target}"
            f"?sslmode=disable"
        )

    def sqlalchemy_url(
        self,
        driver: str = "psycopg",
        *,
        db: str | None = None,
        transport: Transport = "auto",
    ) -> str:
        """Build a SQLAlchemy 2 connection URL for `driver` (e.g. `'psycopg'`, `'asyncpg'`).

        Handles driver-specific query parameters accurately:
          - `psycopg` / `psycopg2`: uses `sslmode=disable` (and empty netloc host on UDS)
          - `asyncpg`: uses `ssl=disable` (since `asyncpg` rejects `sslmode`), defaulting to
            loopback TCP in `"auto"` mode for cross-platform compatibility and empty netloc
            host when `transport="uds"` is explicitly requested.
        """
        scheme = f"postgresql+{driver}" if driver else "postgresql"
        target = _percent_encode_segment(db or self._db)
        is_asyncpg = driver == "asyncpg"
        ssl_param = "ssl=disable" if is_asyncpg else "sslmode=disable"

        if transport == "auto":
            use_uds = (not is_asyncpg) and (self._socket_dir is not None)
        else:
            use_uds = self._use_uds(transport)

        if use_uds:
            # Empty netloc host avoids SQLAlchemy passing duplicate `host` kwargs to drivers.
            return (
                f"{scheme}://postgres@/{target}"
                f"?host={self._socket_dir}&port={self._port}&{ssl_param}"
            )
        return (
            f"{scheme}://postgres:{self._password}@127.0.0.1:{self._port}/{target}"
            f"?{ssl_param}"
        )

    def django_db_config(
        self,
        db: str | None = None,
        *,
        transport: Transport = "auto",
    ) -> dict[str, Any]:
        """Build a Django `DATABASES['default']` configuration dictionary."""
        target = db or self._db
        if self._use_uds(transport):
            return {
                "ENGINE": "django.db.backends.postgresql",
                "NAME": target,
                "USER": "postgres",
                "PASSWORD": "",
                "HOST": self._socket_dir,
                "PORT": str(self._port),
                "OPTIONS": {"sslmode": "disable"},
            }
        return {
            "ENGINE": "django.db.backends.postgresql",
            "NAME": target,
            "USER": "postgres",
            "PASSWORD": self._password,
            "HOST": "127.0.0.1",
            "PORT": str(self._port),
            "OPTIONS": {"sslmode": "disable"},
        }

    # --- Direct wire connection ---

    def connect(
        self,
        db: str | None = None,
        *,
        transport: Transport = "auto",
        user: str = "postgres",
        timeout: float | None = 30.0,
    ) -> Connection:
        """Open a pure-stdlib PostgreSQL v3.0 wire connection to this Bloodgres instance."""
        target = db or self._db
        if self._use_uds(transport):
            assert self._socket_dir is not None
            return Connection.connect_unix(
                self._socket_dir,
                self._port,
                target,
                user=user,
                timeout=timeout,
            )
        return Connection.connect_tcp(
            "127.0.0.1",
            self._port,
            target,
            user=user,
            password=self._password,
            timeout=timeout,
        )

    # --- Lifecycle & Context Managers ---

    def close(self, *, timeout: float = 10.0) -> int | None:
        """Gracefully stop `bloodgres serve` via `SIGTERM` and wait for exit (no zombies)."""
        if self._closed:
            return None
        self._closed = True

        cb = getattr(self, "_atexit_cb", None)
        if cb is not None:
            try:
                atexit.unregister(cb)
            except Exception:
                pass

        exit_code: int | None = None
        proc = self._proc
        self._proc = None
        if proc is not None:
            try:
                if proc.poll() is None:
                    if os.name == "posix":
                        proc.send_signal(signal.SIGTERM)
                    else:
                        proc.terminate()
                    try:
                        exit_code = proc.wait(timeout=timeout)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        exit_code = proc.wait(timeout=5.0)
                else:
                    exit_code = proc.wait()
            except OSError:
                pass

        try:
            self._stderr_file.close()
        except Exception:
            pass
        shutil.rmtree(self._runtime_dir, ignore_errors=True)
        return exit_code

    def __enter__(self) -> Bloodgres:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    async def __aenter__(self) -> Bloodgres:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await asyncio.to_thread(self.close)
