from datetime import UTC, date, datetime, time
from decimal import Decimal

from torva_db import Column

ITEMS = [
    Column("id", "int32"),
    Column("name", "string", default=" None "),
    Column("size", "int32", nullable=True),
    Column("log", "string", nullable=True),
    Column("was", "string", nullable=True),
    Column("price", "int32", default=0),
    Column("locked", "bool", default=False),
    Column("day", "date", nullable=True),
    Column("fault", "string", nullable=True),
]
AFTER_ITEMS = [
    Column("id", "int32"),
    Column("name", "string", default="x"),
    Column("n", "int32", nullable=True),
    Column("user_id", "int32", nullable=True),
    Column("seen", "timestamp", default=datetime(2026, 1, 1, tzinfo=UTC)),
]
VALUES = {
    "bool": True,
    "int8": -(2**7),
    "int16": -(2**15),
    "int32": 2**31 - 1,
    "int64": -(2**63),
    "uint8": 255,
    "uint16": 2**16 - 1,
    "uint32": 2**32 - 1,
    "uint64": 2**64 - 1,
    "float32": 0.5,
    "float64": 0.1,
    "string": "\0 caf\u00e9 \U0001f642",
    "bytes": bytes(range(256)),
    "decimal(38,10)": Decimal("-1234567890123456789012345678.0000000001"),
    "decimal(5,0)": Decimal("-0"),
    "date": date(1, 1, 1),
    "time": time(23, 59, 59, 999999),
    "timestamp": datetime(9999, 12, 31, 23, 59, 59, 999999, tzinfo=UTC),
}
NAMES = ("type", "from", "_2x", "line_2", "end_", "a_b_c", "row", "date", "string")
TYPED = [
    Column("id", "string", auto=True, mask="T-##"),
    *(Column(f"n{i}", type, nullable=True) for i, type in enumerate(VALUES)),
    *(Column(f"r{i}", t, default=v) for i, (t, v) in enumerate(VALUES.items())),
    *(Column(name, "int32", default=i) for i, name in enumerate(NAMES)),
]
MARKS = [
    Column("id", "int32", auto=True),
    Column("line", "string"),
    Column("extra", "string", nullable=True, default="x"),
]
