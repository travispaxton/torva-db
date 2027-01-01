import random
import struct
import unittest
from datetime import UTC, date, datetime, time, timedelta, timezone
from decimal import Decimal, localcontext
from fractions import Fraction

from torva_db._rust import (
    Field,
    KeyCodec,
    ProjectionCodec,
    RecordCodec,
    Schema,
)


class CodecTests(unittest.TestCase):
    def test_packed_example(self):
        c = RecordCodec(
            (
                Field(1, "age", "uint8"),
                Field(2, "active", "bool"),
                Field(3, "name", "string"),
                Field(4, "email", "string"),
            )
        )
        row = {"age": 25, "active": True, "name": "Alice", "email": "alice@example.com"}
        b = c.encode(row)
        self.assertEqual(len(b), 32)
        self.assertEqual(b[:10].hex(), "19010500000016000000")
        c.validate(b)
        self.assertEqual(c.decode(b), row)

    def test_null_empty_unicode(self):
        c = RecordCodec(
            (
                Field(1, "a", "string", True),
                Field(2, "b", "string"),
                Field(3, "n", "int32", True),
                Field(4, "raw", "bytes"),
                Field(5, "u", "string"),
            )
        )
        row = {"a": None, "b": "", "n": None, "raw": b"\x00\xff", "u": "é🐍"}
        b = c.encode(row)
        c.validate(b)
        self.assertEqual(c.decode(b), row)
        self.assertIsInstance(c.get(b, "raw"), memoryview)
        self.assertEqual(c.decode(c.encode(dict(row, a=""))), dict(row, a=""))

    def test_invalid_record(self):
        c = RecordCodec((Field(1, "a", "string"),))
        with self.assertRaises(ValueError):
            c.encode({"a": None})
        with self.assertRaises(ValueError):
            c.encode({})
        with self.assertRaises(ValueError):
            c.get(b"\x01", "a")
        with self.assertRaises(ValueError):
            c.validate(b"\xff\xff\xff\xff")
        with self.assertRaises(ValueError):
            c.validate(c.encode({"a": "x"}) + b"y")

    def test_fixed_types(self):
        c = RecordCodec((Field(1, "i", "int64"), Field(2, "f", "float64")))
        row = {"i": -(2**63), "f": 1.5}
        self.assertEqual(c.decode(c.encode(row)), row)

    def test_bool_requires_bool(self):
        field = Field(1, "b", "bool")
        c = RecordCodec((field,))
        for value in (True, False):
            self.assertIs(c.decode(c.encode({"b": value}))["b"], value)
            self.assertEqual(KeyCodec((field,), [(value,)]).find((value,)), 0)
        for value in ("no", "", 0, 1, 0.0, [], b"\x00"):
            with self.subTest(value=value):
                with self.assertRaises(TypeError):
                    c.encode({"b": value})
                with self.assertRaises(TypeError):
                    KeyCodec((field,), [(value,)])

    def test_numbers_reject_bools(self):
        for type in ("int8", "uint8", "int64", "uint64", "float32", "float64"):
            field = Field(1, "n", type)
            for value in (True, False):
                with self.subTest(type=type, value=value):
                    with self.assertRaises(TypeError):
                        RecordCodec((field,)).encode({"n": value})
                    with self.assertRaises(TypeError):
                        KeyCodec((field,), [(value,)])

    def test_floats_reject_inexact_integers(self):
        for type, exact, inexact in (
            ("float32", (0, -3, 2**24, 2**24 + 2, 2**100), (2**24 + 1, 2**128)),
            ("float64", (0, -3, 2**53, 2**53 + 2, 2**100), (2**53 + 1, 10**400)),
        ):
            field = Field(1, "x", type)
            c = RecordCodec((field,))
            for value in exact:
                with self.subTest(type=type, value=value):
                    self.assertEqual(c.decode(c.encode({"x": value}))["x"], value)
                    self.assertEqual(KeyCodec((field,), [(value,)]).get(0), (value,))
            for value in (*inexact, *(-v for v in inexact)):
                with self.subTest(type=type, value=hex(value)):
                    with self.assertRaises(ValueError):
                        c.encode({"x": value})
                    with self.assertRaises(ValueError):
                        KeyCodec((field,), [(value,)])

    def test_floats_reject_other_numbers(self):
        for type in ("float32", "float64"):
            field = Field(1, "x", type)
            for value in (Decimal("0.1"), Decimal(1), Fraction(1, 3), "1.0"):
                with self.subTest(type=type, value=value):
                    with self.assertRaises(TypeError):
                        RecordCodec((field,)).encode({"x": value})
                    with self.assertRaises(TypeError):
                        KeyCodec((field,), [(value,)])

    def check_values(self, type, accepted, rejected):
        field = Field(1, "x", type)
        c = RecordCodec((field,))
        for value, expected in accepted:
            with self.subTest(type=type, value=value):
                for found in (
                    c.decode(c.encode({"x": value}))["x"],
                    KeyCodec((field,), [(value,)]).get(0)[0],
                ):
                    self.assertEqual(repr(found), repr(expected))
        for error, value in rejected:
            with self.subTest(type=type, value=value):
                with self.assertRaises(error):
                    c.encode({"x": value})
                with self.assertRaises(error):
                    KeyCodec((field,), [(value,)])

    def test_dates(self):
        days = (date.min, date(1969, 12, 31), date(1970, 1, 1), date.max)
        self.check_values(
            "date",
            [(day, day) for day in days],
            [
                (TypeError, datetime(2026, 1, 2)),
                (TypeError, datetime(2026, 1, 2, tzinfo=UTC)),
                (TypeError, "2026-01-02"),
                (TypeError, 0),
            ],
        )

    def test_times(self):
        times = (time.min, time(23, 59, 59, 999_999), time(1, 2, 3, 4))
        self.check_values(
            "time",
            [(t, t) for t in times],
            [
                (ValueError, time(1, tzinfo=UTC)),
                (TypeError, datetime(2026, 1, 2)),
                (TypeError, timedelta(hours=1)),
                (TypeError, 0),
            ],
        )

    def test_timestamps(self):
        east, west = (timezone(timedelta(hours=h)) for h in (5, -5))
        first = datetime.min.replace(tzinfo=UTC)
        last = datetime.max.replace(tzinfo=UTC)
        before = datetime(1969, 12, 31, 23, 59, 59, 999_999, UTC)
        self.check_values(
            "timestamp",
            [
                *((t, t) for t in (first, before, last)),
                (
                    datetime(2026, 1, 2, 3, tzinfo=east),
                    datetime(2026, 1, 1, 22, tzinfo=UTC),
                ),
                (
                    datetime(2026, 1, 2, 3, tzinfo=west),
                    datetime(2026, 1, 2, 8, tzinfo=UTC),
                ),
            ],
            [
                (ValueError, datetime(2026, 1, 2)),
                (ValueError, first.replace(tzinfo=east)),
                (ValueError, last.replace(tzinfo=west)),
                (TypeError, date(2026, 1, 2)),
                (TypeError, 0),
                (TypeError, "2026-01-02T00:00:00Z"),
            ],
        )

    def test_decimals(self):
        largest = "9" * 38
        self.check_values(
            "decimal(5,2)",
            [
                (Decimal("1.5"), Decimal("1.50")),
                (Decimal("1.500000"), Decimal("1.50")),
                (Decimal("-999.99"), Decimal("-999.99")),
                (Decimal("1E+2"), Decimal("100.00")),
                (Decimal("0.01"), Decimal("0.01")),
                (Decimal("-0"), Decimal("0.00")),
                (Decimal("0E+999999"), Decimal("0.00")),
                (7, Decimal("7.00")),
            ],
            [
                (ValueError, Decimal("0.001")),
                (ValueError, Decimal("1.005")),
                (ValueError, Decimal(1000)),
                (ValueError, Decimal("-999.991")),
                (ValueError, 10**400),
                (ValueError, Decimal("1E+999999")),
                (ValueError, Decimal("1E-999999")),
                (ValueError, Decimal("NaN")),
                (ValueError, Decimal("sNaN")),
                (ValueError, Decimal("Infinity")),
                (TypeError, 1.5),
                (TypeError, True),
                (TypeError, "1.5"),
                (TypeError, Fraction(1, 2)),
            ],
        )
        with localcontext(prec=3):
            for type, text in (
                ("decimal(38,0)", largest),
                ("decimal(38,38)", f"0.{largest}"),
                ("decimal(38,10)", f"-{largest[:28]}.{largest[28:]}"),
            ):
                self.check_values(type, [(Decimal(text), Decimal(text))], [])

    def test_type_names(self):
        for type in (
            "decimal",
            "decimal(5)",
            "decimal(0,0)",
            "decimal(39,0)",
            "decimal(5,6)",
            "decimal(05,2)",
            "decimal(5, 2)",
            "Decimal(5,2)",
            "decimal(5,2) ",
            "datetime",
        ):
            with self.subTest(type=type), self.assertRaises(ValueError):
                Field(1, "x", type)

    def test_damaged_values(self):
        for type, stored in (
            ("date", struct.pack("<i", 2**31 - 1)),
            ("date", struct.pack("<i", -(2**31))),
            ("time", struct.pack("<q", -1)),
            ("time", struct.pack("<q", 86_400_000_000)),
            ("timestamp", struct.pack("<q", 2**63 - 1)),
            ("timestamp", struct.pack("<q", -(2**63))),
            ("decimal(3,1)", (1000).to_bytes(16, "little")),
        ):
            with self.subTest(type=type, stored=stored), self.assertRaises(ValueError):
                RecordCodec((Field(1, "x", type),)).decode(stored)

    def test_new_types_keep_their_order(self):
        rng = random.Random(3)
        start = datetime(1960, 1, 1, tzinfo=UTC)
        moments = [
            start + timedelta(microseconds=rng.randrange(10**15)) for _ in range(300)
        ]
        for type, values in (
            ("timestamp", moments),
            ("date", [m.date() for m in moments]),
            ("time", [m.time() for m in moments]),
            (
                "decimal(9,3)",
                [
                    Decimal(rng.randrange(-(10**9) + 1, 10**9)).scaleb(-3)
                    for _ in moments
                ],
            ),
        ):
            with self.subTest(type=type):
                keys = [(v,) for v in sorted(set(values))]
                fields = (Field(1, "x", type),)
                c = KeyCodec.from_bytes(
                    fields, len(keys), KeyCodec(fields, keys).to_bytes()
                )
                self.assertEqual([c.get(i) for i in range(len(keys))], keys)
                for i, key in enumerate(keys):
                    self.assertEqual(c.find(key), i)

    def test_composite_keys(self):
        fields = (Field(1, "tenant", "uint32"), Field(2, "user", "string"))
        keys = [(1, "alice"), (1, "bob"), (1, "bob"), (2, "alice")]
        c = KeyCodec(fields, keys)
        self.assertEqual([c.get(i) for i in range(len(keys))], keys)
        self.assertEqual(c.find((1, "bob")), 1)
        self.assertEqual(c.find((2, "alice")), 3)
        self.assertIsNone(c.find((2, "bob")))
        self.assertEqual(c.lower_bound((1, "c")), 3)
        with self.assertRaises(ValueError):
            KeyCodec(fields, list(reversed(keys)))

    def test_empty_keys_and_binary(self):
        f = (Field(1, "key", "bytes"),)
        self.assertIsNone(KeyCodec(f, []).find((b"",)))
        c = KeyCodec(f, [(b"",), (b"\x00",), (b"\xff",)])
        self.assertEqual(c.find((b"",)), 0)
        self.assertEqual(c.find((b"\xff",)), 2)

    def test_numeric_key_order(self):
        c = KeyCodec((Field(1, "key", "int32"),), [(-256,), (-1,), (0,), (256,)])
        self.assertEqual(c.find((-1,)), 1)
        self.assertEqual(c.find((256,)), 3)

    def test_float_nan_rejected(self):
        with self.assertRaises(ValueError):
            KeyCodec((Field(1, "key", "float32"),), [(float("nan"),)])

    def test_projection(self):
        old = Schema(1, (Field(1, "name", "string"), Field(2, "age", "uint8")))
        new = Schema(
            2,
            (
                Field(3, "email", "string", True),
                Field(1, "full_name", "string"),
                Field(4, "active", "bool"),
            ),
        )
        b = RecordCodec(old.fields).encode({"name": "Alice", "age": 25})
        c = ProjectionCodec(old, new, {4: True})
        self.assertEqual(
            c.decode(b), {"email": None, "full_name": "Alice", "active": True}
        )
        with self.assertRaises(ValueError):
            ProjectionCodec(old, new).decode(b)
        with self.assertRaises(ValueError):
            ProjectionCodec(old, Schema(3, (Field(2, "age", "uint16"),)))


if __name__ == "__main__":
    unittest.main()
