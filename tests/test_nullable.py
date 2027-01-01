import random
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any, cast

from torva_db import (
    TTL,
    AddColumn,
    Column,
    Database,
    ForeignKey,
    Index,
    KeyRange,
    RenameColumn,
    SetNullable,
    connect,
)
from torva_db.dbapi import Error, ProgrammingError
from torva_db.errors import DuplicateKey, ForeignKeyViolation

from .disk import unsynced


class NullableTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.enterContext(unsynced())
        self.path = Path(directory.name) / "db"
        self.db = Database.create(self.path)
        self.addCleanup(lambda: self.db.close())

    def reopen(self):
        self.db.close()
        self.db = Database.open(self.path)

    def items(self, **options):
        return self.db.create_table(
            "Items",
            [
                Column("id", "int32"),
                Column("a", "string", nullable=True),
                Column("b", "int32"),
            ],
            ["id"],
            **options,
        )

    def nullable(self, name, table="Items"):
        return {f.name: f.nullable for f in self.db.table(table).schema.fields}[name]

    def test_an_empty_table(self):
        items = self.items(indexes=[Index("by_a", ("a",), unique=True)])
        for nullable in (False, True, True, False, False):
            self.db.alter_table("Items", SetNullable("a", nullable))
            self.assertEqual(self.nullable("a"), nullable)
        with self.assertRaisesRegex(ValueError, "a cannot be null"):
            items.insert([{"id": 1, "a": None, "b": 1}])
        with self.assertRaisesRegex(ValueError, "Missing value for column: a"):
            items.insert([{"id": 1, "b": 1}])

    def test_a_null_is_refused(self):
        items = self.items(indexes=[Index("by_a", ("a",))])
        items.insert([{"id": 1, "a": "x", "b": 1}, {"id": 2, "a": None, "b": 2}])
        before = items.schema
        for flush in (False, True):
            message = r"^a cannot be null, but it is in row \(2,\)$"
            with self.assertRaisesRegex(ValueError, message):
                self.db.alter_table("Items", SetNullable("a", False))
            self.assertEqual(items.schema, before)
            self.assertEqual([r["id"] for r in items.scan(index="by_a")], [2, 1])
            items.insert([{"id": 3 + flush, "b": 1}])
            items.delete([(3 + flush,)])
            if flush:
                self.reopen()
                items = self.db.table("Items")
            else:
                self.db.flush()
        items.update((2,), {"a": "w"})
        self.db.alter_table("Items", SetNullable("a", False))
        self.assertEqual([r["id"] for r in items.scan(index="by_a")], [2, 1])

    def test_a_null_in_a_column_with_a_default(self):
        self.items()
        column = Column("c", "int8", nullable=True, default=5)
        self.db.table("Items").insert([{"id": 1, "b": 1}])
        self.db.alter_table("Items", AddColumn(column))
        self.db.alter_table("Items", SetNullable("c", False))
        self.assertEqual(self.db.table("Items").get((1,), ["c"]), {"c": 5})
        self.db.alter_table("Items", SetNullable("c", True))
        self.db.table("Items").insert([{"id": 2, "b": 1, "c": None}])
        with self.assertRaisesRegex(ValueError, r"c cannot be null.*\(2,\)"):
            self.db.alter_table("Items", SetNullable("c", False))

    def test_a_column_added_without_values(self):
        items = self.items()
        items.insert([{"id": 1, "b": 1}])
        added = AddColumn(Column("c", "string", nullable=True))
        with self.assertRaisesRegex(ValueError, r"c cannot be null.*\(1,\)"):
            self.db.alter_table("Items", added, SetNullable("c", False))
        self.db.alter_table("Items", added)
        with self.assertRaisesRegex(ValueError, r"c cannot be null.*\(1,\)"):
            self.db.alter_table("Items", SetNullable("c", False))
        items.update((1,), {"c": "x"})
        self.db.alter_table("Items", RenameColumn("c", "d"), SetNullable("d", False))
        for _ in range(2):
            row = self.db.table("Items").get((1,))
            self.assertEqual(row, {"id": 1, "a": None, "b": 1, "d": "x"})
            self.db.flush()
            self.reopen()

    def test_old_rows_are_read_in_both_directions(self):
        items = self.items(indexes=[Index("by_ab", ("b", "a"))])
        expected = []
        for i in range(12):
            row = {"id": i, "a": f"v{i}", "b": -i}
            items.insert([row])
            expected.append(row)
            if i % 3 == 0:
                self.db.flush()
            self.db.alter_table("Items", SetNullable("a", i % 2 == 1))
            for reopened in (False, True):
                with self.subTest(i=i, reopened=reopened):
                    self.assertEqual(list(items.scan()), expected)
                    found = list(items.scan(index="by_ab"))
                    self.assertEqual(found, expected[::-1])
                    found = items.scan(KeyRange.prefix(-i, f"v{i}"), index="by_ab")
                    self.assertEqual(list(found), [row])
                self.reopen()
                items = self.db.table("Items")

    def test_indexes_that_do_not_use_the_column_are_kept(self):
        self.items(
            indexes=[
                Index("by_a", ("a",)),
                Index("by_b", ("b",)),
                Index("words", ("a",), text=True),
            ]
        )
        items = self.db.table("Items")
        items.insert([{"id": 1, "a": "red fox", "b": 1}])

        def ids():
            return {r["name"]: r["id"] for r in self.db.table("catalog.indexes").scan()}

        before = ids()
        self.db.alter_table("Items", SetNullable("a", True))
        self.assertEqual(ids(), before)
        self.db.alter_table("Items", SetNullable("a", False))
        after = ids()
        self.assertNotEqual(after.pop("by_a"), before.pop("by_a"))
        self.assertEqual(after, before)
        self.assertEqual([r["id"] for r in items.search("words", "fox")], [1])
        self.db.flush()
        self.reopen()
        files = [p.name for p in self.path.glob("public/*.vst")]
        self.assertEqual(len(files), 4, files)

    def test_unique_stays_unique(self):
        items = self.items(indexes=[Index("by_a", ("a",), unique=True)])
        items.insert([{"id": 1, "a": "x", "b": 1}])
        for nullable in (False, True):
            self.db.alter_table("Items", SetNullable("a", nullable))
            with self.assertRaises(DuplicateKey):
                items.insert([{"id": 2, "a": "x", "b": 1}])
        items.insert([{"id": 2, "b": 1}, {"id": 3, "b": 1}])

    def test_a_foreign_key(self):
        for on_delete in ("restrict", "cascade"):
            with self.subTest(on_delete=on_delete):
                self.db.create_table("p", [Column("id", "int32")], ["id"])
                key = ForeignKey("up", ("p_id",), "p", ("id",), on_delete)
                columns = [Column("id", "int32"), Column("p_id", "int32", True)]
                c = self.db.create_table("c", columns, ["id"], [key])
                self.db.table("p").insert([{"id": 1}, {"id": 2}])
                c.insert([{"id": 1, "p_id": 1}])
                for nullable in (False, True, False):
                    self.db.alter_table("c", SetNullable("p_id", nullable))
                    with self.assertRaises(ForeignKeyViolation):
                        c.insert([{"id": 5, "p_id": 9}])
                    children = self.db.table("p").children({"id": 1}, "c", "up")
                    self.assertEqual([r["id"] for r in children], [1])
                if on_delete == "restrict":
                    with self.assertRaises(ForeignKeyViolation):
                        self.db.table("p").delete([(1,)])
                else:
                    self.db.table("p").delete([(1,)])
                    self.assertEqual(list(c.scan()), [])
                self.db.drop_table("c")
                self.db.drop_table("p")

    def test_refusals(self):
        self.db.create_table("p", [Column("id", "int32")], ["id"])
        self.db.create_table(
            "t",
            [
                Column("id", "int32", auto=True),
                Column("p_id", "int32", nullable=True),
                Column("at", "timestamp"),
            ],
            ["id"],
            [ForeignKey("up", ("p_id",), "p", ("id",), "set null")],
            [Index("by_at", ("at",))],
            TTL("at", timedelta(days=1)),
        )
        self.db.create_table("n", [Column("id", "int32"), Column("s", "int8")], ["id"])
        for table, name, nullable, message in (
            ("t", "id", True, "auto column cannot be nullable"),
            ("n", "id", True, "Primary-key fields"),
            ("t", "p_id", False, "up requires nullable columns for set null"),
            ("t", "at", True, "needs a column that cannot be null"),
            ("t", "nope", True, "Unknown column: nope"),
        ):
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, message):
                self.db.alter_table(table, SetNullable(name, nullable))
        for value in (None, 1, "no"):
            with self.assertRaises(TypeError):
                SetNullable("a", cast(Any, value))
        self.db.table("t").insert([{"at": datetime.now(UTC)}])

    def test_a_computed_column(self):
        self.items()
        double = Column("double", "int64", nullable=True, computed="length(a) * 2")
        self.db.alter_table("Items", AddColumn(double))
        self.db.create_index("Items", "by_double", ["double"])
        items = self.db.table("Items")
        items.insert([{"id": 1, "a": "xy", "b": 1}, {"id": 2, "b": 1}])
        with self.assertRaisesRegex(ValueError, "Cannot compute Items.double"):
            self.db.alter_table("Items", SetNullable("double", False))
        items.delete([(2,)])
        self.db.alter_table("Items", SetNullable("double", False))
        found = list(items.scan(KeyRange.prefix(4), ["id"], index="by_double"))
        self.assertEqual(found, [{"id": 1}])
        with self.assertRaisesRegex(ValueError, "Cannot compute Items.double"):
            items.insert([{"id": 2, "b": 1}])

    def test_transactions(self):
        self.db.create_table("p", [Column("id", "int32")], ["id"])
        items = self.items(indexes=[Index("by_a", ("a",))])
        items.insert([{"id": 1, "a": "x", "b": 1}])

        def change():
            self.db.table("p").insert([{"id": 7}])
            items.insert([{"id": 2, "a": "y", "b": 1}])
            self.db.alter_table("Items", AddColumn(Column("p_id", "int32", True)))
            items.update_many([((1,), {"p_id": 7}), ((2,), {"p_id": 7})])
            self.db.alter_table(
                "Items", SetNullable("p_id", False), SetNullable("a", False)
            )
            key = ForeignKey("up", ("p_id",), "p", ("id",))
            self.db.add_foreign_key("Items", key)
            items.insert([{"id": 3, "a": "z", "b": 1, "p_id": 7}])

        before = list(items.scan())

        def check_undone():
            self.assertEqual(list(items.scan()), before)
            self.assertEqual(list(items.scan(index="by_a")), before)
            self.assertTrue(self.nullable("a"))

        with self.assertRaises(ZeroDivisionError), self.db.transaction():
            change()
            raise ZeroDivisionError
        check_undone()
        with self.db.transaction():
            with self.assertRaises(ZeroDivisionError), self.db.savepoint():
                change()
                raise ZeroDivisionError
            check_undone()
        with self.db.transaction():
            change()
        for _ in range(2):
            items = self.db.table("Items")
            self.assertEqual([r["p_id"] for r in items.scan(index="by_a")], [7] * 3)
            self.assertFalse(self.nullable("a") or self.nullable("p_id"))
            with self.assertRaises(ForeignKeyViolation):
                self.db.table("p").delete([(7,)])
            self.db.flush()
            self.reopen()

    def test_another_open_database(self):
        items = self.items(indexes=[Index("by_a", ("a",))])
        items.insert([{"id": 1, "a": "x", "b": 1}])
        with Database.open(self.path) as other:
            theirs = other.table("Items")
            for nullable in (False, True, False):
                self.db.alter_table("Items", SetNullable("a", nullable))
                self.assertEqual([r["id"] for r in theirs.scan(index="by_a")], [1])
            with self.assertRaisesRegex(ValueError, "cannot be null"):
                theirs.insert([{"id": 2, "a": None, "b": 1}])

    def test_sql(self):
        with connect(self.path, autocommit=True) as connection:
            run = connection.execute
            run("create table t (id int primary key, a text, b int not null)")
            run("insert into t values (1, 'x', 1), (2, null, 1)")
            with self.assertRaisesRegex(Error, "a cannot be null"):
                run("alter table t alter column a set not null")
            run("update t set a = 'y' where a is null")
            run("alter table t alter column a set not null, alter b drop not null")
            with self.assertRaisesRegex(Error, "a cannot be null"):
                run("insert into t values (3, null, 1)")
            run("insert into t values (3, 'z', null)")
            self.assertEqual(run("select id from t where b is null").fetchall(), [(3,)])
            for sql in (
                "alter table t alter a not null",
                "alter table t alter a set null",
                "alter table t alter a drop",
                "alter table t alter nope set not null",
            ):
                with self.subTest(sql=sql), self.assertRaises(ProgrammingError):
                    run(sql)

    def test_matches_a_model(self):
        rng = random.Random(5)
        items = self.items(
            indexes=[
                Index("by_a", ("a",)),
                Index("by_ba", ("b", "a")),
                Index("words", ("a",), text=True),
            ]
        )
        model: dict[int, dict] = {}
        nullable, outcomes = True, {True: 0, False: 0}
        for step in range(1500):
            choice = rng.random()
            i = rng.randrange(12)
            a = None if nullable and rng.random() < 0.1 else rng.choice("xyz")
            row = {"id": i, "a": a, "b": rng.randrange(3)}
            if choice < 0.45:
                items.upsert([row])
                model[i] = row
            elif choice < 0.65:
                items.delete([(i,)])
                model.pop(i, None)
            elif choice < 0.9:
                wanted = not nullable
                valid = wanted or all(r["a"] is not None for r in model.values())
                try:
                    self.db.alter_table("Items", SetNullable("a", wanted))
                except ValueError:
                    self.assertFalse(valid)
                else:
                    self.assertTrue(valid)
                    nullable = wanted
                outcomes[valid] += 1
            elif choice < 0.95:
                self.db.flush()
            else:
                self.reopen()
                items = self.db.table("Items")
            expected = [model[k] for k in sorted(model)]
            self.assertEqual(list(items.scan()), expected, step)
            for index, columns in (("by_a", ("a",)), ("by_ba", ("b", "a"))):
                found = list(items.scan(index=index))
                ordered = sorted(
                    expected, key=lambda r: [(r[c] is not None, r[c]) for c in columns]
                )
                self.assertEqual(found, ordered, step)
            found = {r["id"] for r in items.search("words", "x")}
            self.assertEqual(found, {k for k, r in model.items() if r["a"] == "x"})
        self.assertGreater(min(outcomes.values()), 50)


if __name__ == "__main__":
    unittest.main()
