"""Official Python 3.10+ connector for Bloodgres (zero required dependencies)."""

from .fastapi import bloodgres_lifespan, get_bloodgres, get_db, make_get_db
from .server import Bloodgres, find_binary
from .wire import BloodgresError, Column, Connection, QueryResult

__version__ = "0.7.0"

__all__ = [
    "Bloodgres",
    "BloodgresError",
    "Column",
    "Connection",
    "QueryResult",
    "__version__",
    "bloodgres_lifespan",
    "find_binary",
    "get_bloodgres",
    "get_db",
    "make_get_db",
]
