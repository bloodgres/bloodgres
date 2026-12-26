"""Subprocess lifecycle manager & URL/ORM builders for the `bloodgres` CLI binary.

Zero third-party dependencies. Supports both synchronous (`with`) and non-blocking
asynchronous (`async with`) context managers, `--ready-file` (mode `0600`) startup
handshaking, clean `SIGTERM` shutdown + exit reaping (no zombie processes), and
first-class URL builders for SQLAlchemy 2 (`psycopg`, `asyncpg`, `psycopg2`) and Django.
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


def _validate_db_name(name: str, label: str = "db") -> None:
    if not isinstance(name, str) or not name or "\x00" in name:
        raise ValueError(f"{label} name must be a non-empty string without NUL bytes")


def _cleanup_instance(ref: weakref.ReferenceType[Bloodgres]) -> None:
    inst = ref()
    if inst is not None:
        try:
            inst.close()
        except BaseException:
            pass


class Bloodgres:
    """Managed Bloodgres database server process with sync and async context support.

    Instances start lazily on `__enter__`, `await __aenter__` (offloaded via
    `asyncio.to_thread` so the asyncio event loop is never blocked), explicit
    `start()` / `await astart()`, or first access to any connection property/method.
    """

    def __init__(
        self,
        *,
        data_dir: Path | None,
        db: str = "app",
        dbs: Sequence[str] | None = None,
        bin_path: str | os.PathLike[str] | None = None,
        startup_timeout: float = 10.0,
    ) -> None:
        _validate_db_name(db, "db")
        if startup_timeout <= 0:
            raise ValueError("startup_timeout must be positive")
        self._bin_path = find_binary(bin_path)
        self._data_dir = Path(data_dir).resolve() if data_dir is not None else None
        self._db = db
        self._startup_timeout = float(startup_timeout)
        self._all_dbs: list[str] = [db]
        if dbs is not None:
            for name in dbs:
                _validate_db_name(name, "dbs entry")
                if name not in self._all_dbs:
                    self._all_dbs.append(name)

        self._runtime_dir: Path | None = None
        self._ready_file: Path | None = None
        self._stderr_path: Path | None = None
        self._stderr_file: Any = None
        self._proc: subprocess.Popen[bytes] | None = None
        self._started = False
        self._closed = False
        self._atexit_cb: Any = None

        self._uds_url: str | None = None
        self._tcp_url: str = ""
        self._database_url: str = ""
        self._port: int = 0
        self._password: str = ""
        self._socket_dir: str | None = None

    @classmethod
    def in_memory(
        cls,
        db: str = "app",
        *,
        dbs: Sequence[str] | None = None,
        bin_path: str | os.PathLike[str] | None = None,
        startup_timeout: float = 10.0,
    ) -> Bloodgres:
        """Create a managed in-memory Bloodgres server."""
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
        """Create a managed durable disk-backed Bloodgres server on `data_dir`."""
        return cls(
            data_dir=Path(data_dir),
            db=db,
            dbs=dbs,
            bin_path=bin_path,
            startup_timeout=startup_timeout,
        )

    def start(self) -> Bloodgres:
        """Start the backing `bloodgres serve` process if not already running."""
        if self._closed:
            raise RuntimeError("Bloodgres instance has already been closed")
        if self._started:
            return self

        try:
            runtime_dir = Path(tempfile.mkdtemp(prefix="bloodgres-py-"))
            if os.name == "posix":
                os.chmod(runtime_dir, 0o700)
            self._runtime_dir = runtime_dir
            self._ready_file = runtime_dir / "ready.env"
            self._stderr_path = runtime_dir / "stderr.log"
            self._stderr_file = open(self._stderr_path, "wb")

            self._spawn_and_wait(self._startup_timeout)
            self._started = True
            self._atexit_cb = lambda ref=weakref.ref(self): _cleanup_instance(ref)
            atexit.register(self._atexit_cb)
        except BaseException:
            # Also handles asyncio.CancelledError and KeyboardInterrupt so no child leaks.
            self.close()
            raise
        return self

    async def astart(self) -> Bloodgres:
        """Start the backing `bloodgres serve` process without blocking the event loop."""
        return await asyncio.to_thread(self.start)

    def _ensure_started(self) -> None:
        if not self._started:
            self.start()

    def _spawn_and_wait(self, startup_timeout: float) -> None:
        assert self._ready_file is not None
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
        while True:
            if self._ready_file.is_file():
                try:
                    content = self._ready_file.read_text(encoding="utf-8")
                except OSError:
                    content = ""
                if (
                    "PORT=" in content
                    and "TCP_URL=" in content
                    and "DATABASE_URL=" in content
                ):
                    raw_env = content
                    break
            rc = self._proc.poll()
            if rc is not None:
                err_text = self._read_stderr()
                raise RuntimeError(
                    f"bloodgres serve exited prematurely with status {rc}: {err_text.strip()}"
                )
            if time.monotonic() >= deadline:
                break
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
            if self._stderr_file is not None:
                self._stderr_file.flush()
        except Exception:
            pass
        if self._stderr_path is None:
            return ""
        try:
            return self._stderr_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return ""

    # --- Properties ---

    @property
    def database_url(self) -> str:
        """Preferred PostgreSQL connection URL (UDS on Unix, authenticated TCP on Windows)."""
        self._ensure_started()
        return self._database_url

    @property
    def tcp_url(self) -> str:
        """Authenticated loopback TCP connection URL (`sslmode=disable`)."""
        self._ensure_started()
        return self._tcp_url

    @property
    def uds_url(self) -> str | None:
        """Unix domain socket connection URL (or `None` on platforms without AF_UNIX)."""
        self._ensure_started()
        return self._uds_url

    @property
    def port(self) -> int:
        """Ephemeral loopback TCP / `.s.PGSQL.<port>` port."""
        self._ensure_started()
        return self._port

    @property
    def password(self) -> str:
        """Per-server random 128-bit password required by loopback TCP clients."""
        self._ensure_started()
        return self._password

    @property
    def socket_dir(self) -> str | None:
        """Private `0700` directory containing `.s.PGSQL.<port>` on Unix."""
        self._ensure_started()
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
        self._ensure_started()
        return self._proc.pid if self._proc is not None else None

    @property
    def is_running(self) -> bool:
        """Whether the backing `bloodgres serve` process is currently alive."""
        return self._proc is not None and self._proc.poll() is None

    # --- URL & ORM helpers ---

    def _use_uds(self, transport: Transport) -> bool:
        self._ensure_started()
        if transport == "tcp":
            return False
        if transport == "uds":
            if self._socket_dir is None:
                raise RuntimeError("Unix domain socket transport is unavailable on this platform")
            return True
        return self._socket_dir is not None

    def url(self, db: str | None = None, *, transport: Transport = "auto") -> str:
        """Build a standard `postgres://` URL for `db` (defaulting to the primary db)."""
        self._ensure_started()
        target = _percent_encode_segment(db or self._db)
        if self._use_uds(transport):
            assert self._socket_dir is not None
            encoded_sock = quote(self._socket_dir, safe="/")
            return (
                f"postgres://postgres@localhost:{self._port}/{target}"
                f"?host={encoded_sock}&sslmode=disable"
            )
        encoded_pw = quote(self._password, safe="")
        return (
            f"postgres://postgres:{encoded_pw}@127.0.0.1:{self._port}/{target}"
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
        self._ensure_started()
        scheme = f"postgresql+{driver}" if driver else "postgresql"
        target = _percent_encode_segment(db or self._db)
        is_asyncpg = driver == "asyncpg"
        ssl_param = "ssl=disable" if is_asyncpg else "sslmode=disable"

        if transport == "auto":
            use_uds = (not is_asyncpg) and (self._socket_dir is not None)
        else:
            use_uds = self._use_uds(transport)

        if use_uds:
            assert self._socket_dir is not None
            encoded_sock = quote(self._socket_dir, safe="/")
            # Empty netloc host avoids SQLAlchemy passing duplicate `host` kwargs to drivers.
            return (
                f"{scheme}://postgres@/{target}"
                f"?host={encoded_sock}&port={self._port}&{ssl_param}"
            )
        encoded_pw = quote(self._password, safe="")
        return (
            f"{scheme}://postgres:{encoded_pw}@127.0.0.1:{self._port}/{target}"
            f"?{ssl_param}"
        )

    def django_db_config(
        self,
        db: str | None = None,
        *,
        transport: Transport = "auto",
    ) -> dict[str, Any]:
        """Build a Django `DATABASES['default']` configuration dictionary."""
        self._ensure_started()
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
        self._ensure_started()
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

        cb = self._atexit_cb
        self._atexit_cb = None
        if cb is not None:
            try:
                atexit.unregister(cb)
            except Exception:
                pass

        exit_code: int | None = None
        proc = self._proc
        self._proc = None
        try:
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
        finally:
            stderr_file = self._stderr_file
            self._stderr_file = None
            if stderr_file is not None:
                try:
                    stderr_file.close()
                except Exception:
                    pass
            runtime_dir = self._runtime_dir
            self._runtime_dir = None
            if runtime_dir is not None:
                shutil.rmtree(runtime_dir, ignore_errors=True)
        return exit_code

    def __enter__(self) -> Bloodgres:
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    async def __aenter__(self) -> Bloodgres:
        return await self.astart()

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await asyncio.to_thread(self.close)
