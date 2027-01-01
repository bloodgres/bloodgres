"""Pure-stdlib PostgreSQL v3.0 wire protocol client for Bloodgres.

Supports both Unix domain sockets (`.s.PGSQL.<port>`) and authenticated loopback TCP
(`AuthenticationCleartextPassword`), decoding `RowDescription`, `DataRow`,
`CommandComplete`, `EmptyQueryResponse`, `BackendKeyData`, `ReadyForQuery`, and
structured `ErrorResponse` frames with zero third-party packages.
"""

from __future__ import annotations

import os
import socket
import struct
from collections import deque
from dataclasses import dataclass
from typing import Any, Iterator
from urllib.parse import parse_qs, unquote, urlparse

PROTOCOL_3_0 = 196_608
CANCEL_REQUEST_CODE = 80_877_102
AUTH_OK = 0
AUTH_CLEARTEXT_PASSWORD = 3
MAX_MESSAGE_BYTES = 64 * 1024 * 1024
MAX_STARTUP_BYTES = 64 * 1024
MAX_PASSWORD_BYTES = 1024
MAX_RECV_CHUNK = 65_536
MAX_NOTICES = 256


class BloodgresError(Exception):
    """Structured PostgreSQL / Bloodgres database error carrying SQLSTATE."""

    def __init__(
        self,
        sqlstate: str,
        message: str,
        *,
        severity: str = "ERROR",
        detail: str | None = None,
        hint: str | None = None,
        routine: str | None = None,
    ) -> None:
        self.sqlstate = sqlstate
        self.message = message
        self.severity = severity
        self.detail = detail
        self.hint = hint
        self.routine = routine
        text = f"[{sqlstate}] {message}" if sqlstate else message
        super().__init__(text)


@dataclass(frozen=True)
class Column:
    """Metadata for a result column returned in `RowDescription`."""

    name: str
    type_oid: int
    format_code: int = 0


class QueryResult:
    """Result set returned by `Connection.query()`."""

    def __init__(
        self,
        columns: list[Column],
        rows: list[tuple[str | None, ...]],
        command_tag: str = "",
        tx_status: str = "I",
    ) -> None:
        self.columns = columns
        self.rows = rows
        self.command_tag = command_tag
        self.tx_status = tx_status

    @property
    def rowcount(self) -> int | None:
        """Affected/returned row count parsed from `CommandComplete`, if numeric."""
        if not self.command_tag:
            return None
        parts = self.command_tag.rsplit(" ", 1)
        if len(parts) == 2 and parts[1].isdigit():
            return int(parts[1])
        return None

    def fetchone(self) -> tuple[str | None, ...] | None:
        """Return the first row or `None` if empty."""
        return self.rows[0] if self.rows else None

    def fetchall(self) -> list[tuple[str | None, ...]]:
        """Return all rows as tuples of text values (`None` for SQL NULL)."""
        return list(self.rows)

    def scalar(self) -> str | None:
        """Return the first column of the first row, or `None` if empty."""
        if not self.rows or not self.rows[0]:
            return None
        return self.rows[0][0]

    def dicts(self) -> list[dict[str, str | None]]:
        """Return all rows as dictionaries keyed by column name."""
        names = [col.name for col in self.columns]
        return [dict(zip(names, row)) for row in self.rows]

    def __len__(self) -> int:
        return len(self.rows)

    def __iter__(self) -> Iterator[tuple[str | None, ...]]:
        return iter(self.rows)

    def __getitem__(self, index: int) -> tuple[str | None, ...]:
        return self.rows[index]

    def __repr__(self) -> str:
        return (
            f"QueryResult(columns={len(self.columns)}, rows={len(self.rows)}, "
            f"command_tag={self.command_tag!r})"
        )


def _encode_cstr(value: str) -> bytes:
    if "\x00" in value:
        raise ValueError("PostgreSQL wire string must not contain NUL bytes")
    return value.encode("utf-8") + b"\x00"


def _build_startup_message(user: str, database: str) -> bytes:
    body = (
        struct.pack("!I", PROTOCOL_3_0)
        + b"user\x00"
        + _encode_cstr(user)
        + b"database\x00"
        + _encode_cstr(database)
        + b"\x00"
    )
    total_len = len(body) + 4
    if total_len > MAX_STARTUP_BYTES:
        raise BloodgresError("54000", "StartupMessage exceeds 64 KiB wire limit")
    return struct.pack("!I", total_len) + body


def _build_password_message(password: str) -> bytes:
    payload = _encode_cstr(password)
    msg_len = len(payload) + 4
    if msg_len > MAX_PASSWORD_BYTES:
        raise BloodgresError("54000", "PasswordMessage exceeds 1 KiB wire limit")
    return b"p" + struct.pack("!I", msg_len) + payload


def _build_query_message(sql: str) -> bytes:
    payload = _encode_cstr(sql)
    msg_len = len(payload) + 4
    if msg_len > MAX_MESSAGE_BYTES:
        raise BloodgresError("54000", "SQL query exceeds 64 MiB wire limit")
    return b"Q" + struct.pack("!I", msg_len) + payload


def _build_copy_fail_message(reason: str) -> bytes:
    payload = _encode_cstr(reason)
    return b"f" + struct.pack("!I", len(payload) + 4) + payload


_COPY_FAIL_MESSAGE = _build_copy_fail_message("COPY FROM STDIN is not supported by this connector")


def _parse_error_response(body: bytes) -> BloodgresError:
    fields: dict[str, str] = {}
    pos = 0
    end = len(body)
    while pos < end and body[pos] != 0:
        tag = chr(body[pos])
        pos += 1
        nul = body.find(b"\x00", pos)
        if nul == -1:
            break
        fields[tag] = body[pos:nul].decode("utf-8", errors="replace")
        pos = nul + 1
    return BloodgresError(
        sqlstate=fields.get("C", "XX000"),
        message=fields.get("M", "unknown PostgreSQL error"),
        severity=fields.get("V") or fields.get("S") or "ERROR",
        detail=fields.get("D"),
        hint=fields.get("H"),
        routine=fields.get("R"),
    )


def _parse_row_description(body: bytes) -> list[Column]:
    if len(body) < 2:
        raise BloodgresError("08P01", "truncated RowDescription frame")
    (ncols,) = struct.unpack_from("!H", body, 0)
    pos = 2
    cols: list[Column] = []
    for _ in range(ncols):
        nul = body.find(b"\x00", pos)
        if nul == -1 or nul + 1 + 18 > len(body):
            raise BloodgresError("08P01", "malformed RowDescription column entry")
        name = body[pos:nul].decode("utf-8", errors="replace")
        pos = nul + 1
        _table_oid, _attnum, type_oid, _typlen, _atttypmod, fmt = struct.unpack_from(
            "!IhIhiH", body, pos
        )
        pos += 18
        cols.append(Column(name=name, type_oid=type_oid, format_code=fmt))
    return cols


def _parse_data_row(body: bytes) -> tuple[str | None, ...]:
    if len(body) < 2:
        raise BloodgresError("08P01", "truncated DataRow frame")
    (nvals,) = struct.unpack_from("!H", body, 0)
    pos = 2
    values: list[str | None] = []
    for _ in range(nvals):
        if pos + 4 > len(body):
            raise BloodgresError("08P01", "truncated DataRow value length")
        (vlen,) = struct.unpack_from("!i", body, pos)
        pos += 4
        if vlen == -1:
            values.append(None)
        elif vlen < -1:
            raise BloodgresError("08P01", f"invalid negative DataRow length: {vlen}")
        else:
            if pos + vlen > len(body):
                raise BloodgresError("08P01", "truncated DataRow value bytes")
            values.append(body[pos : pos + vlen].decode("utf-8", errors="replace"))
            pos += vlen
    return tuple(values)


class Connection:
    """Synchronous pure-stdlib PostgreSQL v3.0 connection to Bloodgres."""

    def __init__(
        self,
        sock: socket.socket,
        *,
        user: str,
        database: str,
        password: str = "",
        transport: str = "tcp",
        peer_addr: Any = None,
    ) -> None:
        self._sock: socket.socket | None = sock
        self._buf = bytearray()
        self._transport = transport
        self._peer_addr = peer_addr
        self.user = user
        self.database = database
        self.backend_pid: int = 0
        self.backend_secret: int = 0
        self._has_backend_key: bool = False
        self.tx_status: str = "I"
        self.parameters: dict[str, str] = {}
        self.notices: deque[str] = deque(maxlen=MAX_NOTICES)

        try:
            self._handshake(password)
        except BaseException:
            self.close(send_terminate=False)
            raise

    @classmethod
    def connect_tcp(
        cls,
        host: str,
        port: int,
        database: str = "postgres",
        *,
        user: str = "postgres",
        password: str = "",
        timeout: float | None = 30.0,
    ) -> Connection:
        """Connect over TCP (using `AuthenticationCleartextPassword` when requested)."""
        sock = socket.create_connection((host, port), timeout=timeout)
        try:
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError:
            pass
        return cls(
            sock,
            user=user,
            database=database,
            password=password,
            transport="tcp",
            peer_addr=(host, port),
        )

    @classmethod
    def connect_unix(
        cls,
        socket_dir: str,
        port: int,
        database: str = "postgres",
        *,
        user: str = "postgres",
        timeout: float | None = 30.0,
    ) -> Connection:
        """Connect over a PostgreSQL Unix domain socket (`<socket_dir>/.s.PGSQL.<port>`)."""
        if not hasattr(socket, "AF_UNIX"):
            raise OSError("Unix domain sockets are not supported on this platform")
        sock_path = os.path.join(socket_dir, f".s.PGSQL.{port}")
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(timeout)
        try:
            sock.connect(sock_path)
        except BaseException:
            sock.close()
            raise
        return cls(
            sock,
            user=user,
            database=database,
            password="",
            transport="uds",
            peer_addr=sock_path,
        )

    @classmethod
    def connect_url(cls, url: str, *, timeout: float | None = 30.0) -> Connection:
        """Connect from a PostgreSQL URL (auto-detecting UDS `?host=/...` vs TCP)."""
        parsed = urlparse(url)
        if parsed.scheme not in ("postgres", "postgresql"):
            raise ValueError(f"unsupported PostgreSQL URL scheme: {parsed.scheme!r}")
        user = unquote(parsed.username) if parsed.username else "postgres"
        password = unquote(parsed.password) if parsed.password else ""
        database = unquote(parsed.path.lstrip("/")) if parsed.path else "postgres"
        if not database:
            database = "postgres"
        qs = parse_qs(parsed.query)
        port_vals = qs.get("port")
        port = parsed.port or (int(port_vals[0]) if port_vals else 5432)

        host_param = qs.get("host", [None])[0]
        if host_param and host_param.startswith("/"):
            return cls.connect_unix(host_param, port, database, user=user, timeout=timeout)

        host = host_param or parsed.hostname or "127.0.0.1"
        return cls.connect_tcp(
            host, port, database, user=user, password=password, timeout=timeout
        )

    def _require_sock(self) -> socket.socket:
        if self._sock is None:
            raise BloodgresError("08003", "connection is closed")
        return self._sock

    def _read_exact(self, n: int) -> bytes:
        sock = self._require_sock()
        while len(self._buf) < n:
            want = min(MAX_RECV_CHUNK, max(4096, n - len(self._buf)))
            chunk = sock.recv(want)
            if not chunk:
                raise EOFError("PostgreSQL server closed the connection unexpectedly")
            self._buf.extend(chunk)
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def _read_message(self) -> tuple[str, bytes]:
        header = self._read_exact(5)
        tag = chr(header[0])
        (msg_len,) = struct.unpack("!I", header[1:5])
        if msg_len < 4 or msg_len > MAX_MESSAGE_BYTES:
            raise BloodgresError("08P01", f"invalid backend frame length: {msg_len}")
        body = self._read_exact(msg_len - 4)
        return tag, body

    def _handshake(self, password: str) -> None:
        sock = self._require_sock()
        sock.sendall(_build_startup_message(self.user, self.database))

        while True:
            tag, body = self._read_message()
            if tag == "R":
                if len(body) < 4:
                    raise BloodgresError("08P01", "truncated Authentication frame")
                (auth_type,) = struct.unpack_from("!I", body, 0)
                if auth_type == AUTH_OK:
                    continue
                if auth_type == AUTH_CLEARTEXT_PASSWORD:
                    sock.sendall(_build_password_message(password))
                    continue
                raise BloodgresError(
                    "0A000", f"unsupported authentication method: {auth_type}"
                )
            elif tag == "K":
                if len(body) >= 8:
                    self.backend_pid, self.backend_secret = struct.unpack_from("!ii", body, 0)
                    self._has_backend_key = True
            elif tag == "S":
                parts = body.split(b"\x00")
                if len(parts) >= 2:
                    key = parts[0].decode("utf-8", errors="replace")
                    val = parts[1].decode("utf-8", errors="replace")
                    self.parameters[key] = val
            elif tag == "N":
                self.notices.append(_parse_error_response(body).message)
            elif tag == "E":
                raise _parse_error_response(body)
            elif tag == "Z":
                self.tx_status = chr(body[0]) if body else "I"
                return

    def query(self, sql: str) -> QueryResult:
        """Execute a Simple Query and return its `QueryResult`.

        Always drains backend messages through `ReadyForQuery` (`Z`) before raising
        recoverable SQL `BloodgresError`, keeping the connection synchronized. Any
        `FATAL` error, framing error (`08P01`), socket timeout, EOF, or interrupt
        invalidates and closes the connection immediately so subsequent calls cannot
        read stale bytes from a desynchronized stream.

        `COPY ... FROM STDIN` is not supported: it is aborted, and raises SQLSTATE `57014`.
        """
        sock = self._require_sock()
        msg = _build_query_message(sql)

        columns: list[Column] = []
        rows: list[tuple[str | None, ...]] = []
        command_tag = ""
        error: BloodgresError | None = None

        try:
            sock.sendall(msg)
            while True:
                try:
                    tag, body = self._read_message()
                except EOFError:
                    self.close(send_terminate=False)
                    if error is not None:
                        raise error
                    raise

                if tag == "T":
                    columns = _parse_row_description(body)
                    rows = []
                elif tag == "D":
                    rows.append(_parse_data_row(body))
                elif tag == "C":
                    command_tag = body.rstrip(b"\x00").decode("utf-8", errors="replace")
                elif tag == "I":
                    continue
                elif tag == "S":
                    parts = body.split(b"\x00")
                    if len(parts) >= 2:
                        self.parameters[parts[0].decode("utf-8", errors="replace")] = parts[
                            1
                        ].decode("utf-8", errors="replace")
                elif tag == "N":
                    self.notices.append(_parse_error_response(body).message)
                elif tag == "E":
                    error = _parse_error_response(body)
                    if error.severity == "FATAL":
                        self.close(send_terminate=False)
                        raise error
                elif tag == "G":
                    # CopyInResponse: there is no data to send, and the server would wait for it.
                    sock.sendall(_COPY_FAIL_MESSAGE)
                elif tag == "Z":
                    self.tx_status = chr(body[0]) if body else "I"
                    break
        except BloodgresError as exc:
            if exc.severity == "FATAL" or exc.sqlstate == "08P01":
                self.close(send_terminate=False)
            raise
        except BaseException:
            # Timeout, OSError, KeyboardInterrupt, etc. leave unread frames on the wire.
            self.close(send_terminate=False)
            raise

        if error is not None:
            raise error
        return QueryResult(
            columns=columns,
            rows=rows,
            command_tag=command_tag,
            tx_status=self.tx_status,
        )

    def execute(self, sql: str) -> str:
        """Execute SQL and return the PostgreSQL `CommandComplete` tag."""
        return self.query(sql).command_tag

    def cancel(self, *, timeout: float = 2.0) -> None:
        """Send a PostgreSQL `CancelRequest` for this connection's active query."""
        if not self._has_backend_key or self.backend_pid == 0:
            raise BloodgresError("08003", "connection has no BackendKeyData for cancellation")
        packet = struct.pack(
            "!IIii", 16, CANCEL_REQUEST_CODE, self.backend_pid, self.backend_secret
        )
        if self._transport == "uds":
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(timeout)
            try:
                s.connect(self._peer_addr)
                s.sendall(packet)
            finally:
                s.close()
        else:
            with socket.create_connection(self._peer_addr, timeout=timeout) as s:
                s.sendall(packet)

    def close(self, *, send_terminate: bool = True) -> None:
        """Close the connection cleanly (sending PostgreSQL Terminate `X`)."""
        sock = self._sock
        self._sock = None
        self._buf.clear()
        if sock is None:
            return
        try:
            if send_terminate:
                try:
                    sock.sendall(b"X\x00\x00\x00\x04")
                except OSError:
                    pass
        finally:
            try:
                sock.close()
            except OSError:
                pass

    def __enter__(self) -> Connection:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()
