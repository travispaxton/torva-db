import re
import subprocess
import sys
import tempfile
import unittest
from datetime import UTC, datetime
from decimal import Decimal
from pathlib import Path

from torva_db import Column, Database
from torva_db.compiler import (
    CompileError,
    WitError,
    analyze_source,
    compile_source,
)
from torva_db.compiler.wit import read
from torva_db.errors import TriggerFailed, TriggerRejected

from .trigger_tables import TYPED, VALUES

EXAMPLES = Path(__file__).parent.parent / "examples"
WIT = EXAMPLES / "orders.wit"
TIDY = EXAMPLES / "tidy_order" / "torva"
AVATAR = EXAMPLES / "check_avatar" / "torva"
SOURCES = {
    EXAMPLES / "text" / "text.py": ((), "class"),
    TIDY / "tidy_order.py": (("--wit", TIDY / "orders.wit"), "before insert or update"),
    AVATAR / "check_avatar.py": (
        ("--wit", AVATAR / "users.wit"),
        "before insert or update",
    ),
    EXAMPLES / "log_orders" / "torva" / "log_orders.py": (
        ("--wit", WIT),
        "after insert or update or delete",
    ),
}
EVERY = ("insert", "update", "delete")
ITEMS = [
    Column("id", "int32"),
    Column("name", "string", default="x"),
    Column("size", "int8", nullable=True),
    Column("count", "uint32", default=0),
    Column("unitPrice", "decimal(9,2)", default=Decimal(1)),
    Column("class", "string", default="c"),
]


def indented(body):
    return "\n".join(f"            {line}" for line in body.splitlines())


LOG = [
    Column("id", "int32", auto=True),
    Column("line", "string"),
    Column("extra", "string", nullable=True, default="x"),
    Column("flag", "bool", default=False),
    Column("size", "uint8", nullable=True),
    Column("cost", "decimal(9,2)", nullable=True),
    Column("ratio", "float32", nullable=True),
    Column("seenAt", "timestamp", nullable=True),
]


def logging(body, after=""):
    return f"""class T(AfterInsert[Item]):
    def after_insert(self, new: list[Item]) -> None:
        log: list[Log] = []
        for item in new:
{indented(body)}
        Database.insert(log)
{after}"""


def inserting(body, after=""):
    return f"""class T(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
{indented(body)}
{after}"""


ALL = """class T(BeforeInsert[Item], BeforeUpdate[Item], BeforeDelete[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            item.name = "inserted"

    def before_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            change.new.name = change.old.name + ">" + change.new.name
            if change.new.count < change.old.count:
                change.old.add_error("old")
                change.new.add_error("new")

    def before_delete(self, old: list[Item]) -> None:
        for item in old:
            if item.name == "keep":
                item.add_error("keep this one")
"""


class CompilerTestCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name)
        self.db = Database.create(self.path / "db", sync=False)
        self.addCleanup(self.db.close)
        self.items = self.db.create_table("items", ITEMS, ["id"])

    def trigger(self, source, events=("insert",), table="items", targets=()):
        made = compile_source(source, self.db.table(table).trigger_wit(targets))
        self.db.create_trigger(table, "t", made.wasm, events, made.timing)

    def rejected(self, change, *given):
        with self.assertRaises(TriggerRejected) as caught:
            change(*given)
        return [(error.message, error.key) for error in caught.exception.errors]


class RowTests(CompilerTestCase):
    def test_every_column_type(self):
        columns = [column for column in TYPED if column.name != "end_"]
        typed = self.db.create_table("typed", columns, ["id"])
        plain = self.db.create_table("plain", columns, ["id"])
        source = "class T(BeforeInsert[Typed]):\n"
        source += "    def before_insert(self, new: list[Typed]) -> None:\n"
        self.trigger(source + "        pass\n", table="typed")
        largest = list(VALUES).index("uint64")
        rows = [
            {f"r{largest}": 2**63 - 1},
            {
                f"{kind}{i}": 2**63 - 1 if i == largest else value
                for i, value in enumerate(VALUES.values())
                for kind in "nr"
            },
        ]
        typed.insert(rows)
        plain.insert(rows)
        self.assertEqual(list(typed.scan()), list(plain.scan()))
        self.assertEqual(len(list(typed.scan())), 2)

    def test_bytes(self):
        columns = [
            Column("id", "int32"),
            Column("data", "bytes"),
            Column("more", "bytes", nullable=True),
            Column("text", "string", default=""),
        ]
        files = self.db.create_table("files", columns, ["id"])
        source = """class T(BeforeInsert[Files], BeforeUpdate[Files]):
    def before_insert(self, new: list[Files]) -> None:
        for file in new:
            more = file.more
            if more is None:
                file.more = bytes([len(file.data), 255])
            else:
                file.data += more
            file.text = file.data.hex()
            try:
                file.text += file.data.decode()
            except ValueError as e:
                file.add_error(str(e))

    def before_update(self, changes: list[Change[Files]]) -> None:
        for change in changes:
            if change.new.data != change.old.data:
                change.old.data = b"changed"
"""
        self.trigger(source, ("insert", "update"), "files")
        files.insert([{"id": 1, "data": b""}, {"id": 2, "data": b"a", "more": b"\0b"}])
        self.assertEqual(
            [tuple(row.values()) for row in files.scan()],
            [(1, b"", b"\0\xff", ""), (2, b"a\0b", b"\0b", "610062a\0b")],
        )
        message = "'utf-8' codec can't decode byte 0xff in position 1: "
        self.assertEqual(
            self.rejected(files.insert, [{"id": 3, "data": b"a\xff"}]),
            [(message + "invalid start byte", (3,))],
        )
        files.update((1,), {"data": b"", "text": "same"})
        self.assertEqual(
            self.rejected(files.update, (1,), {"data": b"\0"}),
            [("old rows can't be changed", (1,))],
        )

    def test_every_event(self):
        self.trigger(ALL, EVERY)
        self.items.insert([{"id": 1, "count": 5}, {"id": 2}])
        self.items.update((1,), {"name": "b"})
        self.assertEqual(self.items.get((1,), ["name"]), {"name": "inserted>b"})
        self.assertEqual(
            self.rejected(self.items.update, (1,), {"count": 4}),
            [("new", (1,)), ("old", (1,))],
        )
        self.db.drop_trigger("items", "t")
        self.items.update((2,), {"name": "keep"})
        self.trigger(ALL, EVERY)
        self.assertEqual(
            self.rejected(self.items.delete, [(1,), (2,)]), [("keep this one", (2,))]
        )
        self.items.delete([(1,)])
        self.assertEqual([row["id"] for row in self.items.scan()], [2])

    def test_every_bad_row_is_reported(self):
        self.trigger(
            inserting(
                'if item.count == 0:\n    item.add_error("none")\n'
                'if item.name == "x":\n    item.add_error(f"named {item.name}")'
            )
        )
        rows = [{"id": 1}, {"id": 2, "count": 1, "name": "y"}, {"id": 3, "count": 1}]
        self.assertEqual(
            self.rejected(self.items.insert, rows),
            [("none", (1,)), ("named x", (1,)), ("named x", (3,))],
        )
        self.assertEqual(list(self.items.scan()), [])

    def test_ranges(self):
        self.trigger(
            inserting(
                "size = item.size\nif size is not None:\n    item.size = size + 1\n"
                "item.count -= 1"
            )
        )
        self.items.insert([{"id": 1, "size": 126, "count": 1}, {"id": 2, "count": 1}])
        self.assertEqual([r["size"] for r in self.items.scan()], [127, None])
        self.assertEqual(
            self.rejected(self.items.insert, [{"id": 3, "size": 127, "count": 0}]),
            [("size is out of range: 128", (3,)), ("count is out of range: -1", (3,))],
        )

    def test_raised_errors_reject_the_batch(self):
        self.trigger(inserting("item.count = 10 // item.count"))
        with self.assertRaisesRegex(TriggerRejected, "zero"):
            self.items.insert([{"id": 1, "count": 1}, {"id": 2}])
        self.assertEqual(list(self.items.scan()), [])
        self.items.insert([{"id": 1, "count": 3}])
        self.assertEqual(self.items.get((1,), ["count"]), {"count": 3})

    def test_rows_cannot_be_added_or_removed(self):
        source = inserting("pass").replace("            pass", "            break")
        self.trigger(source + "        new.append(new[0])\n")
        with self.assertRaisesRegex(
            TriggerRejected, "can't add, remove or replace rows"
        ):
            self.items.insert([{"id": 1}])

    def test_old_rows_cannot_be_changed(self):
        source = """class T(BeforeUpdate[Item]):
    def before_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            change.old.name = "changed"
"""
        self.trigger(source, ["update"])
        self.items.insert([{"id": 1}])
        found = self.rejected(self.items.update, (1,), {"count": 4})
        self.assertEqual(found, [("old rows can't be changed", (1,))])

    def test_an_event_without_a_method(self):
        self.trigger(inserting("pass"), ["insert", "delete"])
        self.items.insert([{"id": 1}])
        with self.assertRaisesRegex(TriggerRejected, "T does not handle this event"):
            self.items.delete([(1,)])

    def test_names_of_columns(self):
        for name in ("unitPrice", "unit_price"):
            with self.subTest(name):
                self.trigger(inserting(f"item.{name} *= 2\nitem.class_ += item.name"))
                self.items.upsert([{"id": 1}])
                found = self.items.get((1,), ["unitPrice", "class"])
                self.assertEqual(found, {"unitPrice": 2, "class": "cx"})
                self.db.drop_trigger("items", "t")
                self.items.delete([(1,)])

    def test_names_used_by_the_generated_code(self):
        names = ("add_error", "errors", "i", "row", "saved", "message")
        names += ("date", "int", "str", "list", "field", "Decimal", "value0", "ok")
        columns = [Column("id", "int32")]
        columns += [Column(name, "int16", default=1) for name in names]
        self.db.create_table("odd", columns, ["id"])
        source = inserting('item.addError = 5\nitem.row = 40000\nitem.add_error("bad")')
        self.trigger(source.replace("Item", "Odd"), table="odd")
        found = self.rejected(self.db.table("odd").insert, [{"id": 1}])
        self.assertEqual(found, [("bad", (1,)), ("row is out of range: 40000", (1,))])

    def test_names_that_differ_only_in_case(self):
        self.db.create_table("log", LOG, ["id"])
        wit = self.items.trigger_wit(["log"])
        thing = "@dataclass\nclass {}:\n    size: int\n    {}: int\n\n\n"
        method = "\n    def {}(self) -> None:\n        pass\n"
        source = inserting("item.size = 1")
        for before, after, message, line in (
            (thing.format("Seen", "Size"), "", "names in Seen: size and Size", 4),
            (thing.format("item", "b"), "", "classes: Item and item", 2),
            (thing.format("log", "b"), "", "classes: Log and log", 2),
            (thing.format("t", "b"), "", "classes: t and T", 7),
            ("", method.format("go") + method.format("Go"), "names in T: go and Go", 9),
            ("", method.format("Before_insert"), "names in T: ", 6),
        ):
            kind, _, pair = message.partition(": ")
            with self.subTest(message=message):
                with self.assertRaises(CompileError) as caught:
                    compile_source(before + source + after, wit)
                shown = f"Two {kind} cannot differ only in case: {pair}"
                self.assertTrue(str(caught.exception).startswith(shown))
                self.assertEqual(caught.exception.position[0], line)
        source = inserting("Size = 1\nsize = Size\nself.seen()")
        source = thing.format("Seen", "item") + source
        compile_source(source + method.format("seen"), wit)

    def test_imports_and_other_classes(self):
        source = """from dataclasses import dataclass, field
from decimal import ROUND_HALF_UP, Decimal


@dataclass
class Seen:
    names: list[str] = field(default_factory=list)


class T(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        seen = Seen()
        for item in new:
            seen.names.append(item.name)
            item.name = ",".join(seen.names)
            cent = Decimal("0.01")
            item.unitPrice = (item.unitPrice / 3).quantize(cent, rounding=ROUND_HALF_UP)
"""
        self.trigger(source)
        self.items.insert([{"id": 1}, {"id": 2, "name": "b", "unitPrice": 2}])
        found = [(row["name"], row["unitPrice"]) for row in self.items.scan()]
        self.assertEqual(found, [("x", Decimal("0.33")), ("x,b", Decimal("0.67"))])

    def test_large_batches(self):
        self.trigger(inserting('item.name = " ".join(item.name.split())'))
        rows = [{"id": i, "name": f"  a   {i} "} for i in range(5000)]
        self.items.insert(rows)
        found = [row["name"] for row in self.items.scan()]
        self.assertEqual(found, [f"a {i}" for i in range(5000)])


class AfterTests(CompilerTestCase):
    def setUp(self):
        super().setUp()
        self.log = self.db.create_table("log", LOG, ["id"])

    def logged(self, *columns):
        rows = self.log.scan(None, columns or ["line"])
        return [tuple(row.values()) for row in rows]

    def after(self, source, events=("insert",), targets=("log",)):
        self.trigger(source, events, targets=targets)

    def test_every_event(self):
        source = """class T(AfterInsert[Item], AfterUpdate[Item], AfterDelete[Item]):
    def after_insert(self, new: list[Item]) -> None:
        for item in new:
            self.log("new " + item.name, item.count)

    def after_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            self.log(f"{change.old.name}>{change.new.name}", change.new.count)

    def after_delete(self, old: list[Item]) -> None:
        for item in old:
            self.log("old " + item.name, item.count)

    def log(self, line: str, size: int) -> None:
        Database.insert([Log(line=line, size=size)])
"""
        self.after(source, EVERY)
        self.items.insert([{"id": 1, "count": 5}, {"id": 2, "name": "b"}])
        self.items.update((1,), {"name": "a"})
        self.items.delete([(1,), (2,)])
        expected = [("new x", 5), ("new b", 0), ("x>a", 5), ("old a", 5), ("old b", 0)]
        self.assertEqual(self.logged("line", "size"), expected)

    def test_columns_left_out(self):
        self.after(logging('log.append(Log(line="a"))'))
        self.items.insert([{"id": 1}])
        found = self.logged("line", "extra", "flag", "size", "cost", "seenAt")
        self.assertEqual(found, [("a", None, False, None, None, None)])

    def test_each_type(self):
        body = """line = Log(line=item.name, extra="é", flag=True, size=255)
line.cost = item.unitPrice / 4
line.ratio = 0.5
line.seen_at = datetime(2026, 1, 2, 3, 4, 5, 600)
line.id = 7
log.append(line)"""
        self.after(logging(body))
        self.items.insert([{"id": 1}])
        [row] = self.log.scan()
        seen = datetime(2026, 1, 2, 3, 4, 5, 600, tzinfo=UTC)
        cost = Decimal("0.25")
        self.assertEqual(list(row.values()), [7, "x", "é", True, 255, cost, 0.5, seen])

    def test_several_tables(self):
        self.db.create_table("auditLines", LOG, ["id"])
        body = """log.append(Log(line=item.name))
audits: list[AuditLines] = [AuditLines(line="audit", size=item.id)]
Database.insert(audits)"""
        self.after(logging(body), targets=("log", "auditLines"))
        self.items.insert([{"id": 1}, {"id": 2}])
        self.assertEqual(self.logged(), [("x",), ("x",)])
        audits = self.db.table("auditLines").scan(None, ["line", "size"])
        found = [tuple(row.values()) for row in audits]
        self.assertEqual(found, [("audit", 1), ("audit", 2)])

    def test_a_failed_insert_rejects_the_batch(self):
        for body, message in (
            ("log.append(Log(line='a', cost=Decimal(999999999)))", "cost"),
            (
                "log.append(Log(line='a', size=item.count))",
                "300 is out of range for u8",
            ),
        ):
            with self.subTest(message):
                self.after(
                    logging("log.append(Log(line='b'))\nDatabase.insert(log)\n" + body)
                )
                found = self.rejected(self.items.insert, [{"id": 1, "count": 300}])
                [(shown, key)] = found
                self.assertIn(message, shown)
                self.assertIsNone(key)
                self.assertEqual((list(self.items.scan()), self.logged()), ([], []))
                self.db.drop_trigger("items", "t")

    def test_a_caught_error(self):
        source = """class T(AfterInsert[Item]):
    def after_insert(self, new: list[Item]) -> None:
        for item in new:
            try:
                Database.insert([Log(line=item.name, cost=item.unitPrice * 9999999)])
            except RuntimeError as e:
                Database.insert([Log(line="failed")])
"""
        self.after(source)
        self.items.insert([{"id": 1, "unitPrice": 100}, {"id": 2, "name": "b"}])
        self.assertEqual(self.logged(), [("failed",), ("b",)])

    def test_row_errors_and_a_failed_insert(self):
        body = """if item.name == "bad":
    item.add_error("bad name")
log.append(Log(line="a", cost=Decimal(999999999)))"""
        self.after(logging(body))
        rows = [{"id": i, "name": n} for i, n in enumerate(("bad", "a", "bad"))]
        first, second, third = self.rejected(self.items.insert, rows)
        self.assertEqual((first, second), (("bad name", (0,)), ("bad name", (2,))))
        self.assertIn("cost", third[0])
        self.assertIsNone(third[1])
        self.assertEqual((list(self.items.scan()), self.logged()), ([], []))

    def test_errors_undo_the_inserts(self):
        self.after(logging('log.append(Log(line="a"))\nitem.add_error("no")'))
        found = self.rejected(self.items.insert, [{"id": 1}, {"id": 2}])
        self.assertEqual(found, [("no", (1,)), ("no", (2,))])
        self.assertEqual((list(self.items.scan()), self.logged()), ([], []))

    def test_saved_rows_cannot_be_changed(self):
        self.after(logging('item.name = "b"'))
        found = self.rejected(self.items.insert, [{"id": 1}])
        self.assertEqual(found, [("saved rows can't be changed", (1,))])

    def test_an_event_without_a_method(self):
        self.after(logging("pass"), ["delete", "insert"])
        self.items.insert([{"id": 1}])
        with self.assertRaisesRegex(TriggerRejected, "T does not handle this event"):
            self.items.delete([(1,)])

    def test_a_table_that_is_not_used(self):
        columns = [Column("id", "int32"), Column("data", "bytes")]
        self.db.create_table("blobs", columns, ["id"])
        source = logging('log.append(Log(line="a"))')
        self.after(source, targets=("log", "blobs"))
        self.items.insert([{"id": 1}])
        self.assertEqual(self.logged(), [("a",)])

    def test_a_table_with_bytes(self):
        columns = [
            Column("id", "int32"),
            Column("data", "bytes"),
            Column("more", "bytes", nullable=True),
        ]
        blobs = self.db.create_table("blobs", columns, ["id"])
        body = """data = item.name.encode() + b"\\xff"
log.append(Blobs(id=item.id, data=data))
log.append(Blobs(id=-item.id, data=b"", more=data))"""
        self.after(logging(body).replace("Log", "Blobs"), targets=("blobs",))
        self.items.insert([{"id": 1, "name": "é"}])
        self.assertEqual(
            [tuple(row.values()) for row in blobs.scan()],
            [(-1, b"", b"\xc3\xa9\xff"), (1, b"\xc3\xa9\xff", None)],
        )

    def test_large_batches(self):
        self.after(logging("log.append(Log(line=item.name, extra=item.name))"))
        rows = [{"id": i, "name": f"{i} " * 20} for i in range(5000)]
        self.items.insert(rows)
        self.assertEqual([line for (line,) in self.logged()], [r["name"] for r in rows])

    def test_compile_errors(self):
        wit = self.items.trigger_wit(["log"])
        for source, message, position in (
            (logging("log.append(Log())"), "line", (5, 24)),
            (logging('log.append(Log("a"))'), "takes its columns by name", (5, 28)),
            (
                logging("Database.insert(new)"),
                "expected list[Log], got list[Item]",
                (5, 29),
            ),
            (logging("Database.insert(1)"), "list[Log]", (5, 29)),
            (logging('Database.execute("x")'), "no static method `execute`", (5, 13)),
            (
                logging("pass", "class Log:\n    pass"),
                "Log is a name that triggers already have",
                (7, 1),
            ),
            (
                logging("pass").replace("Item", "Log"),
                "Log is also a table this trigger can insert into",
                (1, 1),
            ),
            (
                logging("pass").replace("log: list[Log] = []", "pass"),
                "Database.insert needs list[Log]",
                (6, 9),
            ),
        ):
            with (
                self.subTest(message=message, source=source),
                self.assertRaisesRegex(CompileError, re.escape(message)) as caught,
            ):
                compile_source(source, wit)
            self.assertEqual(caught.exception.position, position, message)


TEXT = """from dataclasses import dataclass


@dataclass
class Words:
    found: list[str]


def joined(words: Words) -> str:
    return " ".join(words.found)


class Text:
    @staticmethod
    def tidied(text: str) -> str:
        return joined(Text._words(text))

    @staticmethod
    def word_count(text: str | None) -> int:
        if text is None:
            return 0
        return len(text.split())

    @staticmethod
    def _words(text: str) -> Words:
        return Words(text.split())
"""
USING = """from torva_db.classes import Text


class T(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            item.count = Text.word_count(item.name)
            item.name = Text.tidied(item.name)
"""


class PackageTableTests(CompilerTestCase):
    def setUp(self):
        super().setUp()
        self.db.create_schema("acme")
        self.accounts = self.table("acme.crm__Account")

    def table(self, name, *columns):
        return self.db.create_table(name, [Column("id", "int32"), *columns], ["id"])

    def source(self, *rows):
        lines = "".join(f"            Database.insert([{row}])\n" for row in rows)
        return f"""class T(AfterInsert[Account]):
    def after_insert(self, new: list[Account]) -> None:
        for account in new:
{lines}"""

    def test_wit(self):
        self.table("acme.crm__Invoice", Column("due", "date"), Column("n", "int8"))
        self.table("acme.crm__LineItem")
        self.table("acme.crm_invoice", Column("due", "date"))
        self.table("crm__Lead")
        names = ["acme.crm__Invoice", "acme.crm_invoice", "crm__Lead"]
        wit = self.accounts.trigger_wit([*names, "acme.crm__LineItem"])
        self.assertTrue(
            wit.endswith("""
package acme:crm {
  interface invoice {
    type date = string;

    record row {
      id: s32,
      due: date,
      n: s8,
    }

    insert: func(rows: list<row>) -> result<_, string>;
  }

  interface line-item {
    record row {
      id: s32,
    }

    insert: func(rows: list<row>) -> result<_, string>;
  }
}
""")
        )
        for line in (
            "  import acme:crm/invoice;",
            "  import acme:crm/line-item;",
            "  import table-acme-crm-invoice;",
            "  import table-crm-lead;",
            "interface table-acme-crm-invoice {",
            "interface table-crm-lead {",
        ):
            self.assertIn(f"\n{line}\n", wit)
        with self.assertRaisesRegex(WitError, "both called AcmeCrmInvoice"):
            compile_source(self.source("AcmeCrmInvoice(id=1)"), wit)

    def test_inserts(self):
        self.db.create_schema("use")
        columns = [
            Column("price", "decimal(8,2)"),
            Column("due", "date", nullable=True),
            Column("at", "timestamp", nullable=True),
        ]
        names = {
            "acme.crm__Invoice": "AcmeCrmInvoice",
            "acme.crm__LineItems": "AcmeCrmLineItems",
            "acme.billing_2__List": "AcmeBilling2List",
            "acme._9__9a": "AcmeP9T9a",
            "use.import__package": "UseImportPackage",
        }
        tables = [self.table(name, *columns) for name in names]
        price = 'price=Decimal("1.50")'
        rows = [f"{row}(id=account.id, {price})" for row in names.values()]
        self.trigger(self.source(*rows), table="acme.crm__Account", targets=names)
        self.db.table("acme.crm__Account").insert([{"id": 1}, {"id": 5}])
        row = {"price": Decimal("1.50"), "due": None, "at": None}
        for table in tables:
            found = list(self.db.table(table.name).scan())
            self.assertEqual(found, [{"id": 1, **row}, {"id": 5, **row}])
        [trigger] = self.db.table("acme.crm__Account").triggers
        self.assertEqual(sorted(trigger.inserts), sorted(names))

    def test_an_unknown_table(self):
        self.table("acme.crm__Invoice")
        wit = self.accounts.trigger_wit(["acme.crm__Invoice"])
        made = compile_source(self.source("AcmeCrmInvoice(id=1)"), wit)
        self.db.drop_table("acme.crm__Invoice")
        self.table("acme.crm_invoice")
        with self.assertRaisesRegex(ValueError, "unknown table: acme:crm/invoice"):
            self.db.create_trigger(
                "acme.crm__Account", "t", made.wasm, made.events, made.timing
            )


class PackageColumnTests(CompilerTestCase):
    def setUp(self):
        super().setUp()
        columns = [
            Column("id", "int32"),
            Column("crm__CreditLimit", "int32", nullable=True),
            Column("_9__X", "int8", default=0),
            Column("orderID", "int8", default=0),
        ]
        log = [
            Column("id", "int32", auto=True),
            Column("crm__OldLimit", "int32", nullable=True),
            Column("crm__in", "int32", nullable=True),
            Column("crmCreditLimit", "int32", nullable=True),
        ]
        self.accounts = self.db.create_table("accounts", columns, ["id"])
        self.log = self.db.create_table("log", log, ["id"])

    def before(self, line):
        return f"""class T(BeforeInsert[Account]):
    def before_insert(self, new: list[Account]) -> None:
        for account in new:
            {line}
"""

    def after(self, given):
        return f"""class T(AfterUpdate[Account]):
    def after_update(self, changes: list[Change[Account]]) -> None:
        for change in changes:
            old = change.old.crm__credit_limit
            if change.new.crm__credit_limit != old:
                Database.insert([Log({given})])
"""

    def test_before(self):
        line = "account.crm__credit_limit = account.id + account.c9__x"
        self.trigger(self.before(line), table="accounts")
        self.accounts.insert([{"id": 1, "_9__X": 2}])
        [row] = self.accounts.scan()
        self.assertEqual(row["crm__CreditLimit"], 3)

    def test_after(self):
        given = "crm__old_limit=old, crm__in=change.new.crm__credit_limit"
        source = self.after(f"{given}, crm_credit_limit=7")
        self.trigger(source, ("update",), "accounts", ["log"])
        self.accounts.insert([{"id": 1, "crm__CreditLimit": 5}])
        self.accounts.update((1,), {"crm__CreditLimit": 6})
        self.accounts.update((1,), {"orderID": 6})
        self.assertEqual(
            [tuple(row.values())[1:] for row in self.log.scan()], [(5, 6, 7)]
        )

    def test_other_names(self):
        wit = self.accounts.trigger_wit(["log"])
        for source, message in (
            *(
                (
                    self.before(f"account.{name} = 1"),
                    f"Account has no field `{name}`: use `crm__credit_limit`",
                )
                for name in ("crm_credit_limit", "crmCreditLimit", "crm__CreditLimit")
            ),
            (
                self.after("crm_old_limit=old"),
                "`Log` has no argument `crm_old_limit`: use `crm__old_limit`",
            ),
            (self.before("account.nothing = 1"), "Account has no field `nothing`$"),
        ):
            with self.subTest(message), self.assertRaisesRegex(CompileError, message):
                compile_source(source, wit)

    def test_hidden_columns(self):
        hidden = ["crm__CreditLimit", "orderID"]
        wit = self.accounts.trigger_wit(hidden=hidden)
        self.assertEqual(
            [column.source_name for column in read(wit).columns], ["id", "c9__x"]
        )
        self.assertNotIn("crm__CreditLimit", wit)
        source = self.before("account.c9__x = 3")
        with self.assertRaisesRegex(CompileError, "no field `crm__credit_limit`"):
            compile_source(self.before("account.crm__credit_limit = 1"), wit)
        made = compile_source(source, wit)
        self.db.create_trigger("accounts", "t", made.wasm, made.events, made.timing)
        self.accounts.insert([{"id": 1, "crm__CreditLimit": 5, "orderID": 6}])
        [row] = self.accounts.scan()
        self.assertEqual(tuple(row.values()), (1, 5, 3, 6))
        self.assertEqual(self.accounts.trigger_wit(hidden=[]), self.accounts.wit)
        with self.assertRaisesRegex(ValueError, "Unknown column: nope"):
            self.accounts.trigger_wit(hidden=["id", "nope"])
        with self.assertRaisesRegex(TypeError, "hidden must be a collection"):
            self.accounts.trigger_wit(hidden="id")

    def test_source_names(self):
        known = read(self.accounts.trigger_wit(["log"]))
        self.assertEqual(
            [column.source_name for column in known.columns],
            ["id", "crm__credit_limit", "c9__x", "order_id"],
        )
        self.assertEqual(
            [column.source_name for column in known.targets["Log"].columns],
            ["id", "crm__old_limit", "crm__in", "crm_credit_limit"],
        )
        known = read(self.items.trigger_wit())
        self.assertEqual(known.columns[-1].source_name, "class_")

    def test_other_comments(self):
        wit = self.items.trigger_wit()
        line = "    unit-price: decimal,\n"
        self.assertIn(line, wit)
        for comment, expected in (
            ("/// the price__of one", "unit_price"),
            ("// unit__Price", "unit__price"),
            ("/// unit__Price\n    /// in dollars", "unit__price"),
        ):
            with self.subTest(comment):
                known = read(wit.replace(line, f"    {comment}\n{line}"))
                names = [column.source_name for column in known.columns]
                self.assertEqual(names[-2:], [expected, "class_"])


class ClassTests(CompilerTestCase):
    def save(self, source, *imports, replace=False):
        name = source.rpartition("\nclass ")[2].partition(":")[0]
        made = compile_source(source, self.db.class_wit(*imports) if imports else "")
        self.assertEqual((made.timing, made.events), ("", ()))
        self.db.create_class(name, made.wasm, replace=replace)

    def use(self, source, *classes, inserts=()):
        made = compile_source(source, self.items.trigger_wit(inserts, classes))
        self.db.create_trigger("items", "t", made.wasm, ["insert"], made.timing)

    def found(self, *columns):
        return [tuple(row.values()) for row in self.items.scan(None, columns)]

    def test_a_trigger_uses_a_class(self):
        self.save(TEXT)
        self.use(USING, "Text")
        self.assertEqual(self.items.triggers[0].classes, ("Text",))
        self.items.insert([{"id": 1, "name": "  a   b "}, {"id": 2, "name": ""}])
        self.assertEqual(self.found("name", "count"), [("a b", 2), ("", 0)])
        self.save(TEXT.replace('" ".join', '"-".join'), replace=True)
        self.items.insert([{"id": 3, "name": "a  b"}])
        self.assertEqual(self.found("name")[-1], ("a-b",))

    def test_an_after_trigger_uses_a_class(self):
        log = self.db.create_table("log", LOG, ["id"])
        self.save(TEXT)
        source = "from torva_db.classes import Text\n\n\n"
        source += logging("log.append(Log(line=Text.tidied(item.name)))")
        self.use(source, "Text", inserts=["log"])
        self.items.insert([{"id": 1, "name": "  a   b "}])
        self.assertEqual([row["line"] for row in log.scan()], ["a b"])

    def test_classes_import_classes(self):
        self.save(TEXT)
        shout = """from torva_db.classes import Text


class Shout:
    @staticmethod
    def loud(text: str) -> str:
        return Text.tidied(text) + "!"
"""
        self.save(shout, "Text")
        self.use(
            USING.replace("tidied", "loud")
            .replace("import Text", "import Text, Shout")
            .replace("Text.loud", "Shout.loud"),
            "Text",
            "Shout",
        )
        self.items.insert([{"id": 1, "name": " a  b"}])
        self.assertEqual(self.found("name", "count"), [("a b!", 2)])

    def test_every_type(self):
        source = """from datetime import timedelta


class Types:
    @staticmethod
    def flags(on: bool, off: bool | None) -> list[bool]:
        return [on, off is None]

    @staticmethod
    def numbers(i: int, xs: list[float]) -> float:
        return xs[i]

    @staticmethod
    def price(price: Decimal, times: int | None) -> Decimal | None:
        if times is None:
            return None
        return price * times

    @staticmethod
    def next_(day: date) -> date:
        return day

    @staticmethod
    def later(moment: datetime, days: list[int | None]) -> datetime:
        for day in days:
            if day is not None:
                moment = moment + timedelta(days=day)
        return moment

    @staticmethod
    def from_(in_: str) -> str:
        return in_

    @staticmethod
    def joined(items: list[bytes], last: bytes | None) -> bytes:
        if last is not None:
            items.append(last)
        return b"\\x00".join(items)

    @staticmethod
    def nothing() -> None:
        pass
"""
        source = source.replace("next_", "next_day")
        self.save(source)
        body = """Types.nothing()
flags = Types.flags(True, None)
tiny = Types.price(Decimal("0.00000001"), 3)
day = Types.next_day(date(2026, 1, 2))
moment = Types.later(datetime(2026, 1, 2, 3, 4, 5, 6), [1, None, 2])
item.name = f"{flags} {Types.numbers(1, [0.5, 1.5])} {tiny} {day} {moment}"
item.name = item.name + Types.from_(" x") + str(Types.price(item.unitPrice, None))
item.name += Types.joined([b"a", b""], b"\\xff").hex() + repr(Types.joined([], None))"""
        self.use("from torva_db.classes import Types\n\n\n" + inserting(body), "Types")
        self.items.insert([{"id": 1}])
        expected = "[True, True] 1.5 3E-8 2026-01-02 2026-01-05 03:04:05.000006 xNone"
        expected += "610000ffb''"
        self.assertEqual(self.found("name"), [(expected,)])

    def test_an_error_in_a_class(self):
        self.save(TEXT.replace("return len(text.split())", "return 1 // 0"))
        self.use(USING, "Text")
        with self.assertRaisesRegex(TriggerFailed, "Text.word-count"):
            self.items.insert([{"id": 1}])
        self.assertEqual(self.found("id"), [])

    def test_names_of_functions_and_columns(self):
        source = """class Prices:
    @staticmethod
    def unit_price(price: Decimal) -> Decimal:
        return price * 2
"""
        self.save("\n" + source)
        body = "item.unitPrice = Prices.unit_price(item.unitPrice)"
        self.use(
            "from torva_db.classes import Prices\n\n\n" + inserting(body), "Prices"
        )
        self.items.insert([{"id": 1}])
        self.assertEqual(self.found("unitPrice"), [(2,)])

    def test_names_that_differ_only_in_case(self):
        helper = "@dataclass\nclass text:\n    a: int\n\n\n"
        more = "\n    @staticmethod\n    def Words() -> int:\n        return 1\n"
        self.save(TEXT)
        for source, wit, message in (
            (helper + TEXT, "", "classes cannot differ only in case: text and Text"),
            (
                "class Some:\n    words: int" + more,
                "",
                "names in Some cannot differ only in case: words and Words",
            ),
            (
                USING.replace("\n\n\n", "\n\n\n" + helper, 1),
                self.items.trigger_wit(classes=["Text"]),
                "classes cannot differ only in case: Text and text",
            ),
        ):
            with self.subTest(message), self.assertRaisesRegex(CompileError, message):
                compile_source(source, wit)

    def test_exceptions_of_their_own(self):
        short = """class ShortError(ValueError):
    pass


"""
        named = TEXT.replace(
            "class Text:",
            """class Text:
    @staticmethod
    def named(text: str) -> str:
        if text == "":
            raise ShortError("no name")
        return text
""",
        )
        self.save(short + named)
        source = """from torva_db.classes import Text


class SizeError(Exception):
    pass


class HugeError(SizeError):
    pass


def check(item: Item) -> None:
    if item.count > 99:
        raise HugeError("huge")
    if item.count > 9:
        raise SizeError(f"{item.count} is too many")


class Checked(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            try:
                check(item)
            except HugeError as e:
                item.name = str(e)
            item.name = Text.named(item.name)
"""
        self.use(source, "Text")
        self.items.insert([{"id": 1, "count": 100}, {"id": 2, "count": 1}])
        self.assertEqual(self.found("name"), [("huge",), ("x",)])
        with self.assertRaisesRegex(TriggerRejected, "10 is too many"):
            self.items.insert([{"id": 3, "count": 10}])
        with self.assertRaises((TriggerRejected, TriggerFailed)):
            self.items.insert([{"id": 3, "name": ""}])
        self.assertEqual(len(self.found("id")), 2)

    def test_a_class_that_is_based_on_a_protocol(self):
        protocol = """class Tidying(Protocol):
    @staticmethod
    def tidied(text: str) -> str: ...


"""
        source = protocol + TEXT.replace("class Text:", "class Text(Tidying):")
        self.db.create_class("Text", compile_source(source).wasm)
        self.use(USING, "Text")
        self.items.insert([{"id": 1, "name": "  a   b "}])
        self.assertEqual(self.found("name"), [("a b",)])
        for old, new, message in (
            (
                "def tidied(text: str) -> str: ...",
                "def other() -> str: ...",
                "no `other",
            ),
            ("(Tidying)", "(Other)", "a shared class has static methods"),
            ("text: str) -> str: ...", "text: int) -> str: ...", "should be `tidied"),
        ):
            with self.subTest(new), self.assertRaisesRegex(CompileError, message):
                compile_source(source.replace(old, new), "")

    def test_errors_in_imports(self):
        self.save(TEXT)
        wit = self.items.trigger_wit(classes=["Text"])
        for old, new, message, position in (
            ("import Text", "import Nope", "The WIT has no class Nope", (1, 30)),
            (
                "torva_db.classes",
                "classes",
                "can't import `Text` from `classes`",
                (1, 21),
            ),
            ("import Text", "import Text, Change", "Change is a name that", (1, 36)),
            ("Text.tidied(", "Text.nope(", "no static method `nope`", (8, 25)),
            ("Text.tidied(item.name)", "Text.tidied(1)", "str, got int", (8, 37)),
        ):
            with (
                self.subTest(message),
                self.assertRaisesRegex(CompileError, re.escape(message)) as caught,
            ):
                compile_source(USING.replace(old, new), wit)
            self.assertEqual(caught.exception.position, position)

    def test_errors_in_a_class(self):
        static = "    @staticmethod\n    def f(a: int) -> int:\n        return a\n"
        source = f"class A:\n{static}"
        for old, new, message, position in (
            ("    @staticmethod\n", "", "f needs @staticmethod", (2, 5)),
            (static, "    pass\n", "A has no functions to share", (1, 1)),
            ("f(", "_f(", "A has no functions to share", (1, 1)),
            ("class A", "class A__B", "A__B can't be shared", (1, 1)),
            ("f(", "isFree(", "isFree should be called is_free", (3, 5)),
            ("a: int", "aB: int", "aB should be called a_b", (3, 11)),
            ("a: int", "a", "a needs a type", (3, 11)),
            ("a: int", "a: int = 1", "can't have default values", (3, 20)),
            ("a: int", "a: dict[str, int]", "the type dict[str, int]", (3, 14)),
            ("a: int", "a: list[list[int]]", "the type list[int]", (3, 19)),
            ("a: int", "a: list[int] | None", "the type list[int]", (3, 14)),
            (" -> int", "", "f needs a return type", (3, 5)),
            ("return a", "return ''", "expected int, got str", (4, 16)),
            ("class A:\n", "class A:\n    n: int\n\n", "with fields needs", (2, 5)),
            ("class A", f"class B:\n{static}\n\nclass A", "only have one", (7, 1)),
        ):
            with (
                self.subTest(message=message, new=new),
                self.assertRaisesRegex(CompileError, re.escape(message)) as caught,
            ):
                compile_source(source.replace(old, new, 1), "")
            self.assertEqual(caught.exception.position, position)
        self.save("\n" + source)
        with self.assertRaisesRegex(WitError, "already has A"):
            compile_source(source, self.db.class_wit("A"))


class ErrorTests(CompilerTestCase):
    def fails(self, source, message, position):
        with self.assertRaisesRegex(CompileError, re.escape(message)) as caught:
            compile_source(source, self.items.trigger_wit())
        self.assertEqual(caught.exception.position, position)

    def test_errors(self):
        update = inserting("pass").replace("Insert", "Update")
        for source, message, position in (
            ("class T(BeforeInsert[Item]:\n", "invalid syntax", (1, 27)),
            ("", "A trigger is a class such as", (1, 1)),
            ("class T:\n    pass\n", "T has no functions to share", (1, 1)),
            (update, "before_update", (1, 7)),
            (inserting("item.nope = 1"), "nope", (4, 13)),
            (inserting('item.count = "a"'), "int", (4, 26)),
            (
                inserting("pass").replace("[Item])", "[Item], AfterUpdate[Item])", 1),
                "either before or after",
                (1, 29),
            ),
            (
                inserting("Database.insert(new)"),
                "Only an after trigger can insert rows",
                (4, 13),
            ),
            (
                inserting("pass").replace("[Item])", "[Item], BeforeUpdate[Log])", 1),
                "only be for one table",
                (1, 29),
            ),
            (
                inserting("pass").replace("[Item])", "[Item], BeforeInsert[Item])", 1),
                "BeforeInsert is there twice",
                (1, 29),
            ),
            (
                inserting("pass", inserting("pass").replace("T(", "U(")),
                "only have one trigger",
                (5, 1),
            ),
            (
                inserting("pass", "def run() -> None:\n    pass"),
                "run is a name that triggers already have",
                (5, 1),
            ),
            (
                inserting("pass", "class Item:\n    pass"),
                "Item is a name that triggers already have",
                (5, 1),
            ),
            (
                inserting("pass", "def field() -> None:\n    pass"),
                "field is a name that triggers already have",
                (5, 1),
            ),
            (
                inserting("pass").replace("Item", "Change"),
                "Change can't be the name of the table's class",
                (1, 1),
            ),
            (
                inserting("item.unit_price = item.unitPrice"),
                "are one column: use one of them",
                (1, 1),
            ),
        ):
            with self.subTest(message=message, source=source):
                self.fails(source, message, position)

    def test_the_wit(self):
        source = inserting("pass")
        known = self.items.trigger_wit()
        clash = "    name: string,\n    a-1: string,\n    a1: string,\n"
        for wit, message in (
            ("", "needs the WIT of its table"),
            ("package a:b;", "needs the WIT of its table"),
            (known.replace("name: string", "name: thing"), "`thing` does not exist"),
            (known.replace("name: string", "name: char"), "can't use: char"),
            (known.replace("name: string", "name: list<s8>"), r"can't use: list<s8>"),
            (known.replace("    name: string,\n", clash), "conflicts with previous"),
            (known.replace("name: string", "name string"), "The WIT is wrong"),
        ):
            with self.subTest(wit=wit[:20]), self.assertRaisesRegex(WitError, message):
                compile_source(source, wit)


class AnalysisTests(CompilerTestCase):
    def setUp(self):
        super().setUp()
        columns = [Column("id", "int32", auto=True), Column("crm__Line", "string")]
        self.db.create_table("log", columns, ["id"])
        self.db.create_class("Text", compile_source(TEXT).wasm)

    def analyzed(self, source, **given):
        given = {"inserts": ["log"], "classes": ["Text"], **given}
        return self.shown(source, self.items.trigger_wit(**given))

    def shown(self, source, wit):
        found = analyze_source(source, wit)
        lines = source.splitlines()
        types = {
            lines[e.line - 1][e.column - 1 : e.end_column - 1]: e.type
            for e in found.expressions
            if e.line == e.end_line
        }
        return types, {item.name: item for item in found.classes}

    def test_types(self):
        types, classes = self.analyzed(USING)
        self.assertEqual(types["item"], "Item")
        self.assertEqual(types["item.name"], "str")
        self.assertEqual(types["Text.tidied"], "(text: str) -> str")
        self.assertEqual(
            classes["Item"].fields,
            {
                "id": "int",
                "name": "str",
                "size": "int | None",
                "count": "int",
                "unit_price": "Decimal",
                "class_": "str",
            },
        )
        self.assertEqual(
            classes["Item"].methods, {"add_error": "(message: str) -> None"}
        )
        self.assertEqual(classes["Text"].static_methods["tidied"], "(text: str) -> str")
        self.assertFalse([name for name in classes if name.startswith("_")])

    def test_names_that_are_used(self):
        for line, name in (
            ("item.unitPrice = Decimal(1)", "unitPrice"),
            ("item.unit_price = Decimal(1)", "unit_price"),
            ("item.unit_price = item.", "unit_price"),
            ("item.unitPrice = item.", "unitPrice"),
            ("item.unitPrice = item.unit_price", "unit_price"),
        ):
            with self.subTest(line):
                _, classes = self.analyzed(inserting(line))
                self.assertEqual(list(classes["Item"].fields)[4], name)

    def test_an_after_trigger(self):
        source = logging("log.append(Log(crm__line=item.name))\nlog.append(Log(")
        types, classes = self.analyzed(source)
        self.assertEqual(types["Database.insert"], "(rows: list[Log]) -> None")
        self.assertEqual(types["log"], "list[Log]")
        self.assertEqual(
            classes["Log"].fields, {"crm__line": "str", "id": "int | None"}
        )
        self.assertEqual(list(classes["Database"].static_methods), ["insert"])
        _, classes = self.analyzed(inserting("pass"))
        self.assertNotIn("Log", classes)

    def test_unfinished_code(self):
        source = f"""from torva_db.classes import Text


{ALL}"""
        for old, new in (
            ('item.name = "inserted"', "item."),
            ('item.name = "inserted"', "if item.:"),
            ('item.name = "inserted"', "item.add_error("),
            ('item.name = "inserted"', "item.name = Text."),
            ('item.name = "inserted"', 'item.name = "'),
            ('item.name = "inserted"', "xs = [item."),
            ('            item.name = "inserted"\n', ""),
            ('                item.add_error("keep this one")\n', ""),
            ("import Text", "import"),
            ("import Text", "import Text, Nope"),
            ("BeforeDelete[Item]", "BeforeDel"),
            ("BeforeDelete[Item]", "BeforeDelete[Item], AfterInsert[Item]"),
            (source.partition("    def before_update")[2], ""),
            ("def before_delete(self, old: list[Item]) -> None", "def before_del"),
        ):
            with self.subTest(new=new, old=old[:30]):
                changed = source.replace(old, new, 1)
                self.assertNotEqual(changed, source)
                types, classes = self.analyzed(changed)
                if "AfterInsert" in new:
                    continue
                self.assertEqual(types["new"], "list[Item]")
                self.assertEqual(list(classes["Item"].fields)[:2], ["id", "name"])

    def test_code_without_types(self):
        wit = self.items.trigger_wit()
        for source in (
            "",
            "\n\n",
            "class",
            "class T(",
            "x = (",
            '"""',
            "\x00",
            "(" * 10000,
            "if x:\n" * 1000,
            "class T(BeforeInsert[Change]):\n    pass",
            "class T(BeforeInsert[Nope.Item]):\n    pass",
        ):
            with self.subTest(source[:20]):
                analyze_source(source, wit)
                analyze_source(source)

    def test_a_class(self):
        using = (
            TEXT.replace("Text", "Names")
            + """
    @staticmethod
    def again(text: str) -> str:
        return Text.tidied(text) + Names."""
        )
        source = f"from torva_db.classes import Text\n{using}"
        types, classes = self.shown(source, self.db.class_wit("Text"))
        self.assertEqual(types["Text.tidied"], "(text: str) -> str")
        self.assertIn("again", classes["Names"].static_methods)
        self.assertEqual(self.shown(TEXT, "")[0]["text"], "str")
        with self.assertRaisesRegex(WitError, "The WIT is wrong"):
            analyze_source(TEXT, "interface {")


class CommandTests(CompilerTestCase):
    def run_command(self, *given):
        command = [sys.executable, "-m", "torva_db.compiler", *map(str, given)]
        return subprocess.run(command, capture_output=True, text=True, check=False)

    def test_the_examples_are_up_to_date(self):
        output = self.path / "out.wasm"
        for source, (options, shown) in SOURCES.items():
            found = self.run_command(source, *options, "-o", output)
            self.assertEqual(found.returncode, 0, found.stderr)
            self.assertEqual(found.stdout, f"{output}: {shown}\n")
            wasm = source.with_suffix(".wasm").read_bytes()
            self.assertEqual(output.read_bytes(), wasm)

    def test_errors(self):
        source = self.path / "t.py"
        source.write_text(inserting("item.nope = 1"))
        output = self.path / "out.wasm"
        found = self.run_command(source, "--wit", WIT, "-o", output)
        self.assertEqual(found.returncode, 1)
        self.assertTrue(found.stderr.startswith(f"{source}:4:13: "), found.stderr)
        self.assertFalse(output.exists())
        source.write_text(TEXT)
        found = self.run_command(source, "-o", output)
        self.assertEqual(found.stdout, f"{output}: class\n")
        source.write_text(inserting("pass"))
        found = self.run_command(source, "-o", output)
        self.assertEqual(
            found.stderr, "A trigger needs the WIT of its table: use --wit\n"
        )

    def test_the_database_does_not_need_torva(self):
        check = "import sys, torva_db; sys.exit('torva' in sys.modules)"
        found = subprocess.run([sys.executable, "-c", check], check=False)
        self.assertEqual(found.returncode, 0)

    def test_without_torva(self):
        check = "import sys; sys.modules['torva'] = None; import torva_db.compiler"
        command = [sys.executable, "-c", check]
        found = subprocess.run(command, capture_output=True, text=True, check=False)
        self.assertEqual(found.returncode, 1)
        self.assertIn("pip install torva", found.stderr)


if __name__ == "__main__":
    unittest.main()
