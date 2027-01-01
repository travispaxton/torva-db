import random
import tempfile
import threading
import unittest
from contextlib import nullcontext
from dataclasses import replace
from datetime import UTC, date, datetime, time, timedelta
from decimal import Decimal
from pathlib import Path
from typing import Any

from wasmtime import wat2wasm

import torva_db
from torva_db import (
    TTL,
    AddColumn,
    Column,
    Database,
    DropColumn,
    ForeignKey,
    Index,
    RenameColumn,
    SetNullable,
    Trigger,
    TriggerLimits,
)
from torva_db.dbapi import DataError, IntegrityError, OperationalError
from torva_db.errors import (
    DatabaseError,
    DuplicateKey,
    ForeignKeyViolation,
    ReadOnlyTable,
    TableNotFound,
    TriggerFailed,
    TriggerRejected,
    TriggerTooDeep,
)

from .disk import unsynced
from .engine import failing, watched
from .trigger_tables import AFTER_ITEMS, ITEMS, MARKS, NAMES, TYPED, VALUES

TESTS = Path(__file__).parent
BEFORE = (TESTS / "trigger" / "trigger.wasm").read_bytes()
AFTER = (TESTS / "after_trigger" / "trigger.wasm").read_bytes()
INSERT = (TESTS / "insert_trigger" / "trigger.wasm").read_bytes()
EVERY = ("insert", "update", "delete")


class AfterTestCase(unittest.TestCase):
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
        text = [Column(name, "string") for name in ("on_table", "event", "sql")]
        self.steps = self.db.create_table(
            "steps",
            [
                Column("id", "int32", auto=True),
                *text,
                Column("parameters", "string", default=""),
                Column("many", "bool", default=False),
                Column("logged", "bool", default=False),
            ],
            ["id"],
        )
        self.log = self.db.create_table(
            "log", [Column("id", "int32", auto=True), Column("line", "string")], ["id"]
        )

    def reopen(self):
        self.db.close()
        self.db = Database.open(self.path, clock=self.clock)

    def items(self, *more, name="items", events=EVERY, **options):
        table = self.db.create_table(name, [*AFTER_ITEMS, *more], ["id"], **options)
        self.db.create_trigger(name, "act", AFTER, events, "after")
        return table

    def step(self, event, sql, parameters="", table="items", **options):
        row = {"on_table": table, "event": event, "sql": sql, "parameters": parameters}
        self.steps.insert([{**row, **options}])

    def note(self, event, parameters, table="items"):
        marks = " || ' ' || ".join(["cast(? as text)"] * len(parameters.split()))
        sql = f"insert into log (line) values ({marks})"
        self.step(event, sql, parameters, table, many=True)

    def lines(self):
        table = self.db.table("log")
        found = [row["line"] for row in table.scan()]
        table.delete([(row["id"],) for row in list(table.scan())])
        return found

    def rows(self, name="items", *columns):
        if name in ("items", "users", "others"):
            columns = columns or ("id", "name")
        rows = self.db.table(name).scan(None, columns or None)
        return [tuple(row.values()) for row in rows]


class ChangeTests(AfterTestCase):
    def test_every_event(self):
        items = self.items()
        self.note("insert", "event table new.name")
        self.note("update", "event old.name new.name")
        self.note("delete", "event old.name")
        count = "select count(*) n, min(name) first from items"
        for event in EVERY:
            self.step(event, count, logged=True)
        items.insert([{"id": 1, "name": "a"}, {"id": 2, "name": "b"}])
        total = '1 n,first [[Value::Signed({}), Value::Text("{}")]]'
        self.assertEqual(
            self.lines(), ["insert items a", "insert items b", total.format(2, "a")]
        )
        items.update((1,), {"name": "c"})
        self.assertEqual(self.lines(), ["update a c", total.format(2, "b")])
        items.delete([(2,), (9,)])
        self.assertEqual(self.lines(), ["delete b", total.format(1, "c")])
        items.delete([(9,)])
        items.insert([])
        items.update((9,), {"name": "z"})
        self.assertEqual(self.lines(), [])

    def test_changes_come_as_one_batch(self):
        items = self.items()
        for event in EVERY:
            self.step(event, "insert into log (line) values (?)", "event")
            self.step(event, "select ?", "count", logged=True)
        items.insert({"id": i} for i in range(3))
        items.upsert({"id": i} for i in range(2, 7))
        items.delete((i,) for i in range(6))
        self.assertEqual(
            [line.partition("[[")[2] or line for line in self.lines()],
            [
                "insert",
                "Value::Signed(3)]]",
                "insert",
                "Value::Signed(4)]]",
                "update",
                "Value::Signed(1)]]",
                "delete",
                "Value::Signed(6)]]",
            ],
        )

    def test_moved_keys_are_updates(self):
        items = self.items()
        items.insert({"id": i, "name": f"n{i}"} for i in range(1, 4))
        for event in ("insert", "delete"):
            self.note(event, "event")
        self.step("update", "select ?, ?", "old.id new.id", logged=True)
        items.update_many([((1,), {"id": 2}), ((2,), {"id": 3}), ((3,), {"id": 7})])
        moved = self.lines()
        self.assertEqual(len(moved), 3)
        for old, new in ((1, 2), (2, 3), (3, 7)):
            pair = f"Value::Signed({old}), Value::Signed({new})"
            self.assertTrue(any(pair in line for line in moved), moved)
        items.update_many([((2,), {"id": 3}), ((3,), {"id": 2})])
        self.assertEqual(self.rows(), [(2, "n2"), (3, "n1"), (7, "n3")])
        self.assertEqual(sum("Signed" in line for line in self.lines()), 2)

    def test_an_upsert_reports_the_final_rows(self):
        items = self.items()
        self.note("insert", "event new.name")
        self.note("update", "event old.name new.name")
        items.upsert([{"id": 1, "name": "a"}, {"id": 1, "name": "b"}])
        self.assertEqual(self.lines(), ["insert b"])
        items.upsert([{"id": 1, "name": "c"}, {"id": 1, "name": "d"}, {"id": 2}])
        self.assertEqual(self.lines(), ["insert x", "update b d"])

    def test_before_and_after_triggers(self):
        columns = {c.name: c for c in (*ITEMS, *AFTER_ITEMS)}
        items = self.db.create_table("items", columns.values(), ["id"])
        self.db.create_trigger("items", "act", AFTER, EVERY, "after")
        self.db.create_trigger("items", "clean", BEFORE, ["insert"])
        self.note("insert", "new.name")
        self.step("insert", "select size from items", logged=True)
        items.insert([{"id": 1, "name": " ABC "}])
        self.assertEqual(self.lines(), ["abc", "1 size [[Value::Signed(1)]]"])

    def test_triggers_run_in_order_of_name(self):
        items = self.items()
        self.db.create_trigger("items", "a", AFTER, ["insert"], "after")
        self.step("insert", "update items set name = name || '!'")
        self.note("insert", "new.name")
        self.step("insert", "select name from items", logged=True)
        items.insert([{"id": 1}])
        self.assertEqual(
            self.lines(),
            [
                "x",
                '1 name [[Value::Text("x!")]]',
                "x",
                '1 name [[Value::Text("x!!")]]',
            ],
        )

    def test_every_type(self):
        values = {
            "a": True,
            "b": -(2**63),
            "c": 2**64 - 1,
            "d": 0.1,
            "e": "é\0\U0001f600",
            "f": bytes(range(256)),
            "g": Decimal("-12345.60"),
            "h": date(1, 1, 1),
            "i": time(23, 59, 59, 999999),
            "j": datetime(2026, 1, 2, 3, 4, 5, 6, tzinfo=UTC),
        }
        types = ("bool", "int64", "uint64", "float64", "string", "bytes")
        types += ("decimal(12,2)", "date", "time", "timestamp")
        columns = [Column(n, t, nullable=True) for n, t in zip(values, types)]
        items = self.items()
        self.db.create_table("given", [Column("id", "int32"), *columns], ["id"])
        self.db.create_table("copy", [Column("id", "int32"), *columns], ["id"])
        names = ", ".join(values)
        marks = ", ".join("?" * 11)
        sql = f"insert into copy (id, {names}) values ({marks})"
        self.step("insert", sql, f"from select id, {names} from given")
        self.step("insert", f"select {names} from copy where id = 1", logged=True)
        rows = [{"id": 1, **values}, {"id": 2, **dict.fromkeys(values)}]
        self.db.table("given").insert(rows)
        items.insert([{"id": 1}])
        self.assertEqual(self.db.table("copy").get((1,)), {"id": 1, **values})
        copied = self.db.table("copy").get((2,))
        self.assertEqual(copied, {"id": 2, **dict.fromkeys(values)})
        [line] = self.lines()
        for shown in (
            "Value::Boolean(true)",
            "Value::Signed(-9223372036854775808)",
            "Value::Unsigned(18446744073709551615)",
            "Value::Float(0.1)",
            'Value::Decimal("-12345.60")',
            'Value::Date("0001-01-01")',
            'Value::Time("23:59:59.999999")',
            'Value::Timestamp("2026-01-02T03:04:05.000006+00:00")',
        ):
            self.assertIn(shown, line)

    def test_statements_that_fail(self):
        items = self.items()
        for sql, parameters in (
            ("select * from nope", ""),
            ("selec", ""),
            ("select ?", ""),
            ("select 1", "event"),
            ("select ?", "bad"),
            ("select 1 / 0", ""),
            ("select 18446744073709551615 + 1", ""),
            ("insert into items (id) values (1)", ""),
            ("create table t (id int primary key)", ""),
            ("drop trigger act on items", ""),
            ("begin", ""),
            ("commit", ""),
            ("rollback", ""),
            ("savepoint a", ""),
            ("explain select 1", ""),
            ("delete from catalog.triggers", ""),
            ("select " + "(" * 5000 + "1" + ")" * 5000, ""),
        ):
            self.step("insert", sql, parameters, logged=True)
        self.step("insert", "select ?", "new.id", many=True, logged=True)
        many = "insert into log (line) values ('a') returning id"
        self.step("insert", many, many=True, logged=True)
        items.insert([{"id": 1}])
        lines = self.lines()
        self.assertEqual(len(lines), 19)
        for line, message in zip(
            lines,
            (
                "nope",
                "SELEC|selec",
                "Expected 1 parameters, found 0",
                "Expected 0 parameters, found 1",
                "not a date: 'soon'",
                "zero",
                "integer is out of range",
                r"items: \(1,\)",
                *["can only select, insert, update and delete"] * 7,
                "read-only",
                "nested too deeply",
                "executemany requires",
                "does not allow RETURNING",
            ),
        ):
            with self.subTest(message):
                self.assertRegex(line, "^error: ")
                self.assertRegex(line, message)
        self.assertEqual(self.rows(), [(1, "x")])

    def test_mirrored_tables(self):
        rng = random.Random(3)
        items = self.items()
        copy = [Column("id", "int32"), Column("name", "string"), Column("n", "int32")]
        self.db.create_table("mirror", copy, ["id"])
        remove = "delete from mirror where id = ?"
        add = "insert into mirror (id, name, n) values (?, ?, ?)"
        self.step("insert", add, "new.id new.name new.n", many=True)
        self.step("update", remove, "old.id", many=True)
        self.step("update", add, "new.id new.name new.n", many=True)
        self.step("delete", remove, "old.id", many=True)
        model: dict[int, tuple[str, int]] = {}

        def change(model):
            ids = [rng.randrange(12) for _ in range(rng.randint(1, 4))]
            rows = {i: (f"v{rng.randrange(9)}", rng.randrange(9)) for i in ids}
            given = [{"id": i, "name": a, "n": n} for i, (a, n) in rows.items()]
            kind = rng.randrange(4)
            if kind == 0:
                items.insert(given)
                model.update(rows)
            elif kind == 1:
                items.upsert(given)
                model.update(rows)
            elif kind == 2:
                items.delete((i,) for i in ids)
                for i in rows:
                    model.pop(i, None)
            else:
                moves = {i: rng.randrange(12) for i in rows if i in model}
                items.update_many(((i,), {"id": new}) for i, new in moves.items())
                moved = {new: model.pop(i) for i, new in moves.items()}
                model.update(moved)

        failed = 0
        for turn in range(250):
            wanted = dict(model)
            try:
                if turn % 3:
                    change(wanted)
                else:
                    with self.db.transaction():
                        for _ in range(3):
                            kept = dict(wanted)
                            try:
                                change(wanted)
                            except DuplicateKey:
                                wanted = kept
                                failed += 1
                model = wanted
            except DuplicateKey:
                failed += 1
            expected = [(i, *model[i]) for i in sorted(model)]
            self.assertEqual(self.rows("items", "id", "name", "n"), expected)
            self.assertEqual(self.rows("mirror"), expected)
            if turn % 50 == 49:
                self.reopen()
                items = self.db.table("items")
        self.assertGreater(failed, 20)


class FailureTests(AfterTestCase):
    def test_a_rejected_change_is_undone(self):
        items = self.items()
        items.insert([{"id": 1, "name": "a"}])
        for event in EVERY:
            self.note(event, "event")
            self.step(event, "reject", "0")
        message = r"^items.act: not today: \(1,\)$"
        for transaction in (False, True):
            scope = self.db.transaction() if transaction else nullcontext()
            with self.subTest(transaction=transaction):
                with scope:
                    if transaction:
                        self.log.insert([{"line": "kept"}])
                    with self.assertRaisesRegex(TriggerRejected, message):
                        items.update((1,), {"name": "b"})
                    self.assertEqual(self.rows(), [(1, "a")])
                    with self.assertRaisesRegex(TriggerRejected, message):
                        items.upsert([{"id": 1, "name": "c"}])
                    self.assertEqual(self.rows(), [(1, "a")])
                    with self.assertRaisesRegex(TriggerRejected, message):
                        items.delete([(1,)])
                    self.assertEqual(self.rows(), [(1, "a")])
                    with self.assertRaisesRegex(TriggerRejected, r": \(2,\)$"):
                        items.insert([{"id": 2}, {"id": 3}])
                self.reopen()
                items, self.log = self.db.table("items"), self.db.table("log")
                self.assertEqual(self.rows(), [(1, "a")])
                self.assertEqual(self.lines(), ["kept"] if transaction else [])

    def test_several_errors(self):
        items = self.items()
        self.step("insert", "reject", "2 0 - 7 0")
        with self.assertRaises(TriggerRejected) as raised:
            items.insert({"id": id} for id in (5, 6, 7))
        expected = [(7,), (5,), None, None, (5,)]
        errors = raised.exception.errors
        self.assertEqual([error.key for error in errors], expected)
        self.assertEqual({error.message for error in errors}, {"not today"})
        self.assertEqual(self.rows(), [])

    def test_a_failure_without_an_error(self):
        items = self.items()
        self.step("insert", "reject")
        with self.assertRaisesRegex(TriggerFailed, "without an error message"):
            items.insert([{"id": 1}])
        self.assertEqual(self.rows(), [])

    def test_a_rejection_without_a_change(self):
        items = self.items()
        self.step("insert", "reject", "7")
        with self.assertRaisesRegex(TriggerRejected, "^items.act: not today$"):
            items.insert([{"id": 1}])

    def test_faults(self):
        items = self.items()
        for sql, message in (
            ("panic", "unreachable"),
            ("loop", "all fuel consumed"),
            ("recurse", "call stack exhausted"),
            ("memory", "unreachable"),
        ):
            with self.subTest(sql):
                self.steps.delete([(r["id"],) for r in list(self.steps.scan())])
                self.note("insert", "event")
                self.step("insert", sql)
                with self.assertRaisesRegex(TriggerFailed, f"^items.act: .*{message}"):
                    items.insert([{"id": 1}])
                self.assertEqual((self.rows(), self.lines()), ([], []))

    def test_a_handled_error_undoes_only_its_statement(self):
        items = self.items()
        self.db.create_table("t", [Column("id", "int32"), Column("n", "int32")], ["id"])
        self.db.table("t").insert([{"id": 1, "n": 10}, {"id": 2, "n": 20}])
        self.step("insert", "update t set n = n + 1 where id = 1")
        self.step(
            "insert",
            "update t set n = 100 / (? - 2) where id < 9",
            "new.id",
            many=True,
            logged=True,
        )
        self.step("insert", "insert into t values (3, 1), (1, 1)", logged=True)
        self.step("insert", "update t set n = n + 1 where id = 2")
        items.insert([{"id": 1}, {"id": 2}])
        lines = self.lines()
        self.assertEqual(len(lines), 2)
        self.assertRegex(lines[0], "zero")
        self.assertRegex(lines[1], r"t: \(1,\)")
        self.assertEqual(self.rows("t"), [(1, 11), (2, 21)])
        self.reopen()
        self.assertEqual(self.rows("t"), [(1, 11), (2, 21)])

    def test_numbers_are_not_reused(self):
        items = self.items()
        self.db.create_table(
            "t", [Column("id", "int32", auto=True), Column("n", "int32")], ["id"]
        )
        insert = "insert into t (n) values (1) returning id"
        self.step("insert", insert, logged=True)
        self.step("insert", "reject", "-")
        with self.assertRaises(TriggerRejected):
            items.insert([{"id": 1}])
        self.reopen()
        self.assertEqual(self.db.table("t").insert([{"n": 1}]), [(2,)])

    def test_errors_of_the_database_stop_everything(self):
        items = self.items()
        self.step("insert", "select 1", logged=True)
        for error in (OSError("broken disk"), KeyboardInterrupt(), MemoryError()):
            with (
                self.subTest(repr(error)),
                failing("statement", error),
                self.assertRaises(type(error)),
            ):
                items.insert([{"id": 1}])
            self.assertEqual((self.rows(), self.lines()), ([], []))
        with self.assertRaises(DatabaseError), self.db.transaction():
            with (
                failing("statement", KeyboardInterrupt()),
                self.assertRaises(KeyboardInterrupt),
            ):
                items.insert([{"id": 1}])
            items.insert([{"id": 2}])
        self.assertEqual(self.rows(), [])

    def test_savepoints(self):
        items = self.items()
        self.note("insert", "new.name")
        with self.db.transaction():
            items.insert([{"id": 1, "name": "a"}])
            with self.assertRaises(ZeroDivisionError), self.db.savepoint():
                items.insert([{"id": 2, "name": "b"}])
                raise ZeroDivisionError
            items.insert([{"id": 3, "name": "c"}])
        self.assertEqual(self.lines(), ["a", "c"])


class NestingTests(AfterTestCase):
    def test_a_trigger_that_fires_itself(self):
        items = self.items()
        self.step(
            "insert", "insert into items (id) select ? + 1 where ? < 16", "new.id " * 2
        )
        items.insert([{"id": 1}])
        self.assertEqual(len(self.rows()), 16)
        items.delete([(i,) for i in range(20)])
        with self.assertRaisesRegex(TriggerTooDeep, "^items: .* more than 16 deep$"):
            items.insert([{"id": 0}])
        self.assertEqual(self.rows(), [])
        items.insert([{"id": 1}])

    def test_too_deep_cannot_be_handled(self):
        items = self.items()
        self.step("insert", "insert into items (id) values (?)", "new.id", logged=True)
        self.steps.delete([(1,)])
        again = "insert into items (id) select max(id) + 1 from items"
        for _ in range(2):
            self.step("insert", again, logged=True)
        with self.assertRaises(TriggerTooDeep):
            items.insert([{"id": 1}])
        self.assertEqual((self.rows(), self.lines()), ([], []))

    def test_a_full_stack_at_every_level(self):
        items = self.items()
        self.step(
            "insert", "insert into items (id) select ? + 1 where ? < 16", "new.id " * 2
        )
        self.step("insert", "recurse")
        errors = []

        def insert():
            try:
                items.insert([{"id": 1}])
            except TriggerRejected as e:
                errors.append(str(e))

        insert()
        thread = threading.Thread(target=insert)
        thread.start()
        thread.join()
        self.assertEqual(len(errors), 2)
        self.assertRegex(errors[0], "call stack exhausted")
        self.assertEqual(self.rows(), [])

    def test_a_rejection_passes_through_other_triggers(self):
        items = self.items()
        self.items(name="others")
        self.step("insert", "insert into others (id) values (1)")
        self.step("insert", "reject", "0", table="others")
        message = r"^items.act: others.act: not today: \(1,\)$"
        with self.assertRaisesRegex(TriggerRejected, message):
            items.insert([{"id": 5}])
        self.assertEqual((self.rows(), self.rows("others")), ([], []))
        self.steps.update((1,), {"logged": True})
        items.insert([{"id": 5}])
        self.assertEqual(self.lines(), [r"error: others.act: not today: (1,)"])
        self.assertEqual((len(self.rows()), self.rows("others")), (1, []))


class CascadeTests(AfterTestCase):
    def family(self, on_delete):
        users = self.items(name="users")
        key = ForeignKey("user", ("user_id",), "users", ("id",), on_delete)
        items = self.items(foreign_keys=[key])
        users.insert({"id": i, "name": f"u{i}"} for i in range(3))
        items.insert({"id": i, "name": f"i{i}", "user_id": i % 3} for i in range(6))
        return users, items

    def test_cascade(self):
        users, _ = self.family("cascade")
        self.note("delete", "table old.name count")
        self.note("delete", "table old.name", table="users")
        self.step("delete", "select count(*) from items", table="users", logged=True)
        users.delete([(0,), (1,)])
        lines = self.lines()
        self.assertEqual(lines[:2], ["users u0", "users u1"])
        self.assertEqual(lines[2], "1 count [[Value::Signed(2)]]")
        expected = {f"items i{i} 4" for i in (0, 1, 3, 4)}
        self.assertEqual(set(lines[3:]), expected)
        self.assertEqual(len(lines), 7)
        self.step("delete", "reject", "-")
        with self.assertRaises(TriggerRejected):
            users.delete([(2,)])
        self.assertEqual((len(self.rows("users")), len(self.rows())), (1, 2))

    def test_set_null(self):
        users, _ = self.family("set null")
        sql = "insert into log (line) values (? || ' ' || ? || coalesce(?, 'none'))"
        self.step("update", sql, "event new.name new.user_id", many=True)
        users.delete([(0,)])
        self.assertEqual(sorted(self.lines()), ["update i0none", "update i3none"])
        self.assertEqual(self.rows("items", "id", "user_id")[0], (0, None))

    def test_constraints_hold_for_the_trigger(self):
        _, items = self.family("restrict")
        self.step("insert", "delete from users where id = 1", logged=True)
        self.step("insert", "insert into items (id, user_id) values (50, 9)")
        with self.assertRaisesRegex(TriggerRejected, "missing row: users"):
            items.insert([{"id": 9, "user_id": 1}])
        with self.assertRaises(ForeignKeyViolation):
            items.insert([{"id": 9, "user_id": 9}])
        self.steps.delete([(2,)])
        items.insert([{"id": 9, "user_id": 1}])
        self.assertRegex(self.lines()[0], "^error: users .* is referenced by")

    def expiring(self):
        start = datetime(2026, 1, 1, tzinfo=UTC)
        self.now = start
        items = self.items(
            indexes=[Index("by_seen", ("seen",))],
            ttl=TTL("seen", timedelta(hours=1)),
        )
        items.insert({"id": i, "name": f"n{i}", "seen": start} for i in range(3))
        return items

    def test_expired_rows(self):
        self.expiring()
        self.note("delete", "old.name count")
        self.now += timedelta(hours=1)
        self.assertEqual(self.rows(), [])
        self.assertEqual(self.lines(), ["n0 3", "n1 3", "n2 3"])
        self.reopen()
        self.assertEqual(self.lines(), [])

    def test_a_trigger_may_keep_expired_rows(self):
        self.expiring()
        self.db.create_table("t", [Column("id", "int32")], ["id"])
        self.db.table("t").insert([{"id": 1}])
        self.note("delete", "old.name")
        self.step("delete", "insert into t (id) values (?)", "old.id", many=True)
        self.now += timedelta(hours=1)
        self.assertEqual(self.rows("items", "id"), [(1,)])
        self.assertEqual(self.lines(), ["n0", "n2"])
        self.assertEqual(self.rows("t"), [(0,), (1,), (2,)])
        self.reopen()
        self.assertEqual(self.rows("items", "id"), [(1,)])

    def test_an_expired_parent_goes_with_its_last_child(self):
        ttl = TTL("seen", timedelta(hours=1))
        users = self.db.create_table(
            "users",
            [Column("id", "int32"), Column("seen", "timestamp")],
            ["id"],
            indexes=[Index("by_seen", ("seen",))],
            ttl=ttl,
        )
        self.expiring()
        users.insert({"id": i, "seen": self.now} for i in range(3))
        self.db.drop_ttl("items")
        self.db.table("items").delete([(2,)])
        self.db.add_foreign_key("items", ForeignKey("user", ("id",), "users", ("id",)))
        self.db.set_ttl("items", "seen", timedelta(hours=1))
        self.db.create_table("t", [Column("id", "int32")], ["id"])
        self.db.table("t").insert([{"id": 1}])
        self.step("delete", "insert into t (id) values (?)", "old.id", many=True)
        self.now += timedelta(hours=1)
        self.assertEqual([row["id"] for row in users.scan()], [1])

    def returning(self, sql):
        self.expiring()
        self.step("delete", sql, "old.id old.seen", many=True)
        self.now += timedelta(hours=1)
        self.db.drop_ttl("items")
        self.assertEqual({row[1] for row in self.rows()}, {"again"})
        self.assertEqual(len(self.rows()), 3)

    def test_expired_rows_that_return(self):
        self.returning("insert into items (id, name, seen) values (?, 'again', ?)")

    def test_expired_rows_that_return_with_another_key(self):
        sql = "insert into items (id, name, seen) values (? + 10, 'again', ?)"
        self.returning(sql)
        self.assertEqual(self.rows("items", "id"), [(10,), (11,), (12,)])


class DefinitionTests(AfterTestCase):
    def test_timing_is_saved(self):
        columns = {c.name: c for c in (*ITEMS, *AFTER_ITEMS)}
        self.db.create_table("items", columns.values(), ["id"])
        self.db.create_trigger("items", "act", AFTER, EVERY, "after")
        self.db.create_trigger("items", "a", BEFORE, ["insert"])
        expected = (Trigger("a", ("insert",), "before"), Trigger("act", EVERY, "after"))
        self.assertEqual(self.db.table("items").triggers, expected)
        self.db.flush()
        self.reopen()
        self.assertEqual(self.db.table("items").triggers, expected)
        self.db.drop_trigger("items", "act")
        self.db.table("items").delete([(1,)])
        self.assertEqual(self.db.table("items").triggers, expected[:1])

    def test_the_wasm_must_match_the_timing(self):
        self.items()
        for wasm, timing, message in (
            (BEFORE, "after", "has the world before-trigger, not after-trigger"),
            (AFTER, "before", "has the world after-trigger, not before-trigger"),
            (AFTER, "During", "runs before or after a change"),
        ):
            with self.subTest(timing), self.assertRaisesRegex(ValueError, message):
                self.db.create_trigger("items", "x", wasm, ["insert"], timing)

    def test_imports_that_do_not_match_the_wit(self):
        self.items()
        for text, message in (
            (
                """(import "torva-db:trigger/database@1.0.0" (instance
                    (export "execute" (func))))""",
                "does not match the WIT: execute",
            ),
            (
                """(import "torva-db:trigger/database@1.0.0" (instance
                    (export "drop-all" (func))))""",
                "does not match the WIT: drop-all",
            ),
            (
                '(import "wasi:cli/exit@0.2.0" (instance (export "exit" (func))))',
                "after trigger cannot import wasi:cli/exit",
            ),
            (
                """(import "a:b/c" (instance
                    (export "file" (type (sub resource)))))""",
                "after trigger cannot import a:b/c",
            ),
            (
                """(import "a:b/c" (instance
                    (type $e (enum "x"))
                    (export "e" (type (eq $e)))))""",
                "must export the function run",
            ),
        ):
            with self.subTest(text), self.assertRaisesRegex(ValueError, message):
                wasm = bytes(wat2wasm(f"(component {text})"))
                self.db.create_trigger("items", "x", wasm, ["insert"], "after")


class UpdateOfTests(AfterTestCase):
    def items(self, update_of):
        table = self.db.create_table("items", AFTER_ITEMS, ["id"])
        self.db.create_trigger("items", "act", AFTER, EVERY, "after", update_of)
        return table

    def test_only_changed_columns_count(self):
        items = self.items(["name"])
        self.step("insert", "insert into log (line) values (?)", "event")
        self.note("update", "old.name new.name")
        items.insert({"id": i, "name": "a"} for i in range(3))
        items.update((1,), {"n": 1, "name": "a"})
        self.assertEqual(self.lines(), ["insert"])
        items.upsert({"id": i, "name": "ab"[i % 2], "n": i} for i in range(4))
        self.assertEqual(sorted(self.lines()), ["a b", "insert"])
        items.update((1,), {"id": 7, "name": "c"})
        items.update((2,), {"id": 8})
        self.assertEqual(self.lines(), ["b c"])

    def test_a_trigger_that_does_not_fire_itself(self):
        items = self.items(["name"])
        self.step("update", "update items set n = coalesce(n, 0) + 1")
        items.insert([{"id": 1, "name": "a"}])
        items.update((1,), {"name": "b"})
        items.update((1,), {"user_id": 5})
        self.assertEqual(self.rows("items", "name", "n"), [("b", 1)])

    def test_unchanged_columns_do_not_count_as_nesting(self):
        self.items(["name"])
        self.db.create_table("others", AFTER_ITEMS, ["id"])
        self.db.create_trigger("others", "act", AFTER, EVERY, "after")
        self.db.table("items").insert([{"id": 1, "name": "a"}])
        self.step("insert", "update items set n = 1", table="others")
        with self.db.trigger_limits(TriggerLimits(depth=1)):
            self.db.table("others").insert([{"id": 1}])
            self.assertEqual(self.rows("items", "n"), [(1,)])
            self.step("insert", "update items set name = 'b'", table="others")
            with self.assertRaises(TriggerTooDeep):
                self.db.table("others").insert([{"id": 2}])


class InsertTests(AfterTestCase):
    def setUp(self):
        super().setUp()
        self.db.create_schema("other")
        self.source = self.db.create_table("typed", TYPED, ["id"])
        self.copies = self.db.create_table("copies", TYPED, ["id"])
        self.marks = self.db.create_table("other.marks", MARKS, ["id"])

    def create(self, events=EVERY, update_of=()):
        self.db.create_trigger("typed", "copy", INSERT, events, "after", update_of)

    def marked(self):
        return [row["line"] for row in self.db.table("other.marks").scan()]

    def test_every_type(self):
        self.create()
        given = {
            f"{kind}{i}": value
            for i, value in enumerate(VALUES.values())
            for kind in "nr"
        }
        names = dict(zip(NAMES, range(10, 19)))
        self.source.insert([{**given, **names, "type": 9}, {}, {"id": "T-40"}])
        expected = [repr(row) for row in self.source.scan()]
        self.assertEqual([repr(row) for row in self.copies.scan()], expected)
        self.assertEqual(self.copies.insert([{}]), [("T-41",)])
        found = [tuple(row.values()) for row in self.marks.scan()]
        self.assertEqual(found, [(1, "insert 3", None)])

    def test_columns_left_out_are_filled_in(self):
        self.create()
        self.source.insert([{"id": "T-07", "type": 1, "n1": 5, "r1": 5, "from": 5}])
        self.db.create_table("plain", TYPED, ["id"]).insert([{}])
        found = [repr(row) for row in self.copies.scan()]
        self.assertEqual(found, [repr(row) for row in self.db.table("plain").scan()])

    def test_each_event(self):
        self.create(update_of=["n1"])
        [key, other] = self.source.insert([{"type": 1}, {"type": 1}])
        self.source.update(key, {"n1": 4})
        self.source.update(key, {"n2": 4})
        self.source.delete([key, other])
        self.assertEqual(self.marked(), ["insert 2", "update 1", "delete 2"])
        self.assertEqual(self.copies.estimated_rows(), 5)

    def test_a_refused_row_undoes_everything(self):
        self.create()
        self.copies.insert([{"id": "T-02"}])
        with self.assertRaisesRegex(TriggerRejected, r"copies: \('T-02',\)"):
            self.source.insert([{}, {}])
        with self.assertRaisesRegex(TriggerRejected, "n15 is not a date: 'soon'"):
            self.source.insert([{"id": "T-50", "type": 2}])
        self.assertEqual(self.source.estimated_rows(), 0)
        self.assertEqual(self.copies.estimated_rows(), 1)
        self.assertEqual(self.marked(), [])

    def test_a_handled_refusal_undoes_only_the_insert(self):
        self.create()
        self.copies.insert([{"id": "T-02"}])
        self.source.insert([{"type": 3}, {}])
        self.assertEqual(len(list(self.source.scan())), 2)
        self.assertEqual(len(list(self.copies.scan())), 1)
        [first, second] = self.marked()
        self.assertEqual(first, "insert 2")
        self.assertEqual(second, "copies: ('T-02',)")

    def test_triggers_of_the_target_fire(self):
        self.db.create_table("items", AFTER_ITEMS, ["id"])
        self.create()
        same = (TESTS / "typed_trigger" / "trigger.wasm").read_bytes()
        self.db.create_trigger("copies", "same", same, ["insert"])
        with watched() as run:
            self.source.insert([{}, {}])
        self.assertEqual([table for table, _, _ in run], ["typed", "copies"])
        self.assertEqual(len(list(self.copies.scan())), 2)

    def test_errors_of_the_database_stop_everything(self):
        self.create()
        failure = OSError("disk full")
        with (
            failing("write", failure, "copies"),
            self.assertRaises(OSError) as raised,
        ):
            self.source.insert([{"type": 3}])
        self.assertIs(raised.exception, failure)
        self.assertEqual(self.source.estimated_rows(), 0)
        self.assertEqual(self.marked(), [])

    def test_definitions_are_saved(self):
        self.create(update_of=["n1", "end_"])
        inserts = ("copies", "other.marks")
        expected = (Trigger("copy", EVERY, "after", ("n1", "end_"), inserts),)
        self.assertEqual(self.source.triggers, expected)
        self.db.flush()
        self.reopen()
        self.assertEqual(self.db.table("typed").triggers, expected)
        self.db.table("typed").insert([{}])
        self.assertEqual(self.marked(), ["insert 1"])
        self.db.drop_table("typed")
        for name in ("triggers", "trigger_update_columns", "trigger_insert_columns"):
            self.assertEqual(list(self.db.table(f"catalog.{name}").scan()), [], name)
        self.db.drop_table("copies")

    def test_the_target_is_protected(self):
        self.create()
        used = "used by trigger: typed.copy"
        for name in ("copies", "other.marks"):
            with self.assertRaisesRegex(ValueError, used):
                self.db.drop_table(name)
            with self.assertRaisesRegex(ValueError, used):
                self.db.rename_table(name, f"{name}_2")
        for change in (
            DropColumn("n3"),
            RenameColumn("n3", "n_3"),
            SetNullable("n3", False),
            SetNullable("r3", True),
        ):
            with self.assertRaisesRegex(ValueError, used):
                self.db.alter_table("copies", change)
        self.db.alter_table("copies", AddColumn(Column("z", "int8", default=3)))
        self.db.alter_table("copies", RenameColumn("z", "zz"))
        self.db.alter_table("copies", SetNullable("zz", True))
        self.db.alter_table("copies", SetNullable("zz", False))
        self.db.alter_table("copies", AddColumn(Column("y", "int8", nullable=True)))
        with self.assertRaisesRegex(ValueError, used):
            self.db.alter_table("copies", SetNullable("y", False))
        self.db.alter_table("copies", DropColumn("y"))
        self.db.rename_table("typed", "renamed")
        self.source.insert([{}])
        self.assertEqual([row["zz"] for row in self.copies.scan()], [3])
        self.db.drop_trigger("renamed", "copy")
        self.db.alter_table("copies", DropColumn("n3"))
        self.db.rename_table("copies", "copied")
        self.db.drop_table("copied")

    def test_the_target_must_match(self):
        [n3] = [c for c in TYPED if c.name == "n3"]
        others = [c for c in TYPED if c is not n3]
        for columns, message in (
            (others, "copies: The WASM has a column that the table lacks: n3"),
            ([*others, replace(n3, type="int64")], "n3 as option<s32> instead of"),
            ([*others, replace(n3, nullable=False)], "n3 as option<s32> instead of"),
            ([*TYPED, Column("z", "int8")], "copies: The WASM leaves out z"),
            (None, "unknown table: table-copies"),
        ):
            self.db.drop_table("copies")
            if columns is not None:
                self.db.create_table("copies", columns, ["id"])
            with self.subTest(message), self.assertRaisesRegex(ValueError, message):
                self.create()
            if columns is None:
                self.db.create_table("copies", TYPED, ["id"])
        self.db.create_table("_copies", TYPED, ["id"])
        with self.assertRaisesRegex(ValueError, "have the same name in WIT"):
            self.create()
        self.db.rename_table("_copies", "more")
        self.create()

    def test_a_trigger_may_insert_into_its_own_table(self):
        self.db.drop_table("typed")
        self.db.create_trigger("copies", "copy", INSERT, ["update"], "after")
        self.db.create_trigger("copies", "again", INSERT, ["delete"], "after")
        [key] = self.copies.insert([{"type": 1}])
        self.copies.update(key, {"n1": 1})
        self.copies.delete([key])
        found = [row["id"] for row in self.copies.scan()]
        self.assertEqual(found, ["T-02", "T-03"])
        self.db.drop_table("copies")

    def test_interfaces_that_do_not_match_the_wit(self):
        row = '(record (field "id" (option s32)) (field "line" string))'
        for name, parts, message in (
            ("table-other-marks", '(export "insert" (func))', "cannot import torva-db"),
            (
                "table-other-marks",
                f"""(type $r {row}) (export "row" (type $x (eq $r)))
                    (export "insert" (func (param "rows" (list $x))))""",
                "does not match the WIT: insert",
            ),
            (
                "table-other-marks",
                f"""(type $r {row}) (export "row" (type $x (eq $r)))
                    (export "insert" (func (param "rows" (list $x))
                        (result (result (error string)))))
                    (export "remove" (func))""",
                "does not match the WIT: remove",
            ),
            ("tables", '(export "insert" (func))', "cannot import torva-db"),
        ):
            text = f'(import "torva-db:trigger/{name}@1.0.0" (instance {parts}))'
            with self.subTest(message), self.assertRaisesRegex(ValueError, message):
                wasm = bytes(wat2wasm(f"(component {text})"))
                self.db.create_trigger("typed", "x", wasm, ["insert"], "after")

    def test_the_wit(self):
        wit = self.source.trigger_wit(["copies", "other.marks"])
        path = TESTS / "insert_trigger" / "typed.wit"
        self.assertEqual(wit, path.read_text())
        self.assertEqual(self.source.trigger_wit(), self.source.wit)
        self.assertEqual(self.source.trigger_wit(["copies"] * 2).count("import"), 2)
        with self.assertRaises(TypeError):
            self.source.trigger_wit("copies")
        with self.assertRaises(TableNotFound):
            self.source.trigger_wit(["nope"])
        with self.assertRaises(ReadOnlyTable):
            self.source.trigger_wit(["catalog.tables"])
        self.db.create_table("other_marks", MARKS, ["id"])
        with self.assertRaisesRegex(ValueError, "have the same name in WIT"):
            self.source.trigger_wit(["other.marks", "other_marks"])


class SQLTests(AfterTestCase):
    def setUp(self):
        super().setUp()
        self.db.close()
        self.connection = torva_db.connect(self.path)
        self.addCleanup(self.connection.close)
        self.db = self.connection._database
        self.steps, self.log = self.db.table("steps"), self.db.table("log")
        self.run_sql(
            "create table items (id int auto primary key, name text not null, n int, "
            "user_id int, seen timestamp not null default timestamp '2026-01-01 00:00:00+00:00')"
        )
        self.run_sql(
            "create trigger act after insert or update or delete on items as ?", AFTER
        )
        self.connection.commit()

    def run_sql(self, sql, *given):
        return self.connection.execute(sql, given)

    def found(self, sql):
        return self.run_sql(sql).fetchall()

    def test_definition(self):
        found = self.found("select name, timing, on_delete from catalog.triggers")
        self.assertEqual(found, [("act", "after", True)])
        with self.assertRaisesRegex(torva_db.dbapi.ProgrammingError, "BEFORE or AFTER"):
            self.run_sql("create trigger x during insert on items as ?", AFTER)

    def test_a_rejected_statement_is_undone(self):
        self.note("insert", "new.name")
        self.step("delete", "reject", "0")
        self.run_sql("insert into items (name) values ('a'), ('b')")
        with self.assertRaisesRegex(IntegrityError, r"not today: \(1,\)"):
            self.run_sql("delete from items")
        self.step("update", "panic")
        with self.assertRaisesRegex(OperationalError, "unreachable"):
            self.run_sql("update items set name = 'c'")
        self.connection.commit()
        self.assertEqual(self.found("select name from items"), [("a",), ("b",)])
        self.assertEqual(self.lines(), ["a", "b"])

    def test_returning_shows_the_inserted_rows(self):
        self.step("insert", "update items set name = 'changed' where id = 1")
        self.step("insert", "delete from items where id = 2")
        cursor = self.run_sql(
            "insert into items (name) values ('a'), ('b') returning id, name"
        )
        self.assertEqual(cursor.fetchall(), [(1, "a"), (2, "b")])
        self.assertEqual(cursor.rowcount, 2)
        self.assertEqual(self.found("select id, name from items"), [(1, "changed")])

    def test_a_failed_returning_inserts_nothing(self):
        self.run_sql("insert into items (name) values ('a')")
        with self.assertRaises(DataError):
            self.run_sql("insert into items (name) values ('b') returning 1 / (id - 2)")
        self.connection.commit()
        self.assertEqual(self.found("select name from items"), [("a",)])

    def test_executemany(self):
        self.note("insert", "new.name count")
        many = self.connection.executemany
        many("insert into items (name) values (?)", [("a",), ("b",)])
        self.assertEqual(self.lines(), ["a 2", "b 2"])


if __name__ == "__main__":
    unittest.main()
