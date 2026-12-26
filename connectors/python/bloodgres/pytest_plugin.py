"""Pytest plugin providing fast, isolated Bloodgres fixtures.

Automatically discovered via the `pytest11` entry point when installed, and safely
importable even when `pytest` is not installed.
"""

from __future__ import annotations

from pathlib import Path
from typing import Iterator

from .server import Bloodgres
from .wire import Connection

try:
    import pytest
except ImportError:  # pragma: no cover - pytest is an optional extra
    pytest = None  # type: ignore[assignment]


if pytest is not None:

    @pytest.fixture(scope="session")
    def bloodgres_server() -> Iterator[Bloodgres]:
        """Session-scoped in-memory Bloodgres server."""
        with Bloodgres.in_memory() as bg:
            yield bg

    @pytest.fixture
    def bloodgres() -> Iterator[Bloodgres]:
        """Function-scoped isolated in-memory Bloodgres server."""
        with Bloodgres.in_memory() as bg:
            yield bg

    @pytest.fixture
    def bloodgres_url(bloodgres: Bloodgres) -> str:
        """PostgreSQL connection URL for the function-scoped Bloodgres server."""
        return bloodgres.database_url

    @pytest.fixture
    def bloodgres_conn(bloodgres: Bloodgres) -> Iterator[Connection]:
        """Pure-stdlib PostgreSQL v3.0 connection to the function-scoped server."""
        with bloodgres.connect() as conn:
            yield conn

    @pytest.fixture
    def bloodgres_dir(tmp_path: Path) -> Iterator[Bloodgres]:
        """Function-scoped durable disk-backed Bloodgres server under `tmp_path`."""
        with Bloodgres.open(tmp_path / "bloodgres") as bg:
            yield bg
