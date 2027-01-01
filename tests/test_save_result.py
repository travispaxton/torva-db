import random
import tempfile
import unittest
from pathlib import Path
from textwrap import dedent, indent
from typing import Any, cast

from torva_db import Column, Database, ForeignKey, Index, KeyRange, RowError, SaveResult
from torva_db.compiler import compile_source
from torva_db.errors import (
    DatabaseError,
    IndexOutdated,
    ReadOnlyTable,
    TooManyRetries,
    TriggerRejected,
)

from .engine import failing, watched

ITEMS = [
    Column("id", "int32", auto=True),
    Column("name", "string"),
    Column("n", "int8", default=0),
]
LOG = [Column("id", "int32", auto=True), Column("line", "string")]
CHECK = """class Check(BeforeInsert[Item], BeforeUpdate[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            self.check(item)

    def before_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            self.check(change.new)

    def check(self, item: Item) -> None:
        if item.name == "bad":
            item.add_error("bad name")
        if item.n < 0:
            item.add_error("below zero")
        if item.name == "big":
            item.n = 100
"""
WRITE = """class Write(AfterInsert[Item], AfterUpdate[Item], AfterDelete[Item]):
    def after_insert(self, new: list[Item]) -> None:
        self.write(new, "late", "too late")

    def after_update(self, changes: list[Change[Item]]) -> None:
        new: list[Item] = []
        for change in changes:
            new.append(change.new)
        self.write(new, "late", "too late")

    def after_delete(self, old: list[Item]) -> None:
        self.write(old, "kept", "cannot go")

    def write(self, items: list[Item], refused: str, message: str) -> None:
        log: list[Log] = []
        for item in items:
            log.append(Log(line=text(item.name)))
            if item.name == refused:
                item.add_error(message)
        Database.insert(log)


def text(value: str | None) -> str:
    if value is None:
        return ""
    return value
"""
KEEP = """class Keep(BeforeDelete[Item], BeforeUpdate[Item]):
    def before_delete(self, old: list[Item]) -> None:
        for item in old:
            if item.name == "kept":
                item.add_error("cannot go")

    def before_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            if change.new.name == "kept":
                change.new.add_error("cannot change")
"""


def inserting(name, body, timing="Before"):
    return f"""class {name}({timing}Insert[Item]):
    def {timing.lower()}_insert(self, new: list[Item]) -> None:
{indent(dedent(body).strip(), " " * 8)}
"""


class SaveResultTestCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name)
        self.db = Database.create(self.path / "db", sync=False)
        self.addCleanup(lambda: self.db.close())

    def reopen(self):
        self.db.close()
        self.db = Database.open(self.path / "db", sync=False)

    def trigger(self, table, source, events, timing="before", targets=()):
        made = compile_source(source, self.db.table(table).trigger_wit(targets))
        self.assertEqual(made.timing, timing)
        name = source.split("(")[0].removeprefix("class ").lower()
        self.db.create_trigger(table, name, made.wasm, events, timing)

    def items(self, name="items", **options):
        return self.db.create_table(name, ITEMS, ["id"], **options)

    def logging(self, name="items", events=("insert", "update", "delete")):
        self.db.create_table("log", LOG, ["id"])
        self.trigger(name, WRITE, events, "after", ["log"])

    def lines(self):
        return [row["line"] for row in self.db.table("log").scan()]

    def rows(self, table, *columns):
        rows = self.db.table(table).scan(None, columns or None)
        return [tuple(row.values()) for row in rows]

    def check(self, results, *expected):
        found = [r.key if r.success else [e.message for e in r.errors] for r in results]
        self.assertEqual(found, list(expected))
        for result in results:
            self.assertIsInstance(result, SaveResult)
            self.assertEqual(result.success, result.key is not None)


class InsertTests(SaveResultTestCase):
    def test_good_rows_are_saved(self):
        items = self.items()
        rows = [
            {"name": "a"},
            {"name": None},
            {"name": "b", "n": 999},
            {"name": "c"},
            {"nope": 1},
            5,
            {"id": "x", "name": "d"},
            {"id": 9, "name": "e"},
            {"name": "f"},
        ]
        results = cast(Any, items).insert(iter(rows), all_or_none=False)
        saved = [r.key[0] for r in results if r.key is not None]
        self.assertEqual([r.success for r in results], [1, 0, 0, 1, 0, 0, 0, 1, 1])
        self.assertEqual(saved[2:], [9, 10])
        self.assertEqual(self.rows("items", "name"), [(n,) for n in "acef"])
        for i, message in (
            (1, "name cannot be null"),
            (2, "n is out of range for int8"),
            (4, "Missing value for column: name"),
            (5, "A row must be a mapping"),
            (6, "id requires an integer"),
        ):
            [error] = results[i].errors
            self.assertIn(message, error.message)
            self.assertIsNone(error.key)
        self.reopen()
        self.assertEqual(self.rows("items", "name"), [(n,) for n in "acef"])
        [(id,)] = self.db.table("items").insert([{"name": "g"}])
        self.assertEqual(id, 11)

    def test_all_or_none_is_the_default(self):
        items = self.items()
        options: dict[str, Any]
        for options in ({}, {"all_or_none": True}):
            with self.assertRaises(ValueError):
                items.insert([{"name": "a"}, {"name": None}], **options)
            with self.assertRaises(ValueError):
                items.upsert([{"name": "a"}, {"name": None}], **options)
            self.assertEqual(self.rows("items"), [])
        self.assertEqual(items.insert([{"id": 1, "name": "a"}]), [(1,)])
        change = [((1,), {"name": None})]
        with self.assertRaises(ValueError):
            items.update_many(change)
        self.assertEqual(items.update_many([((1,), {"n": 1}), ((2,), {"n": 1})]), 1)
        self.assertEqual(items.delete([(1,), (1,), (2,)]), 1)

    def test_nothing_or_nothing_good(self):
        items = self.items()
        for save in (items.insert, items.upsert, items.update_many, items.delete):
            self.assertEqual(save([], all_or_none=False), [])
        size = self.db._engine.inspect().log_path.stat().st_size
        results = items.insert([{"id": 1, "name": None}] * 2, all_or_none=False)
        self.check(results, *[["name cannot be null"]] * 2)
        self.assertEqual(self.db._engine.inspect().log_path.stat().st_size, size)

    def test_duplicates(self):
        items = self.items(indexes=[Index("by_name", ("name",), unique=True)])
        items.insert([{"id": 1, "name": "a"}])
        rows = [
            {"id": 1, "name": "x"},
            {"id": 2, "name": "b"},
            {"id": 2, "name": "c"},
            {"id": 3, "name": "b"},
            {"id": 4, "name": "a"},
            {"id": 5, "name": "c"},
        ]
        results = items.insert(rows, all_or_none=False)
        same_key, same_name = "DuplicateKey: items: ({},)", "DuplicateKey: by_name: "
        self.check(
            results,
            [same_key.format(1)],
            (2,),
            [same_key.format(2)],
            [same_name + "('b',)"],
            [same_name + "('a',)"],
            (5,),
        )
        self.assertEqual(self.rows("items", "name"), [("a",), ("b",), ("c",)])

    def test_a_duplicate_of_a_refused_row_stays_refused(self):
        name = Index("by_name", ("name",), unique=True)
        self.db.create_table("p", [Column("m", "int8")], ["m"]).insert([{"m": 1}])
        key = ForeignKey("up", ("n",), "p", ("m",))
        items = self.items(foreign_keys=[key], indexes=[name])
        rows = [
            {"id": 1, "name": "a", "n": 9},
            {"id": 1, "name": "b", "n": 1},
            {"id": 2, "name": "c", "n": 9},
            {"id": 3, "name": "c", "n": 1},
            {"id": 4, "name": "c", "n": 1},
        ]
        missing = "ForeignKeyViolation: items.up refers to a missing row: p (9,)"
        self.check(
            items.insert(rows, all_or_none=False),
            [missing],
            ["DuplicateKey: items: (1,)"],
            [missing],
            (3,),
            ["DuplicateKey: by_name: ('c',)"],
        )

    def test_a_duplicate_of_a_duplicate_stays_refused(self):
        items = self.items(indexes=[Index("by_name", ("name",), unique=True)])
        pairs = ((1, "a"), (2, "a"), (2, "b"), (3, "b"), (3, "c"))
        rows = [{"id": id, "name": name} for id, name in pairs]
        results = items.insert(rows, all_or_none=False)
        same_name = "DuplicateKey: by_name: ('a',)"
        same_key = "DuplicateKey: items: ({},)"
        refused = [[same_name], [same_key.format(2)], (3,), [same_key.format(3)]]
        self.check(results, (1,), *refused)

    def test_duplicates_in_two_indexes(self):
        indexes = [Index(f"by_{c}", (c,), unique=True) for c in ("name", "n")]
        items = self.items(indexes=indexes)
        pairs = (("a", 1), ("a", 2), ("b", 2))
        rows = [{"id": i, "name": name, "n": n} for i, (name, n) in enumerate(pairs)]
        results = items.insert(rows, all_or_none=False)
        same_name, same_n = "DuplicateKey: by_name: ('a',)", "DuplicateKey: by_n: (2,)"
        self.check(results, (0,), [same_name], [same_n])

    def test_rows_that_refer_to_each_other(self):
        columns = [Column("id", "int32"), Column("up", "int32", nullable=True)]
        key = ForeignKey("parent", ("up",), "t", ("id",))
        tree = self.db.create_table("t", columns, ["id"], [key])
        ups = {1: 2, 2: None, 3: 4, 4: 5, 5: 99, 6: 6, 7: 1}
        rows = [{"id": id, "up": up} for id, up in ups.items()]
        results = tree.insert(rows, all_or_none=False)
        missing = "ForeignKeyViolation: t.parent refers to a missing row: t ({},)"
        failed = [[missing.format(i)] for i in (4, 5, 99)]
        self.check(results, (1,), (2,), *failed, (6,), (7,))

    def test_a_refused_row_is_not_tried_again(self):
        columns = [
            Column("id", "int32"),
            Column("email", "string"),
            Column("boss", "int32", nullable=True),
        ]
        key = ForeignKey("boss_key", ("boss",), "staff", ("id",))
        index = Index("by_email", ("email",), unique=True)
        staff = self.db.create_table("staff", columns, ["id"], [key], [index])
        given = ((1, "a", 3), (2, "a", None), (3, "c", 2), (4, "d", None))
        rows = [{"id": id, "email": e, "boss": boss} for id, e, boss in given]
        missing = "ForeignKeyViolation: staff.boss_key refers to a missing row: "
        self.check(
            staff.insert(rows, all_or_none=False),
            [missing + "staff (3,)"],
            ["DuplicateKey: by_email: ('a',)"],
            [missing + "staff (2,)"],
            (4,),
        )
        self.check(staff.insert(rows[1:3], all_or_none=False), (2,), (3,))

    def test_computed_columns(self):
        half = Column("part", "int32", computed="100 / n")
        table = self.db.create_table("t", [*ITEMS, half], ["id"])
        rows = [{"id": i, "name": "", "n": i % 2} for i in range(4)]
        results = table.insert(rows, all_or_none=False)
        self.assertEqual([r.success for r in results], [False, True, False, True])
        self.assertIn("Cannot compute t.part", results[0].errors[0].message)

    def test_masked_keys(self):
        columns = [Column("id", "string", auto=True, mask="N-##"), ITEMS[1]]
        table = self.db.create_table("t", columns, ["id"])
        rows = [{"name": "a"}, {"id": "x", "name": "b"}, {"id": "N-07", "name": "c"}]
        results = table.insert(rows, all_or_none=False)
        self.assertEqual([r.key for r in results], [("N-01",), None, ("N-07",)])

    def test_failures_of_the_whole_call_are_raised(self):
        with self.assertRaises(ReadOnlyTable):
            self.db.table("catalog.tables").insert([{}], all_or_none=False)
        items = self.items(indexes=[Index("by_name", ("name",))])
        with self.assertRaises(TypeError):
            cast(Any, items).insert(5, all_or_none=False)
        outdated = failing("index", IndexOutdated())
        with outdated, self.assertRaises(IndexOutdated):
            items.insert([{"name": "a"}], all_or_none=False)
        self.assertEqual(self.rows("items"), [])
        self.db.close()
        with self.assertRaises(DatabaseError):
            items.insert([{"name": "a"}], all_or_none=False)

    def test_transactions(self):
        items = self.items()
        self.logging()
        rows = [{"name": "a"}, {"name": "late"}, {"name": "b"}]
        with self.db.transaction():
            items.insert([{"name": "first"}])
            results = items.insert(rows, all_or_none=False)
            self.assertEqual([r.success for r in results], [True, False, True])
            with self.assertRaises(KeyError), self.db.savepoint():
                items.insert(rows, all_or_none=False)
                raise KeyError
            items.insert([{"name": "last"}])
        expected = ["first", "a", "b", "last"]
        for _ in range(2):
            self.assertEqual(self.rows("items", "name"), [(n,) for n in expected])
            self.assertEqual(self.lines(), expected)
            self.reopen()
        items = self.db.table("items")
        with self.assertRaises(KeyError), self.db.transaction():
            items.insert(rows, all_or_none=False)
            raise KeyError
        self.assertEqual(self.lines(), expected)


class TriggerTests(SaveResultTestCase):
    def test_errors_before_and_after(self):
        items = self.items()
        self.trigger("items", CHECK, ["insert", "update"])
        self.logging()
        names = ["a", "bad", "late", "big", "bad", "b"]
        rows = [{"name": name, "n": -(i == 4)} for i, name in enumerate(names)]
        with watched() as run:
            results = items.insert(rows, all_or_none=False)
        self.check(
            results,
            (1,),
            ["bad name"],
            ["too late"],
            (4,),
            ["bad name", "below zero"],
            (6,),
        )
        self.assertEqual(results[1].errors, (RowError("bad name", (2,)),))
        self.assertEqual(results[2].errors, (RowError("too late", (3,)),))
        sizes = [changes for _, _, changes in run]
        self.assertEqual(sizes, [6, 4, 4, 3, 3])
        self.assertEqual(self.rows("items", "id", "n"), [(1, 0), (4, 100), (6, 0)])
        self.assertEqual(self.lines(), ["a", "big", "b"])
        changes = [((i,), {"name": n}) for i, n in ((6, "late"), (1, "c"), (4, "bad"))]
        results = items.update_many(changes, all_or_none=False)
        self.check(results, ["too late"], (1,), ["bad name"])
        self.assertEqual(self.lines(), ["a", "big", "b", "c"])

    def test_a_trigger_that_names_no_row_refuses_every_row_left(self):
        source = inserting(
            "Limit",
            """
            log: list[Log] = []
            for item in new:
                if item.name == "late":
                    item.add_error("too late")
                if item.name == "full":
                    log.append(Log(id=0, line=""))
            Database.insert(log)
            """,
            "After",
        )
        items = self.items()
        self.db.create_table("log", LOG, ["id"]).insert([{"id": 0, "line": "x"}])
        self.trigger("items", source, ["insert"], "after", ["log"])
        rows = [{"name": "a"}, {"name": None}, {"name": "late"}, {"name": "full"}]
        results = items.insert(rows, all_or_none=False)
        self.assertEqual([len(r.errors) for r in results], [1, 1, 2, 1])
        self.assertIn("log: (0,)", results[0].errors[0].message)
        self.assertEqual(results[2].errors[0].message, "too late")
        self.assertEqual(results[1].errors[0].message, "name cannot be null")
        self.assertEqual((self.rows("items"), self.lines()), ([], ["x"]))

    def one_at_a_time(self, extra=""):
        body = """
        found = False
        for item in new:
            if item.name == "late":
                if not found:
                    item.add_error("too late")
                found = True
        """
        source = inserting("First", body, "After") + extra
        self.trigger("items", source, ["insert"], "after")

    def test_three_attempts(self):
        items = self.items()
        self.one_at_a_time()
        rows = [{"id": i, "name": n} for i, n in enumerate(["late", "a", "late"])]
        late = ["too late"]
        with watched() as run:
            self.check(items.insert(rows, all_or_none=False), late, (1,), late)
        self.assertEqual([changes for _, _, changes in run], [3, 2, 1])
        rows = [{"id": i, "name": n} for i, n in enumerate(["late", "b"] * 3, 10)]
        refused = self.assertRaisesRegex(TooManyRetries, "refused on attempt 3")
        with watched() as run, refused:
            items.insert(rows, all_or_none=False)
        self.assertEqual([changes for _, _, changes in run], [6, 5, 4])
        self.assertEqual(self.rows("items", "id"), [(1,)])
        with self.db.transaction():
            items.insert([{"id": 2, "name": "c"}])
            with self.assertRaises(TooManyRetries):
                items.insert(rows, all_or_none=False)
        for _ in range(2):
            self.assertEqual(self.rows("items", "id"), [(1,), (2,)])
            self.reopen()

    def test_every_refusal_on_the_last_attempt_fails_the_call(self):
        columns = [
            Column("id", "int32"),
            Column("name", "string"),
            Column("up", "int32", nullable=True),
        ]
        key = ForeignKey("parent", ("up",), "items", ("id",))
        items = self.db.create_table("items", columns, ["id"], [key])
        self.one_at_a_time()
        rows = [
            {"id": 1, "name": "late", "up": None},
            {"id": 2, "name": "late", "up": None},
            {"id": 3, "name": "a", "up": None},
            {"id": 4, "name": "b", "up": 1},
        ]
        missing = "ForeignKeyViolation: items.parent refers to a missing row: items "
        late = ["too late"]
        results = items.insert(rows, all_or_none=False)
        self.check(results, late, late, (3,), [missing + "(1,)"])
        items.delete([(3,)])
        rows[3]["up"] = 2
        with self.assertRaises(TooManyRetries):
            items.insert(rows, all_or_none=False)
        self.assertEqual(self.rows("items"), [])

    def test_a_trigger_that_breaks_on_the_last_attempt(self):
        items = self.items()
        self.one_at_a_time("""
        if not found:
            self.again()

    def again(self) -> None:
        self.again()
""")
        rows = [{"id": i, "name": n} for i, n in enumerate(["late", "a", "late"])]
        results = items.insert(rows[:2], all_or_none=False)
        self.assertEqual(results[0].errors[0].message, "too late")
        self.assertIn("TriggerFailed: items.first", results[1].errors[0].message)
        with self.assertRaises(TooManyRetries):
            items.insert(rows, all_or_none=False)
        self.assertEqual(self.rows("items"), [])

    def test_all_after_triggers_run_in_one_attempt(self):
        items = self.items()
        for i in range(5):
            source = inserting(
                f"After{i}",
                f"""
                for item in new:
                    if item.n == {i}:
                        item.add_error("no {i}")
                    if item.n == 9:
                        item.add_error("nine {i}")
                """,
                "After",
            )
            self.trigger("items", source, ["insert"], "after")
        rows = [{"name": "a", "n": n} for n in (0, 1, 2, 3, 4, 5, 9)]
        with watched() as run:
            results = items.insert(rows, all_or_none=False)
        refused = [[f"no {i}"] for i in range(5)]
        self.check(results, *refused, (6,), [f"nine {i}" for i in range(5)])
        sizes = [changes for _, _, changes in run]
        self.assertEqual(sizes, [7] * 5 + [1] * 5)

    def test_refusals_before_the_save_are_not_limited(self):
        items = self.items()
        for i in range(5):
            source = inserting(
                f"Before{i}",
                f"""
                for item in new:
                    if item.n == {i}:
                        item.add_error("no {i}")
                """,
            )
            self.trigger("items", source, ["insert"])
        rows = [{"name": "a", "n": n} for n in range(6)]
        results = items.insert(rows, all_or_none=False)
        self.check(results, *[[f"no {i}"] for i in range(5)], (6,))

    def test_a_broken_trigger_refuses_every_row(self):
        items = self.items()
        source = inserting("Loop", "self.again()")
        source += "\n    def again(self) -> None:\n        self.again()\n"
        self.trigger("items", source, ["insert"])
        results = items.insert([{"name": "a"}, {"name": "b"}], all_or_none=False)
        for result in results:
            [error] = result.errors
            self.assertRegex(error.message, "^TriggerFailed: items.loop: .*exhausted")

    def test_keys_changed_by_a_trigger(self):
        source = inserting(
            "Move",
            """
            for item in new:
                if item.name == "moved":
                    item.id = 7
                if item.name == "bad":
                    item.add_error("bad name")
            """,
        )
        items = self.items()
        self.trigger("items", source, ["insert"])
        self.logging(events=["insert"])
        rows = [
            {"id": 7, "name": "bad"},
            {"id": 1, "name": "moved"},
            {"id": 7, "name": "a"},
            {"id": 8, "name": "late"},
        ]
        self.check(
            items.insert(rows, all_or_none=False),
            ["bad name"],
            (7,),
            ["DuplicateKey: items: (7,)"],
            ["too late"],
        )

    def test_upsert(self):
        items = self.items()
        items.insert({"id": i, "name": f"n{i}"} for i in range(1, 4))
        self.trigger("items", CHECK, ["insert", "update"])
        self.logging()
        rows = [
            {"id": 1, "name": "a"},
            {"id": 2, "name": "bad"},
            {"id": 9, "name": "bad"},
            {"id": 8, "name": "b"},
            {"id": 3, "name": "late"},
            {"id": 8, "name": "c"},
            {"name": "d"},
            {"id": 1, "name": "late"},
        ]
        self.check(
            items.upsert(rows, all_or_none=False),
            (1,),
            ["bad name"],
            ["bad name"],
            (8,),
            ["too late"],
            (8,),
            (10,),
            ["too late"],
        )
        expected = [(1, "a"), (2, "n2"), (3, "n3"), (8, "c"), (10, "d")]
        self.assertEqual(self.rows("items", "id", "name"), expected)
        self.assertEqual(sorted(self.lines()), ["a", "c", "d"])


class UpdateTests(SaveResultTestCase):
    def test_update_many(self):
        items = self.items(indexes=[Index("by_name", ("name",), unique=True)])
        items.insert({"id": i, "name": f"n{i}"} for i in range(1, 7))
        changes = [
            ((1,), {"name": "n2"}),
            ((2,), {"name": "n1"}),
            ((9,), {"name": "x"}),
            ((3,), {"name": None}),
            ((1,), {"name": "again"}),
            (("x",), {}),
            ((4,), {"name": "n6"}),
            ((5,), 5),
            ((6,), {"nope": 1}),
        ]
        results = cast(Any, items).update_many(iter(changes), all_or_none=False)
        succeeded = [r.success for r in results]
        self.assertEqual(succeeded, [True, True, *[False] * 7])
        self.assertEqual(results[2].errors, (RowError("No such row", (9,)),))
        messages = [r.errors[0].message for r in results[3:]]
        self.assertEqual(messages[0], "name cannot be null")
        self.assertIn("updated twice", messages[1])
        self.assertIn("id requires an int", messages[2])
        self.assertEqual(messages[3], "DuplicateKey: by_name: ('n6',)")
        self.assertIn("Unknown columns: nope", messages[5])
        expected = ["n2", "n1", "n3", "n4", "n5", "n6"]
        self.assertEqual(self.rows("items", "name"), [(n,) for n in expected])

    def test_a_second_update_of_a_refused_row_stays_refused(self):
        items = self.items()
        items.insert([{"id": 1, "name": "a"}])
        changes = [((1,), {"name": name}) for name in (None, "b", "c")]
        results = items.update_many(changes, all_or_none=False)
        twice = ["A row is updated twice: (1,)"]
        self.check(results, ["name cannot be null"], twice, twice)
        self.assertEqual(self.rows("items", "name"), [("a",)])

    def test_changed_keys(self):
        items = self.items()
        self.logging()
        items.insert({"id": i, "name": f"n{i}"} for i in range(1, 7))
        self.db.table("log").delete([(i,) for i in range(1, 7)])
        changes = [
            ((1,), {"id": 2}),
            ((2,), {"id": 3}),
            ((3,), {"id": 30, "name": "late"}),
            ((4,), {"id": 40}),
            ((5,), {"id": 40}),
            ((6,), {"id": 5}),
        ]
        results = items.update_many(changes, all_or_none=False)
        self.check(
            results,
            ["DuplicateKey: items: (2,)"],
            ["DuplicateKey: items: (3,)"],
            ["too late"],
            (40,),
            ["DuplicateKey: items: (40,)"],
            ["DuplicateKey: items: (5,)"],
        )
        ids = [id for (id,) in self.rows("items", "id")]
        self.assertEqual((ids, self.lines()), ([1, 2, 3, 5, 6, 40], ["n4"]))

    def test_a_changed_key_that_is_referenced(self):
        items = self.items()
        items.insert({"id": i, "name": ""} for i in (1, 2, 3))
        columns = [Column("id", "int32"), Column("item", "int32")]
        key = ForeignKey("up", ("item",), "items", ("id",))
        self.db.create_table("kids", columns, ["id"], [key]).insert(
            [{"id": 5, "item": 2}]
        )
        changes = [((i,), {"id": i + 10}) for i in (1, 2, 3)]
        self.check(
            items.update_many(changes, all_or_none=False),
            (11,),
            ["ForeignKeyViolation: items (2,) is referenced by kids.up"],
            (13,),
        )

    def test_a_trigger_on_some_columns(self):
        items = self.items()
        items.insert({"id": i, "name": "a"} for i in range(4))
        wasm = compile_source(CHECK, items.trigger_wit()).wasm
        self.db.create_trigger("items", "check", wasm, ["update"], update_of=["name"])
        names = ("a", "b", "a", "bad")
        changes = [((i,), {"name": name, "n": 1}) for i, name in enumerate(names)]
        results = items.update_many(changes, all_or_none=False)
        self.check(results, (0,), (1,), (2,), ["bad name"])

    def test_the_first_of_two_changes_wins_through_a_parent(self):
        columns = [
            Column("id", "int32"),
            Column("up", "int32", nullable=True),
            Column("n", "int32"),
            Column("total", "int32", computed="parent.n", nullable=True),
        ]
        key = ForeignKey("parent", ("up",), "t", ("id",))
        index = Index("by_total", ("total",), unique=True)
        tree = self.db.create_table("t", columns, ["id"], [key], [index])
        ups = {1: None, 2: None, 3: 2, 4: 1, 5: None}
        tree.insert({"id": id, "up": up, "n": id} for id, up in ups.items())
        changes = [((4,), {"up": 5}), ((2,), {"n": 5})]
        results = tree.update_many(changes, all_or_none=False)
        self.check(results, (4,), ["DuplicateKey: by_total: (5,)"])

    def test_a_parent_that_breaks_a_computed_column(self):
        items = self.items()
        items.insert({"id": i, "name": "", "n": 1} for i in (1, 2, 3))
        columns = [
            Column("id", "int32"),
            Column("item", "int32"),
            Column("part", "int32", computed="100 / up.n"),
        ]
        key = ForeignKey("up", ("item",), "items", ("id",))
        kids = self.db.create_table("kids", columns, ["id"], [key])
        kids.insert({"id": i, "item": i} for i in (1, 2))
        rows = [{"id": 3, "item": 9}, {"id": 4, "item": 3}]
        results = kids.insert(rows, all_or_none=False)
        missing = "ForeignKeyViolation: kids.up refers to a missing row: items (9,)"
        self.check(results, [missing], (4,))
        kids.delete([(4,)])
        changes = [((i,), {"n": 0 if i > 1 else 5}) for i in (1, 2, 3)]
        results = items.update_many(changes, all_or_none=False)
        self.assertEqual([r.success for r in results], [True, False, True])
        self.assertIn("Cannot compute kids.part", results[1].errors[0].message)
        self.assertEqual(self.rows("kids", "part"), [(20,), (100,)])


class DeleteTests(SaveResultTestCase):
    def family(self, on_delete, *names):
        parents = self.items("parents")
        parents.insert({"id": i, "name": f"p{i}"} for i in range(1, 6))
        columns = [
            Column("id", "int32"),
            Column("name", "string"),
            Column("up", "int32", nullable=True),
        ]
        key = ForeignKey("parent", ("up",), "parents", ("id",), on_delete)
        kids = self.db.create_table("kids", columns, ["id"], [key])
        kids.insert(
            {"id": i * 10, "name": name, "up": i} for i, name in enumerate(names, 1)
        )
        return parents, kids

    def ids(self, table):
        return [id for (id,) in self.rows(table, "id")]

    def test_missing_and_restricted(self):
        parents, _ = self.family("restrict", "a", "b")
        keys = [(1,), (3,), (9,), ("x",), (3,), (2,)]
        results = parents.delete(keys, all_or_none=False)
        self.assertEqual(
            [r.success for r in results], [False, True, *[False] * 2, 1, 0]
        )
        self.assertEqual(results[1], results[4])
        self.assertEqual(results[2].errors, (RowError("No such row", (9,)),))
        self.assertIn("is referenced by kids.parent", results[0].errors[0].message)
        self.assertEqual(self.ids("parents"), [1, 2, 4, 5])

    def test_triggers(self):
        items = self.items()
        names = ["a", "kept", "b", "kept"]
        items.insert({"id": i, "name": name} for i, name in enumerate(names, 1))
        self.logging(events=["delete"])
        keys = [(i,) for i in range(1, 5)]
        results = items.delete(keys, all_or_none=False)
        self.check(results, (1,), ["cannot go"], (3,), ["cannot go"])
        self.assertEqual((self.ids("items"), self.lines()), ([2, 4], ["a", "b"]))
        self.trigger("items", KEEP, ["delete"])
        results = items.delete(keys[1:2], all_or_none=False)
        self.assertEqual(results[0].errors, (RowError("cannot go", (2,)),))

    def test_a_child_that_cannot_go_keeps_its_parent(self):
        for timing in ("before", "after"):
            with self.subTest(timing):
                parents, _ = self.family("cascade", "a", "kept", "b")
                if timing == "before":
                    self.trigger("kids", KEEP, ["delete"])
                else:
                    self.logging("kids", ["delete"])
                keys = [(1,), (2,), (3,), (4,)]
                results = parents.delete(keys, all_or_none=False)
                self.check(results, (1,), ["cannot go"], (3,), (4,))
                self.assertEqual(results[1].errors[0].key, (20,))
                self.assertEqual(self.ids("parents"), [2, 5])
                self.assertEqual(self.ids("kids"), [20])
            for table in ("kids", "parents"):
                self.db.drop_table(table)

    def test_a_grandchild_that_cannot_go(self):
        parents, _ = self.family("cascade", "a", "b", "c")
        columns = [Column("id", "int32"), Column("kid", "int32")]
        key = ForeignKey("up", ("kid",), "kids", ("id",))
        self.db.create_table("toys", columns, ["id"], [key]).insert(
            [{"id": 1, "kid": 20}, {"id": 2, "kid": 20}]
        )
        results = parents.delete([(1,), (2,), (3,)], all_or_none=False)
        self.check(
            results,
            (1,),
            ["ForeignKeyViolation: kids (20,) is referenced by toys.up"],
            (3,),
        )
        self.assertEqual((self.ids("parents"), self.ids("kids")), ([2, 4, 5], [20]))

    def test_set_null(self):
        parents, _ = self.family("set null", "a", "kept", "b", "c")
        self.trigger("kids", KEEP, ["update"])
        results = parents.delete([(i,) for i in range(1, 5)], all_or_none=False)
        self.check(results, (1,), ["cannot change"], (3,), (4,))
        self.assertEqual(self.rows("kids", "up"), [(None,), (2,), (None,), (None,)])

    def test_two_parents_of_the_same_child(self):
        parents = self.items("parents")
        parents.insert({"id": i, "name": ""} for i in range(1, 4))
        columns = [Column("id", "int32"), Column("a", "int32"), Column("b", "int32")]
        columns.append(Column("name", "string", default="kept"))
        keys = [
            ForeignKey(f"to_{c}", (c,), "parents", ("id",), "cascade") for c in "ab"
        ]
        kids = self.db.create_table("kids", columns, ["id"], keys)
        kids.insert([{"id": 1, "a": 1, "b": 2}])
        self.trigger("kids", KEEP, ["delete"])
        results = parents.delete([(1,), (2,), (3,)], all_or_none=False)
        self.check(results, ["cannot go"], ["cannot go"], (3,))


class RandomTests(SaveResultTestCase):
    def table(self, db):
        columns = [
            Column("id", "int32"),
            Column("name", "string", nullable=True),
            Column("n", "int8", default=0),
            Column("up", "int32", nullable=True),
        ]
        key = ForeignKey("parent", ("up",), "items", ("id",), "cascade")
        index = Index("by_name", ("name",), unique=True)
        table = db.create_table("items", columns, ["id"], [key], [index])
        db.create_table("log", LOG, ["id"])
        checked = CHECK.replace('item.name == "big"', "item.n == 90")
        for source, events, timing, targets in (
            (checked, ["insert", "update"], "before", []),
            (WRITE, ["insert", "update", "delete"], "after", ["log"]),
        ):
            wasm = compile_source(source, table.trigger_wit(targets)).wasm
            db.create_trigger("items", timing, wasm, events, timing)
        return table

    def given(self, rng, id):
        names = ["bad", "late", "kept", None, *(f"n{i}" for i in range(12))]
        return {
            "id": id,
            "name": rng.choice(names),
            "n": rng.choice([-1, 0, 1, 2, 3, 90, 300]),
            "up": rng.choice([None, None, rng.randrange(14)]),
        }

    def attempt(self, seed):
        rng = random.Random(seed)
        other = Database.create(self.path / f"other{seed}", sync=False)
        self.addCleanup(other.close)
        db = Database.create(self.path / f"db{seed}", sync=False)
        self.addCleanup(db.close)
        first, second = self.table(db), self.table(other)
        failures = saved = 0
        for _ in range(6):
            kind = rng.choice(["insert", "insert", "upsert", "update_many", "delete"])
            ids = [rng.randrange(14) for _ in range(rng.randrange(1, 9))]
            if kind in ("insert", "upsert"):
                calls: list = [self.given(rng, id) for id in ids]
            elif kind == "update_many":
                calls = []
                for id in ids:
                    row = self.given(rng, rng.choice([id, rng.randrange(14)]))
                    names = rng.sample(sorted(row), 2)
                    calls.append(((id,), {name: row[name] for name in names}))
            else:
                calls = [(id,) for id in ids]
            results = getattr(first, kind)(calls, all_or_none=False)
            good = [c for c, r in zip(calls, results, strict=True) if r.success]
            bad = [c for c, r in zip(calls, results) if not r.success]
            keys = [r.key for r in results if r.success]
            if kind in ("insert", "upsert"):
                self.assertEqual(getattr(second, kind)(good), keys)
            else:
                count = getattr(second, kind)(good)
                self.assertEqual(count, len(set(keys)))
            for name in ("items", "log"):
                rows = [
                    [
                        tuple(row.values())[name == "log" :]
                        for row in d.table(name).scan()
                    ]
                    for d in (db, other)
                ]
                self.assertEqual(rows[0], rows[1], (seed, kind))
            shared = (
                "DuplicateKey: ",
                "ForeignKeyViolation: ",
                "A row is updated twice",
            )
            for call, result in zip(calls, results):
                if result.success:
                    continue
                if all(e.message.startswith(shared) for e in result.errors):
                    continue
                try:
                    with db.transaction():
                        count = getattr(first, kind)([call])
                        self.assertFalse(
                            count and (kind != "update_many" or call[0] not in keys),
                            (seed, kind, calls, results, call),
                        )
                        raise KeyError
                except ValueError, KeyError, TriggerRejected, DatabaseError:
                    pass
            failures, saved = failures + len(bad), saved + len(good)
        db.close()
        with Database.open(self.path / f"db{seed}") as db:
            rows = list(db.table("items").scan())
            for row in rows:
                if row["name"] is not None:
                    found = db.table("items").scan(
                        KeyRange.prefix(row["name"]), index="by_name"
                    )
                    self.assertEqual(list(found), [row])
        return failures, saved

    def test_random_batches(self):
        found = [self.attempt(seed) for seed in range(40)]
        failures, saved = (sum(counts) for counts in zip(*found))
        self.assertGreater(failures, 150)
        self.assertGreater(saved, 150)


if __name__ == "__main__":
    unittest.main()
