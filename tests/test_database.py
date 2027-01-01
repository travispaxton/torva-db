import os
import random
import tempfile
import unittest
from dataclasses import replace
from datetime import UTC, date, datetime, time, timedelta, timezone
from decimal import Decimal
from functools import partial
from itertools import chain, repeat
from ntpath import isreserved
from pathlib import Path
from typing import Any, cast
from unittest import mock

from torva_db import (
    TTL,
    Access,
    AddColumn,
    Column,
    Database,
    DropColumn,
    FieldAccess,
    ForeignKey,
    Index,
    KeyRange,
    RenameColumn,
)
from torva_db._rust import Catalog, Pattern, Root, Segment, words
from torva_db.errors import (
    CorruptionError,
    DatabaseClosed,
    DatabaseError,
    DatabaseExists,
    DatabaseNotFound,
    DuplicateKey,
    ForeignKeyExists,
    ForeignKeyNotFound,
    ForeignKeyViolation,
    IndexExists,
    IndexNotFound,
    IndexOutdated,
    OutcomeUnknown,
    ReadOnlyTable,
    SchemaExists,
    SchemaNotEmpty,
    SchemaNotFound,
    SequenceExhausted,
    TableExists,
    TableNotFound,
)

from .disk import faked, unsynced
from .engine import (
    FIRST_COLUMN_ID,
    FIRST_ID,
    failing,
    index_tree,
    numbers,
    settings,
    table_tree,
    watched,
)
from .trigger_tables import MARKS, TYPED

INSERT = (Path(__file__).parent / "insert_trigger" / "trigger.wasm").read_bytes()
USERS = (
    Column("id", "uint32"),
    Column("name", "string"),
    Column("email", "string", nullable=True),
)


class DatabaseTestCase(unittest.TestCase):
    now: Any = None

    def clock(self):
        return self.now or datetime.now(UTC)

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.enterContext(unsynced())
        self.path = Path(directory.name) / "db"
        self.db = Database.create(self.path, clock=self.clock)
        self.addCleanup(lambda: self.db.close())

    def reopen(self, **options):
        catalog, failed = (
            self.db._engine.inspect().catalog,
            self.db._engine.inspect().is_broken,
        )
        self.db.close()
        self.db = Database.open(self.path, clock=self.clock, **options)
        if not failed:
            self.assertEqual(self.db._engine.inspect().catalog, catalog)
        return self.db

    def users(self, count=3):
        table = self.db.create_table("users", USERS, ["id"])
        table.insert({"id": i, "name": f"u{i}"} for i in range(1, count + 1))
        return table

    def row(self, table, *key):
        row = table.get(key)
        assert row is not None
        return row

    def files(self, suffix):
        return sorted(p.name for p in self.path.rglob(f"*.{suffix}"))

    def segments(self):
        root = self.db._engine.inspect().root
        trees = self.db._engine.inspect().trees
        listed = {trees[t].file(id) for t, ids in root.segments.items() for id in ids}
        self.assertEqual({*self.path.rglob("*.vst")}, listed)
        return [
            id for tree, ids in root.segments.items() if tree >= FIRST_ID for id in ids
        ]

    @property
    def log(self):
        return self.db._engine.inspect().log_path


class LifecycleTests(DatabaseTestCase):
    def test_create_and_open(self):
        self.db.close()
        with self.assertRaises(DatabaseExists):
            Database.create(self.path)
        with self.assertRaises(DatabaseNotFound):
            Database.open(self.path / "missing")
        self.assertFalse((self.path / "missing").exists())
        with self.assertRaises(DatabaseClosed):
            self.db.tables()

    def test_create_refuses_other_directories(self):
        other = self.path.parent / "other"
        other.mkdir()
        (other / "notes.txt").write_text("mine")
        with self.assertRaises(ValueError):
            Database.create(other)


class DefinitionTests(DatabaseTestCase):
    def test_tables(self):
        users = self.users()
        self.db.create_table("a", USERS, ["id"])
        self.assertEqual(self.db.tables(), ["a", "users"])
        with self.assertRaises(TableExists):
            self.db.create_table("a", USERS, ["id"])
        with self.assertRaises(TableExists):
            self.db.rename_table("a", "users")
        self.db.rename_table("users", "people")
        self.assertEqual(users.name, "people")
        self.reopen()
        self.assertEqual(self.db.tables(), ["a", "people"])
        self.assertEqual(self.row(self.db.table("people"), 1)["name"], "u1")

    def test_invalid_tables(self):
        for name, columns, key in (
            ("", USERS, ["id"]),
            ("t", USERS, []),
            ("t", USERS, ["nope"]),
            ("t", USERS, ["email"]),
            ("t", (*USERS, Column("id", "bool")), ["id"]),
            ("t", (Column("id", "varchar"),), ["id"]),
        ):
            with self.subTest(name=name, key=key), self.assertRaises(ValueError):
                self.db.create_table(name, columns, key)
        self.assertEqual(self.db.tables(), [])

    def test_drop_table(self):
        users = self.users()
        self.db.flush()
        users.insert([{"id": 9, "name": "logged"}])
        self.db.drop_table("users")
        self.assertEqual(self.segments(), [])
        with self.assertRaises(TableNotFound):
            users.get((1,))
        with self.assertRaises(TableNotFound):
            self.db.table("users")
        self.db.create_table("users", USERS, ["id"])
        self.reopen()
        self.assertEqual(list(self.db.table("users").scan()), [])

    def test_alter_table(self):
        users = self.users(1)
        self.db.flush()
        users.insert([{"id": 2, "name": "u2", "email": "e"}])
        self.db.alter_table(
            "users",
            RenameColumn("name", "full_name"),
            DropColumn("email"),
            AddColumn(Column("raw", "bytes", default=b"\x00\xff")),
            RenameColumn("id", "user_id"),
        )
        users.insert([{"user_id": 3, "full_name": "u3", "raw": b""}])
        users.insert([{"user_id": 4, "full_name": "u4"}])
        expected = [
            {"user_id": 1, "full_name": "u1", "raw": b"\x00\xff"},
            {"user_id": 2, "full_name": "u2", "raw": b"\x00\xff"},
            {"user_id": 3, "full_name": "u3", "raw": b""},
            {"user_id": 4, "full_name": "u4", "raw": b"\x00\xff"},
        ]
        self.assertEqual(list(users.scan()), expected)
        users = self.reopen().table("users")
        self.assertEqual(list(users.scan()), expected)
        self.db.flush()
        self.assertEqual(list(users.scan()), expected)

    def test_readded_column_does_not_revive_values(self):
        users = self.users(0)
        users.insert([{"id": 1, "name": "a", "email": "old"}])
        self.db.alter_table("users", DropColumn("email"))
        self.db.alter_table(
            "users", AddColumn(Column("email", "string", nullable=True))
        )
        self.assertIsNone(self.row(users, 1)["email"])

    def test_invalid_alter_changes_nothing(self):
        users = self.users()
        before = users.schema
        for changes in (
            (AddColumn(Column("x", "bool")),),
            (AddColumn(Column("name", "bool", nullable=True)),),
            (DropColumn("id"),),
            (DropColumn("nope"),),
            (RenameColumn("name", "email"),),
            (DropColumn("email"), DropColumn("email")),
        ):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                self.db.alter_table("users", *changes)
        self.assertEqual(users.schema, before)


class WriteTests(DatabaseTestCase):
    def test_insert_is_atomic(self):
        users = self.users()
        for rows in (
            [{"id": 8, "name": "x"}, {"id": 1, "name": "x"}],
            [{"id": 8, "name": "x"}, {"id": 8, "name": "y"}],
        ):
            with self.assertRaises(DuplicateKey):
                users.insert(rows)
        self.assertIsNone(users.get((8,)))

    def test_invalid_rows(self):
        users = self.users()
        for row in (
            {"id": 8},
            {"id": 8, "name": None},
            {"id": None, "name": "x"},
            {"id": -1, "name": "x"},
            {"id": 8, "name": "x", "nope": 1},
        ):
            with self.subTest(row=row), self.assertRaises(ValueError):
                users.insert([row])
        with self.assertRaises(TypeError):
            users.insert(cast(Any, {"id": 8, "name": "x"}))
        self.assertEqual(len(list(users.scan())), 3)

    def test_upsert_update_delete(self):
        users = self.users()
        users.upsert([{"id": 1, "name": "new"}, {"id": 4, "name": "u4"}])
        self.assertTrue(users.update((2,), {"email": "e"}))
        self.assertTrue(users.update((3,), {"id": 30}))
        self.assertFalse(users.update((99,), {"name": "x"}))
        with self.assertRaises(DuplicateKey):
            users.update((1,), {"id": 2})
        self.assertEqual(users.delete([(4,), (4,), (99,)]), 1)
        expected = [
            {"id": 1, "name": "new", "email": None},
            {"id": 2, "name": "u2", "email": "e"},
            {"id": 30, "name": "u3", "email": None},
        ]
        self.assertEqual(list(users.scan()), expected)
        self.assertEqual(list(self.reopen().table("users").scan()), expected)

    def test_delete_hides_row_in_segment(self):
        users = self.users()
        self.db.flush()
        users.delete([(2,)])
        self.db.flush()
        self.assertEqual(len(self.segments()), 2)
        self.assertIsNone(users.get((2,)))
        self.assertEqual([r["id"] for r in users.scan()], [1, 3])
        users.insert([{"id": 2, "name": "again"}])
        self.assertEqual(self.row(users, 2)["name"], "again")


class UpdateManyTests(DatabaseTestCase):
    def setUp(self):
        super().setUp()
        self.table = self.users()
        self.db.create_index("users", "by_name", ["name"], unique=True)

    def names(self):
        return {row["id"]: row["name"] for row in self.table.scan()}

    def test_keys_and_unique_values_can_be_swapped(self):
        count = self.table.update_many(
            [((1,), {"id": 2, "name": "u3"}), ((2,), {"id": 1}), ((3,), {"name": "u1"})]
        )
        self.assertEqual(count, 3)
        self.assertEqual(self.names(), {1: "u2", 2: "u3", 3: "u1"})
        self.assertEqual(
            self.reopen().table("users").get((2,), ["name"]), {"name": "u3"}
        )

    def test_missing_keys_are_skipped(self):
        found = self.table.update_many([((9,), {"name": "x"}), ((1,), {"name": "y"})])
        self.assertEqual(found, 1)
        self.assertEqual(self.names()[1], "y")

    def test_a_bad_change_changes_nothing(self):
        before = self.names()
        for changes, error in (
            ([((1,), {"name": "x"}), ((2,), {"name": "u3"})], DuplicateKey),
            ([((1,), {"name": "x"}), ((2,), {"id": 3})], DuplicateKey),
            ([((1,), {"id": 7}), ((2,), {"id": 7})], DuplicateKey),
            ([((1,), {"name": "x"}), ((1,), {"name": "y"})], ValueError),
            ([((1,), {"name": "x"}), ((2,), {"nope": 1})], ValueError),
        ):
            with self.assertRaises(error):
                self.table.update_many(changes)
            self.assertEqual(self.names(), before)


class FileNameTests(DatabaseTestCase):
    def test_windows_device_names_are_refused(self):
        self.users()
        text = Column("x", "string", nullable=True)
        devices = [f"{name}{i}" for name in ("com", "lpt") for i in range(1, 10)]
        for name in ("CON", "Nul", "cOm1"):
            with self.assertRaisesRegex(ValueError, "Windows device name"):
                self.db.create_table(name, USERS, ["id"])
            with self.assertRaisesRegex(ValueError, "Windows device name"):
                self.db.alter_table("users", RenameColumn("name", name))
        for name in ("con", "prn", "aux", "nul", *devices):
            self.assertTrue(isreserved(name))
            for call in (
                partial(self.db.create_schema, name),
                partial(self.db.create_table, name, USERS, ["id"]),
                partial(self.db.rename_table, "users", name),
                partial(self.db.create_table, "t", [Column(name, "int8")], [name]),
                partial(self.db.alter_table, "users", RenameColumn("name", name)),
                partial(
                    self.db.alter_table, "users", AddColumn(replace(text, name=name))
                ),
            ):
                with self.assertRaisesRegex(ValueError, "Windows device name"):
                    call()
        for name in ("con1", "console", "com", "com10", "lpt0", "null"):
            self.assertFalse(isreserved(name))
            self.db.create_schema(name)
        self.assertFalse(isreserved("con_1"))
        self.db.create_table("con_1", USERS, ["id"])

    def test_schema_folders_cannot_clash_with_other_files(self):
        for name in ("lock", "root", "wal", "vst", "rootlock"):
            self.db.create_schema(name)
            table = self.db.create_table(f"{name}.t", USERS, ["id"])
            table.insert([{"id": 1, "name": name}])
        self.db.flush()
        self.reopen()
        for name in ("lock", "root", "wal", "vst", "rootlock"):
            self.assertEqual(self.row(self.db.table(f"{name}.t"), 1)["name"], name)
        for path in self.path.iterdir():
            self.assertEqual(path.is_file(), "." in path.name)


class ConstraintNameTests(DatabaseTestCase):
    def setUp(self):
        super().setUp()
        self.users()
        self.db.create_table(
            "orders", [Column("id", "int8"), Column("user_id", "uint32")], ["id"]
        )

    def calls(self, name):
        key = ForeignKey(name, ("user_id",), "users", ("id",))
        columns = [Column("id", "int8"), Column("user_id", "uint32")]
        return (
            partial(self.db.create_index, "users", name, ["name"]),
            partial(self.db.create_text_index, "users", name, ["name"]),
            partial(self.db.add_foreign_key, "orders", key),
            partial(self.db.create_table, "t", columns, ["id"], [key]),
        )

    def test_index_and_foreign_key_names(self):
        for name in ("Name", "a b", "a-b", "9", "_", "a__b", "é", "con", "x" * 256):
            for call in self.calls(name):
                with self.assertRaisesRegex(ValueError, "Invalid (index|foreign key)"):
                    call()
        with self.assertRaisesRegex(ValueError, "Invalid index name"):
            self.db.create_index("users", "", ["name"])
        self.assertEqual(self.db.tables(), ["orders", "users"])
        for name in ("orders", "users"):
            table = self.db.table(name)
            self.assertEqual((table.indexes, table.foreign_keys), ((), ()))
        for name in ("_9", "x" * 255):
            create_index, _, add_foreign_key, create_table = self.calls(name)
            for call in (create_index, add_foreign_key, create_table):
                call()
            self.db.drop_table("t")
            self.db.drop_foreign_key("orders", name)
            self.db.drop_index("orders", name)

    def test_a_foreign_key_needs_a_name(self):
        with self.assertRaises(TypeError):
            cast(Any, ForeignKey)(columns=("a",), table="users", references=("id",))
        with self.assertRaisesRegex(ValueError, "Invalid foreign key name"):
            self.calls("")[2]()
        self.assertEqual(self.db.table("orders").foreign_keys, ())


class ColumnNameTests(DatabaseTestCase):
    def test_allowed_names(self):
        names = ("a", "a_b9", "_9", "_a_b_", "a_", "x" * 255)
        for name in (
            *names,
            "A",
            "orderId",
            "ID",
            "_X",
            "Order_ID",
            "Z9",
            "a__b",
            "sales_2__Region_1",
        ):
            self.db.create_table("t", [Column(name, "uint32")], [name])
            self.db.table("t").insert([{name: 1}])
            self.db.alter_table("t", RenameColumn(name, "id"), RenameColumn("id", name))
            self.reopen()
            self.assertEqual(list(self.db.table("t").scan()), [{name: 1}])
            self.db.drop_table("t")

    def test_other_names_are_refused(self):
        table = self.users()
        before = list(table.scan())
        for name in (
            "full name",
            "Full-Name",
            "\u212a",
            "é",
            "a.b",
            "a\n",
            "",
            "-",
            "a-b",
            "9",
            "9a",
            "_",
            "__",
            "a___b",
            "a__b__C",
            "__a",
            "a__",
            "_\n",
            "x" * 256,
        ):
            column = Column(name, "string", nullable=True)
            with self.assertRaisesRegex(ValueError, "Invalid column name"):
                self.db.create_table("t", [Column("id", "uint32"), column], ["id"])
            for change in (AddColumn(column), RenameColumn("name", name)):
                with self.assertRaisesRegex(ValueError, "Invalid column name"):
                    self.db.alter_table("users", change)
        self.assertEqual(self.db.tables(), ["users"])
        self.assertEqual(list(table.scan()), before)


class ReadTests(DatabaseTestCase):
    def events(self):
        events = self.db.create_table(
            "events",
            [Column("n", "int32"), Column("user", "string"), Column("tenant", "int32")],
            ["tenant", "user"],
        )
        rows = [
            {"n": i, "tenant": t, "user": u}
            for i, (t, u) in enumerate((t, u) for t in (-1, 1, 2) for u in "abc")
        ]
        events.insert(rows[::2])
        self.db.flush()
        events.insert(rows[1::2])
        return events

    def test_key_ranges(self):
        events = self.events()
        for key_range, expected in (
            (None, [0, 1, 2, 3, 4, 5, 6, 7, 8]),
            (KeyRange.prefix(1), [3, 4, 5]),
            (KeyRange.prefix(1, "b"), [4]),
            (KeyRange(lower=(1,)), [3, 4, 5, 6, 7, 8]),
            (KeyRange(lower=(1,), lower_inclusive=False), [6, 7, 8]),
            (KeyRange(upper=(1,)), [0, 1, 2, 3, 4, 5]),
            (KeyRange(upper=(1,), upper_inclusive=False), [0, 1, 2]),
            (KeyRange((1, "b"), (2, "a")), [4, 5, 6]),
            (KeyRange((1, "b"), (2, "a"), False, False), [5]),
            (KeyRange((2,), (1,)), []),
            (KeyRange((5,)), []),
        ):
            with self.subTest(key_range=key_range):
                rows = list(events.scan(key_range))
                self.assertEqual([r["n"] for r in rows], expected)
                backwards = list(events.scan(key_range, reverse=True))
                self.assertEqual(backwards, rows[::-1])

    def test_invalid_keys(self):
        events = self.events()
        with self.assertRaises(ValueError):
            events.get((1,))
        with self.assertRaises(TypeError):
            events.get(cast(Any, "ab"))
        for bound in ((), (1, "a", 2), (2**40,)):
            with self.subTest(bound=bound), self.assertRaises(ValueError):
                events.scan(KeyRange(lower=bound))

    def test_columns(self):
        events = self.events()
        self.assertEqual(
            events.get((1, "b"), ["user", "n"]),
            {"user": "b", "n": 4},
        )
        self.assertEqual(next(events.scan(columns=["n"])), {"n": 0})
        self.assertEqual(len(list(events.scan(columns=[]))), 9)
        with self.assertRaises(ValueError):
            events.scan(columns=["nope"])
        with self.assertRaises(TypeError):
            events.scan(columns="n")

    def test_scan_is_a_snapshot(self):
        users = self.users(6)
        self.db.flush()
        scan = users.scan()
        next(scan)
        users.delete([(2,)])
        users.insert([{"id": 100, "name": "late"}])
        with settings(max_segments=1):
            self.db.flush()
        self.db.alter_table("users", DropColumn("name"))
        self.assertEqual([r["name"] for r in scan], ["u2", "u3", "u4", "u5", "u6"])

    def test_key_only_table(self):
        tags = self.db.create_table("tags", [Column("tag", "bytes")], ["tag"])
        tags.insert([{"tag": b"b"}, {"tag": b""}])
        self.db.flush()
        self.db.alter_table("tags", AddColumn(Column("n", "int8", default=7)))
        self.assertEqual(
            list(self.reopen().table("tags").scan()),
            [{"tag": b"", "n": 7}, {"tag": b"b", "n": 7}],
        )


class IndexTests(DatabaseTestCase):
    def people(self):
        people = self.db.create_table(
            "people",
            [
                Column("id", "uint32"),
                Column("country", "string"),
                Column("city", "string", nullable=True),
                Column("age", "int16"),
            ],
            ["id"],
        )
        places = [
            ("US", "Boston"),
            ("CA", "Toronto"),
            ("US", "Austin"),
            ("US", None),
            ("US", "Boston"),
            ("CA", ""),
        ]
        rows = [
            {"id": i, "country": country, "city": city, "age": 20 + i}
            for i, (country, city) in enumerate(places, 1)
        ]
        people.insert(rows[:3])
        self.db.flush()
        self.db.create_index("people", "by_place", ["country", "city"])
        people.insert(rows[3:])
        return people

    def ids(self, table, *bounds, index="by_place", **options):
        rows = table.scan(KeyRange(*bounds), index=index, **options)
        return [row["id"] for row in rows]

    def test_composite_ranges(self):
        people = self.people()
        for flushed in (False, True):
            for bounds, expected in (
                ((), [6, 2, 4, 3, 1, 5]),
                ((("US",), ("US",)), [4, 3, 1, 5]),
                ((("US", "Boston"), ("US", "Boston")), [1, 5]),
                ((("US", None), ("US", None)), [4]),
                ((("US", None), ("US",), False), [3, 1, 5]),
                ((("US", "B"), ("US",), False), [1, 5]),
                ((None, ("US",), True, False), [6, 2]),
                ((("CA", ""), ("CA", "")), [6]),
                ((("US", "Boston", 1), ("US",), False), [5]),
                ((("ZZ",),), []),
            ):
                with self.subTest(flushed=flushed, bounds=bounds):
                    self.assertEqual(self.ids(people, *bounds), expected)
                    self.assertEqual(
                        self.ids(people, *bounds, reverse=True), expected[::-1]
                    )
            people = self.reopen().table("people")
            self.db.flush()

    def test_columns(self):
        people = self.people()
        us = KeyRange.prefix("US", "Boston")
        self.assertEqual(
            list(people.scan(us, ["age", "city"], index="by_place")),
            [{"age": 21, "city": "Boston"}, {"age": 25, "city": "Boston"}],
        )
        with failing("fetch", AssertionError()):
            self.assertEqual(
                list(people.scan(us, ["city", "id"], index="by_place")),
                [{"city": "Boston", "id": 1}, {"city": "Boston", "id": 5}],
            )

    def test_writes_maintain_index(self):
        people = self.people()
        self.db.flush()
        people.update((1,), {"city": "Austin"})
        people.update((3,), {"id": 30})
        people.update((2,), {"age": 99})
        people.delete([(4,)])
        people.upsert(
            [
                {"id": 5, "country": "FR", "city": None, "age": 1},
                {"id": 5, "country": "DE", "city": None, "age": 1},
            ]
        )
        for _ in range(2):
            self.assertEqual(self.ids(people), [6, 2, 5, 1, 30])
            self.assertEqual(
                [r["age"] for r in people.scan(index="by_place")],
                [26, 99, 1, 21, 23],
            )
            people = self.reopen().table("people")
            self.db.flush()

    def test_definitions(self):
        people = self.people()
        self.assertEqual(
            people.indexes, (Index("by_place", ("country", "city"), False),)
        )
        with self.assertRaises(IndexExists):
            self.db.create_index("people", "by_place", ["age"])
        for name, columns in (
            ("", ["age"]),
            ("x", []),
            ("x", ["nope"]),
            ("x", ["age", "age"]),
        ):
            with self.subTest(columns=columns), self.assertRaises(ValueError):
                self.db.create_index("people", name, columns)
        with self.assertRaises(TypeError):
            self.db.create_index("people", "x", "age")
        with self.assertRaises(IndexNotFound):
            people.scan(index="nope")
        with self.assertRaises(IndexNotFound):
            self.db.drop_index("people", "nope")
        with self.assertRaises(ValueError):
            people.scan(KeyRange.prefix(None), index="by_place")
        with self.assertRaises(ValueError):
            people.scan(KeyRange.prefix("US", "x", 1, 1), index="by_place")
        with self.assertRaises(TypeError):
            people.scan(KeyRange(lower=cast(Any, "US")), index="by_place")

    def test_drop_index_and_table(self):
        people = self.people()
        self.db.flush()
        scan = people.scan(index="by_place")
        next(scan)
        self.db.drop_index("people", "by_place")
        self.assertEqual(len(list(scan)), 5)
        self.assertEqual(people.indexes, ())
        people.insert([{"id": 7, "country": "US", "city": None, "age": 1}])
        self.db.create_index("people", "by_place", ["country", "city"])
        people = self.reopen().table("people")
        self.assertEqual(self.ids(people), [6, 2, 4, 7, 3, 1, 5])
        self.db.drop_table("people")
        self.assertEqual(self.segments(), [])
        self.assertEqual(self.reopen().tables(), [])

    def test_dropping_while_the_log_is_full(self):
        drops = (
            lambda db: db.drop_table("t"),
            lambda db: db.drop_index("t", "by_v"),
        )
        for i, drop in enumerate(drops):
            with self.subTest(i):
                self.reopen(flush_bytes=1 << 20)
                columns = [Column("id", "int32"), Column("v", "string")]
                table = self.db.create_table("t", columns, ["id"])
                self.db.create_index("t", "by_v", ["v"])
                table.insert({"id": k, "v": "x" * 50} for k in range(20))
                self.reopen(flush_bytes=100)
                drop(self.db)
                self.assertLessEqual(
                    self.db._engine.inspect().root.segments.keys(),
                    self.db._engine.inspect().trees.keys(),
                )
                self.segments()
                self.reopen()
                self.segments()
                if "t" in self.db.tables():
                    self.assertEqual(len(list(self.db.table("t").scan())), 20)

    def test_drop_table_when_files_cannot_be_deleted(self):
        people = self.people()
        self.db.flush()
        people.delete([(1,)])
        users = self.users()
        with faked(unlink=mock.Mock(side_effect=OSError("busy"))):
            self.db.drop_table("people")
        self.assertEqual(self.db.tables(), ["users"])
        self.db.flush()
        self.assertEqual(len(list(users.scan())), 3)
        self.reopen()
        self.assertEqual(len(self.segments()), 1)

    def test_alter_indexed_table(self):
        people = self.people()
        self.db.alter_table(
            "people",
            RenameColumn("country", "nation"),
            AddColumn(Column("score", "float32", default=0.1)),
        )
        self.assertEqual(people.indexes[0].columns, ("nation", "city"))
        self.db.create_index("people", "by_score", ["score", "id"])
        people.update((3,), {"score": 0.0})
        for _ in range(2):
            self.assertEqual(self.ids(people, index="by_score"), [3, 1, 2, 4, 5, 6])
            self.assertEqual(
                self.ids(people, (0.1,), (0.1,), index="by_score"), [1, 2, 4, 5, 6]
            )
            people = self.reopen().table("people")
        with self.assertRaises(ValueError):
            self.db.alter_table("people", DropColumn("city"))
        self.db.drop_index("people", "by_place")
        self.db.alter_table("people", DropColumn("city"))
        self.assertEqual(self.ids(people, index="by_score"), [3, 1, 2, 4, 5, 6])

    def test_nan_is_rejected(self):
        table = self.db.create_table(
            "t", [Column("id", "int8"), Column("x", "float64")], ["id"]
        )
        nan = {"id": 1, "x": float("nan")}
        table.insert([nan])
        with self.assertRaises(ValueError):
            self.db.create_index("t", "by_x", ["x"])
        self.assertEqual(self.segments(), [])
        table.delete([(1,)])
        self.db.create_index("t", "by_x", ["x"])
        with self.assertRaises(ValueError):
            table.insert([nan])
        self.assertEqual(list(table.scan()), [])

    def test_bool_columns(self):
        table = self.db.create_table(
            "t", [Column("id", "int8"), Column("on", "bool", nullable=True)], ["id"]
        )
        self.db.create_index("t", "by_on", ["on"])
        table.insert([{"id": i, "on": on} for i, on in enumerate((True, None, False))])
        with self.assertRaises(TypeError):
            table.insert([{"id": 9, "on": "no"}])
        with self.assertRaises(TypeError):
            table.update((0,), {"on": 0})
        with self.assertRaises(TypeError):
            table.scan(KeyRange.prefix("no"), index="by_on")
        with self.assertRaises(TypeError):
            self.db.alter_table("t", AddColumn(Column("x", "bool", default="no")))
        for _ in range(2):
            self.assertEqual(self.ids(table, index="by_on"), [1, 2, 0])
            for value, id in ((None, 1), (False, 2), (True, 0)):
                self.assertEqual(
                    self.ids(table, (value,), (value,), index="by_on"), [id]
                )
            table = self.reopen().table("t")
            self.db.flush()

    def test_number_columns(self):
        table = self.db.create_table(
            "t", [Column("id", "int8"), Column("x", "float64", nullable=True)], ["id"]
        )
        self.db.create_index("t", "by_x", ["x"])
        table.insert([{"id": 1, "x": 5}, {"id": 2, "x": None}])
        for error, row in (
            (TypeError, {"id": True, "x": 1.0}),
            (TypeError, {"id": 3, "x": True}),
            (TypeError, {"id": 3, "x": Decimal("0.1")}),
            (ValueError, {"id": 3, "x": 2**53 + 1}),
        ):
            with self.subTest(row=row), self.assertRaises(error):
                table.insert([row])
        with self.assertRaises(TypeError):
            table.get((True,))
        with self.assertRaises(ValueError):
            table.scan(KeyRange.prefix(2**53 + 1), index="by_x")
        with self.assertRaises(TypeError):
            table.scan(KeyRange.prefix(Decimal(5)), index="by_x")
        table = self.reopen().table("t")
        self.assertEqual(self.ids(table, index="by_x"), [2, 1])
        self.assertEqual(self.ids(table, (5,), (5,), index="by_x"), [1])

    def test_negative_zero_is_preserved(self):
        table = self.db.create_table(
            "t", [Column("id", "int8"), Column("x", "float64")], ["id"]
        )
        self.db.create_index("t", "by_x", ["x"])
        table.insert([{"id": 1, "x": 0.0}])
        table.update((1,), {"x": -0.0})
        rows = table.scan(KeyRange.prefix(0.0), ["x"], index="by_x")
        self.assertEqual([str(row["x"]) for row in rows], ["-0.0"])

    def test_failed_index_creation(self):
        people = self.people()
        real = os.replace
        for replace_first in (False, True):
            with self.subTest(replace_first=replace_first):

                def fail(*args, replace_first=replace_first):
                    if replace_first:
                        real(*args)
                    raise OSError("disk")

                with (
                    faked(replace=fail),
                    self.assertRaises(OutcomeUnknown),
                ):
                    self.db.create_index("people", "by_age", ["age"])
                with self.assertRaises(DatabaseError):
                    people.delete([(1,)])
                people = self.reopen().table("people")
                self.assertEqual(len(people.indexes), 2 if replace_first else 1)
                for index in people.indexes:
                    self.assertEqual(len(self.ids(people, index=index.name)), 6)

    def test_unique(self):
        users = self.users()
        self.db.create_index("users", "by_name", ["name"], unique=True)
        self.db.create_index("users", "by_email", ["email", "name"], unique=True)
        for flushed in (False, True):
            with self.subTest(flushed=flushed):
                for write in (
                    lambda: users.insert([{"id": 9, "name": "u1"}]),
                    lambda: users.upsert([{"id": 9, "name": "u1"}]),
                    lambda: users.update((2,), {"name": "u1"}),
                    lambda: users.insert(
                        [{"id": 8, "name": "x"}, {"id": 9, "name": "x"}]
                    ),
                ):
                    with self.assertRaises(DuplicateKey):
                        write()
                self.assertEqual(len(list(users.scan())), 3)
                self.assertEqual(len(list(users.scan(index="by_name"))), 3)
                self.db.flush()
        users.upsert([{"id": 1, "name": "u2"}, {"id": 2, "name": "u1"}])
        self.assertTrue(users.update((1,), {"id": 10}))
        self.assertEqual(self.ids(users, index="by_name"), [2, 10, 3])

    def test_unique_ignores_nulls(self):
        users = self.users()
        self.db.create_index("users", "by_email", ["email"], unique=True)
        users.insert([{"id": 4, "name": "x"}, {"id": 5, "name": "y", "email": ""}])
        with self.assertRaises(DuplicateKey):
            users.update((4,), {"email": ""})
        self.db.drop_index("users", "by_email")
        users.update((4,), {"email": ""})
        files = self.files("vst")
        with self.assertRaises(DuplicateKey):
            self.db.create_index("users", "by_email", ["email"], unique=True)
        self.assertEqual(self.files("vst"), files)
        self.assertEqual(users.indexes, ())

    def test_scan_is_a_snapshot(self):
        people = self.people()
        expected = list(people.scan(index="by_place"))
        seen = []
        for i, row in enumerate(people.scan(index="by_place")):
            seen.append(row)
            people.update((row["id"],), {"country": "ZZ", "age": 0})
            if i == 1:
                people.delete([(1,)])
                people.insert([{"id": 1, "country": "ZZ", "city": None, "age": 0}])
            if i == 2:
                with settings(max_segments=1):
                    self.db.flush()
        self.assertEqual(seen, expected)

    def test_unfinished_write_keeps_row_and_index_together(self):
        people = self.people()
        log = self.path / self.files("wal")[0]
        size = log.stat().st_size
        people.update((1,), {"country": "AA", "city": "x"})
        self.db.close()
        complete = log.read_bytes()
        for end in range(size, len(complete) + 1):
            with self.subTest(end=end):
                log.write_bytes(complete[:end])
                with Database.open(self.path) as db:
                    people = db.table("people")
                    rows = list(people.scan(index="by_place"))
                    self.assertEqual(
                        sorted(rows, key=lambda r: r["id"]), list(people.scan())
                    )
                    changed = self.row(people, 1)["country"] == "AA"
                    self.assertEqual(changed, end == len(complete))

    def test_matches_a_model(self):
        rng = random.Random(2)
        table = self.db.create_table(
            "t",
            [
                Column("k", "int16"),
                Column("a", "int8", nullable=True),
                Column("b", "string"),
                Column("n", "uint32"),
            ],
            ["k"],
        )
        self.db.create_index("t", "ab", ["a", "b"])
        self.db.create_index("t", "by_n", ["n"], unique=True)
        model: dict[int, dict[str, Any]] = {}

        def order(row):
            return (row["a"] is not None, row["a"] or 0, row["b"], row["k"])

        with (
            settings(block_bytes=200),
            settings(max_segments=3),
        ):
            for step in range(1500):
                k = rng.randrange(100)
                if rng.random() < 0.3:
                    table.delete([(k,)])
                    model.pop(k, None)
                else:
                    a = rng.choice([None, -1, 0, 1])
                    n = rng.randrange(400)
                    row = {"k": k, "a": a, "b": rng.choice("xyz"), "n": n}
                    if any(r["n"] == n and r["k"] != k for r in model.values()):
                        with self.assertRaises(DuplicateKey):
                            table.upsert([row])
                    else:
                        table.upsert([row])
                        model[k] = row
                if step % 40 == 0:
                    self.db.flush()
                if step % 170 == 0:
                    table = self.reopen(sync=False).table("t")
                if step % 300 == 0:
                    self.db.drop_index("t", "ab")
                    self.db.create_index("t", "ab", ["a", "b"])
                if step % 10 == 0:
                    rows = sorted(model.values(), key=order)
                    self.assertEqual(list(table.scan(index="ab")), rows)
                    a, b = rng.choice([None, -1, 0, 1]), rng.choice("xyz")
                    self.assertEqual(
                        list(table.scan(KeyRange.prefix(a, b), index="ab")),
                        [r for r in rows if (r["a"], r["b"]) == (a, b)],
                    )
                    self.assertEqual(
                        list(table.scan(index="by_n")),
                        sorted(rows, key=lambda r: r["n"]),
                    )


class ForeignKeyTests(DatabaseTestCase):
    def shop(self, on_delete="restrict"):
        users = self.users()
        orders = self.db.create_table(
            "orders",
            [Column("id", "uint32"), Column("user_id", "uint32", nullable=True)],
            ["id"],
            [ForeignKey("user_id_fkey", ("user_id",), "users", ("id",), on_delete)],
        )
        orders.insert(
            {"id": i, "user_id": user} for i, user in enumerate((1, 1, 2, None))
        )
        return users, orders

    def pairs(self, orders):
        return [(row["id"], row["user_id"]) for row in orders.scan()]

    def test_child_requires_parent(self):
        _, orders = self.shop()
        before = self.pairs(orders)
        for write in (
            lambda: orders.insert([{"id": 9, "user_id": 3}, {"id": 8, "user_id": 99}]),
            lambda: orders.upsert([{"id": 0, "user_id": 99}]),
            lambda: orders.update((0,), {"user_id": 99}),
        ):
            with self.assertRaises(ForeignKeyViolation):
                write()
        self.assertEqual(self.pairs(orders), before)
        self.assertTrue(orders.update((0,), {"user_id": 3}))
        self.assertTrue(orders.update((1,), {"user_id": None}))

    def test_restrict(self):
        users, orders = self.shop()
        before = self.pairs(orders)
        with self.assertRaises(ForeignKeyViolation):
            users.delete([(3,), (1,)])
        with self.assertRaises(ForeignKeyViolation):
            users.update((1,), {"id": 10})
        self.assertEqual(len(list(users.scan())), 3)
        self.assertTrue(users.update((1,), {"name": "new"}))
        users.upsert([{"id": 1, "name": "newer"}])
        self.assertEqual(users.delete([(3,)]), 1)
        orders.delete([(2,)])
        self.assertEqual(users.delete([(2,)]), 1)
        self.assertEqual(self.pairs(orders), [before[0], before[1], before[3]])

    def test_cascade_and_set_null(self):
        for on_delete, expected in (
            ("cascade", [(2, 2), (3, None)]),
            ("set null", [(0, None), (1, None), (2, 2), (3, None)]),
        ):
            with self.subTest(on_delete=on_delete):
                users, orders = self.shop(on_delete)
                with self.assertRaises(ForeignKeyViolation):
                    users.update((1,), {"id": 10})
                self.assertEqual(users.delete([(1,), (3,)]), 2)
                self.assertEqual(self.pairs(orders), expected)
                self.reopen()
                orders = self.db.table("orders")
                self.assertEqual(self.pairs(orders), expected)
                rows = list(orders.scan(index="user_id_fkey"))
                self.assertEqual(len(rows), len(expected))
                self.db.drop_table("orders")
                self.db.drop_table("users")

    def test_creates_an_index_when_needed(self):
        _, orders = self.shop()
        automatic = Index("user_id_fkey", ("user_id",), False)
        self.assertEqual(orders.indexes, (automatic,))
        with self.assertRaises(ValueError):
            self.db.drop_index("orders", "user_id_fkey")
        self.db.create_index("orders", "by_user", ["user_id", "id"])
        self.db.create_index("orders", "by_id", ["id", "user_id"])
        self.db.drop_index("orders", "user_id_fkey")
        with self.assertRaises(ValueError):
            self.db.drop_index("orders", "by_user")
        self.db.drop_index("orders", "by_id")
        self.db.drop_foreign_key("orders", "user_id_fkey")
        foreign_key = ForeignKey(
            "user_id_fkey", ("user_id",), "users", ("id",), "cascade"
        )
        self.db.add_foreign_key("orders", foreign_key)
        self.assertEqual([i.name for i in orders.indexes], ["by_user"])
        self.db.drop_foreign_key("orders", "user_id_fkey")
        self.db.drop_index("orders", "by_user")
        self.db.create_index("orders", "user_id_fkey", ["id"])
        with self.assertRaises(IndexExists):
            self.db.add_foreign_key("orders", foreign_key)
        self.assertEqual(orders.foreign_keys, ())
        self.db.drop_index("orders", "user_id_fkey")
        self.db.add_foreign_key("orders", foreign_key)
        self.assertEqual(orders.indexes, (automatic,))
        self.reopen()
        orders = self.db.table("orders")
        self.assertEqual(orders.indexes, (automatic,))
        self.db.table("users").delete([(1,)])
        self.assertEqual(self.pairs(orders), [(2, 2), (3, None)])
        self.assertEqual(len(list(orders.scan(index="user_id_fkey"))), 2)

    def test_primary_key_serves_as_the_index(self):
        for on_delete in ("restrict", "cascade"):
            with self.subTest(on_delete=on_delete):
                users = self.users()
                items = self.db.create_table(
                    "items",
                    [Column("user", "uint32"), Column("line", "uint8")],
                    ["user", "line"],
                    [ForeignKey("user_fkey", ("user",), "users", ("id",), on_delete)],
                )
                self.assertEqual(items.indexes, ())
                rows = [{"user": u, "line": n} for u in (1, 2) for n in (1, 2)]
                items.insert(rows)
                user = users.get((1,))
                assert user is not None
                found = users.children(user, "items", "user_fkey", reverse=True)
                self.assertEqual(list(found), [rows[1], rows[0]])
                if on_delete == "restrict":
                    with self.assertRaises(ForeignKeyViolation):
                        users.delete([(1,)])
                else:
                    users.delete([(1,)])
                    self.assertEqual(list(items.scan()), rows[2:])
                self.db.drop_table("items")
                self.db.drop_table("users")

    def test_several_foreign_keys_in_one_table(self):
        self.users()
        links = self.db.create_table(
            "links",
            [Column("id", "uint8"), Column("a", "uint32"), Column("b", "uint32")],
            ["id"],
            [ForeignKey(f"{c}_fkey", (c,), "users", ("id",)) for c in ("a", "b")],
        )
        self.db.create_table("last", [Column("id", "uint8")], ["id"])
        self.db.table("last").insert([{"id": 7}])
        links.insert([{"id": 1, "a": 1, "b": 2}, {"id": 2, "a": 2, "b": 2}])
        for flush in (False, True):
            if flush:
                self.db.flush()
            self.reopen()
            users, links = self.db.table("users"), self.db.table("links")
            self.assertEqual([i.name for i in links.indexes], ["a_fkey", "b_fkey"])
            for column, id, expected in (
                ("a", 1, [1]),
                ("a", 2, [2]),
                ("b", 1, []),
                ("b", 2, [1, 2]),
            ):
                found = users.children({"id": id}, "links", f"{column}_fkey")
                self.assertEqual([row["id"] for row in found], expected)
            self.assertEqual(list(self.db.table("last").scan()), [{"id": 7}])

    def test_joins(self):
        users, orders = self.shop()
        rows = list(orders.scan())
        self.assertEqual(
            [orders.parent(row, "user_id_fkey", ["name"]) for row in rows],
            [{"name": "u1"}, {"name": "u1"}, {"name": "u2"}, None],
        )
        self.assertEqual(orders.parent(rows[0], "user_id_fkey"), users.get((1,)))
        for user, expected in ((1, [0, 1]), (2, [2]), (3, []), (99, [])):
            for reverse in (False, True):
                found = users.children(
                    {"id": user}, "orders", "user_id_fkey", ["id"], reverse
                )
                self.assertEqual(
                    [row["id"] for row in found], sorted(expected, reverse=reverse)
                )
        self.assertEqual(
            list(users.children({"id": 1}, "orders", "user_id_fkey")), rows[:2]
        )

    def test_join_order_follows_the_chosen_index(self):
        users, orders = self.shop()
        self.db.alter_table("orders", AddColumn(Column("n", "int8", default=0)))
        self.db.create_index("orders", "by_n", ["user_id", "n"])
        self.db.create_index("orders", "n_first", ["n", "user_id"])
        orders.update((0,), {"n": 5})
        for index, expected in ((None, [0, 1]), ("by_n", [1, 0])):
            found = users.children({"id": 1}, "orders", "user_id_fkey", index=index)
            self.assertEqual([row["id"] for row in found], expected)
        for error, index in ((ValueError, "n_first"), (IndexNotFound, "nope")):
            with self.assertRaises(error):
                users.children({"id": 1}, "orders", "user_id_fkey", index=index)

    def test_only_defined_joins_are_allowed(self):
        users, orders = self.shop()
        order = {"id": 0, "user_id": 1}
        for error, join in (
            (ForeignKeyNotFound, lambda: orders.parent(order, "nope")),
            (ForeignKeyNotFound, lambda: users.parent({"id": 1}, "user_id_fkey")),
            (ForeignKeyNotFound, lambda: users.children({"id": 1}, "orders", "nope")),
            (ForeignKeyNotFound, lambda: orders.children(order, "users", "nope")),
            (
                ForeignKeyNotFound,
                lambda: orders.children(order, "orders", "user_id_fkey"),
            ),
            (TableNotFound, lambda: users.children({"id": 1}, "x", "user_id_fkey")),
            (ValueError, lambda: orders.parent({"id": 0}, "user_id_fkey")),
            (ValueError, lambda: orders.parent(order, "user_id_fkey", ["nope"])),
            (
                ValueError,
                lambda: orders.parent({"user_id": None}, "user_id_fkey", ["nope"]),
            ),
            (
                ValueError,
                lambda: users.children({"name": "u1"}, "orders", "user_id_fkey"),
            ),
            (TypeError, lambda: orders.parent(cast(Any, (0, 1)), "user_id_fkey")),
        ):
            with self.assertRaises(error):
                join()
        self.db.drop_foreign_key("orders", "user_id_fkey")
        with self.assertRaises(ForeignKeyNotFound):
            orders.parent(order, "user_id_fkey")

    def test_self_joins(self):
        staff = self.db.create_table(
            "staff",
            [Column("id", "uint8"), Column("boss", "uint8", nullable=True)],
            ["id"],
            [ForeignKey("boss_fkey", ("boss",), "staff", ("id",))],
        )
        rows = [{"id": 1, "boss": None}, {"id": 2, "boss": 1}, {"id": 3, "boss": 1}]
        staff.insert(rows)
        self.assertEqual(staff.parent(rows[1], "boss_fkey"), rows[0])
        self.assertIsNone(staff.parent(rows[0], "boss_fkey"))
        self.assertEqual(list(staff.children(rows[0], "staff", "boss_fkey")), rows[1:])
        self.assertEqual(list(staff.children(rows[1], "staff", "boss_fkey")), [])

    def test_restrict_stops_a_cascade(self):
        users, orders = self.shop("cascade")
        items = self.db.create_table(
            "items",
            [Column("order_id", "uint32"), Column("line", "uint8")],
            ["order_id", "line"],
            [ForeignKey("order_id_fkey", ("order_id",), "orders", ("id",))],
        )
        items.insert([{"order_id": 1, "line": 1}])
        before = self.pairs(orders)
        with self.assertRaises(ForeignKeyViolation):
            users.delete([(1,)])
        self.assertEqual(self.pairs(orders), before)
        self.assertIsNotNone(users.get((1,)))
        items.delete([(1, 1)])
        users.delete([(1,)])
        self.assertEqual(self.pairs(orders), before[2:])

    def test_self_reference(self):
        for on_delete in ("restrict", "cascade"):
            with self.subTest(on_delete=on_delete):
                staff = self.db.create_table(
                    "staff",
                    [Column("id", "uint8"), Column("boss", "uint8", nullable=True)],
                    ["id"],
                    [ForeignKey("boss_fkey", ("boss",), "staff", ("id",), on_delete)],
                )
                rows = [(1, 2), (2, 1), (3, 2), (4, 4), (5, None)]
                staff.insert({"id": id, "boss": boss} for id, boss in rows)
                self.assertTrue(staff.update((4,), {"id": 6, "boss": 6}))
                self.assertEqual(staff.delete([(6,)]), 1)
                if on_delete == "restrict":
                    with self.assertRaises(ForeignKeyViolation):
                        staff.delete([(1,), (2,)])
                    self.assertEqual(staff.delete([(1,), (2,), (3,)]), 3)
                else:
                    self.assertEqual(staff.delete([(1,)]), 1)
                self.assertEqual([r["id"] for r in staff.scan()], [5])
                self.db.drop_table("staff")

    def test_composite_key(self):
        columns = [Column("a", "string"), Column("b", "int8")]
        parent = self.db.create_table("parent", columns, ["b", "a"])
        parent.insert([{"a": "x", "b": 1}])
        child = self.db.create_table(
            "child",
            [
                Column("id", "int8"),
                Column("pa", "string", nullable=True),
                Column("pb", "int8", nullable=True),
            ],
            ["id"],
            [ForeignKey("to_parent", ("pb", "pa"), "parent", ("b", "a"), "set null")],
        )
        child.insert([{"id": 1, "pa": "x", "pb": 1}, {"id": 2, "pa": "zzz"}])
        with self.assertRaises(ForeignKeyViolation):
            child.insert([{"id": 3, "pa": "x", "pb": 2}])
        parent.insert([{"a": "x", "b": 2}])
        row = {"id": 1, "pa": "x", "pb": 1}
        self.assertEqual(child.parent(row, "to_parent"), {"a": "x", "b": 1})
        self.assertIsNone(child.parent({"pa": "zzz", "pb": None}, "to_parent"))
        for b, expected in ((1, [row]), (2, [])):
            found = parent.children({"a": "x", "b": b}, "child", "to_parent")
            self.assertEqual(list(found), expected)
        for references in (("a", "b"), ("b",)):
            with self.assertRaises(ValueError):
                self.db.add_foreign_key(
                    "child", ForeignKey("x", ("pb", "pa"), "parent", references)
                )
        parent.delete([(1, "x")])
        self.assertEqual(
            [(r["pa"], r["pb"]) for r in child.scan()], [(None, None), ("zzz", None)]
        )

    def test_definitions(self):
        _, orders = self.shop()
        expected = ForeignKey(
            "user_id_fkey", ("user_id",), "users", ("id",), "restrict"
        )
        self.assertEqual(orders.foreign_keys, (expected,))
        with self.assertRaises(ForeignKeyViolation):
            self.db.drop_table("users")
        with self.assertRaises(ValueError):
            self.db.alter_table("orders", DropColumn("user_id"))
        self.db.rename_table("users", "people")
        self.db.alter_table("orders", RenameColumn("user_id", "person_id"))
        self.db.alter_table("people", RenameColumn("id", "person"))
        self.reopen()
        orders = self.db.table("orders")
        expected = ForeignKey(
            "user_id_fkey", ("person_id",), "people", ("person",), "restrict"
        )
        self.assertEqual(orders.foreign_keys, (expected,))
        with self.assertRaises(ForeignKeyViolation):
            orders.insert([{"id": 9, "person_id": 99}])

    def test_invalid_definitions(self):
        self.shop()
        columns = [Column("id", "uint32"), Column("n", "uint8")]
        for error, foreign_key in (
            (TableNotFound, lambda: ForeignKey("id_fkey", ("id",), "nope", ("id",))),
            (ValueError, lambda: ForeignKey("nope_fkey", ("nope",), "users", ("id",))),
            (ValueError, lambda: ForeignKey("n_fkey", ("n",), "users", ("id",))),
            (ValueError, lambda: ForeignKey("fkey", (), "users", ())),
            (
                ValueError,
                lambda: ForeignKey("id_n_fkey", ("id", "n"), "users", ("id",)),
            ),
            (
                ValueError,
                lambda: ForeignKey("id_fkey", ("id",), "users", ("id",), "set null"),
            ),
            (
                ValueError,
                lambda: ForeignKey("id_fkey", ("id",), "users", ("id",), "explode"),
            ),
            (
                TypeError,
                lambda: ForeignKey("id_fkey", cast(Any, "id"), "users", ("id",)),
            ),
            (
                TypeError,
                lambda: ForeignKey("id_fkey", ("id",), "users", cast(Any, "id")),
            ),
            (ValueError, lambda: ForeignKey("id_fkey", ("id",), "users", ("name",))),
            (
                ValueError,
                lambda: ForeignKey("id_fkey", ("id",), "users", ("id", "name")),
            ),
            (ValueError, lambda: ForeignKey("id_fkey", ("id",), "users", ())),
        ):
            with self.assertRaises(error):
                self.db.create_table("t", columns, ["id"], [foreign_key()])
        self.assertEqual(self.db.tables(), ["orders", "users"])

    def test_add_and_drop(self):
        users, orders = self.shop()
        with self.assertRaises(ForeignKeyExists):
            self.db.add_foreign_key(
                "orders", ForeignKey("user_id_fkey", ("user_id",), "users", ("id",))
            )
        with self.assertRaises(ForeignKeyNotFound):
            self.db.drop_foreign_key("orders", "nope")
        self.db.drop_foreign_key("orders", "user_id_fkey")
        orders.insert([{"id": 9, "user_id": 99}])
        cascade = ForeignKey("user_id_fkey", ("user_id",), "users", ("id",), "cascade")
        with self.assertRaises(ForeignKeyViolation):
            self.db.add_foreign_key("orders", cascade)
        self.assertEqual(orders.foreign_keys, ())
        orders.delete([(9,)])
        self.db.add_foreign_key("orders", cascade)
        users.delete([(1,)])
        self.assertEqual(self.pairs(orders), [(2, 2), (3, None)])

    def test_matches_a_model(self):
        for replace_indexes in (True, False):
            with self.subTest(replace_indexes=replace_indexes):
                self.check_model(random.Random(3), replace_indexes)

    def check_model(self, rng, replace_indexes):
        actions = {"r": "restrict", "c": "cascade", "s": "set null"}
        parents = self.db.create_table("parents", [Column("id", "int8")], ["id"])
        kids = self.db.create_table(
            "kids",
            [
                Column("id", "int8"),
                *(Column(c, "int8", nullable=True) for c in ("r", "c", "s", "boss")),
            ],
            ["id"],
            [
                *(
                    ForeignKey(f"{c}_fkey", (c,), "parents", ("id",), a)
                    for c, a in actions.items()
                ),
                ForeignKey("boss_fkey", ("boss",), "kids", ("id",), "cascade"),
            ],
        )
        columns = ("r", "c", "s", "boss")
        if replace_indexes:
            for column in columns:
                self.db.create_index("kids", f"by_{column}", [column, "id"])
                self.db.drop_index("kids", f"{column}_fkey")
        people: set[int] = set()
        model: dict[int, dict[str, Any]] = {}
        outcomes = {"applied": 0, "rejected": 0}

        def valid(people, model):
            return all(
                row[c] is None or row[c] in people
                for row in model.values()
                for c in actions
            ) and all(r["boss"] is None or r["boss"] in model for r in model.values())

        def delete_people(gone):
            left = people - gone
            rows = {id: dict(row) for id, row in model.items()}
            for id in [i for i, row in rows.items() if row["c"] in gone]:
                del rows[id]
            return left, without_orphans(rows, gone)

        def without_orphans(rows, gone=frozenset()):
            while orphans := [
                i
                for i, row in rows.items()
                if row["boss"] is not None and row["boss"] not in rows
            ]:
                for id in orphans:
                    del rows[id]
            for row in rows.values():
                if row["s"] in gone:
                    row["s"] = None
            return rows

        for step in range(1200):
            pick = rng.random()
            some = {rng.randrange(8) for _ in range(rng.randrange(1, 4))}
            if pick < 0.3:
                expected = people | some, model
                write = partial(parents.upsert, [{"id": i} for i in some])
            elif pick < 0.45:
                expected = delete_people(some & people)
                write = partial(parents.delete, [(i,) for i in some])
            elif pick < 0.6:
                rows = {i: dict(r) for i, r in model.items() if i not in some}
                expected = people, without_orphans(rows)
                write = partial(kids.delete, [(i,) for i in some])
            else:
                rows = [
                    {
                        "id": i,
                        **{c: rng.choice((None, None, *range(8))) for c in actions},
                        "boss": rng.choice((None, None, *range(8))),
                    }
                    for i in some
                ]
                expected = people, {**model, **{r["id"]: r for r in rows}}
                write = partial(kids.upsert, rows)
            if valid(*expected):
                write()
                people, model = expected
                outcomes["applied"] += 1
            else:
                with self.assertRaises(ForeignKeyViolation):
                    write()
                outcomes["rejected"] += 1
            self.assertEqual({r["id"] for r in parents.scan()}, people)
            self.assertEqual({r["id"]: r for r in kids.scan()}, model)
            id = rng.randrange(8)
            for column in columns:
                parent = kids if column == "boss" else parents
                self.assertEqual(
                    list(parent.children({"id": id}, "kids", f"{column}_fkey")),
                    [r for _, r in sorted(model.items()) if r[column] == id],
                )
                if id in model:
                    found = kids.parent(model[id], f"{column}_fkey")
                    key = model[id][column]
                    self.assertEqual(found and found["id"], key)
            if step % 100 == 0:
                self.db.flush()
        self.assertGreater(min(outcomes.values()), 100)
        self.db.drop_table("kids")
        self.db.drop_table("parents")


class LikeTests(DatabaseTestCase):
    def places(self):
        table = self.db.create_table(
            "places",
            [
                Column("id", "uint8"),
                Column("country", "string"),
                Column("city", "string", nullable=True),
            ],
            ["id"],
        )
        self.db.create_index("places", "by_place", ["country", "city"])
        self.db.create_index("places", "by_city", ["city"])
        cities = ("Toronto", "Torbay", "Tor", "Ottawa", None, "tor", "Tor\U0010ffffx")
        table.insert(
            {"id": i, "country": country, "city": city}
            for i, (country, city) in enumerate(
                (country, city) for country in ("CA", "US") for city in cities
            )
        )
        return table

    def ids(self, rows):
        return sorted(row["id"] for row in rows)

    def test_starts_with(self):
        places = self.places()
        for values, index, expected in (
            (("CA", "Tor"), "by_place", [0, 1, 2, 6]),
            (("Tor",), "by_city", [0, 1, 2, 6, 7, 8, 9, 13]),
            (("Tor\U0010ffff",), "by_city", [6, 13]),
            (("C",), "by_place", list(range(7))),
            (("US", ""), "by_place", [7, 8, 9, 10, 12, 13]),
            (("",), "by_city", [0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 12, 13]),
            (("x",), "by_city", []),
        ):
            with self.subTest(values=values):
                found = places.scan(KeyRange.starts_with(*values), index=index)
                self.assertEqual(self.ids(found), expected)
        places.insert([{"id": 99, "country": "CA", "city": "Tos"}])
        found = places.scan(KeyRange.starts_with("CA", "Tor"), index="by_place")
        self.assertEqual(self.ids(found), [0, 1, 2, 6])
        for values in ((), (1,), ("CA", None)):
            with self.assertRaises(TypeError):
                KeyRange.starts_with(*values)

    def test_like(self):
        places = self.places()
        city = [None, "by_city", "by_place"]
        for like, expected in (
            ({"city": "Tor%"}, [0, 1, 2, 6, 7, 8, 9, 13]),
            ({"city": "%o%"}, [0, 1, 2, 5, 6, 7, 8, 9, 12, 13]),
            ({"city": "Tor"}, [2, 9]),
            ({"city": "%"}, [0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 12, 13]),
            ({"city": "%y", "country": "U_"}, [8]),
            ({}, list(range(14))),
        ):
            for index in city:
                for columns in (None, ["id"], ["id", "city"]):
                    with self.subTest(like=like, index=index, columns=columns):
                        rows = list(places.scan(None, columns, index=index, like=like))
                        self.assertEqual(self.ids(rows), expected)
                        names = columns or ["id", "country", "city"]
                        self.assertTrue(all(list(row) == names for row in rows))
        found = places.scan(
            KeyRange.prefix("US"), index="by_place", reverse=True, like={"city": "To%"}
        )
        self.assertEqual([row["id"] for row in found], [13, 7, 8, 9])

    def test_ilike(self):
        places = self.places()
        for ilike, like, expected in (
            ({"city": "tor%"}, None, [0, 1, 2, 5, 6, 7, 8, 9, 12, 13]),
            ({"city": "TOR"}, None, [2, 5, 9, 12]),
            ({"city": "TOR", "country": "c_"}, None, [2, 5]),
            ({"city": "TOR"}, {"city": "T%"}, [2, 9]),
            ({"city": "%y"}, {"country": "US"}, [8]),
            ({}, None, list(range(14))),
        ):
            for index in (None, "by_city", "by_place"):
                for columns in (None, ["id"], ["id", "city"]):
                    with self.subTest(ilike=ilike, index=index, columns=columns):
                        rows = list(
                            places.scan(
                                None, columns, index=index, like=like, ilike=ilike
                            )
                        )
                        self.assertEqual(self.ids(rows), expected)
                        names = columns or ["id", "country", "city"]
                        self.assertTrue(all(list(row) == names for row in rows))
        for error, ilike in (
            (ValueError, {"nope": "%"}),
            (ValueError, {"id": "%"}),
            (ValueError, {"city": "x\\"}),
            (TypeError, {"city": None}),
            (TypeError, "city"),
        ):
            with self.subTest(ilike=ilike), self.assertRaises(error):
                places.scan(ilike=cast(Any, ilike))

    def test_like_reads_only_the_prefix(self):
        places = self.places()
        for key_range, like, index, reads in (
            (None, {"city": "Tor%y"}, "by_city", 8),
            (KeyRange.prefix("CA"), {"city": "Tor%y"}, "by_place", 4),
            (None, {"country": "C%", "city": "Tor%"}, "by_place", 7),
            (KeyRange(("CA",)), {"city": "Tor%"}, "by_place", 14),
            (KeyRange(("CA",), ("CA",), False), {"city": "Tor%"}, "by_place", 0),
        ):
            with (
                self.subTest(like=like, index=index),
                watched("entry") as read,
            ):
                list(places.scan(key_range, index=index, like=like))
                self.assertEqual(len(read), reads)

    def test_like_on_the_primary_key(self):
        table = self.db.create_table(
            "t", [Column("a", "string"), Column("b", "string")], ["a", "b"]
        )
        table.insert({"a": a, "b": b} for a in ("x", "xy", "y") for b in ("p", "pq"))
        found = table.scan(like={"a": "x%", "b": "%q"})
        self.assertEqual([r["a"] for r in found], ["x", "xy"])
        found = table.scan(KeyRange.prefix("xy"), ["a"], like={"b": "p_"})
        self.assertEqual(list(found), [{"a": "xy"}])

    def test_invalid_like(self):
        places = self.places()
        for error, like in (
            (ValueError, {"nope": "%"}),
            (ValueError, {"id": "%"}),
            (ValueError, {"city": "x\\"}),
            (TypeError, {"city": None}),
            (TypeError, "city"),
        ):
            with self.subTest(like=like), self.assertRaises(error):
                places.scan(like=cast(Any, like))

    def test_matches_a_model(self):
        rng = random.Random(4)
        table = self.db.create_table(
            "t",
            [
                Column("k", "int16"),
                Column("a", "string"),
                Column("b", "string", nullable=True),
            ],
            ["k"],
        )
        self.db.create_index("t", "ab", ["a", "b"])
        self.db.create_index("t", "by_b", ["b"])

        def text(size):
            return "".join(
                rng.choices("ab%\U0010ffff\ud7ff\ue000", k=rng.randrange(size))
            )

        rows = [
            {"k": k, "a": text(3), "b": rng.choice((None, text(5), text(5)))}
            for k in range(400)
        ]
        table.insert(rows[:200])
        self.db.flush()
        table.insert(rows[200:])
        found = 0
        for _ in range(1500):
            like = {
                c: "".join(rng.choices(("a", "b", "%", "_", "\\%", "\ud7ff"), k=3))
                for c in rng.choice((("a",), ("b",), ("a", "b")))
            }
            a = rng.choice(rows)["a"]
            index, key_range = rng.choice(
                (
                    (None, None),
                    ("by_b", None),
                    ("ab", None),
                    ("ab", KeyRange.prefix(a)),
                    ("ab", KeyRange((a,))),
                    ("ab", KeyRange(None, (a,), upper_inclusive=False)),
                )
            )
            patterns = {c: Pattern.like(p) for c, p in like.items()}
            expected = [
                row
                for row in table.scan(key_range, index=index)
                if all(
                    row[c] is not None and p.matches(row[c])
                    for c, p in patterns.items()
                )
            ]
            actual = list(table.scan(key_range, index=index, like=like))
            self.assertEqual(actual, expected, (like, index, key_range))
            found += len(actual)
        self.assertGreater(found, 1000)


class TextIndexTests(DatabaseTestCase):
    def posts(self):
        posts = self.db.create_table(
            "posts",
            [
                Column("id", "uint8"),
                Column("title", "string"),
                Column("body", "string", nullable=True),
            ],
            ["id"],
        )
        posts.insert(
            [
                {"id": 1, "title": "Red fox", "body": "The fox jumps."},
                {"id": 2, "title": "Blue", "body": "A red, RED bird"},
                {"id": 3, "title": "Foxes", "body": None},
            ]
        )
        self.db.create_text_index("posts", "words", ["title", "body"])
        return posts

    def ids(self, table, text):
        return [row["id"] for row in table.search("words", text)]

    def test_search(self):
        posts = self.posts()
        for _ in range(2):
            for text, expected in (
                ("red", [1, 2]),
                ("RED!", [1, 2]),
                ("fox red", [1]),
                ("jumps red the", [1]),
                ("fox bird", []),
                ("foxes", [3]),
                ("fo", []),
            ):
                with self.subTest(text=text):
                    self.assertEqual(self.ids(posts, text), expected)
            self.db.flush()
            posts = self.reopen().table("posts")
        self.assertEqual(
            list(posts.search("words", "blue", ["title"])), [{"title": "Blue"}]
        )

    def test_writes_maintain_index(self):
        posts = self.posts()
        self.db.flush()
        posts.update((1,), {"title": "Green fox"})
        posts.update((2,), {"id": 9, "body": None})
        posts.delete([(3,)])
        posts.insert([{"id": 4, "title": "", "body": "red"}])
        for _ in range(2):
            self.assertEqual(self.ids(posts, "red"), [4])
            self.assertEqual(self.ids(posts, "green fox jumps"), [1])
            self.assertEqual(self.ids(posts, "blue"), [9])
            self.assertEqual(self.ids(posts, "foxes"), [])
            self.db.flush()
            posts = self.reopen().table("posts")

    def test_search_reads_a_snapshot(self):
        posts = self.posts()
        found = posts.search("words", "red fox")
        posts.delete([(1,)])
        posts.insert([{"id": 5, "title": "red fox"}])
        self.assertEqual([(r["id"], r["title"]) for r in found], [(1, "Red fox")])
        self.assertEqual(self.ids(posts, "red fox"), [5])

    def test_definitions(self):
        posts = self.posts()
        info = Index("words", ("title", "body"), False, True)
        self.assertEqual(posts.indexes, (info,))
        self.db.create_index("posts", "by_title", ["title"])
        for error, call in (
            (IndexNotFound, lambda: posts.scan(index="words")),
            (IndexNotFound, lambda: posts.search("by_title", "x")),
            (IndexNotFound, lambda: posts.search("nope", "x")),
            (ValueError, lambda: posts.search("words", "!?")),
            (TypeError, lambda: posts.search("words", cast(Any, None))),
            (ValueError, lambda: posts.search("words", "red", ["nope"])),
            (ValueError, lambda: self.db.create_text_index("posts", "x", ["id"])),
            (ValueError, lambda: self.db.create_text_index("posts", "x", [])),
            (
                IndexExists,
                lambda: self.db.create_text_index("posts", "words", ["body"]),
            ),
            (ValueError, lambda: self.db.alter_table("posts", DropColumn("body"))),
        ):
            with self.assertRaises(error):
                call()
        self.db.alter_table("posts", RenameColumn("body", "text"))
        posts = self.reopen().table("posts")
        self.assertEqual(posts.indexes[0].columns, ("title", "text"))
        self.assertEqual(self.ids(posts, "jumps"), [1])
        self.db.drop_index("posts", "words")
        self.db.drop_index("posts", "by_title")
        self.assertEqual(posts.indexes, ())
        with self.assertRaises(IndexNotFound):
            posts.search("words", "red")

    def test_does_not_serve_foreign_keys(self):
        self.db.create_table("tags", [Column("name", "string")], ["name"]).insert(
            [{"name": "a b"}]
        )
        uses = self.db.create_table(
            "uses", [Column("id", "uint8"), Column("tag", "string")], ["id"]
        )
        self.db.create_text_index("uses", "words", ["tag"])
        self.db.add_foreign_key(
            "uses", ForeignKey("tag_fkey", ("tag",), "tags", ("name",))
        )
        self.assertEqual([i.name for i in uses.indexes], ["words", "tag_fkey"])
        with self.assertRaises(ValueError):
            self.db.drop_index("uses", "tag_fkey")
        uses.insert([{"id": 1, "tag": "a b"}])
        tags = self.db.table("tags")
        found = tags.children({"name": "a b"}, "uses", "tag_fkey")
        self.assertEqual([row["id"] for row in found], [1])
        with self.assertRaises(IndexNotFound):
            tags.children({"name": "a b"}, "uses", "tag_fkey", index="words")

    def test_changed_word_rules_are_refused(self):
        posts = self.posts()
        before = list(posts.scan())
        with settings(unicode="99.0.0"):
            posts = self.reopen().table("posts")
            for use in (
                lambda: posts.search("words", "red"),
                lambda: posts.insert([{"id": 9, "title": "red"}]),
                lambda: posts.delete([(1,)]),
            ):
                with self.assertRaises(IndexOutdated):
                    use()
            self.assertEqual(list(posts.scan()), before)
            self.db.drop_index("posts", "words")
            self.db.create_text_index("posts", "words", ["title", "body"])
            posts.delete([(1,)])
            self.assertEqual(self.ids(posts, "red"), [2])

    def test_matches_a_model(self):
        rng = random.Random(5)
        table = self.db.create_table(
            "t",
            [
                Column("j", "string"),
                Column("k", "int8"),
                Column("a", "string"),
                Column("b", "string", nullable=True),
            ],
            ["k", "j"],
        )
        self.db.create_text_index("t", "words", ["a", "b"])
        self.db.create_text_index("t", "keys", ["j", "a"])
        model: dict[tuple[int, str], dict[str, Any]] = {}
        vocabulary = ("ant", "Bee", "CAT", "dog", "\u00c9mu", "e\u0301mu", "-", "x1")

        def text(size):
            return rng.choice((" ", ", ")).join(
                rng.choices(vocabulary, k=rng.randrange(size))
            )

        def matching(columns, wanted):
            return [
                row
                for _, row in sorted(model.items())
                if wanted <= {w for c in columns if row[c] for w in words(row[c])}
            ]

        found = 0
        with (
            settings(block_bytes=200),
            settings(max_segments=3),
        ):
            for step in range(1200):
                rows = [
                    {
                        "j": rng.choice(vocabulary),
                        "k": rng.randrange(6),
                        "a": text(4),
                        "b": rng.choice((None, text(4))),
                    }
                    for _ in range(rng.randrange(1, 4))
                ]
                if rng.random() < 0.4:
                    table.delete([(r["k"], r["j"]) for r in rows])
                    for r in rows:
                        model.pop((r["k"], r["j"]), None)
                else:
                    table.upsert(rows)
                    model |= {(r["k"], r["j"]): r for r in rows}
                if step % 40 == 0:
                    self.db.flush()
                if step % 170 == 0:
                    table = self.reopen(sync=False).table("t")
                if step % 300 == 0:
                    self.db.drop_index("t", "words")
                    self.db.create_text_index("t", "words", ["a", "b"])
                query = " ".join(rng.choices(vocabulary, k=rng.randrange(1, 4)))
                if not (wanted := set(words(query))):
                    continue
                for index, columns in (("words", "ab"), ("keys", "ja")):
                    expected = matching(columns, wanted)
                    self.assertEqual(list(table.search(index, query)), expected)
                    found += len(expected)
        self.assertGreater(found, 1000)
        for index, columns in (("words", "ab"), ("keys", "ja")):
            stored = [e[0] for e in index_tree(table, index).scan()]
            expected = {
                (word, *key)
                for key, row in model.items()
                for c in columns
                if row[c]
                for word in words(row[c])
            }
            self.assertEqual(stored, sorted(expected))


VALUES = {
    "date": [date(1969, 1, 2), date(2026, 1, 2), date(2026, 1, 3)],
    "time": [time(0), time(9, 30), time(23, 59, 59, 999_999)],
    "timestamp": [
        datetime(1969, 1, 2, tzinfo=UTC),
        datetime(2026, 1, 2, 3, 4, 5, 6, UTC),
        datetime(2026, 1, 3, tzinfo=UTC),
    ],
    "decimal(6,2)": [Decimal("-0.01"), Decimal("0.00"), Decimal("1234.50")],
}


class TypeTests(DatabaseTestCase):
    def test_keys_indexes_and_ranges(self):
        for type, values in VALUES.items():
            with self.subTest(type=type):
                table = self.db.create_table(
                    "t", [Column("k", type), Column("v", type, nullable=True)], ["k"]
                )
                self.db.create_index("t", "by_v", ["v"])
                low, middle, high = values
                rows = [
                    {"k": low, "v": high},
                    {"k": middle, "v": None},
                    {"k": high, "v": low},
                ]
                table.insert(reversed(rows))
                for _ in range(2):
                    self.assertEqual(repr(list(table.scan())), repr(rows))
                    self.assertEqual(table.get((middle,)), rows[1])
                    found = table.scan(KeyRange((middle,), (high,)))
                    self.assertEqual(list(found), rows[1:])
                    found = table.scan(index="by_v")
                    self.assertEqual(
                        repr(list(found)), repr([rows[1], rows[2], rows[0]])
                    )
                    found = table.scan(KeyRange.prefix(high), index="by_v")
                    self.assertEqual(list(found), rows[:1])
                    self.db.flush()
                    table = self.reopen().table("t")
                with self.assertRaises(DuplicateKey):
                    table.insert([{"k": low}])
                self.db.drop_table("t")

    def test_defaults_and_foreign_keys(self):
        for type, (low, middle, _) in VALUES.items():
            with self.subTest(type=type):
                parents = self.db.create_table("parents", [Column("k", type)], ["k"])
                parents.insert([{"k": low}, {"k": middle}])
                kids = self.db.create_table("kids", [Column("id", "int8")], ["id"])
                kids.insert([{"id": 1}])
                self.db.alter_table("kids", AddColumn(Column("p", type, default=low)))
                self.db.add_foreign_key(
                    "kids", ForeignKey("p_fkey", ("p",), "parents", ("k",))
                )
                self.db.flush()
                kids = self.reopen().table("kids")
                [kid] = kids.scan()
                self.assertEqual(repr(kid["p"]), repr(low))
                self.assertEqual(kids.parent(kid, "p_fkey"), {"k": low})
                parents = self.db.table("parents")
                with self.assertRaises(ForeignKeyViolation):
                    parents.delete([(low,)])
                self.db.drop_table("kids")
                self.db.drop_table("parents")

    def test_equal_values_are_one_key(self):
        west = timezone(timedelta(hours=-5))
        for type, stored, same in (
            (
                "timestamp",
                datetime(2026, 1, 2, 8, tzinfo=UTC),
                datetime(2026, 1, 2, 3, tzinfo=west),
            ),
            ("decimal(6,2)", Decimal("1.50"), Decimal("1.5")),
            ("decimal(6,2)", Decimal("2.00"), 2),
        ):
            with self.subTest(type=type, same=same):
                table = self.db.create_table("t", [Column("k", type)], ["k"])
                table.insert([{"k": same}])
                self.assertEqual(repr(table.get((stored,))), repr({"k": stored}))
                with self.assertRaises(DuplicateKey):
                    table.insert([{"k": stored}])
                self.assertEqual(table.delete([(same,)]), 1)
                self.db.drop_table("t")

    def test_types_must_match_in_foreign_keys(self):
        self.db.create_table("parents", [Column("k", "decimal(6,2)")], ["k"])
        with self.assertRaises(ValueError):
            self.db.create_table(
                "kids",
                [Column("id", "int8"), Column("p", "decimal(7,2)")],
                ["id"],
                [ForeignKey("p_fkey", ("p",), "parents", ("k",))],
            )


class SystemTableTests(DatabaseTestCase):
    def shop(self):
        self.users()
        self.db.create_table(
            "orders",
            [
                Column("id", "uint32"),
                Column("user", "uint32"),
                Column("note", "string", True, "none"),
            ],
            ["id"],
            [ForeignKey("user_fkey", ("user",), "users", ("id",), "cascade")],
        )
        self.db.create_text_index("orders", "words", ["note"])

    def named(self, table, name):
        rows = self.db.table(table).scan()
        own = [row for row in rows if row.get("table_id", row.get("id")) >= FIRST_ID]
        [row] = [row for row in own if row["name"] == name]
        return row

    def test_describe_the_schema(self):
        self.shop()
        for _ in range(2):
            self.assertEqual(self.db.tables(), ["orders", "users"])
            tables = self.db.table("catalog.tables")
            orders = self.named("catalog.tables", "orders")
            users = self.named("catalog.tables", "users")
            columns = tables.children(orders, "catalog.columns", "table_id_fkey")
            columns = list(columns)
            note = columns[2]
            self.assertEqual(
                [
                    (r["name"], r["type"], r["nullable"], r["key_position"])
                    for r in columns
                ],
                [
                    ("id", "uint32", False, 0),
                    ("user", "uint32", False, None),
                    ("note", "string", True, None),
                ],
            )
            indexes = self.db.table("catalog.indexes")
            found = list(tables.children(orders, "catalog.indexes", "table_id_fkey"))
            self.assertEqual([r["name"] for r in found], ["user_fkey", "words"])
            self.assertEqual([bool(r["tokenizer"]) for r in found], [False, True])
            fields = indexes.children(
                found[1], "catalog.index_columns", "table_id_index_id_fkey"
            )
            fields = list(fields)
            self.assertEqual([r["column_id"] for r in fields], [note["id"]])
            used = self.db.table("catalog.index_columns").parent(
                fields[0], "column_id_fkey"
            )
            self.assertEqual(used, note)
            [key] = tables.children(users, "catalog.foreign_keys", "parent_id_fkey")
            self.assertEqual((key["name"], key["on_delete"]), ("user_fkey", "cascade"))
            keys = self.db.table("catalog.foreign_keys")
            self.assertEqual(keys.parent(key, "table_id_fkey"), orders)
            [column] = keys.children(
                key, "catalog.foreign_key_columns", "table_id_foreign_key_fkey"
            )
            self.assertEqual(column["column_id"], columns[1]["id"])
            self.db.flush()
            self.reopen()

    def test_catalog_describes_itself(self):
        for _ in range(2):
            tables = self.db.table("catalog.tables")
            [schema] = [
                r
                for r in self.db.table("catalog.schemas").scan()
                if r["name"] == "catalog"
            ]
            schemas = self.db.table("catalog.schemas")
            found = schemas.children(schema, "catalog.tables", "schema_id_fkey")
            names = {f"catalog.{row['name']}": row for row in found}
            self.assertEqual(sorted(names), self.db.tables("catalog"))
            for name, row in names.items():
                columns = tables.children(row, "catalog.columns", "table_id_fkey")
                fields = self.db.table(name).schema.fields
                self.assertEqual(
                    [(r["name"], r["type"], r["nullable"]) for r in columns],
                    [(f.name, f.type, f.nullable) for f in fields],
                )
            self.db.flush()
            self.reopen()

    def test_catalog_references_exist(self):
        self.shop()
        at = Column("at", "timestamp")
        self.db.create_table("links", [Column("id", "int8"), at], ["id"])
        self.db.create_index("links", "by_at", ["at"])
        self.db.set_ttl("links", "at", timedelta(days=1))
        self.db.alter_table("links", AddColumn(Column("n", "int8", True)))
        self.db.create_schema("other")
        self.db.create_table("typed", TYPED, ["id"])
        self.db.create_table("copies", TYPED, ["id"])
        self.db.create_table("other.marks", MARKS, ["id"])
        self.db.create_trigger("typed", "copy", INSERT, ["update"], "after", ["n1"])
        rules = Access({"view": "true"}, fields={"n": FieldAccess("false")})
        self.db.set_access("links", rules)
        db = self.db.with_full_access()
        checked = set()
        for name in db.tables("catalog"):
            table = db.table(name)
            for key in table.foreign_keys:
                for row in table.scan():
                    if all(row[column] is not None for column in key.columns):
                        self.assertIsNotNone(table.parent(row, key.name), (key, row))
                        checked.add((name, key.table))
        for name in (
            "tables",
            "index_columns",
            "foreign_key_columns",
            "sequences",
            "trigger_columns",
            "trigger_update_columns",
            "trigger_insert_columns",
            "column_rules",
        ):
            self.assertIn((f"catalog.{name}", "catalog.columns"), checked)

    def test_old_versions_are_kept(self):
        users = self.users()
        self.db.alter_table("users", RenameColumn("name", "title"), DropColumn("email"))
        found = {
            name: [r for r in self.db.table(name).scan() if r["table_id"] >= FIRST_ID]
            for name in ("catalog.columns", "catalog.column_versions")
        }
        self.assertEqual(
            [(r["id"] - FIRST_COLUMN_ID, r["name"]) for r in found["catalog.columns"]],
            [(0, "id"), (1, "title")],
        )
        self.assertEqual(
            [(r["version"], r["name"]) for r in found["catalog.column_versions"]],
            [(1, "id"), (1, "name"), (1, "email")],
        )
        self.assertEqual(self.named("catalog.tables", "users")["version"], 2)
        self.assertEqual(self.row(users, 1), {"id": 1, "title": "u1"})

    def test_column_ids_are_unique_and_never_reused(self):
        def ids():
            rows = self.db.table("catalog.columns").scan()
            return {row["id"] for row in rows if row["id"] >= FIRST_COLUMN_ID}

        self.shop()
        seen = ids()
        self.assertEqual(len(seen), 6)
        n, m = Column("n", "int8", True), Column("m", "int8")
        for action in (
            lambda: self.db.alter_table("orders", AddColumn(n)),
            lambda: self.db.alter_table("orders", DropColumn("n"), AddColumn(n)),
            lambda: self.db.create_table("other", [m], ["m"]),
            lambda: self.db.alter_table("users", AddColumn(n)),
        ):
            with self.assertRaises(ZeroDivisionError), self.db.transaction():
                action()
                undone = ids() - seen
                raise ZeroDivisionError
            self.reopen()
            action()
            made = ids() - seen - undone
            self.assertEqual((len(undone), len(made)), (1, 1))
            self.assertFalse(ids() & undone)
            self.assertGreater(min(made), max(undone))
            seen |= made | undone

    def test_cannot_be_changed(self):
        self.shop()
        before = self.db._engine.inspect().catalog.dump()
        tables = self.db.table("catalog.tables")
        row = {"id": 1, "schema_id": 2, "name": "x", "version": 1}
        id = self.named("catalog.tables", "users")["id"]
        for change in (
            lambda: tables.insert([row]),
            lambda: tables.insert([]),
            lambda: tables.upsert([row]),
            lambda: tables.update((id,), {"name": "x"}),
            lambda: tables.delete([(id,)]),
            lambda: tables.delete([(1,)]),
            lambda: self.db.drop_table("catalog.tables"),
            lambda: self.db.rename_table("catalog.tables", "x"),
            lambda: self.db.alter_table("catalog.tables", DropColumn("name")),
            lambda: self.db.create_index("catalog.tables", "x", ["name"]),
            lambda: self.db.create_text_index("catalog.tables", "x", ["name"]),
            lambda: self.db.drop_index("catalog.foreign_keys", "parent_id_fkey"),
            lambda: self.db.drop_foreign_key("catalog.columns", "table_id_fkey"),
            lambda: self.db.add_foreign_key(
                "catalog.tables", ForeignKey("id_fkey", ("id",), "users", ("id",))
            ),
        ):
            with self.assertRaises(ReadOnlyTable):
                change()
        with self.assertRaises(TableNotFound):
            self.db.add_foreign_key(
                "orders", ForeignKey("id_fkey", ("id",), "catalog.tables", ("id",))
            )
        for change in (
            lambda: self.db.create_table("catalog.x", USERS, ["id"]),
            lambda: self.db.rename_table("users", "catalog.x"),
        ):
            with self.assertRaises(ReadOnlyTable):
                change()
        self.assertEqual(self.reopen()._engine.inspect().catalog.dump(), before)

    def test_unfinished_change_is_discarded(self):
        self.shop()
        for change in (
            lambda db: db.create_table("new", USERS, ["id"]),
            lambda db: db.alter_table("users", DropColumn("email")),
            lambda db: db.drop_foreign_key("orders", "user_fkey"),
            lambda db: db.drop_table("orders"),
        ):
            before, log = self.db._engine.inspect().catalog, self.log
            size = log.stat().st_size
            change(self.db)
            after = self.db._engine.inspect().catalog
            self.db.close()
            complete = log.read_bytes()
            for end in {*range(size, len(complete), 7), len(complete)}:
                log.write_bytes(complete[:end])
                with Database.open(self.path) as db:
                    expected = after if end == len(complete) else before
                    self.assertEqual(db._engine.inspect().catalog, expected)
            log.write_bytes(complete)
            self.db = Database.open(self.path)

    def test_failed_change_is_not_applied(self):
        self.shop()
        self.db.flush()
        for change in (
            lambda db: db.create_table("new", USERS, ["id"]),
            lambda db: db.create_index("users", "by_name", ["name"]),
            lambda db: db.drop_table("orders"),
        ):
            before = self.db._engine.inspect().catalog.tables
            errors = chain([OSError("disk")], repeat(None))
            with (
                faked(sync=mock.Mock(side_effect=errors)),
                self.assertRaises(OSError),
            ):
                change(self.db)
            self.db.tables()
            self.assertEqual(self.db._engine.inspect().catalog.tables, before)
            self.assertEqual(self.reopen()._engine.inspect().catalog.tables, before)
            change(self.db)

    def test_foreign_keys_are_listed_by_name(self):
        self.users()
        links = self.db.create_table(
            "links",
            [Column(c, "uint32") for c in ("id", "a", "b", "c")],
            ["id"],
            [ForeignKey(f"{c}_fkey", (c,), "users", ("id",)) for c in ("c", "a")],
        )
        self.db.add_foreign_key("links", ForeignKey("b_fkey", ("b",), "users", ("id",)))
        expected = ["a_fkey", "b_fkey", "c_fkey"]
        self.assertEqual([f.name for f in links.foreign_keys], expected)
        links = self.reopen().table("links")
        self.assertEqual([f.name for f in links.foreign_keys], expected)

    def test_ids_are_never_reused(self):
        self.users()
        self.db.drop_table("users")
        users = self.users(0)
        self.assertEqual(list(users.scan()), [])
        users = self.reopen().table("users")
        self.assertEqual(list(users.scan()), [])
        ids = {id for id, _ in self.db._engine.inspect().catalog.tables.items()}
        self.db.drop_table("users")
        self.db.flush()
        self.reopen()
        self.users(0)
        tables = self.db._engine.inspect().catalog.tables
        self.assertGreater(min(id for id in tables if id >= FIRST_ID), max(ids))

    def test_damaged_definitions_are_detected(self):
        self.shop()
        rows = self.db._engine.inspect().catalog.dump()
        self.assertEqual(Catalog.load(rows), self.db._engine.inspect().catalog)
        for name, found in rows.items():
            for i, row in enumerate(found):
                if row.get("name") == "email":
                    continue
                damaged = {**rows, name: found[:i] + found[i + 1 :]}
                with (
                    self.subTest(name=name, row=row),
                    self.assertRaises(CorruptionError),
                ):
                    Catalog.load(damaged)

    def test_files_of_unknown_trees_are_detected(self):
        self.users()
        self.db.flush()
        root = self.db._engine.inspect().root
        self.db.close()
        ids = next(iter(root.segments.values()))
        Root(root.wal, root.next_file_id, {**root.segments, 999: ids}).save(
            self.path / "root.json"
        )
        with self.assertRaises(CorruptionError):
            Database.open(self.path)
        root.save(self.path / "root.json")
        self.db = Database.open(self.path)

    def test_random_changes_survive(self):
        rng = random.Random(6)
        names = ("a", "b", "c")
        types = ("int8", "string", "bool")
        rows: dict[str, dict[int, dict[str, Any]]] = {}
        counts = {"done": 0, "refused": 0}

        def change(db, name, kind):
            if kind != "create":
                table = db.table(name)
                keys = table.schema.primary_key
                columns = [f for f in table.schema.fields if f.id not in keys]
            else:
                table, columns = None, []
            column = rng.choice(columns).name if columns else "x"
            new = f"x{rng.randrange(6)}"
            if kind == "create":
                db.create_table(
                    name,
                    [Column("k", "int8"), Column("x", "int8", True)],
                    ["k"],
                    rng.choice(
                        ((), [ForeignKey("x_fkey", ("x",), rng.choice(names), ("k",))])
                    ),
                )
                rows[name] = {}
            elif kind == "drop":
                db.drop_table(name)
                del rows[name]
            elif kind == "rename":
                other = rng.choice(names)
                db.rename_table(name, other)
                rows[other] = rows.pop(name)
            elif kind == "add":
                type = rng.choice(types)
                db.alter_table(name, AddColumn(Column(new, type, True)))
                for row in rows[name].values():
                    row[new] = None
            elif kind == "remove":
                db.alter_table(name, DropColumn(column))
                for row in rows[name].values():
                    del row[column]
            elif kind == "move":
                db.alter_table(name, RenameColumn(column, new))
                for row in rows[name].values():
                    row[new] = row.pop(column)
            elif kind == "index":
                db.create_index(name, new, [column])
            elif kind == "text":
                db.create_text_index(name, new, [column])
            elif kind == "unindex":
                assert table is not None
                db.drop_index(
                    name, rng.choice([i.name for i in table.indexes] or ["x"])
                )
            elif kind == "unlink":
                db.drop_foreign_key(name, "x_fkey")
            elif kind == "write":
                assert table is not None
                values = {"int8": 1, "string": "one two", "bool": True}
                k = rng.randrange(20)
                row = {f.name: rng.choice((None, values[f.type])) for f in columns}
                table.upsert([{"k": k, **row}])
                rows[name][k] = {"k": k, **row}

        kinds = (
            *("create", "add", "write", "write", "write", "index", "text"),
            *("drop", "rename", "remove", "move", "unindex", "unlink"),
        )
        with settings(max_segments=2):
            for step in range(1500):
                name, kind = rng.choice(names), rng.choice(kinds)
                try:
                    change(self.db, name, kind)
                    counts["done"] += 1
                except DatabaseError, ValueError:
                    counts["refused"] += 1
                if step % 23 == 0:
                    self.db.flush()
                if step % 7 == 0:
                    size = rng.choice((500, 5000, 1 << 20))
                    self.reopen(sync=False, flush_bytes=size)
                self.segments()
                self.assertEqual(self.db.tables(), sorted(rows))
                for name, expected in rows.items():
                    table = self.db.table(name)
                    self.assertEqual({r["k"]: r for r in table.scan()}, expected)
                    for index in table.indexes:
                        if not index.text:
                            found = table.scan(index=index.name)
                            self.assertEqual({r["k"]: r for r in found}, expected)
        self.assertGreater(min(counts.values()), 300)


class SchemaTests(DatabaseTestCase):
    def directories(self):
        return sorted(p.name for p in self.path.iterdir() if p.is_dir())

    def test_files_are_in_a_directory_per_schema(self):
        self.db.create_schema("sales")
        self.assertEqual(self.directories(), [])
        columns = [Column("id", "uint8")]
        for name in ("a", "sales.a", "sales.b"):
            self.db.create_table(name, columns, ["id"]).insert([{"id": 1}])
        self.db.flush()
        self.db.create_index("sales.a", "x", ["id"])
        self.assertEqual(self.directories(), ["catalog", "public", "sales"])
        self.assertEqual(len([*(self.path / "public").iterdir()]), 1)
        self.assertEqual(len([*(self.path / "sales").iterdir()]), 3)
        self.assertEqual(
            {p.suffix for p in self.path.rglob("*") if p.is_file()},
            {".vst", ".wal", ".json", ".lock"},
        )
        self.reopen()
        self.segments()
        self.assertEqual(list(self.db.table("sales.a").scan(index="x")), [{"id": 1}])
        self.db.drop_table("sales.a")
        self.db.drop_table("sales.b")
        self.db.drop_schema("sales")
        self.db.drop_table("a")
        self.assertEqual(self.directories(), ["catalog"])
        self.reopen()
        self.segments()

    def test_schema_and_table_names(self):
        names = {
            "a": "a",
            "b0": "_0",
            "sales2026q1": "sales_2026_q1",
            "z": "a_",
            "x" * 255: "x" * 255,
        }
        columns = [Column("id", "uint8")]
        for name, table_name in names.items():
            self.db.create_schema(name)
            table = self.db.create_table(f"{name}.{table_name}", columns, ["id"])
            table.insert([{"id": len(name)}])
            self.db.flush()
        self.reopen()
        self.segments()
        self.assertEqual(self.directories(), sorted(["catalog", *names]))
        for name, table_name in names.items():
            rows = list(self.db.table(f"{name}.{table_name}").scan())
            self.assertEqual(rows, [{"id": len(name)}])
        for name in (
            "",
            "-",
            "a-b",
            "0",
            "0a",
            "_",
            "__",
            "_" * 255,
            "a__b__c",
            "__a",
            "a__",
            "a___b",
            "a b",
            "b.a.b",
            "a/b",
            "..",
            "b\n",
            "a%",
            "caf\u00e9",
            "\u0661",
            "\0",
            "x" * 256,
        ):
            with self.subTest(name=name):
                with self.assertRaises(ValueError):
                    self.db.create_schema(name)
                for prefix in ("", "a."):
                    with self.assertRaises(ValueError):
                        self.db.create_table(prefix + name, columns, ["id"])
                    with self.assertRaises(ValueError):
                        self.db.rename_table("a.a", prefix + name)
        for name in ("Sales", "aB", "a__b", "a_b", "_a", "a_"):
            with self.assertRaisesRegex(ValueError, "Invalid schema name"):
                self.db.create_schema(name)
        self.assertEqual(len(self.db.schemas()), len(names) + 2)
        self.assertEqual(self.db.tables(), [])
        self.assertEqual(self.db.tables("a"), ["a.a"])

    def test_package_tables(self):
        columns = [Column("id", "uint8")]
        self.db.create_schema("acme")
        names = ["acme.crm__Account", "acme.crm_2__line_items", "crm__Account"]
        for i, name in enumerate(names):
            self.db.create_table(name, columns, ["id"]).insert([{"id": i}])
        self.db.create_table("acme.Lead", columns, ["id"]).insert([{"id": 9}])
        self.db.rename_table("acme.Lead", "acme.crm__Lead")
        self.db.flush()
        self.reopen()
        self.segments()
        self.assertEqual(self.db.tables("acme"), sorted([*names[:2], "acme.crm__Lead"]))
        for i, name in (*enumerate(names), (9, "acme.crm__Lead")):
            self.assertEqual(list(self.db.table(name).scan()), [{"id": i}])
        with self.assertRaisesRegex(ValueError, "Two tables cannot differ only"):
            self.db.create_table("acme.CRM__Account", columns, ["id"])

    def test_capital_letters(self):
        columns = [Column("Id", "uint8"), Column("userName", "string")]
        self.db.create_schema("sales")
        for name in ("Orders", "sales.orders", "sales.lineItems"):
            table = self.db.create_table(name, columns, ["Id"])
            table.insert([{"Id": 1, "userName": name}])
        self.db.flush()
        for name in ("orders", "ORDERS", "public.orders", "sales.Orders"):
            with self.assertRaisesRegex(ValueError, "Two tables cannot differ only"):
                self.db.create_table(name, columns, ["Id"])
        with self.assertRaisesRegex(ValueError, "in case: lineItems and lineitems"):
            self.db.rename_table("sales.orders", "sales.lineitems")
        with self.assertRaises(TableExists):
            self.db.create_table("Orders", columns, ["Id"])
        for name in ("orders", "sales.lineitems", "Sales.orders"):
            with self.assertRaises(DatabaseError):
                self.db.table(name)
        self.db.rename_table("Orders", "orders")
        self.db.rename_table("orders", "ORDERS")
        self.reopen()
        self.assertEqual(self.db.tables(), ["ORDERS"])
        for name, value in (("ORDERS", "Orders"), ("sales.lineItems",) * 2):
            [row] = self.db.table(name).scan()
            self.assertEqual(row, {"Id": 1, "userName": value})
        self.db.drop_table("ORDERS")
        self.db.create_table("orders", columns, ["Id"])

    def test_columns_that_differ_only_in_case(self):
        id, name = Column("id", "uint8"), Column("userName", "string", nullable=True)
        message = "Two columns cannot differ only in case: userName and username"
        lower = replace(name, name="username")
        with self.assertRaisesRegex(ValueError, message):
            self.db.create_table("t", [id, name, lower], ["id"])
        table = self.db.create_table("t", [id, name], ["id"])
        table.insert([{"id": 1, "userName": "a"}])
        with self.assertRaisesRegex(ValueError, message):
            self.db.alter_table("t", AddColumn(lower))
        with self.assertRaisesRegex(ValueError, "in case: ID and id|id and ID"):
            self.db.alter_table("t", RenameColumn("userName", "ID"))
        with self.assertRaisesRegex(ValueError, "userName cannot be both a column"):
            self.db.create_index("t", "username", ["userName"])
        with self.assertRaises(ValueError):
            table.insert([{"id": 2, "username": "a"}])
        self.db.alter_table("t", RenameColumn("userName", "username"))
        self.db.alter_table("t", DropColumn("username"), AddColumn(name))
        self.assertEqual(list(table.scan()), [{"id": 1, "userName": None}])

    def test_file_names_start_with_the_table_or_index_id(self):
        table = self.users()
        self.db.flush()
        self.db.create_index("users", "by_name", ["name"])
        table.insert([{"id": 9, "name": "u9"}])
        self.db.flush()
        self.db.rename_table("users", "people")
        self.reopen()
        self.segments()
        table = self.db.table("people")
        [index] = self.db.table("catalog.indexes").scan(KeyRange.prefix(table._id))
        names = [p.name for p in (self.path / "public").iterdir()]
        self.assertEqual(
            sorted(int(name.split("-")[0]) for name in names),
            [table._id] * 2 + [index["id"]] * 2,
        )
        self.assertEqual(len({name.split("-")[1] for name in names}), 4)
        self.assertEqual(len(list(table.scan(index="by_name"))), 4)

    def test_leftover_files_are_removed(self):
        self.users()
        self.db.flush()
        self.db.close()
        for name in ("public/100-00000999.vst", "old/99-00000998.vst", "00000997.wal"):
            path = self.path / name
            path.parent.mkdir(exist_ok=True)
            path.write_bytes(b"leftover")
        (self.path / "mine").mkdir()
        (self.path / "mine" / "notes.txt").write_text("keep")
        self.reopen()
        self.segments()
        self.assertEqual(self.files("wal"), [self.log.name])
        self.assertEqual(self.directories(), ["catalog", "mine", "public"])
        self.assertEqual(len(list(self.db.table("users").scan())), 3)

    def test_names(self):
        self.assertEqual(self.db.schemas(), ["catalog", "public"])
        self.db.create_schema("sales")
        self.users()
        orders = self.db.create_table("sales.users", USERS, ["id"])
        orders.insert([{"id": 9, "name": "other"}])
        for _ in range(2):
            self.assertEqual(self.db.schemas(), ["catalog", "public", "sales"])
            self.assertEqual(self.db.tables(), ["users"])
            self.assertEqual(self.db.tables("sales"), ["sales.users"])
            for name, expected in (
                ("users", [1, 2, 3]),
                ("public.users", [1, 2, 3]),
                ("sales.users", [9]),
            ):
                table = self.db.table(name)
                self.assertEqual([r["id"] for r in table.scan()], expected)
                self.assertEqual(table.name, name.removeprefix("public."))
            self.db.flush()
            self.reopen()
        self.db.rename_table("sales.users", "sales.people")
        self.db.rename_table("public.users", "people")
        self.assertEqual(self.db.tables("sales"), ["sales.people"])
        self.assertEqual(self.db.tables(), ["people"])
        self.db.rename_table("people", "public.people")
        self.assertEqual(self.db.tables(), ["people"])

    def test_foreign_keys_between_schemas(self):
        self.db.create_schema("sales")
        users = self.users()
        orders = self.db.create_table(
            "sales.orders",
            [Column("id", "uint32"), Column("user", "uint32")],
            ["id"],
            [ForeignKey("user_fkey", ("user",), "users", ("id",))],
        )
        lines = self.db.create_table(
            "lines",
            [Column("id", "uint32"), Column("order", "uint32")],
            ["id"],
            [ForeignKey("order_fkey", ("order",), "sales.orders", ("id",), "cascade")],
        )
        orders.insert([{"id": 1, "user": 2}])
        lines.insert([{"id": 5, "order": 1}])
        self.assertEqual(orders.foreign_keys[0].table, "users")
        self.assertEqual(lines.foreign_keys[0].table, "sales.orders")
        self.assertEqual(orders.parent({"user": 2}, "user_fkey"), users.get((2,)))
        found = users.children({"id": 2}, "sales.orders", "user_fkey")
        self.assertEqual(list(found), [{"id": 1, "user": 2}])
        with self.assertRaises(TableNotFound):
            users.children({"id": 2}, "orders", "user_fkey")
        with self.assertRaises(ForeignKeyViolation):
            self.db.drop_table("users")
        with self.assertRaises(ForeignKeyViolation):
            users.delete([(2,)])
        orders.delete([(1,)])
        self.assertEqual(list(lines.scan()), [])

    def test_foreign_key_to_a_name_in_two_schemas(self):
        self.users()
        self.db.create_schema("sales")
        self.db.create_table("sales.users", USERS, ["id"]).insert(
            [{"id": 9, "name": "other"}]
        )
        links = self.db.create_table(
            "links",
            [Column("id", "uint32"), Column("a", "uint32"), Column("b", "uint32")],
            ["id"],
            [
                ForeignKey("a_fkey", ("a",), "users", ("id",)),
                ForeignKey("b_fkey", ("b",), "sales.users", ("id",)),
            ],
        )
        links.insert([{"id": 1, "a": 1, "b": 9}])
        self.assertEqual(
            [f.table for f in links.foreign_keys], ["users", "sales.users"]
        )
        for a, b in ((9, 9), (1, 1)):
            with self.assertRaises(ForeignKeyViolation):
                links.insert([{"id": 2, "a": a, "b": b}])

    def test_drop(self):
        self.db.create_schema("sales")
        self.db.create_table("sales.users", USERS, ["id"])
        with self.assertRaises(SchemaNotEmpty):
            self.db.drop_schema("sales")
        self.db.drop_table("sales.users")
        self.db.drop_schema("sales")
        self.assertEqual(self.reopen().schemas(), ["catalog", "public"])
        with self.assertRaises(SchemaNotFound):
            self.db.create_table("sales.users", USERS, ["id"])
        self.db.create_schema("sales")
        self.assertEqual(self.db.tables("sales"), [])
        for name in ("catalog", "public"):
            with self.assertRaises(ValueError):
                self.db.drop_schema(name)

    def test_invalid_names(self):
        self.users()
        self.db.create_schema("sales")
        for error, change in (
            (SchemaExists, lambda: self.db.create_schema("sales")),
            (SchemaExists, lambda: self.db.create_schema("public")),
            (SchemaExists, lambda: self.db.create_schema("catalog")),
            (ValueError, lambda: self.db.create_schema("")),
            (ValueError, lambda: self.db.create_schema("a.b")),
            (SchemaNotFound, lambda: self.db.drop_schema("nope")),
            (SchemaNotFound, lambda: self.db.tables("nope")),
            (SchemaNotFound, lambda: self.db.table("nope.users")),
            (TableNotFound, lambda: self.db.table("sales.users")),
            (TableNotFound, lambda: self.db.table("tables")),
            (TableExists, lambda: self.db.create_table("public.users", USERS, ["id"])),
            (ValueError, lambda: self.db.rename_table("users", "sales.users")),
            *(
                (
                    ValueError,
                    lambda name=name: self.db.create_table(name, USERS, ["id"]),
                )
                for name in ("", ".", ".x", "x.", "sales.", "a.b.c", "sales..x")
            ),
        ):
            with self.assertRaises(error):
                change()
        self.assertEqual(self.db.tables(), ["users"])


class SequenceTests(DatabaseTestCase):
    def table(self, mask="INV-###", type="string"):
        return self.db.create_table(
            "t",
            [Column("id", type, auto=True, mask=mask), Column("v", "int8", True)],
            ["id"],
        )

    def ids(self):
        return [row["id"] for row in self.db.table("t").scan()]

    def last(self):
        [row] = numbers(self.db)
        return row["last_value"]

    def test_integers(self):
        table = self.table("", "uint32")
        self.assertEqual(table.insert([{"v": 5}, {}]), [(1,), (2,)])
        self.assertEqual(table.upsert([{"id": 2, "v": 6}, {"v": 7}]), [(2,), (3,)])
        table.delete([(3,)])
        for _ in range(2):
            self.db.flush()
            table = self.reopen().table("t")
        self.assertEqual(table.insert([{}]), [(4,)])
        self.assertEqual(self.ids(), [1, 2, 4])

    def test_masks(self):
        for mask, first, third in (
            ("INV-#####", "INV-00001", "INV-00003"),
            ("#", "1", "3"),
            ("2026/##-A", "2026/01-A", "2026/03-A"),
            ("1#1", "111", "131"),
        ):
            with self.subTest(mask=mask):
                table = self.table(mask)
                self.assertEqual(table.insert([{}, {}])[0], (first,))
                table = self.reopen().table("t")
                self.assertEqual(table.insert([{}]), [(third,)])
                self.assertEqual(table.get((first,)), {"id": first, "v": None})
                self.db.drop_table("t")

    def test_numbers_keep_going_past_the_mask(self):
        for mask, texts in (
            ("N#", ["N8", "N9", "N10", "N11"]),
            ("1#1", ["181", "191", "1101", "1111"]),
        ):
            with self.subTest(mask=mask):
                table = self.table(mask)
                table.insert([{}] * 11)
                for _ in range(2):
                    self.assertEqual(self.ids()[7:], texts)
                    found = table.scan(KeyRange((texts[1],), (texts[2],)))
                    self.assertEqual([r["id"] for r in found], texts[1:3])
                    self.db.flush()
                    table = self.reopen().table("t")
                self.db.drop_table("t")

    def test_given_values_move_the_counter(self):
        table = self.table()
        keys = table.insert([{"id": "INV-007"}, {}, {"id": "INV-002"}, {}])
        self.assertEqual(
            [k for (k,) in keys], ["INV-007", "INV-008", "INV-002", "INV-009"]
        )
        table.update(("INV-002",), {"id": "INV-1020"})
        self.assertEqual(self.last(), 1020)
        self.assertEqual(table.insert([{}]), [("INV-1021",)])
        table.update(("INV-1021",), {"v": 1})
        self.assertEqual(self.last(), 1021)
        for error, value in (
            (ValueError, "INV-1"),
            (ValueError, "INV-0001"),
            (ValueError, "INV-0x1"),
            (ValueError, "INV-+12"),
            (ValueError, "INV-1_2"),
            (ValueError, "INV- 12"),
            (ValueError, "INV--12"),
            (ValueError, "INV-"),
            (ValueError, "INV-\u0661\u0662\u0663"),
            (ValueError, "OLD-001"),
            (ValueError, "001"),
            (ValueError, f"INV-{2**64}"),
            (TypeError, 1),
            (TypeError, None),
        ):
            with self.subTest(value=value):
                for write in (table.insert, table.upsert):
                    with self.assertRaises(error):
                        write([{"id": value}])
                with self.assertRaises(error):
                    table.update(("INV-1021",), {"id": value})
                if value is not None:
                    with self.assertRaises(error):
                        table.get((value,))
                    with self.assertRaises(error):
                        table.delete([(value,)])
                    with self.assertRaises(error):
                        table.scan(KeyRange((value,)))
        self.assertEqual(self.last(), 1021)

    def test_negative_values(self):
        table = self.table("", "int8")
        self.assertEqual(table.insert([{"id": -5}, {"id": 0}, {}]), [(-5,), (0,), (1,)])
        with self.assertRaises(TypeError):
            table.insert([{"id": True}])

    def test_failed_inserts_use_up_their_numbers(self):
        self.users()
        table = self.db.create_table(
            "t",
            [Column("id", "uint32", auto=True), Column("user", "uint32")],
            ["id"],
            [ForeignKey("user_fkey", ("user",), "users", ("id",))],
        )
        table.insert([{"user": 1}])
        cases: list[tuple[type[Exception], int, Any]] = [
            (ForeignKeyViolation, 3, [{"user": 1}, {"user": 99}]),
            (DuplicateKey, 4, [{"user": 1}, {"id": 1, "user": 1}]),
            (ValueError, 7, [{"user": 1}, {"user": None}, {"user": 1}]),
            (ValueError, 8, [{"user": 1}, {"id": 2**32, "user": 1}]),
            (DuplicateKey, 8, [{"id": 500, "user": 1}, {"id": 1, "user": 1}]),
            (ForeignKeyViolation, 8, [{"id": 500, "user": 99}]),
            (TypeError, 9, [{"user": 1}, 5]),
            (ForeignKeyViolation, 21, [{"id": 20, "user": 1}, {"user": 99}]),
        ]
        for error, last, rows in cases:
            with self.subTest(rows=rows):
                with self.assertRaises(error):
                    table.insert(rows)
                self.assertEqual(self.last(), last)
                table = self.reopen().table("t")
                self.assertEqual(self.last(), last)
        with self.assertRaises(ForeignKeyViolation):
            table.upsert([{"user": 99}])
        self.assertEqual(table.insert([{"user": 1}]), [(23,)])
        self.assertEqual(self.ids(), [1, 23])

    def test_rows_may_come_from_the_same_table(self):
        table = self.table()
        table.insert([{}])
        keys = table.insert({"v": len(table.insert([{}]))} for _ in range(2))
        self.assertEqual(keys, [("INV-004",), ("INV-005",)])
        self.assertEqual(self.ids(), [f"INV-{i:03}" for i in range(1, 6)])

    def test_a_failed_write_cannot_save_the_counter(self):
        table = self.table()
        table.insert([{}])
        with (
            faked(pwrite=mock.Mock(side_effect=OSError)),
            self.assertRaises(OSError),
        ):
            table.insert([{}])
        with self.assertRaises(DatabaseError):
            table.insert([{}])
        self.assertEqual(self.reopen().table("t").insert([{}]), [("INV-002",)])

    def test_running_out(self):
        for type, mask, last, value in (
            ("int8", "", 127, 127),
            ("uint8", "", 255, 255),
            ("int64", "", 2**63 - 1, 2**63 - 1),
            ("uint64", "", 2**64 - 1, 2**64 - 1),
            ("string", "N##", 2**64 - 1, f"N{2**64 - 1}"),
        ):
            with self.subTest(type=type, mask=mask):
                table = self.table(mask, type)
                table.insert([{"id": value}])
                self.assertEqual(self.last(), last)
                with self.assertRaises(SequenceExhausted):
                    table.insert([{}])
                table = self.reopen().table("t")
                with self.assertRaises(SequenceExhausted):
                    table.insert([{}])
                self.db.drop_table("t")

    def test_several_columns(self):
        table = self.db.create_table(
            "t",
            [
                Column("id", "uint32", auto=True),
                Column("code", "string", auto=True, mask="C##"),
            ],
            ["id"],
        )
        table.insert([{}, {"code": "C10"}, {}])
        rows = [(r["id"], r["code"]) for r in table.scan()]
        self.assertEqual(rows, [(1, "C01"), (2, "C10"), (3, "C11")])
        self.db.alter_table("t", RenameColumn("code", "label"))
        table.insert([{}])
        self.assertEqual(self.row(table, 4)["label"], "C12")
        self.db.alter_table("t", DropColumn("label"))
        self.assertEqual(self.last(), 4)
        table = self.reopen().table("t")
        self.assertEqual(table.insert([{}]), [(5,)])
        self.db.create_index("t", "x", ["id"])
        self.db.rename_table("t", "u")
        self.assertEqual(self.reopen().table("u").insert([{}]), [(6,)])
        self.db.drop_table("u")
        self.assertEqual(numbers(self.db), [])

    def test_invalid_definitions(self):
        for column in (
            Column("id", "string", auto=True),
            Column("id", "string", auto=True, mask="INV-"),
            Column("id", "string", auto=True, mask="#-#"),
            Column("id", "string", auto=True, mask="#" * 20),
            Column("id", "string", mask="INV-"),
            Column("id", "uint8", auto=True, mask="##"),
            Column("id", "uint8", mask="##"),
            Column("id", "bytes", mask="##"),
            Column("id", "float64", auto=True),
            Column("id", "bool", auto=True),
            Column("id", "uint8", True, auto=True),
            Column("id", "uint8", False, 5, auto=True),
            Column("id", "string", False, "5", mask="##"),
        ):
            with self.subTest(column=column), self.assertRaises(ValueError):
                self.db.create_table("t", [Column("k", "int8"), column], ["k"])
        self.users()
        for column in (
            Column("n", "uint8", True, auto=True),
            Column("n", "string", True, auto=True, mask="##"),
        ):
            with self.assertRaises(ValueError):
                self.db.alter_table("users", AddColumn(column))

    def test_unfinished_insert_keeps_rows_and_counter_together(self):
        table = self.table()
        table.insert([{}])
        size = self.log.stat().st_size
        table.insert([{}, {}])
        log = self.log
        self.db.close()
        complete = log.read_bytes()
        for end in range(size, len(complete) + 1):
            log.write_bytes(complete[:end])
            with Database.open(self.path) as db:
                last = 3 if end == len(complete) else 1
                rows = [r["id"] for r in db.table("t").scan()]
                self.assertEqual(rows, [f"INV-{i:03}" for i in range(1, last + 1)])
                expected = [(f"INV-{last + 1:03}",)]
                self.assertEqual(db.table("t").insert([{}]), expected)


class MaskTests(DatabaseTestCase):
    def parent(self):
        table = self.db.create_table(
            "orders", [Column("id", "string", auto=True, mask="O-#")], ["id"]
        )
        table.insert([{}] * 12)
        return table

    def lines(self, on_delete="restrict", mask=""):
        return self.db.create_table(
            "lines",
            [Column("id", "uint32", auto=True), Column("o", "string", True, mask=mask)],
            ["id"],
            [ForeignKey("o_fkey", ("o",), "orders", ("id",), on_delete)],
        )

    def test_values_are_stored_as_numbers(self):
        table = self.db.create_table(
            "t",
            [
                Column("id", "string", auto=True, mask="KEYMASK-#"),
                Column("n", "string", mask="VALUEMASK-#"),
            ],
            ["id"],
        )
        self.db.create_index("t", "by_n", ["n"])
        self.db.flush()
        table.insert([{"n": "VALUEMASK-7"}])
        log = self.log.read_bytes()
        self.db.flush()
        data = b"".join(p.read_bytes() for p in (self.path / "public").iterdir())
        for text in (b"KEYMASK", b"VALUEMASK"):
            self.assertNotIn(text, log)
            self.assertNotIn(text, data)
        row = {"id": "KEYMASK-1", "n": "VALUEMASK-7"}
        self.assertEqual(list(self.reopen().table("t").scan()), [row])

    def test_foreign_keys_use_the_mask_of_the_parent(self):
        orders, lines = self.parent(), self.lines()
        self.assertEqual(lines.schema.fields[1].mask, "O-#")
        lines.insert([{"o": "O-9"}, {"o": "O-10"}, {"o": "O-10"}, {"o": None}])
        row = self.row(lines, 2)
        self.assertEqual(row, {"id": 2, "o": "O-10"})
        self.assertEqual(lines.parent(row, "o_fkey"), {"id": "O-10"})
        self.assertIsNone(lines.parent({"o": None}, "o_fkey"))
        found = orders.children({"id": "O-10"}, "lines", "o_fkey")
        self.assertEqual([r["id"] for r in found], [2, 3])
        with self.assertRaisesRegex(ForeignKeyViolation, "O-13"):
            lines.insert([{"o": "O-13"}])
        with self.assertRaisesRegex(ForeignKeyViolation, "O-10"):
            orders.delete([("O-10",)])
        with self.assertRaises(ValueError):
            lines.insert([{"o": "O-010"}])
        with self.assertRaisesRegex(DuplicateKey, "O-10"):
            orders.insert([{"id": "O-10"}])
        with self.assertRaisesRegex(DuplicateKey, "O-10"):
            orders.update(("O-11",), {"id": "O-10"})

    def test_deleting_a_masked_parent(self):
        for on_delete, left in (("cascade", ["O-9"]), ("set null", ["O-9", None])):
            with self.subTest(on_delete=on_delete):
                orders, lines = self.parent(), self.lines(on_delete)
                lines.insert([{"o": "O-9"}, {"o": "O-10"}])
                self.assertEqual(orders.delete([("O-10",), ("O-99",)]), 1)
                self.assertEqual([r["o"] for r in lines.scan()], left)
                self.db.drop_table("lines")
                self.db.drop_table("orders")

    def test_foreign_keys_need_the_same_mask(self):
        self.parent()
        with self.assertRaises(ValueError):
            self.lines(mask="O-##")
        self.lines(mask="O-#")
        self.db.drop_table("lines")
        lines = self.db.create_table(
            "lines", [Column("id", "uint8"), Column("o", "string", True)], ["id"]
        )
        key = ForeignKey("o_fkey", ("o",), "orders", ("id",))
        with self.assertRaises(ValueError):
            self.db.add_foreign_key("lines", key)
        self.db.alter_table(
            "lines", DropColumn("o"), AddColumn(Column("o", "string", True, mask="O-#"))
        )
        self.db.add_foreign_key("lines", key)
        lines.insert([{"id": 1, "o": "O-12"}])
        self.assertEqual(self.row(self.reopen().table("lines"), 1)["o"], "O-12")

    def test_a_table_can_refer_to_itself(self):
        table = self.db.create_table(
            "t",
            [
                Column("id", "string", auto=True, mask="T#"),
                Column("up", "string", nullable=True),
            ],
            ["id"],
            [ForeignKey("up_fkey", ("up",), "t", ("id",), "cascade")],
        )
        table.insert([{}, {"up": "T1"}, {"up": "T2"}, {}])
        self.assertEqual(table.delete([("T1",)]), 1)
        self.assertEqual([r["id"] for r in table.scan()], ["T4"])

    def test_defaults(self):
        table = self.users()
        column = Column("n", "string", default="N-03", mask="N-##")
        self.db.alter_table("users", AddColumn(column))
        for _ in range(2):
            self.assertEqual({r["n"] for r in table.scan()}, {"N-03"})
            self.db.flush()
            table = self.reopen().table("users")
        for default in ("N-3", "x", 3):
            with self.assertRaises((ValueError, TypeError)):
                self.db.alter_table(
                    "users",
                    AddColumn(Column("m", "string", False, default, mask="N-##")),
                )

    def test_like_and_prefixes(self):
        orders = self.parent()
        for like, count in (("O-1%", 4), ("O-_", 9), ("%2", 2), ("X%", 0)):
            found = list(orders.scan(like={"id": like}))
            self.assertEqual(len(found), count, like)
        for key_range in (KeyRange.starts_with("O-1"), KeyRange.starts_with("O-")):
            with self.assertRaisesRegex(ValueError, "like"):
                orders.scan(key_range)
        lines = self.lines()
        lines.insert([{"o": "O-1"}, {"o": "O-11"}])
        self.db.create_index("lines", "by_o", ["o"])
        found = lines.scan(index="by_o", like={"o": "O-1%"})
        self.assertEqual([r["o"] for r in found], ["O-1", "O-11"])
        with self.assertRaisesRegex(ValueError, "like"):
            lines.scan(KeyRange.starts_with("O-1"), index="by_o")
        with self.assertRaises(ValueError):
            self.db.create_text_index("lines", "words", ["o"])

    def test_text_search_finds_masked_keys(self):
        table = self.db.create_table(
            "t",
            [Column("id", "string", auto=True, mask="T#"), Column("note", "string")],
            ["id"],
        )
        table.insert({"note": f"row {i % 2}"} for i in range(12))
        self.db.create_text_index("t", "words", ["note"])
        found = [r["id"] for r in table.search("words", "row 1")]
        self.assertEqual(found, ["T2", "T4", "T6", "T8", "T10", "T12"])

    def test_behaves_like_an_integer_column(self):
        rng = random.Random(11)
        text = "N-{:02}".format
        tables = []
        for name, type, mask in (("a", "uint64", ""), ("b", "string", "N-##")):
            table = self.db.create_table(
                name,
                [
                    Column("id", type, auto=True, mask=mask),
                    Column("n", type, True, mask=mask),
                    Column("up", type, True, mask=mask),
                    Column("v", "uint8"),
                ],
                ["id"],
                [ForeignKey("up_fkey", ("up",), name, ("id",), "set null")],
            )
            self.db.create_index(name, "by_n", ["n", "v"])
            self.db.create_index(name, "by_v", ["v"])
            tables.append(table)

        def masked(row):
            return {
                k: text(v) if k != "v" and v is not None else v for k, v in row.items()
            }

        def both(action):
            results = []
            for table, change in zip(tables, (lambda v: v, text)):
                try:
                    results.append(action(table, change))
                except (DuplicateKey, ForeignKeyViolation) as e:
                    results.append(type_of(e))
            return results

        def type_of(error):
            return error.__class__

        with settings(max_segments=2):
            for step in range(900):
                pick, id = rng.random(), rng.randrange(1, 150)
                n = rng.choice((None, rng.randrange(150)))
                up, v = (
                    rng.choice((None, None, rng.randrange(1, 150))),
                    rng.randrange(4),
                )
                row = {"n": n, "up": up, "v": v}
                if pick < 0.5:
                    if pick < 0.25:
                        row["id"] = id
                    method = "insert" if step % 2 else "upsert"

                    def write(table, change, row=row, method=method):
                        given = row if change(1) == 1 else masked(row)
                        return getattr(table, method)([given])

                    a, b = both(write)
                    if isinstance(a, list):
                        a = [(text(k),) for (k,) in a]
                elif pick < 0.7:
                    a, b = both(lambda t, f, id=id: t.delete([(f(id),)]))
                elif pick < 0.8:

                    def move(table, change, id=id, n=n):
                        new = None if n is None else change(n)
                        return table.update((change(id),), {"n": new})

                    a, b = both(move)
                else:
                    low, high = sorted((rng.randrange(150), rng.randrange(150)))
                    index = rng.choice((None, "by_n"))
                    reverse = rng.random() < 0.5
                    a, b = both(
                        lambda t, f, low=low, high=high, i=index, r=reverse: list(
                            t.scan(KeyRange((f(low),), (f(high),)), reverse=r, index=i)
                        )
                    )
                    a = list(map(masked, a))
                self.assertEqual(a, b)
                if step % 41 == 0:
                    self.db.flush()
                if step % 67 == 0:
                    self.reopen(sync=False)
                    tables = [self.db.table("a"), self.db.table("b")]
        for index in (None, "by_n", "by_v"):
            a, b = both(lambda t, f, i=index: list(t.scan(index=i)))
            self.assertEqual(list(map(masked, a)), b)
            self.assertGreater(len(a), 20)
        [first, second] = numbers(self.db)
        self.assertEqual(first["last_value"], second["last_value"])


class StorageTests(DatabaseTestCase):
    def test_matches_a_dict(self):
        rng = random.Random(1)
        columns = [Column("k", "int16"), Column("v", "string")]
        table = self.db.create_table("t", columns, ["k"])
        model = {}
        with (
            settings(block_bytes=200),
            settings(max_segments=3),
        ):
            for step in range(1500):
                k = rng.randrange(-150, 150)
                if rng.random() < 0.3:
                    self.assertEqual(table.delete([(k,)]), k in model)
                    model.pop(k, None)
                else:
                    table.upsert([{"k": k, "v": str(step)}])
                    model[k] = str(step)
                if step % 40 == 0:
                    self.db.flush()
                if step % 170 == 0:
                    table = self.reopen(sync=False).table("t")
                if step % 25 == 0:
                    low, high = sorted(rng.choices(range(-160, 160), k=2))
                    rows = table.scan(KeyRange((low,), (high,), True, False))
                    self.assertEqual(
                        [(r["k"], r["v"]) for r in rows],
                        sorted((k, v) for k, v in model.items() if low <= k < high),
                    )
                    row = table.get((k,))
                    self.assertEqual(row and row["v"], model.get(k))
        self.assertLessEqual(len(self.segments()), 3)
        self.assertGreaterEqual(table.estimated_rows(), len(model))

    def test_flushes_when_full(self):
        users = self.users(0)
        users = self.reopen(flush_bytes=1000).table("users")
        for i in range(100):
            users.insert([{"id": i, "name": "x"}])
        self.assertGreater(len(self.segments()), 0)
        self.assertEqual(len(self.files("wal")), 1)
        self.assertEqual([r["id"] for r in users.scan()], list(range(100)))

    def test_compaction_to_nothing(self):
        users = self.users()
        self.db.flush()
        users.delete([(1,), (2,), (3,)])
        with settings(max_segments=1):
            self.db.flush()
        self.assertEqual(self.segments(), [])
        self.assertEqual(list(self.reopen().table("users").scan()), [])

    def versions(self, table):
        return [segment.version for segment in table_tree(table).segments]

    def test_each_segment_has_one_schema_version(self):
        users = self.users()
        self.db.flush()
        users.insert([{"id": 4, "name": "u4", "email": "secret"}])
        self.db.alter_table(
            "users", DropColumn("email"), AddColumn(Column("n", "int8", default=7))
        )
        users.delete([(1,)])
        users.insert([{"id": 5, "name": "u5", "n": 1}])
        self.db.alter_table("users", RenameColumn("name", "title"))
        expected = [
            {"id": 2, "title": "u2", "n": 7},
            {"id": 3, "title": "u3", "n": 7},
            {"id": 4, "title": "u4", "n": 7},
            {"id": 5, "title": "u5", "n": 1},
        ]
        self.assertEqual(list(users.scan()), expected)
        self.db.flush()
        self.assertEqual(self.versions(users), [1, 3])
        self.assertEqual(list(users.scan()), expected)
        users = self.reopen().table("users")
        self.assertEqual(self.versions(users), [1, 3])
        self.assertEqual(list(users.scan()), expected)
        self.assertNotIn(b"secret", self.stored())
        with settings(max_segments=1):
            users.delete([(5,)])
            self.db.flush()
        self.assertEqual(self.versions(users), [3])
        self.assertEqual(list(users.scan()), expected[:3])

    def stored(self):
        return b"".join(p.read_bytes() for p in self.path.rglob("*.vst"))

    def test_merging_removes_dropped_columns(self):
        users = self.users()
        users.update((1,), {"email": "secret"})
        self.db.flush()
        self.db.alter_table("users", DropColumn("email"))
        users.update((2,), {"name": "new"})
        self.db.flush()
        self.assertIn(b"secret", self.stored())
        with settings(max_segments=1):
            users.update((2,), {"name": "newer"})
            self.db.flush()
        self.assertNotIn(b"secret", self.stored())
        self.assertEqual(self.row(users, 1), {"id": 1, "name": "u1"})

    def test_segment_versions_are_checked(self):
        self.users()
        self.db.flush()
        tree = table_tree(self.db.table("users"))
        [segment] = tree.segments
        rows = list(tree.scan())
        for version, error in ((2, ValueError), (0, ValueError)):
            with self.assertRaises(error):
                Segment.write(self.path / "x", segment.key_fields, version, rows, 200)
        (self.path / "x").unlink()
        rows = [(key, 2, value) for key, _, value in rows]
        self.db.close()
        Segment.write(segment.path, segment.key_fields, 2, rows, 200)
        with self.assertRaises(CorruptionError):
            Database.open(self.path)

    def test_unfinished_log_write_is_discarded(self):
        users = self.users()
        log = self.path / self.files("wal")[0]
        size = log.stat().st_size
        users.insert([{"id": 4, "name": "u4"}, {"id": 5, "name": "u5"}])
        self.db.close()
        complete = log.read_bytes()
        for end in range(size, len(complete)):
            for padding in (b"", bytes(50)):
                if padding and end != size:
                    continue
                with self.subTest(end=end, padding=padding):
                    log.write_bytes(complete[:end] + padding)
                    with Database.open(self.path) as db:
                        users = db.table("users")
                        self.assertEqual([r["id"] for r in users.scan()], [1, 2, 3])
                        users.insert([{"id": 6, "name": "u6"}])
                    with Database.open(self.path) as db:
                        self.assertEqual(self.row(db.table("users"), 6)["name"], "u6")

    def test_corruption_is_detected(self):
        users = self.users()
        log = self.path / self.files("wal")[0]
        users.insert([{"id": 4, "name": "u4"}])
        self.db.close()
        data = bytearray(log.read_bytes())
        data[10] ^= 1
        log.write_bytes(data)
        with self.assertRaises(CorruptionError):
            Database.open(self.path)
        data[10] ^= 1
        log.write_bytes(data)
        users = self.reopen().table("users")
        self.db.flush()
        segment = table_tree(users).segments[0].path
        data = bytearray(segment.read_bytes())
        data[10] ^= 1
        segment.write_bytes(data)
        with self.assertRaises(CorruptionError):
            users.get((1,))

    def test_interrupted_flush(self):
        users = self.users()
        self.db.flush()
        users.delete([(1,)])
        real = os.replace
        for replace_first in (False, True):
            with self.subTest(replace_first=replace_first):

                def fail(*args, replace_first=replace_first):
                    if replace_first:
                        real(*args)
                    raise OSError("disk")

                with (
                    faked(replace=fail),
                    self.assertRaises(OutcomeUnknown),
                ):
                    self.db.flush()
                with self.assertRaises(DatabaseError):
                    users.insert([{"id": 9, "name": "x"}])
                users = self.reopen().table("users")
                self.assertEqual([r["id"] for r in users.scan()], [2, 3])
                self.assertEqual(len(self.files("wal")), 1)

    def test_discarded_log_entries_do_not_reappear(self):
        self.db.create_table("t", [Column("id", "uint32")], ["id"])
        table = self.reopen(sync=False).table("t")
        start = self.log.stat().st_size
        table.insert([{"id": 1}])
        end = self.log.stat().st_size
        table.insert([{"id": 2}])
        log = self.log
        self.db.close()
        data = bytearray(log.read_bytes())
        data[end - 1] ^= 1
        log.write_bytes(data)
        self.db = Database.open(self.path)
        self.assertEqual(list(self.db.table("t").scan()), [])
        self.db.table("t").insert([{"id": 3}])
        self.assertGreater(end, start)
        self.assertEqual(self.log.stat().st_size, end)
        self.assertEqual(list(self.reopen().table("t").scan()), [{"id": 3}])

    def test_failed_write_does_not_reappear(self):
        users = self.users()
        with (
            faked(sync=mock.Mock(side_effect=OSError("disk"))),
            self.assertRaises(OutcomeUnknown),
        ):
            users.insert([{"id": 4, "name": "u4"}])
        self.assertIsNone(users.get((4,)))
        with self.assertRaises(DatabaseError):
            users.insert([{"id": 5, "name": "u5"}])
        self.assertIsNone(self.reopen().table("users").get((4,)))


class SyncTests(unittest.TestCase):
    def test_real_sync(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "a" / "b"
            with Database.create(path) as db:
                db.create_table("users", USERS, ["id"]).insert([{"id": 1, "name": "x"}])
                db.flush()
            with Database.open(path) as db:
                self.assertEqual(len(list(db.table("users").scan())), 1)


class TTLTests(DatabaseTestCase):
    def setUp(self):
        super().setUp()
        self.now = datetime(2026, 1, 1, tzinfo=UTC)

    def at(self, minutes):
        return datetime(2026, 1, 1, tzinfo=UTC) + timedelta(minutes=minutes)

    def sessions(self, *more, foreign_keys=(), name="sessions"):
        columns = [Column("id", "int32"), Column("seen", "timestamp"), *more]
        table = self.db.create_table(name, columns, ["id"], foreign_keys)
        self.db.create_index(name, "by_seen", ["seen", "id"])
        self.db.set_ttl(name, "seen", timedelta(minutes=10))
        return table

    def ids(self, name="sessions"):
        return [row["id"] for row in self.db.table(name).scan()]

    def test_rows_are_gone_when_their_time_has_passed(self):
        sessions = self.sessions(Column("note", "string", default="a word"))
        self.db.create_text_index("sessions", "words", ["note"])
        sessions.insert({"id": i, "seen": self.at(i)} for i in range(3))
        for now, expected in (
            (self.at(10) - timedelta(microseconds=1), [0, 1, 2]),
            (self.at(10), [1, 2]),
            (self.at(12), []),
        ):
            self.now = now
            self.assertEqual(self.ids(), expected)
            self.assertEqual(
                [r["id"] for r in sessions.scan(index="by_seen")], expected
            )
            found = sorted(r["id"] for r in sessions.search("words", "word"))
            self.assertEqual(found, expected)
            self.assertEqual(sessions.get((0,)) is None, 0 not in expected)
            self.reopen()
            sessions = self.db.table("sessions")
            self.assertEqual(self.ids(), expected)
            self.assertEqual(sessions.estimated_rows() >= len(expected), True)

    def test_rows_are_deleted_and_not_only_hidden(self):
        sessions = self.sessions(Column("name", "string"))
        self.db.create_index("sessions", "by_name", ["name"], unique=True)
        sessions.insert([{"id": 1, "seen": self.at(0), "name": "a"}])
        self.now = self.at(10)
        sessions.insert([{"id": 1, "seen": self.at(9), "name": "a"}])
        self.now = self.at(0)
        self.assertEqual(self.ids(), [1])
        self.now = self.at(19)
        self.db.tables()
        self.now = self.at(0)
        self.assertEqual(self.ids(), [])
        self.db.flush()
        self.assertEqual(sessions.estimated_rows(), 0)

    def test_definitions(self):
        columns = [
            Column("id", "int32"),
            Column("seen", "timestamp"),
            Column("maybe", "timestamp", nullable=True),
            Column("day", "date"),
            Column("later", "timestamp", nullable=True, computed="seen"),
        ]
        table = self.db.create_table("t", columns, ["id"])
        for column in ("maybe", "day", "later"):
            self.db.create_index("t", f"by_{column}", [column])
        self.db.create_index("t", "second", ["id", "seen"])
        hour = timedelta(hours=1)
        for error, message, column, after in (
            (ValueError, "index that starts with seen", "seen", hour),
            (ValueError, "cannot be null: maybe", "maybe", hour),
            (ValueError, "cannot be null: later", "later", hour),
            (ValueError, "needs a timestamp: day", "day", hour),
            (ValueError, "Unknown column: nope", "nope", hour),
            (ValueError, "out of range", "seen", -hour),
            (ValueError, "out of range", "seen", timedelta.max),
            (TypeError, "timedelta", "seen", cast(Any, 60)),
        ):
            with self.assertRaisesRegex(error, message):
                self.db.set_ttl("t", column, after)
        with self.assertRaises(ReadOnlyTable):
            self.db.set_ttl("catalog.tables", "id", hour)
        self.assertIsNone(table.ttl)
        self.db.create_index("t", "by_seen", ["seen"])
        self.db.set_ttl("t", "seen", hour)
        with self.assertRaisesRegex(ValueError, "TTL of t needs an index"):
            self.db.drop_index("t", "by_seen")
        with self.assertRaises(ValueError):
            self.db.alter_table("t", DropColumn("later"), DropColumn("seen"))
        self.db.create_index("t", "other", ["seen", "day"])
        self.db.drop_index("t", "by_seen")
        self.db.alter_table("t", RenameColumn("seen", "used"))
        self.reopen()
        self.assertEqual(self.db.table("t").ttl, TTL("used", hour))
        self.db.set_ttl("t", "used", timedelta(0))
        self.assertEqual(self.db.table("t").ttl, TTL("used", timedelta(0)))
        self.db.drop_ttl("t")
        self.db.drop_index("t", "other")
        self.reopen()
        self.assertIsNone(self.db.table("t").ttl)

    def test_a_table_is_created_with_indexes_and_a_ttl(self):
        self.users()
        columns = [
            Column("id", "int32"),
            Column("user", "uint32"),
            Column("seen", "timestamp"),
            Column("note", "string"),
        ]
        indexes = (
            Index("by_seen", ("seen",)),
            Index("by_user", ("user", "seen"), unique=True),
            Index("words", ("note",), text=True),
        )
        ttl = TTL("seen", timedelta(minutes=10))
        key = ForeignKey("of_user", ("user",), "users", ("id",))
        table = self.db.create_table("t", columns, ["id"], [key], indexes, ttl)
        self.assertEqual((table.indexes, table.ttl), (indexes, ttl))
        row = {"id": 1, "user": 1, "seen": self.at(0), "note": "a b"}
        table.insert([row])
        with self.assertRaises(DuplicateKey):
            table.insert([{**row, "id": 2}])
        self.db.flush()
        table = self.reopen().table("t")
        self.assertEqual((table.indexes, table.ttl), (indexes, ttl))
        self.assertEqual(list(table.scan(index="by_user")), [row])
        self.assertEqual(list(table.search("words", "b")), [row])
        self.now = self.at(10)
        self.assertEqual(self.ids("t"), [])
        for error, index, wanted in (
            (IndexExists, [*indexes, Index("words", ("user",))], None),
            (ValueError, [Index("user", ("id",))], None),
            (ValueError, [Index("x", ("nope",))], None),
            (ValueError, indexes[1:], ttl),
        ):
            with self.assertRaises(error):
                self.db.create_table("bad", columns, ["id"], (), index, wanted)
        self.assertEqual(self.db.tables(), ["t", "users"])
        with self.assertRaises(TypeError):
            Index("x", cast(Any, "seen"))
        with self.assertRaises(ValueError):
            Index("x", ("note",), unique=True, text=True)

    def test_the_primary_key_counts_as_an_index(self):
        columns = [Column("at", "timestamp"), Column("id", "int32")]
        events = self.db.create_table("events", columns, ["at", "id"])
        self.db.set_ttl("events", "at", timedelta(0))
        events.insert([{"at": self.at(1), "id": 1}, {"at": self.at(2), "id": 2}])
        self.now = self.at(1)
        self.assertEqual(self.ids("events"), [2])

    def test_a_ttl_longer_than_time_itself(self):
        self.sessions().insert([{"id": 1, "seen": self.at(-9)}])
        self.db.set_ttl("sessions", "seen", timedelta(days=1_000_000))
        self.assertEqual(self.ids(), [1])

    def test_foreign_keys_are_followed(self):
        users = self.sessions(name="users")
        users.insert({"id": i, "seen": self.at(i)} for i in range(4))
        for action, nullable in (("cascade", False), ("set null", True)):
            name = action.replace(" ", "_")
            self.db.create_table(
                name,
                [Column("id", "int32"), Column("user", "int32", nullable)],
                ["id"],
                [ForeignKey("of_user", ("user",), "users", ("id",), action)],
            ).insert({"id": i, "user": i} for i in range(4))
        self.now = self.at(11)
        self.assertEqual(self.ids("cascade"), [2, 3])
        found = [row["user"] for row in self.db.table("set_null").scan()]
        self.assertEqual(found, [None, None, 2, 3])

    def test_a_row_that_is_still_needed_stays(self):
        users = self.sessions(name="users")
        users.insert({"id": i, "seen": self.at(0)} for i in range(4))
        key = ForeignKey("of_user", ("user",), "users", ("id",))
        orders = self.sessions(
            Column("user", "int32"), foreign_keys=[key], name="orders"
        )
        orders.insert(
            [
                {"id": 1, "user": 1, "seen": self.at(0)},
                {"id": 2, "user": 2, "seen": self.at(5)},
                {"id": 3, "user": 3, "seen": self.at(500)},
            ]
        )
        self.now = self.at(10)
        with self.db.transaction():
            self.assertEqual((self.ids("users"), self.ids("orders")), ([2, 3], [2, 3]))
        self.now = self.at(15)
        self.assertEqual((self.ids("users"), self.ids("orders")), ([3], [3]))
        orders.delete([(3,)])
        self.assertEqual(self.ids("users"), [])

    def test_a_row_whose_children_cannot_change_stays(self):
        for i, (computed, nullable) in enumerate(
            (("of_user.id", False), ("coalesce(of_user.id, 9)", True))
        ):
            with self.subTest(computed):
                users = self.sessions(name=f"users{i}")
                self.now = self.at(0)
                users.insert({"id": id, "seen": self.at(0)} for id in range(4))
                kids = self.db.create_table(
                    f"kids{i}",
                    [
                        Column("id", "int32"),
                        Column("user", "int32", nullable=True),
                        Column("shown", "int32", nullable, computed=computed),
                    ],
                    ["id"],
                    [ForeignKey("of_user", ("user",), users.name, ("id",), "set null")],
                )
                self.db.create_index(kids.name, "by_shown", ["shown"], unique=True)
                kids.insert({"id": id, "user": id} for id in (1, 2))
                self.now = self.at(10)
                self.assertEqual(self.ids(users.name), [1, 2] if i == 0 else [2])
                kids.delete([(1,), (2,)])
                self.assertEqual(self.ids(users.name), [])

    def test_transactions(self):
        sessions = self.sessions()
        sessions.insert([{"id": 1, "seen": self.at(0)}, {"id": 2, "seen": self.at(5)}])
        with self.db.transaction():
            self.now = self.at(10)
            self.assertEqual(self.ids(), [1, 2])
            sessions.insert([{"id": 3, "seen": self.at(-99)}])
            self.assertEqual(self.ids(), [1, 2, 3])
        self.assertEqual(self.ids(), [2])
        self.now = self.at(15)
        with self.assertRaises(KeyError), self.db.transaction():
            sessions.insert([{"id": 4, "seen": self.at(15)}])
            raise KeyError
        self.now = self.at(0)
        self.assertEqual(self.ids(), [])

    def test_another_handle_sees_the_same_rows(self):
        self.sessions().insert([{"id": 1, "seen": self.at(0)}])
        with Database.open(self.path, clock=self.clock) as other:
            table = other.table("sessions")
            self.assertEqual(len(list(table.scan())), 1)
            self.now = self.at(10)
            self.assertEqual(self.ids(), [])
            self.now = self.at(0)
            self.assertEqual(len(list(table.scan())), 0)

    def test_computed_columns(self):
        plans = self.db.create_table(
            "plans", [Column("id", "int32"), Column("ends", "timestamp")], ["id"]
        )
        plans.insert({"id": i, "ends": self.at(i * 10)} for i in (1, 2))
        self.db.create_table(
            "users",
            [
                Column("id", "int32"),
                Column("plan", "int32"),
                Column("seen", "timestamp"),
                Column(
                    "ends",
                    "timestamp",
                    computed="case when seen > of_plan.ends then seen else of_plan.ends end",
                ),
            ],
            ["id"],
            [ForeignKey("of_plan", ("plan",), "plans", ("id",))],
        ).insert(
            [
                {"id": 1, "plan": 1, "seen": self.at(0)},
                {"id": 2, "plan": 2, "seen": self.at(0)},
                {"id": 3, "plan": 1, "seen": self.at(30)},
            ]
        )
        with self.assertRaisesRegex(ValueError, "needs an index"):
            self.db.set_ttl("users", "ends", timedelta(0))
        self.db.create_index("users", "by_ends", ["ends"])
        self.db.set_ttl("users", "ends", timedelta(0))
        self.now = self.at(10)
        self.assertEqual(self.ids("users"), [2, 3])
        plans.update((2,), {"ends": self.at(-5)})
        self.assertEqual(self.ids("users"), [3])
        self.now = self.at(30)
        self.assertEqual(self.ids("users"), [])

    def test_an_outdated_index_of_the_ttl(self):
        ends = Column(
            "ends", "timestamp", computed="case when lower(name) = 'a' then seen end"
        )
        columns = [Column("id", "int32"), Column("seen", "timestamp")]
        columns += [Column("name", "string"), ends]
        self.db.create_table("t", columns, ["id"]).insert(
            [{"id": 1, "seen": self.at(0), "name": "A"}]
        )
        self.db.create_index("t", "by_ends", ["ends"])
        self.db.set_ttl("t", "ends", timedelta(0))
        self.now = self.at(-1)
        with settings(unicode="99.0.0"):
            self.reopen()
            self.now = self.at(0)
            self.assertEqual(self.ids("t"), [1])
            self.db.create_index("t", "newer", ["ends"])
            self.db.drop_index("t", "by_ends")
            self.assertEqual(self.ids("t"), [])

    def test_an_index_with_ilike_depends_on_unicode(self):
        self.sessions(
            Column("name", "string"),
            Column("a", "bool", computed="name ilike 'a%'"),
            Column("b", "bool", computed="name like 'a%'"),
        )
        self.db.create_index("sessions", "by_a", ["a"])
        self.db.create_index("sessions", "by_b", ["b"])
        table = self.db.table("sessions")
        table.insert([{"id": 1, "seen": self.at(0), "name": "Ann"}])
        self.assertEqual(len(list(table.scan(KeyRange.prefix(True), index="by_a"))), 1)
        self.assertEqual(len(list(table.scan(KeyRange.prefix(True), index="by_b"))), 0)
        with settings(unicode="99.0.0"):
            self.reopen()
            table = self.db.table("sessions")
            with self.assertRaises(IndexOutdated):
                list(table.scan(index="by_a"))
            self.assertEqual(len(list(table.scan(index="by_b"))), 1)

    def test_an_outdated_index_does_not_block_the_database(self):
        self.sessions(
            Column("name", "string"), Column("low", "string", computed="lower(name)")
        )
        self.db.create_index("sessions", "by_low", ["low"])
        self.db.table("sessions").insert([{"id": 1, "seen": self.at(0), "name": "A"}])
        with settings(unicode="99.0.0"):
            self.reopen()
            self.now = self.at(10)
            self.assertEqual(self.ids(), [1])
            self.db.drop_index("sessions", "by_low")
            self.assertEqual(self.ids(), [])

    def test_matches_a_model(self):
        rng = random.Random(8)
        sessions = self.sessions(Column("up", "int32", True))
        key = ForeignKey("of_up", ("up",), "sessions", ("id",), "cascade")
        self.db.add_foreign_key("sessions", key)
        model: dict[int, tuple[int, int | None]] = {}
        minute, expired = 0, 0

        def expire():
            gone = {i for i, (seen, _) in model.items() if seen + 10 <= minute}
            while more := {i for i, (_, up) in model.items() if up in gone} - gone:
                gone |= more
            for i in gone:
                del model[i]
            return len(gone)

        with settings(max_segments=3):
            for step in range(1200):
                minute += rng.randrange(3)
                self.now = self.at(minute)
                expired += expire()
                id, seen = rng.randrange(40), minute + rng.randrange(-12, 25)
                up = rng.choice([None, *model])
                if up is not None and up != id:
                    sessions.upsert([{"id": id, "seen": self.at(seen), "up": up}])
                else:
                    up = None
                    sessions.upsert([{"id": id, "seen": self.at(seen)}])
                model[id] = seen, up
                if step % 40 == 0:
                    self.db.flush()
                    expire()
                if step % 170 == 0:
                    sessions = self.reopen(sync=False).table("sessions")
                    expire()
                expired += expire()
                found = {
                    r["id"]: (r["seen"], r["up"])
                    for r in sessions.scan(index=rng.choice((None, "by_seen")))
                }
                expected = {i: (self.at(s), up) for i, (s, up) in model.items()}
                self.assertEqual(found, expected)
        self.assertGreater(expired, 300)


if __name__ == "__main__":
    unittest.main()
