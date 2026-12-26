"""FastAPI lifespan and dependency helpers for Bloodgres.

Works with zero required pip dependencies (uses real `fastapi.Request` annotations when
FastAPI is installed, and degrades cleanly to `Any` otherwise).
"""

import asyncio
import inspect
from contextlib import asynccontextmanager
from os import PathLike
from typing import Any, AsyncIterator, Callable, Iterator, Sequence

from .server import Bloodgres, Transport
from .wire import Connection

try:
    from fastapi import Request as _FastAPIRequest
except ImportError:  # pragma: no cover - FastAPI is an optional extra
    _FastAPIRequest = Any  # type: ignore[misc,assignment]


def bloodgres_lifespan(
    *,
    data_dir: str | PathLike[str] | None = None,
    db: str = "app",
    dbs: Sequence[str] | None = None,
    bin_path: str | PathLike[str] | None = None,
    startup_timeout: float = 10.0,
    state_attr: str = "bloodgres",
    on_startup: Callable[[Bloodgres], Any] | None = None,
) -> Callable[[Any], AsyncIterator[None]]:
    """Create a FastAPI `lifespan` context manager that manages a Bloodgres instance.

    Attaches the running `Bloodgres` instance to `app.state.<state_attr>` (default:
    `app.state.bloodgres`) and shuts it down cleanly via `SIGTERM` on application exit.
    Both startup and synchronous `on_startup` hooks run off the ASGI event loop via
    `asyncio.to_thread`.
    """

    @asynccontextmanager
    async def _lifespan(app: Any) -> AsyncIterator[None]:
        if data_dir is None:
            bg = Bloodgres.in_memory(
                db,
                dbs=dbs,
                bin_path=bin_path,
                startup_timeout=startup_timeout,
            )
        else:
            bg = Bloodgres.open(
                data_dir,
                db,
                dbs=dbs,
                bin_path=bin_path,
                startup_timeout=startup_timeout,
            )
        async with bg:
            setattr(app.state, state_attr, bg)
            if on_startup is not None:
                if inspect.iscoroutinefunction(on_startup):
                    await on_startup(bg)
                else:
                    result = await asyncio.to_thread(on_startup, bg)
                    if inspect.isawaitable(result):
                        await result
            yield

    return _lifespan


def get_bloodgres(request: _FastAPIRequest, *, state_attr: str = "bloodgres") -> Bloodgres:
    """Retrieve the active `Bloodgres` instance attached to `request.app.state`."""
    bg = getattr(request.app.state, state_attr, None)
    if bg is None:
        raise RuntimeError(
            f"Bloodgres instance not found on app.state.{state_attr}; "
            "did you pass lifespan=bloodgres_lifespan(...) to FastAPI()?"
        )
    return bg


def get_db(request: _FastAPIRequest) -> Iterator[Connection]:
    """FastAPI dependency (`Depends(get_db)`) yielding a per-request Bloodgres connection."""
    bg = get_bloodgres(request)
    conn = bg.connect()
    try:
        yield conn
    finally:
        conn.close()


def make_get_db(
    *,
    db: str | None = None,
    transport: Transport = "auto",
    state_attr: str = "bloodgres",
) -> Callable[[_FastAPIRequest], Iterator[Connection]]:
    """Build a customized `get_db` dependency targeting a specific `db` or `state_attr`."""

    def _dep(request: _FastAPIRequest) -> Iterator[Connection]:
        bg = get_bloodgres(request, state_attr=state_attr)
        conn = bg.connect(db=db, transport=transport)
        try:
            yield conn
        finally:
            conn.close()

    return _dep
