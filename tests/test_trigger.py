import os
import pickle
import random
import tempfile
import unittest
from dataclasses import replace
from datetime import UTC, datetime, timedelta
from decimal import Decimal
from pathlib import Path
from typing import Any, cast

from wasmtime import wat2wasm

import torva_db
from torva_db import (
    AddColumn,
    Column,
    Database,
    DropColumn,
    ForeignKey,
    Index,
    RenameColumn,
    SetNullable,
    Trigger,
)
from torva_db.compiler import compile_source
from torva_db.dbapi import IntegrityError, OperationalError, ProgrammingError
from torva_db.errors import (
    DuplicateKey,
    ForeignKeyViolation,
    ReadOnlyTable,
    RowError,
    TriggerExists,
    TriggerFailed,
    TriggerNotFound,
    TriggerRejected,
)

from .disk import unsynced
from .engine import watched
from .trigger_tables import AFTER_ITEMS, ITEMS, NAMES, TYPED, VALUES

TESTS = Path(__file__).parent
WASM = (TESTS / "trigger" / "trigger.wasm").read_bytes()
TYPED_WASM = (TESTS / "typed_trigger" / "trigger.wasm").read_bytes()
EVERY = ("insert", "update", "delete")


class TriggerTestCase(unittest.TestCase):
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

    def reopen(self):
        self.db.close()
        self.db = Database.open(self.path, clock=self.clock)

    def items(self, *more, events=EVERY, name="items", **options):
        table = self.db.create_table(name, [*ITEMS, *more], ["id"], **options)
        self.db.create_trigger(name, "clean", WASM, events)
        return table

    def rows(self, name="items", *columns):
        columns = columns or ("id", "name", "size", "log")
        return [tuple(r.values()) for r in self.db.table(name).scan(None, columns)]


class DefinitionTests(TriggerTestCase):
    def refused(self, wasm, message, error: type[Exception] = ValueError):
        with self.assertRaisesRegex(error, message):
            self.db.create_trigger("t", "x", wasm, ["insert"])

    def setUp(self):
        super().setUp()
        self.db.create_table("t", ITEMS, ["id"])

    def test_triggers_are_listed_and_saved(self):
        table = self.db.table("t")
        self.db.create_trigger("t", "b", WASM, ["delete", "insert"])
        self.db.create_trigger("t", "a", WASM, ["update"])
        expected = (Trigger("a", ("update",)), Trigger("b", ("insert", "delete")))
        self.assertEqual(table.triggers, expected)
        self.db.flush()
        self.reopen()
        self.assertEqual(self.db.table("t").triggers, expected)
        with self.assertRaises(TriggerExists):
            self.db.create_trigger("t", "a", WASM, ["insert"])
        self.db.drop_trigger("t", "a")
        with self.assertRaises(TriggerNotFound):
            self.db.drop_trigger("t", "a")
        self.reopen()
        self.assertEqual(self.db.table("t").triggers, expected[1:])
        self.db.drop_table("t")
        self.assertEqual(list(self.db.table("catalog.triggers").scan()), [])
        self.assertEqual(list(self.db.table("catalog.trigger_columns").scan()), [])

    def test_names_and_events(self):
        for name in ("", "A", "a__b", "a-b"):
            with self.assertRaisesRegex(ValueError, "Invalid trigger name"):
                self.db.create_trigger("t", name, WASM, ["insert"])
        for events in ((), ("insert", "insert"), ("select",)):
            with self.assertRaisesRegex(ValueError, "one or more of"):
                self.db.create_trigger("t", "x", WASM, events)
        with self.assertRaises(TypeError):
            self.db.create_trigger("t", "x", WASM, cast(Any, "insert"))
        with self.assertRaises(ReadOnlyTable):
            self.db.create_trigger("catalog.tables", "x", WASM, ["insert"])

    def test_only_compiled_components_are_accepted(self):
        self.refused("(component)", "compiled WASM, not str", TypeError)
        self.refused(b"(component)", "requires compiled WASM")
        self.refused(b"", "requires compiled WASM")
        self.refused(wat2wasm("(module)"), "not a core module")
        self.refused(WASM[:-100], "Invalid WASM component")
        broken = bytearray(WASM)
        broken[5000:5100] = bytes(100)
        self.refused(bytes(broken), "Invalid WASM component")
        self.assertEqual(self.db.table("t").triggers, ())
        self.db.create_trigger("t", "x", cast(Any, bytearray(WASM)), ["insert"])

    def test_components_that_do_not_match_the_wit(self):
        lifted = """
            (core module $m (func (export "f") (result i32) i32.const 0))
            (core instance $i (instantiate $m))
            (func $f (result u32) (canon lift (core func $i "f")))
        """
        clock = "wasi:clocks/wall-clock@0.2.0"
        for text, message in (
            ("", "must export the function run"),
            (f'{lifted} (export "ran" (func $f))', "must export the function run"),
            (
                f'{lifted} (export "run" (func $f))',
                r"run does not match the WIT: func\(\) -> u32",
            ),
            (
                f'(import "{clock}" (instance (export "now" (func))))',
                f"cannot import {clock}",
            ),
            ('(import "log" (func))', "cannot import log"),
            (
                """(import "torva-db:trigger/database@1.0.0" (instance
                    (export "execute" (func))))""",
                "before trigger cannot import torva-db:trigger/database",
            ),
            (
                """(import "torva-db:trigger/types@1.0.0" (instance
                    (type $e (enum "insert" "update"))
                    (export "event" (type (eq $e)))))""",
                "does not match the WIT: event",
            ),
            (
                """(import "torva-db:trigger/types@1.0.0" (instance
                    (export "now" (func))))""",
                "does not match the WIT: now",
            ),
        ):
            with self.subTest(text):
                self.refused(wat2wasm(f"(component {text})"), message)

    def test_definitions_roll_back(self):
        with self.assertRaises(KeyError), self.db.transaction():
            self.db.create_trigger("t", "x", WASM, ["insert"])
            raise KeyError
        self.assertEqual(self.db.table("t").triggers, ())


class ChangeTests(TriggerTestCase):
    def test_insert(self):
        items = self.items()
        items.insert([{"id": 2, "name": " Pen "}, {"id": 1}])
        items.insert([{"id": 3}])
        self.assertEqual(
            self.rows(),
            [
                (1, "none", 2, "insert items;"),
                (2, "pen", 2, "insert items;"),
                (3, "none", 1, "insert items;"),
            ],
        )
        self.reopen()
        self.db.table("items").insert([{"id": 4, "name": "INK"}])
        self.assertEqual(self.rows()[3], (4, "ink", 1, "insert items;"))

    def test_update_and_upsert(self):
        items = self.items()
        items.insert([{"id": i, "name": f"N{i}"} for i in range(3)])
        items.update((0,), {"name": "NEW", "log": None})
        items.update_many([((1,), {"log": ""}), ((2,), {"id": 7}), ((9,), {})])
        items.upsert([{"id": 1, "name": "UP"}, {"id": 8, "name": "IN"}, {"id": 0}])
        self.assertEqual(
            self.rows("items", "id", "name", "size", "log", "was"),
            [
                (0, "none", 2, "update items;", "new"),
                (1, "up", 2, "update items;", "n1"),
                (7, "n2", 2, "insert items;update items;", "n2"),
                (8, "in", 1, "insert items;", None),
            ],
        )

    def test_values_are_checked_before_the_trigger(self):
        self.items(Column("extra", "string"))
        items = self.db.table("items")
        with watched() as run:
            for row, message in (
                ({"id": 1}, "Missing value for column: extra"),
                ({"id": 1, "extra": None}, "extra cannot be null"),
                ({"id": 1, "extra": "x", "name": None}, "name cannot be null"),
                ({"id": 1, "extra": "x", "nope": 1}, "Unknown columns: nope"),
                ({"id": 2**31, "extra": "x"}, "id is out of range for int32"),
            ):
                for write in (items.insert, items.upsert):
                    with self.assertRaisesRegex(ValueError, message):
                        write([row])
            self.assertEqual(run, [])
        items.insert([{"id": 1, "extra": "kept"}])
        items.update((1,), {"name": "B"})
        self.assertEqual(self.rows("items", "name", "extra"), [("b", "kept")])

    def test_only_the_chosen_events_fire(self):
        items = self.items(events=["update"])
        items.insert([{"id": 1, "name": "A"}])
        self.assertEqual(self.rows(), [(1, "A", None, None)])
        items.upsert([{"id": 1, "name": "B"}, {"id": 2, "name": "B"}])
        self.assertEqual(
            self.rows(), [(1, "b", 1, "update items;"), (2, "B", None, None)]
        )
        items.delete([(1,)])

    def test_one_batch_for_each_call(self):
        items = self.items()
        with watched() as run:
            items.insert({"id": i, "name": "x"} for i in range(500))
            items.update_many(((i,), {"name": "y"}) for i in range(500))
            items.delete((i,) for i in range(500))
            items.insert([])
            items.delete([(1,)])
        expected = [("items", event, 500) for event in EVERY]
        self.assertEqual(run, expected)

    def test_rejected_batches_change_nothing(self):
        items = self.items()
        items.insert([{"id": 1, "name": "a", "price": 1}])
        before = self.rows()
        message = r"items.clean: price is below zero: \(3,\)"
        with self.assertRaisesRegex(TriggerRejected, message):
            items.insert([{"id": 2}, {"id": 3, "price": -1}, {"id": 4}])
        with self.assertRaisesRegex(TriggerRejected, r"below zero: \(1,\)"):
            items.update((1,), {"price": -5, "id": 9})
        with self.assertRaisesRegex(TriggerRejected, "clean: not today$"):
            items.insert([{"id": 5, "fault": "no change"}])
        with self.assertRaisesRegex(TriggerFailed, "without an error message"):
            items.insert([{"id": 5, "fault": "no message"}])
        self.assertEqual(self.rows(), before)

    def test_every_error_is_reported(self):
        items = self.items()
        rows: list[dict[str, Any]] = [{"id": i, "price": i % 2 - 1} for i in range(24)]
        rows[3]["fault"] = "no change"
        with self.assertRaises(TriggerRejected) as raised:
            items.insert(rows)
        error = pickle.loads(pickle.dumps(raised.exception))
        self.assertEqual(error.trigger, "items.clean")
        below = [RowError("price is below zero", (i,)) for i in range(0, 24, 2)]
        expected = [*below[:2], RowError("not today"), *below[2:]]
        self.assertEqual(list(error.errors), expected)
        shown = "; ".join(map(str, expected[:10]))
        self.assertEqual(str(error), f"items.clean: {shown}; and 3 more")
        self.assertIn("(0,); price is below zero: (2,); not today; ", shown)
        self.assertEqual(self.rows(), [])
        with self.assertRaises(TriggerRejected) as raised:
            items.insert(rows[4:23:2])
        self.assertTrue(str(raised.exception).endswith(": (22,)"))

    def test_delete(self):
        items = self.items()
        items.insert({"id": i, "locked": i == 2} for i in range(4))
        with self.assertRaisesRegex(TriggerRejected, r"the row is locked: \(2,\)"):
            items.delete([(1,), (2,)])
        self.assertEqual(items.delete([(1,), (3,), (9,)]), 2)
        self.assertEqual([row[0] for row in self.rows()], [0, 2])

    def test_faults(self):
        items = self.items()
        for fault, message in (
            ("panic", "unreachable"),
            ("loop", "all fuel consumed"),
            ("memory", "unreachable"),
            ("missing row", "0 rows returned instead of 1"),
            ("extra row", "2 rows returned instead of 1"),
            ("bad date", "day is not a date: 'soon'"),
        ):
            with (
                self.subTest(fault),
                self.assertRaisesRegex(TriggerFailed, f"items.clean: .*{message}"),
            ):
                items.insert([{"id": 1, "fault": fault}])
        self.assertEqual(self.rows(), [])
        items.insert([{"id": 1}])
        self.assertEqual(len(self.rows()), 1)

    def test_every_type_arrives_and_returns(self):
        given = {
            f"{kind}{i}": value
            for i, value in enumerate(VALUES.values())
            for kind in "nr"
        }
        rows = [given, {}, {"id": "T-09", "type": 5, "from": 6, "_2x": 7}]
        for name in ("plain", "fired"):
            table = self.db.create_table(name, TYPED, ["id"])
            if name == "fired":
                self.db.create_trigger(name, "same", TYPED_WASM, EVERY)
            keys = table.insert(rows)
            self.assertEqual(keys, [("T-01",), ("T-02",), ("T-09",)])
            table.update((keys[0]), {"n0": False, "end_": 9})
            table.update((keys[1]), {"n12": b"", "r12": b"", "n11": ""})
            self.assertEqual(table.insert([{}]), [("T-10",)])
        fired = [repr(row) for row in self.db.table("fired").scan()]
        self.assertEqual(fired, [repr(r) for r in self.db.table("plain").scan()])
        last = self.db.table("fired").get(("T-09",), NAMES)
        expected = {**dict(zip(NAMES, range(9))), "type": 5, "from": 6, "_2x": 7}
        self.assertEqual(last, expected)

    def test_a_trigger_that_changes_the_key(self):
        table = self.items()
        self.assertEqual(table.insert([{"id": 1, "fault": "new key"}]), [(101,)])
        with self.assertRaises(DuplicateKey):
            table.insert([{"id": 1, "fault": "new key"}])
        table.update((101,), {"size": 1})
        self.assertEqual(self.rows("items", "id"), [(201,)])
        with self.assertRaisesRegex(TriggerFailed, "cannot change id here"):
            table.upsert([{"id": 201, "fault": "new key"}])
        with self.assertRaisesRegex(TriggerFailed, "cannot change id here"):
            table.upsert([{"id": 5, "fault": "new key"}])

    def test_sequences_follow_keys_set_by_a_trigger(self):
        columns = [Column("id", "int32", auto=True), *ITEMS[1:]]
        table = self.db.create_table("n", columns, ["id"])
        self.db.create_trigger("n", "x", WASM, EVERY)
        self.assertEqual(table.insert([{"fault": "new key"}]), [(101,)])
        self.assertEqual(table.insert([{}]), [(102,)])

    def test_triggers_run_in_order_of_name(self):
        items = self.items(events=["insert"])
        self.db.create_trigger("items", "a", WASM, EVERY)
        items.insert([{"id": 1}])
        self.assertEqual(self.rows()[0][3], "insert items;insert items;")
        items.update((1,), {"log": ""})
        self.assertEqual(self.rows()[0][3], "update items;")

    def test_constraints_are_checked_after_the_trigger(self):
        self.items(
            Column("label", "string", nullable=True, computed="upper(name)"),
            indexes=[Index("one", ("name",), unique=True)],
        )
        items = self.db.table("items")
        items.insert([{"id": 1, "name": "A"}])
        with self.assertRaises(DuplicateKey):
            items.insert([{"id": 2, "name": " a "}])
        self.assertEqual(self.rows("items", "label"), [("A",)])

    def test_schema_changes(self):
        items = self.items(Column("spare", "string", nullable=True))
        items.insert([{"id": 1, "name": "A"}])
        for change in (
            DropColumn("size"),
            RenameColumn("log", "note"),
            SetNullable("size", False),
            SetNullable("name", True),
        ):
            with self.assertRaisesRegex(ValueError, "used by trigger: clean"):
                self.db.alter_table("items", change)
        self.db.alter_table(
            "items",
            DropColumn("spare"),
            AddColumn(Column("added", "string", default="new")),
        )
        self.db.alter_table("items", RenameColumn("added", "extra"))
        self.db.alter_table("items", SetNullable("extra", True))
        self.db.rename_table("items", "things")
        self.db.create_schema("s")
        self.db.table("things").update((1,), {"name": "B"})
        self.assertEqual(self.rows("things", "name", "extra"), [("b", "new")])
        self.items(name="s.items").insert([{"id": 1}])
        self.assertEqual(self.rows("s.items")[0][3], "insert s.items;")
        self.reopen()
        with self.db.transaction():
            self.db.drop_trigger("things", "clean")
            self.db.alter_table("things", RenameColumn("log", "note"))
        with self.assertRaisesRegex(ValueError, "column that the table lacks: log"):
            self.db.create_trigger("things", "clean", WASM, EVERY)

    def test_transactions_and_savepoints(self):
        items = self.items()
        with self.db.transaction():
            items.insert([{"id": 1, "name": "A"}])
            with self.assertRaises(TriggerFailed), self.db.savepoint():
                items.insert([{"id": 2, "fault": "panic"}])
            with self.assertRaises(KeyError), self.db.savepoint():
                self.db.drop_trigger("items", "clean")
                raise KeyError
            items.insert([{"id": 3, "name": "C"}])
        self.assertEqual(self.rows("items", "id", "name"), [(1, "a"), (3, "c")])

    def test_other_handles_and_processes(self):
        self.items()
        with Database.open(self.path) as other:
            other.table("items").insert([{"id": 1, "name": "A"}])
            self.assertEqual(self.rows("items", "name"), [("a",)])
            self.db.drop_trigger("items", "clean")
            other.table("items").insert([{"id": 2, "name": "B"}])
        self.db.create_trigger("items", "clean", WASM, EVERY)
        child = os.fork()
        if child == 0:
            code = 1
            try:
                with Database.open(self.path) as db:
                    try:
                        db.table("items").insert([{"id": 4, "fault": "panic"}])
                    except TriggerFailed:
                        db.table("items").insert([{"id": 3, "name": "C"}])
                        code = 0
            finally:
                os._exit(code)
        self.assertEqual(os.waitpid(child, 0)[1], 0)
        self.assertEqual(self.rows("items", "name"), [("a",), ("B",), ("c",)])


class WitTests(TriggerTestCase):
    def table(self, *columns, name="t"):
        return self.db.create_table(name, [Column("id", "int32"), *columns], ["id"])

    def test_the_wit_follows_the_table(self):
        for name, columns, path in (
            ("items", ITEMS, "trigger/items.wit"),
            ("after", AFTER_ITEMS, "after_trigger/items.wit"),
            ("typed", TYPED, "typed_trigger/typed.wit"),
        ):
            with self.subTest(name):
                table = self.db.create_table(name, columns, ["id"])
                self.assertEqual(table.wit, (TESTS / path).read_text())
        table = self.table(
            Column("price", "decimal(12,2)"),
            Column("tax", "decimal(12,2)", computed="round(price * 0.2, 2)"),
        )
        self.assertIn("{\n    id: s32,\n    price: decimal,\n  }", table.wit)
        self.db.alter_table("t", AddColumn(Column("use", "bool", nullable=True)))
        self.assertIn("    price: decimal,\n    %use: option<bool>,\n", table.wit)

    def test_capital_letters_in_wit(self):
        names = {
            "orderId": "order-id",
            "UserID": "user-id",
            "HTTPServer": "http-server",
            "line2Total": "line2-total",
            "Use": "%use",
            "A": "a",
            "_X_yZ": "x-y-z",
            "_9A": "c9-a",
            "sales__Region": "sales-region",
        }
        table = self.table(*(Column(name, "int8") for name in names))
        for name in names.values():
            self.assertIn(f"    {name}: s8,\n", table.wit)
        self.assertEqual(table.wit.count("///"), 1)
        self.assertIn("    /// sales__Region\n    sales-region: s8,\n", table.wit)
        self.table(Column("Size", "int8"), name="lineItems")
        self.assertIn("interface table-line-items {", table.trigger_wit(["lineItems"]))

    def test_names_that_clash_in_wit(self):
        for first, second in (
            ("a", "_a"),
            ("a_", "a"),
            ("_a", "a_"),
            ("_2", "c2"),
            *(("order_id", "orderId"), ("userId", "user_ID")),
            ("sales__Region", "sales_Region"),
        ):
            message = f"{first} and {second} have the same name in WIT"
            columns = Column(first, "int8"), Column(second, "int8", default=0)
            with self.subTest(first), self.assertRaisesRegex(ValueError, message):
                self.table(*columns)
            self.table(columns[0])
            with self.assertRaisesRegex(ValueError, message):
                self.db.alter_table("t", AddColumn(columns[1]))
            self.db.drop_table("t")
        self.table(Column("a_1", "int8"), Column("a1", "int8"), Column("_1", "int8"))

    def test_computed_columns_are_left_out(self):
        columns = [c for c in ITEMS if c.name != "was"]
        was = Column("was", "string", nullable=True, computed="upper(name)")
        self.db.create_table("t", [*columns, was], ["id"])
        with self.assertRaisesRegex(ValueError, "column that the table lacks: was"):
            self.db.create_trigger("t", "x", WASM, EVERY)

    def test_every_column_must_match(self):
        for i, column in enumerate(ITEMS):
            others = [c for c in ITEMS if c is not column]
            changed = replace(column, type="int16", default=None)
            nullable = replace(column, nullable=not column.nullable, default=None)
            cases = [
                ([], "column that the table lacks"),
                ([changed], " instead of .*s16"),
            ]
            if i:
                cases.append(([nullable], f"WASM has {column.name} as "))
            for added, message in cases:
                key = "id" if i else (added[0].name if added else "name")
                columns = [*added, *others]
                if not i and added:
                    columns = [*others, *added]
                self.db.create_table("t", columns, [key])
                with (
                    self.subTest(column.name, message=message),
                    self.assertRaisesRegex(ValueError, message),
                ):
                    self.db.create_trigger("t", "x", WASM, EVERY)
                self.db.drop_table("t")
        self.items(name="more")
        self.db.create_table("t", [*reversed(ITEMS), Column("z", "string")], ["id"])
        self.db.create_trigger("t", "x", WASM, EVERY)
        self.db.table("t").insert([{"id": 1, "name": " A ", "z": "kept"}])
        self.assertEqual(self.rows("t", "name", "z"), [("a", "kept")])


class UpdateOfTests(TriggerTestCase):
    def table(self, *columns, update_of=("price", "name"), **options):
        table = self.db.create_table("items", [*ITEMS, *columns], ["id"], **options)
        self.db.create_trigger("items", "clean", WASM, EVERY, "before", update_of)
        table.insert({"id": i, "name": f"n{i}"} for i in range(4))
        return table

    def fired(self):
        table = self.db.table("items")
        found = [
            (row["id"], row["size"])
            for row in table.scan()
            if (row["log"] or "").endswith("update items;")
        ]
        self.db.drop_trigger("items", "clean")
        table.update_many(((row["id"],), {"log": None}) for row in list(table.scan()))
        self.db.create_trigger(
            "items", "clean", WASM, EVERY, "before", ["price", "name"]
        )
        return found

    def test_only_changed_columns_count(self):
        items = self.table()
        self.assertEqual(self.fired(), [])
        items.update((1,), {"day": datetime(2026, 1, 1).date(), "was": "x"})
        items.update((1,), {"price": 0, "name": "n1"})
        self.assertEqual(self.fired(), [])
        changes = [((0,), {"price": 5}), ((1,), {"was": " A "}), ((2,), {"name": "Z"})]
        items.update_many(changes)
        self.assertEqual(self.rows("items", "name", "was")[1], ("n1", " A "))
        self.assertEqual(self.fired(), [(0, 2), (2, 2)])
        rows = [{"id": i, "name": "z", "price": 5} for i in (0, 2, 3, 9)]
        items.upsert(rows)
        self.assertEqual(self.fired(), [(0, 3), (2, 3), (3, 3)])
        items.upsert(rows)
        self.assertEqual(self.fired(), [])

    def test_the_wasm_is_not_called_without_changes(self):
        items = self.table()
        with watched() as run:
            items.update((1,), {"was": "x"})
            items.update((9,), {"price": 1})
        self.assertEqual(run, [])

    def test_a_rejection_names_the_right_row(self):
        items = self.table()
        changes = [((i,), {"was": "x"} if i < 3 else {"price": -1}) for i in range(4)]
        with self.assertRaisesRegex(TriggerRejected, r"below zero: \(3,\)"):
            items.update_many(changes)
        self.assertEqual(self.rows("items", "was"), [(None,)] * 4)

    def test_earlier_triggers_count(self):
        items = self.table(update_of=["log"])
        items.update((1,), {"was": "x"})
        self.assertEqual(self.rows()[1][3], "insert items;")
        self.db.create_trigger("items", "a", WASM, ["update"])
        items.update((1,), {"was": "x"})
        self.assertEqual(self.rows()[1][3], "insert items;update items;update items;")

    def test_changes_are_compared_as_stored(self):
        columns = [
            Column("ratio", "float64", nullable=True),
            Column("data", "bytes", nullable=True),
            Column("code", "string", nullable=True, mask="C-##"),
            Column("cost", "decimal(5,2)", nullable=True),
        ]
        items = self.table(*columns, update_of=[c.name for c in columns])
        steps = (
            ({"ratio": float("nan")}, 1),
            ({"ratio": float("nan")}, 0),
            ({"ratio": 0.0}, 1),
            ({"ratio": 0}, 0),
            ({"data": b""}, 1),
            ({"data": bytearray()}, 0),
            ({"data": None}, 1),
            ({"code": "C-01"}, 1),
            ({"code": "C-01"}, 0),
            ({"code": "C-02"}, 1),
            ({"cost": 1}, 1),
            ({"cost": Decimal("1.00")}, 0),
            ({"cost": Decimal("1.01")}, 1),
        )
        for changes, calls in steps:
            with (
                self.subTest(changes),
                watched() as run,
            ):
                items.update((1,), changes)
                self.assertEqual(len(run), calls)

    def test_keys_and_cascades(self):
        users = self.db.create_table("users", [Column("id", "int32")], ["id"])
        users.insert({"id": i} for i in range(4))
        key = ForeignKey("of_user", ("user",), "users", ("id",), "set null")
        items = self.table(
            Column("user", "int32", nullable=True),
            update_of=["id", "user"],
            foreign_keys=[key],
        )
        items.upsert({"id": i, "name": f"n{i}", "user": i} for i in range(4))
        items.update((3,), {"id": 5})
        items.update((0,), {"price": 5})
        users.delete([(1,)])
        logs = [row[3].count("update") for row in self.rows()]
        self.assertEqual(logs, [1, 1 + 1, 1, 1 + 1])

    def test_definitions(self):
        items = self.table(Column("tax", "int64", computed="price * 2"))
        expected = (Trigger("clean", EVERY, "before", ("price", "name")),)
        self.assertEqual(items.triggers, expected)
        self.db.flush()
        self.reopen()
        self.assertEqual(self.db.table("items").triggers, expected)
        for columns, events, message in (
            (["nope"], EVERY, "Unknown column: nope"),
            (["price", "price"], EVERY, "distinct columns"),
            (["tax"], EVERY, "cannot use a computed column: tax"),
            (["price"], ["insert", "delete"], "needs a trigger on update"),
        ):
            with self.subTest(message), self.assertRaisesRegex(ValueError, message):
                self.db.create_trigger("items", "x", WASM, events, "before", columns)
        with self.assertRaisesRegex(TypeError, "not a string"):
            self.db.create_trigger("items", "x", WASM, EVERY, "before", "price")
        self.db.drop_table("items")
        found = list(self.db.table("catalog.trigger_update_columns").scan())
        self.assertEqual(found, [])

    def test_columns_outside_the_wasm(self):
        items = self.table(Column("spare", "int32", default=0), update_of=["spare"])
        with self.assertRaisesRegex(ValueError, "used by trigger: clean"):
            self.db.alter_table("items", DropColumn("spare"))
        self.db.alter_table("items", RenameColumn("spare", "kept"))
        self.assertEqual(items.triggers[0].update_of, ("kept",))
        items.update((1,), {"kept": 1})
        items.update((1,), {"price": 1})
        self.assertEqual(self.rows()[1][3], "insert items;update items;")

    def test_random_changes(self):
        rng = random.Random(6)
        items = self.table()
        model = {i: (f"n{i}", 0, 0) for i in range(4)}
        for _ in range(150):
            keys = rng.sample(range(8), rng.randrange(1, 6))
            rows = {i: (rng.choice("ab"), rng.randrange(2)) for i in keys}
            if rng.random() < 0.5:
                given = [{"id": i, "name": n, "price": p} for i, (n, p) in rows.items()]
                kept = {i: r["log"] for i in keys if (r := items.get((i,)))}
                items.upsert({**row, "log": kept.get(row["id"])} for row in given)
                for i, (name, price) in rows.items():
                    old = model.get(i, (name, price, 0))
                    model[i] = (name, price, old[2] + (old[:2] != (name, price)))
            else:
                items.update_many(((i,), {"price": p}) for i, (_, p) in rows.items())
                for i, (_, price) in rows.items():
                    if i in model:
                        name, old, count = model[i]
                        model[i] = (name, price, count + (old != price))
            found = {
                row["id"]: (row["name"], row["price"], row["log"].count("update"))
                for row in items.scan()
            }
            self.assertEqual(found, model)


UNDO = """class Undo(BeforeUpdate[Item]):
    def before_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            change.new.user = change.old.user
"""


class CascadeTests(TriggerTestCase):
    def family(self, action):
        users = self.db.create_table("users", [Column("id", "int32")], ["id"])
        users.insert({"id": i} for i in range(4))
        key = ForeignKey("of_user", ("user",), "users", ("id",), action)
        kids = self.items(
            Column("user", "int32", nullable=True),
            foreign_keys=[key],
        )
        kids.insert({"id": i, "user": i % 4} for i in range(8))
        return users, kids

    def test_cascaded_deletes_fire(self):
        users, kids = self.family("cascade")
        kids.update((5,), {"locked": True})
        with self.assertRaisesRegex(TriggerRejected, r"locked: \(5,\)"):
            users.delete([(0,), (1,)])
        self.assertEqual(users.estimated_rows(), 4)
        with watched() as run:
            users.delete([(0,), (2,)])
        self.assertEqual([changes for _, _, changes in run], [4])
        self.assertEqual(self.rows("items", "id"), [(1,), (3,), (5,), (7,)])

    def test_set_null_fires_an_update(self):
        users, kids = self.family("set null")
        kids.update((1,), {"log": None})
        users.delete([(1,), (2,)])
        found = self.rows("items", "id", "user", "size", "log")
        self.assertEqual(found[1], (1, None, 4, "update items;update items;"))
        self.assertEqual(found[2], (2, None, 4, "insert items;update items;"))
        self.assertEqual(found[3], (3, 3, 8, "insert items;"))
        kids.update((3,), {"fault": "x"})
        self.db.drop_trigger("items", "clean")
        kids.update((3,), {"fault": "new key"})
        self.db.create_trigger("items", "clean", WASM, EVERY)
        with self.assertRaisesRegex(TriggerFailed, "cannot change id here"):
            users.delete([(3,)])

    def test_a_trigger_cannot_break_a_foreign_key(self):
        users, _ = self.family("set null")

        self.db.drop_trigger("items", "clean")
        undo = compile_source(UNDO, self.db.table("items").wit)
        self.db.create_trigger("items", "undo", undo.wasm, ["update"])
        with self.assertRaises(ForeignKeyViolation):
            users.delete([(1,)])
        self.assertEqual(len(self.rows("users", "id")), 4)

    def test_expired_rows(self):
        start = datetime(2026, 1, 1, tzinfo=UTC)
        self.now = start
        items = self.items(
            Column("seen", "timestamp"),
            indexes=[Index("by_seen", ("seen",))],
            ttl=torva_db.TTL("seen", timedelta(hours=1)),
        )
        items.insert({"id": i, "seen": start, "locked": i == 1} for i in range(3))
        self.now = start + timedelta(hours=1)
        self.assertEqual(self.rows("items", "id"), [(1,)])
        items.update((1,), {"locked": False})
        self.assertEqual(self.rows("items", "id"), [])

    def test_cascades_match_single_steps(self):
        rng = random.Random(5)
        users, kids = self.family("cascade")
        model = {row[0]: row[1] for row in self.rows("items", "id", "user")}
        for _ in range(60):
            gone = {rng.randrange(4) for _ in range(2)}
            users.delete([(i,) for i in gone])
            model = {i: u for i, u in model.items() if u not in gone}
            self.assertEqual(dict(self.rows("items", "id", "user")), model)
            users.upsert({"id": i} for i in gone)
            for i in range(3):
                id, user = rng.randrange(20), rng.randrange(4)
                kids.upsert([{"id": id, "user": user}])
                model[id] = user


class SQLTests(TriggerTestCase):
    def setUp(self):
        super().setUp()
        self.db.close()
        self.connection = torva_db.connect(self.path, autocommit=True)
        self.addCleanup(self.connection.close)
        self.run_sql(
            "create table items (id int auto primary key, name text not null, "
            "size int, price int not null default 0, log text, was text, "
            "locked bool not null default false, day date, fault text)"
        )
        self.create = "create trigger clean before insert or update on items as ?"

    def run_sql(self, sql, *given):
        return self.connection.execute(sql, given)

    def found(self, sql):
        return self.connection.execute(sql).fetchall()

    def test_triggers(self):
        self.run_sql(self.create, WASM)
        table = self.connection._database.table("items")
        self.assertEqual(table.triggers, (Trigger("clean", ("insert", "update")),))
        cursor = self.run_sql(
            "insert into items (name) values (' A '), ('B') returning id, name, size"
        )
        self.assertEqual(cursor.fetchall(), [(1, "a", 2), (2, "b", 2)])
        self.run_sql("insert into items (name) values ('c')")
        self.run_sql("update items set name = 'D', log = null where id < 3")
        self.assertEqual(
            self.found("select name, size, log from items where id = 1"),
            [("d", 2, "update items;")],
        )
        with self.assertRaisesRegex(IntegrityError, r"below zero: \(2,\)"):
            self.run_sql("update items set price = 1 - id")
        with self.assertRaisesRegex(IntegrityError, "price cannot be null"):
            self.run_sql("update items set price = null")
        with self.assertRaisesRegex(OperationalError, "unreachable"):
            self.run_sql("update items set fault = 'panic'")
        found = self.found("select name, on_insert, on_delete from catalog.triggers")
        self.assertEqual(found, [("clean", True, False)])
        self.run_sql("drop trigger clean on items")
        with self.assertRaisesRegex(IntegrityError, "Missing values for items: name"):
            self.run_sql("insert into items (price) values (1)")
        with self.assertRaisesRegex(ProgrammingError, "TriggerNotFound"):
            self.run_sql("drop trigger clean on items")

    def test_update_of(self):
        self.run_sql(
            "create trigger clean before update of price, name or insert on items as ?",
            WASM,
        )
        [trigger] = self.connection._database.table("items").triggers
        expected = Trigger("clean", ("insert", "update"), "before", ("price", "name"))
        self.assertEqual(trigger, expected)
        self.run_sql("insert into items (name) values ('a'), ('b')")
        self.run_sql("update items set was = 'x', price = 1 - id where id = 1")
        self.run_sql("update items set price = 1 where id = 2")
        found = self.found("select was, size from items order by id")
        self.assertEqual(found, [("x", 2), ("b", 1)])
        for events, message in (
            ("insert of price", "ON"),
            ("update of", "a column name"),
            ("update of price,", "a column name"),
            ("update of nope", "Unknown column: nope"),
            ("update of price or update of name", "one or more of"),
        ):
            with (
                self.subTest(events),
                self.assertRaisesRegex(ProgrammingError, message),
            ):
                self.run_sql(f"create trigger x before {events} on items as ?", WASM)

    def test_executemany_inserts_one_batch(self):
        self.run_sql(self.create, WASM)
        many = self.connection.executemany
        cursor = many("insert into items (name) values (?), ('B')", [("A",), ("C",)])
        self.assertEqual(cursor.rowcount, 4)
        found = self.found("select name, size from items order by id")
        self.assertEqual(found, [("a", 4), ("b", 4), ("c", 4), ("b", 4)])
        self.assertEqual(many("insert into items (name) values (?)", []).rowcount, 0)
        many("update items set price = price + ? where id = ?", [(1, 1), (2, 1)])
        self.assertEqual(self.found("select price from items where id = 1"), [(3,)])

    def test_bad_statements(self):
        for sql, given, message in (
            (self.create, "(component)", "compiled WASM, not str"),
            (self.create, None, "compiled WASM, not NoneType"),
            (self.create, b"x", "requires compiled WASM"),
            (self.create.replace("before", "after"), WASM, "not after-trigger"),
            (self.create.replace("update", "select"), WASM, "INSERT, UPDATE or DELETE"),
            (self.create.replace("update", "insert"), WASM, "one or more of"),
            (self.create.replace("items", "nope"), WASM, "TableNotFound"),
            (self.create.replace("clean", "a__b"), WASM, "Invalid trigger name"),
        ):
            with self.subTest(sql), self.assertRaisesRegex(ProgrammingError, message):
                self.run_sql(sql, given)


if __name__ == "__main__":
    unittest.main()
