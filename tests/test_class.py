import tempfile
import threading
import unittest
from pathlib import Path
from textwrap import dedent, indent
from typing import Any, cast

from wasmtime import wat2wasm

import torva_db
from torva_db import Column, Database, Trigger, TriggerLimits
from torva_db._rust import Catalog
from torva_db.compiler import compile_source
from torva_db.dbapi import IntegrityError, ProgrammingError
from torva_db.errors import (
    ClassExists,
    ClassNotFound,
    CorruptionError,
    TriggerFailed,
    TriggerRejected,
)

TESTS = Path(__file__).parent
RUST_CLASS = (TESTS / "class" / "trigger.wasm").read_bytes()
RUST_TRIGGER = (TESTS / "class_trigger" / "trigger.wasm").read_bytes()
TEXT = """class Text:
    @staticmethod
    def tidied(text: str) -> str:
        return " ".join(text.split())

    @staticmethod
    def words(text: str | None) -> list[str]:
        if text is None:
            return []
        return text.split()

    @staticmethod
    def is_free(price: Decimal) -> bool:
        return price == 0
"""
DASHED = TEXT.replace('" ".join', '"-".join')
TIDY = """from torva_db.classes import Text


class Tidy(BeforeInsert[Item], BeforeUpdate[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            self.tidy(item)

    def before_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            self.tidy(change.new)

    def tidy(self, item: Item) -> None:
        if Text.is_free(item.price):
            item.add_error(Text.tidied("not   free"))
        item.name = Text.tidied(item.name)
"""
ITEMS = [
    Column("id", "int32"),
    Column("name", "string", default="x"),
    Column("price", "decimal(9,2)", default=1),
    Column("best", "decimal(9,2)", nullable=True),
    Column("n", "int64", nullable=True),
]
LOG = [Column("id", "int32", auto=True), Column("line", "string")]
EMPTY = '(component (instance $i) (export "torva-db:trigger/class-text@1.0.0" (instance $i)))'


def importing(*classes):
    return "".join(f"from torva_db.classes import {name}\n" for name in classes)


def shared(name, *functions, imports=()):
    lines = [importing(*imports), f"class {name}:"]
    for function in functions or ("f() -> None: pass",):
        lines += ["    @staticmethod", f"    def {function}"]
    return "\n".join(lines) + "\n"


class ClassTestCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "db"
        self.db = Database.create(self.path, sync=False)
        self.addCleanup(lambda: self.db.close())
        self.items = self.db.create_table("items", ITEMS, ["id"])

    def reopen(self):
        self.db.close()
        self.db = Database.open(self.path, sync=False)
        self.items = self.db.table("items")

    def save(self, source, *imports, replace=False, name=None):
        name = name or source.partition("class ")[2].partition(":")[0]
        wasm = compile_source(source, self.db.class_wit(*imports)).wasm
        self.db.create_class(name, wasm, replace=replace)

    def trigger(self, source, *classes, events=("insert",), table="items", inserts=()):
        found = self.db.table(table)
        made = compile_source(source, found.trigger_wit(inserts, classes))
        name = source.partition("class ")[2].partition("(")[0].lower()
        self.db.create_trigger(table, name, made.wasm, events, made.timing)

    def before(self, body, *classes, name="T"):
        source = f"""{importing(*classes)}
class {name}(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
{indent(dedent(body).strip(), " " * 12)}
"""
        self.trigger(source, *classes)

    def names(self):
        return [row["name"] for row in self.items.scan()]


class SharedClassTests(ClassTestCase):
    def test_triggers_share_a_class(self):
        self.save(TEXT)
        self.trigger(TIDY, "Text", events=["insert", "update"])
        others = self.db.create_table("others", ITEMS, ["id"])
        self.trigger(TIDY, "Text", events=["insert"], table="others")
        for table in (self.items, others):
            table.insert([{"id": 1, "name": " a  b "}, {"id": 2, "name": "c"}])
            found = [row["name"] for row in table.scan()]
            self.assertEqual(found, ["a b", "c"])
            with self.assertRaises(TriggerRejected) as raised:
                table.insert([{"id": 3}, {"id": 4, "price": 0}])
            self.assertEqual(
                str(raised.exception), f"{table.name}.tidy: not free: (4,)"
            )
        self.items.update((2,), {"name": "  d "})
        self.assertEqual(self.names(), ["a b", "d"])
        expected = Trigger("tidy", ("insert", "update"), classes=("Text",))
        self.assertEqual(self.items.triggers, (expected,))
        self.assertEqual(self.db.classes(), ["Text"])

    def test_a_new_version_is_used_by_every_trigger(self):
        self.save(TEXT)
        self.trigger(TIDY, "Text")
        with self.assertRaisesRegex(ClassExists, "Text"):
            self.save(TEXT)
        self.items.insert([{"id": 1, "name": "a b"}])
        self.save(DASHED, replace=True)
        self.items.insert([{"id": 2, "name": "a b"}])
        self.reopen()
        self.items.insert([{"id": 3, "name": "a b"}])
        self.assertEqual(self.names(), ["a b", "a-b", "a-b"])

    def test_a_version_that_breaks_a_user_is_refused(self):
        self.save(TEXT)
        self.save(
            shared(
                "More",
                "f(text: str) -> list[str]: return Text.words(text)",
                imports=["Text"],
            ),
            "Text",
        )
        self.trigger(TIDY, "Text")
        for old, new, message in (
            ("is_free", "is_gratis", "trigger: items.tidy: .* has no function is-free"),
            ("words", "all", "class: More: The class Text has no function words"),
            (
                "price: Decimal) -> bool:\n        return price == 0",
                "price: date) -> bool:\n        return True",
                r"is-free as func\(price: decimal\) -> bool, but it is func\(price: da",
            ),
            ("price: Decimal)", "price: Decimal, b: bool)", "items.tidy"),
            (
                "bool:\n        return price == 0",
                "Decimal:\n        return price",
                r"but it is func\(price: decimal\) -> decimal",
            ),
            ("(text: str | None)", "(text: str | None, b: bool)", "class: More"),
        ):
            with self.subTest(new), self.assertRaisesRegex(ValueError, message):
                self.assertIn(old, TEXT)
                self.save(TEXT.replace(old, new), replace=True)
        fine = TEXT.replace("text: str)", "given: str)").replace("(text.", "(given.")
        self.assertNotEqual(fine, TEXT)
        fine += "\n    @staticmethod\n    def more() -> None:\n        pass\n"
        self.save(fine, replace=True)
        self.items.insert([{"id": 1, "name": " a  b"}])
        self.assertEqual(self.names(), ["a b"])

    def test_dropping_a_class(self):
        self.save(TEXT)
        self.save(shared("More", imports=["Text"]), "Text")
        self.db.drop_class("More")
        self.save(
            shared(
                "More",
                "f(text: str) -> str: return Text.tidied(text)",
                imports=["Text"],
            ),
            "Text",
        )
        self.trigger(TIDY, "Text")
        with self.assertRaisesRegex(ValueError, "used by trigger: items.tidy"):
            self.db.drop_class("Text")
        self.db.drop_trigger("items", "tidy")
        with self.assertRaisesRegex(ValueError, "used by class: More"):
            self.db.drop_class("Text")
        self.db.drop_class("More")
        self.db.drop_class("Text")
        self.assertEqual(self.db.classes(), [])
        for action in (self.db.drop_class, self.db.class_wit):
            with self.assertRaises(ClassNotFound):
                action("Text")
        self.save(TEXT)
        self.trigger(TIDY, "Text")
        self.db.drop_table("items")
        self.db.drop_class("Text")
        self.db.close()
        self.db = Database.open(self.path, sync=False)
        self.assertEqual(self.db.classes(), [])

    def test_after_triggers(self):
        self.db.create_table("log", LOG, ["id"])
        self.save(TEXT)
        source = """from torva_db.classes import Text


class Write(AfterInsert[Item], AfterDelete[Item]):
    def after_insert(self, new: list[Item]) -> None:
        log: list[Log] = []
        for item in new:
            for word in Text.words(item.name):
                log.append(Log(line=word))
            log.append(Log(line=Text.tidied(item.name)))
            if Text.is_free(item.price):
                item.add_error("free")
        Database.insert(log)

    def after_delete(self, old: list[Item]) -> None:
        pass
"""
        self.trigger(source, "Text", events=["insert", "delete"], inserts=["log"])
        self.items.insert([{"id": 1, "name": " a  b "}])
        lines = [row["line"] for row in self.db.table("log").scan()]
        self.assertEqual(lines, ["a", "b", "a b"])
        results = self.items.insert(
            [{"id": 2}, {"id": 3, "price": 0}], all_or_none=False
        )
        self.assertEqual([r.success for r in results], [True, False])

    def test_values_are_copied(self):
        self.save("""class Lists:
    @staticmethod
    def more(words: list[str]) -> list[str]:
        words.append("x")
        return words

    @staticmethod
    def nothing(words: list[str]) -> None:
        words.append("y")
""")
        self.before(
            """
            words = item.name.split()
            more = Lists.more(words)
            Lists.nothing(words)
            Lists.more(words)
            more.append("z")
            more = Lists.more(Lists.more(more))
            words.append("end")
            item.name = " ".join(words)
            item.name = "+".join(Lists.more(item.name.split()))
            """,
            "Lists",
        )
        self.items.insert([{"id": 1, "name": "a b"}, {"id": 2, "name": ""}])
        self.assertEqual(self.names(), ["a+b+end+x", "end+x"])

    def test_many_values_are_passed(self):
        names = [f"v{i}" for i in range(16)]
        given = ", ".join(f"{name}: int" for name in names)
        self.save(shared("Sum", f"last({given}) -> int: return v15"))
        values = ", ".join(map(str, range(16)))
        self.before(f"item.n = Sum.last({values})", "Sum")
        self.items.insert([{"id": 1}])
        self.assertEqual([row["n"] for row in self.items.scan()], [15])

    def test_classes_import_classes(self):
        self.save(TEXT)
        self.save(
            shared(
                "Left",
                "f(text: str) -> str: return Text.tidied(text)",
                imports=["Text"],
            ),
            "Text",
        )
        self.save(
            shared(
                "Right",
                "f(price: Decimal) -> bool: return Text.is_free(price)",
                "g(text: str) -> list[str]: return Text.words(text)",
                imports=["Text"],
            ),
            "Text",
        )
        self.save(
            """from torva_db.classes import Left, Right


class Top:
    @staticmethod
    def f(text: str, price: Decimal) -> str:
        if Right.f(price):
            return "+".join(Right.g(text))
        return Left.f(text)
""",
            "Left",
            "Right",
        )
        self.before("item.name = Top.f(item.name, item.price)", "Top")
        for _ in range(2):
            self.items.insert(
                [{"id": 1, "name": "a  b"}, {"id": 2, "name": "a  b", "price": 0}]
            )
            self.assertEqual(self.names(), ["a b", "a+b"])
            self.items.delete([(1,), (2,)])
            self.reopen()
        with self.assertRaisesRegex(ValueError, "other: Left -> Text -> Left"):
            self.save(
                importing("Left")
                + TEXT.replace("return price == 0", 'return Left.f("") == ""'),
                "Left",
                replace=True,
            )
        self.save(shared("More", imports=["Text"]), "Text")
        self.save(shared("More"), replace=True)
        self.save(shared("More2", "f() -> None: More.f()", imports=["More"]), "More")

    def test_a_class_that_imports_itself(self):
        self.save(shared("A"))
        wit = self.db.class_wit("A")
        self.save(shared("B"))
        source = shared("B", "f() -> None: A.f()", imports=["A"])
        wasm = compile_source(source, wit).wasm
        renamed = wasm.replace(b"class-a@", b"class-b@")
        with self.assertRaisesRegex(ValueError, "B -> B"):
            self.db.create_class("B", renamed, replace=True)
        with self.assertRaisesRegex(ValueError, "unknown class: class-c"):
            renamed = wasm.replace(b"class-a@", b"class-c@")
            self.db.create_class("B", renamed, replace=True)

    def test_the_depth_is_limited(self):
        same = "f(text: str) -> str: return text"
        self.save(shared("C1", same))

        def added(i):
            before = f"C{i - 1}"
            function = f"f(text: str) -> str: return {before}.f(text)"
            self.save(shared(f"C{i}", function, imports=[before]), before)

        for i in range(2, 17):
            added(i)
        with self.assertRaisesRegex(ValueError, "C17 imports classes more than 16"):
            added(17)
        self.save(shared("C0", same))
        with self.assertRaisesRegex(ValueError, "imports classes more than 16"):
            self.save(
                shared("C1", "f(text: str) -> str: return C0.f(text)", imports=["C0"]),
                "C0",
                replace=True,
            )
        self.before("item.name = C16.f(item.name)", "C16")
        found = []

        def insert():
            found.extend(self.items.insert([{"id": 1, "name": "deep"}]))

        thread = threading.Thread(target=insert)
        thread.start()
        thread.join()
        self.assertEqual((found, self.names()), ([(1,)], ["deep"]))

    def test_errors_inside_a_class(self):
        self.save(shared("Bad", "loop(n: int) -> int: return Bad.loop(n) + 1"))
        self.save(
            shared("More", "f(n: int) -> int: return Bad.loop(n)", imports=["Bad"]),
            "Bad",
        )
        self.before("item.n = Bad.loop(1)", "Bad")
        message = "^items.t: Bad.loop: wasm trap: .*exhausted$"
        with self.assertRaisesRegex(TriggerFailed, message):
            self.items.insert([{"id": 1}])
        self.db.drop_trigger("items", "t")
        self.before("item.n = More.f(1)", "More")
        with self.assertRaisesRegex(TriggerFailed, message):
            self.items.insert([{"id": 1}])
        self.assertEqual(self.names(), [])

    def test_the_memory_of_a_class_is_reused(self):
        self.save(shared("Same", 'f(text: str) -> bool: return text == "x"'))
        body = 'if Same.f(item.name):\n    item.name = "no"\n' * 40
        self.before(body, "Same")
        text = "y" * 10_000
        limits = TriggerLimits(memory_bytes=24 * 1024 * 1024, fuel=10**10)
        with self.db.trigger_limits(limits):
            self.items.insert({"id": i, "name": text} for i in range(100))
        self.assertEqual(set(self.names()), {text})

    def test_other_languages(self):
        self.save(TEXT)
        self.assertEqual(
            self.items.trigger_wit(classes=["Text"]),
            (TESTS / "class_trigger" / "items.wit").read_text(),
        )
        self.db.create_trigger("items", "rust", RUST_TRIGGER, ["insert"])
        self.items.insert([{"id": 1, "name": " a  b "}])
        self.assertEqual(self.names(), ["a b (2)"])
        with self.assertRaisesRegex(TriggerRejected, r"free: \(2,\)"):
            self.items.insert([{"id": 2, "price": 0}])
        self.db.drop_trigger("items", "rust")
        self.db.create_class("Prices", RUST_CLASS)
        wit = (TESTS / "class" / "class.wit").read_text().partition("\nworld")[0]
        self.assertEqual(self.db.class_wit("Prices"), wit)
        self.before(
            """
            item.price = Prices.with_cents(item.price)
            longest = Prices.longest(item.name.split())
            if longest is None:
                longest = "none"
            item.name = longest
            for number in Prices.from_(255, 7):
                item.n = number
            for number in Prices.from_(255, None):
                if number < 0:
                    item.best = Decimal(255)
            Prices.check(item.name != "bad")
            if item.id == 3:
                least = Prices.every(-128, -32768, -2147483648, 0, 0, 0.5, "01:02:03")
                most = Prices.every(
                    127, 32767, 2147483647, 65535, 4294967295, 1.5, None
                )
                item.name = f"{least} {most} {Prices.size(item.name.encode())}"
            if item.name == "large":
                Prices.every(128, 0, 0, 0, 0, 0.0, None)
            """,
            "Prices",
        )
        self.items.insert([{"id": 3, "name": "a ccc bb"}, {"id": 4, "name": ""}])
        found = [tuple(map(str, row.values())) for row in self.items.scan()][1:]
        every = "-128,-32768,-2147483648,0,0,0.5,01:02:03 "
        every += "127,32767,2147483647,65535,4294967295,1.5,- 3"
        self.assertEqual(found[0], ("3", every, "1.99", "255.00", "7"))
        self.assertEqual(found[1], ("4", "none", "1.99", "255.00", "7"))
        with self.assertRaisesRegex(TriggerFailed, "items.t: Prices.check: wasm trap"):
            self.items.insert([{"id": 5, "name": "bad"}])
        with self.assertRaisesRegex(TriggerRejected, "out of range|too large|s8"):
            self.items.insert([{"id": 5, "name": "large"}])

    def test_names(self):
        same = TEXT.partition(":")[2]
        for name, shown in (
            ("HTTPText", "class-http-text"),
            ("order_text", "class-order-text"),
            ("A1", "class-a1"),
        ):
            self.save(f"class {name}:{same}")
            self.assertIn(f"interface {shown} {{", self.db.class_wit(name))
        self.before("item.name = HTTPText.tidied(item.name)", "HTTPText")
        self.items.insert([{"id": 1, "name": " a"}])
        self.assertEqual(self.names(), ["a"])
        self.assertEqual(self.db.classes(), ["A1", "HTTPText", "order_text"])
        for name, message in (
            ("OrderText", "order_text and OrderText have the same name in WIT"),
            ("a1", "Two classes cannot differ only in case: A1 and a1"),
            ("con", "Windows"),
            ("a__b", "Invalid class name"),
            ("a.b", "Invalid class name"),
        ):
            with self.subTest(name), self.assertRaisesRegex(ValueError, message):
                valid = "Fine" if name in ("a__b", "a.b") else name
                made = compile_source(f"class {valid}:{same}")
                self.db.create_class(name, made.wasm)

    def test_the_wit(self):
        self.save(TEXT)
        self.save("""class Dates:
    @staticmethod
    def type_of(a: date, b: Decimal | None, record: str) -> list[datetime]:
        return []

    @staticmethod
    def interface(n: list[int | None]) -> float:
        return 1.0

    @staticmethod
    def nothing() -> None:
        pass
""")
        self.assertEqual(
            self.db.class_wit("Dates", "Dates"),
            """package torva-db:trigger@1.0.0;

interface class-dates {
  record decimal {
    decimal: string,
  }

  record date {
    date: string,
  }

  record timestamp {
    timestamp: string,
  }

  type-of: func(a: date, b: option<decimal>, %record: string) -> list<timestamp>;
  %interface: func(n: list<option<s64>>) -> f64;
  nothing: func();
}
""",
        )
        self.assertEqual(self.items.trigger_wit(classes=[]), self.items.wit)
        for name in ("inserts", "classes"):
            options: dict[str, Any] = {name: "Text"}
            with self.assertRaisesRegex(TypeError, f"{name} must be a collection"):
                self.items.trigger_wit(**options)
        with self.assertRaises(ClassNotFound):
            self.items.trigger_wit(classes=["Nope"])
        self.before("Dates.nothing()", "Dates")
        self.items.insert([{"id": 1}])


class CheckTests(ClassTestCase):
    def component(self, text):
        return bytes(wat2wasm(text))

    def test_the_wasm_of_a_class_is_checked(self):
        text = compile_source(TEXT).wasm
        memory = '(import "torva-db:trigger/database@1.0.0" (instance $d))'
        export = '(export "torva-db:trigger/class-text@1.0.0" (instance $i))'
        core = """(core module $m
            (memory (export "memory") 1)
            (func (export "f") (param i32 i32))
            (func (export "realloc") (param i32 i32 i32 i32) (result i32) (i32.const 0)))
        (core instance $c (instantiate $m))"""
        pair = f"""(component {core}
            (func $f (param "x" (tuple string)) (canon lift (core func $c "f")
                (memory (core memory $c "memory"))
                (realloc (core func $c "realloc"))))
            (instance $i (export "f" (func $f))) {export})"""
        for wasm, kind, message in (
            ("(component)", TypeError, "A class requires compiled WASM, not str"),
            (b"x", ValueError, "A class requires compiled WASM"),
            (self.component("(module)"), ValueError, "not a core module"),
            (self.component("(component)"), ValueError, "has no functions"),
            (self.component(EMPTY), ValueError, "The class Text has no functions"),
            (text + b"x", ValueError, "Invalid WASM component"),
            (
                self.component(f"(component {memory} (instance $i) {export})"),
                ValueError,
                "can only import other classes, not torva-db:trigger/database",
            ),
            (
                compile_source(shared("Other")).wasm,
                ValueError,
                "The class Text can only export torva-db:trigger/class-text@1.0.0, not ",
            ),
            (self.component(pair), ValueError, "f uses a type that classes cannot"),
            (RUST_TRIGGER, ValueError, "can only export"),
        ):
            with self.subTest(message), self.assertRaisesRegex(kind, message):
                self.db.create_class("Text", cast(Any, wasm))
        self.assertEqual(self.db.classes(), [])

    def test_a_trigger_needs_its_classes(self):
        self.save(TEXT)
        wasm = compile_source(TIDY, self.items.trigger_wit(classes=["Text"])).wasm
        self.db.drop_class("Text")
        with self.assertRaisesRegex(ValueError, "unknown class: class-text"):
            self.db.create_trigger("items", "tidy", wasm, ["insert"])
        self.save(TEXT.replace("is_free", "free"))
        with self.assertRaisesRegex(ValueError, "Text has no function is-free"):
            self.db.create_trigger("items", "tidy", wasm, ["insert"])
        self.assertEqual(self.items.triggers, ())


class StorageTests(ClassTestCase):
    def test_transactions(self):
        self.save(TEXT)
        self.trigger(TIDY, "Text")
        with self.assertRaises(KeyError), self.db.transaction():
            self.save(DASHED, replace=True)
            self.save(shared("More"))
            self.items.insert([{"id": 1, "name": "a b"}])
            self.assertEqual(self.names(), ["a-b"])
            raise KeyError
        self.assertEqual((self.names(), self.db.classes()), ([], ["Text"]))
        with self.db.transaction():
            with self.assertRaises(KeyError), self.db.savepoint():
                self.save(DASHED, replace=True)
                raise KeyError
            self.items.insert([{"id": 1, "name": "a b"}])
        self.assertEqual(self.names(), ["a b"])

    def test_another_connection(self):
        with Database.open(self.path, sync=False) as other:
            self.save(TEXT)
            self.trigger(TIDY, "Text")
            other.table("items").insert([{"id": 1, "name": " a "}])
            self.save(DASHED, replace=True)
            other.table("items").insert([{"id": 2, "name": "a b"}])
            self.assertEqual(self.names(), ["a", "a-b"])
            self.db.drop_trigger("items", "tidy")
            other.drop_class("Text")
            self.assertEqual(self.db.classes(), [])

    def test_the_catalog(self):
        self.save(TEXT)
        self.save(
            shared(
                "More",
                "f(text: str) -> str: return Text.tidied(text)",
                imports=["Text"],
            ),
            "Text",
        )
        self.trigger(TIDY, "Text")
        rows = {
            name: [
                {k: v for k, v in row.items() if k not in ("wasm", "table_id")}
                for row in self.db.table(f"catalog.{name}").scan()
            ]
            for name in ("classes", "class_imports", "trigger_imports")
        }
        self.assertEqual(
            rows,
            {
                "classes": [{"name": "More"}, {"name": "Text"}],
                "class_imports": [{"class": "More", "imported": "Text"}],
                "trigger_imports": [{"trigger": "tidy", "imported": "Text"}],
            },
        )
        self.db.flush()
        self.db.create_index("items", "by_name", ["name"])
        self.reopen()
        self.items.insert([{"id": 1, "name": " a "}])
        self.assertEqual(self.names(), ["a"])

    def test_a_damaged_catalog(self):
        self.save(TEXT)
        self.save(shared("More"))
        self.trigger(TIDY, "Text")
        rows = self.db._engine.inspect().catalog.dump()
        self.assertEqual(Catalog.load(rows), self.db._engine.inspect().catalog)
        circle = [
            {"class": "More", "imported": "Text"},
            {"class": "Text", "imported": "More"},
        ]
        unknown = [{"class": "More", "imported": "Nope"}]
        for damaged in (
            {"class_imports": circle},
            {"class_imports": unknown},
            {"classes": [c for c in rows["classes"] if c["name"] == "More"]},
        ):
            with self.assertRaises(CorruptionError):
                Catalog.load({**rows, **damaged})

    def test_sql(self):
        self.db.close()
        connection = torva_db.connect(self.path, sync=False)
        self.addCleanup(connection.close)
        run, text = connection.execute, compile_source(TEXT).wasm
        run("create class Text as ?", (text,))
        with self.assertRaisesRegex(ProgrammingError, "ClassExists: Text"):
            run("create class Text as ?", (text,))
        run("create or replace class Text as ?", (text,))
        wit = connection._database.table("items").trigger_wit(classes=["Text"])
        wasm = compile_source(TIDY, wit).wasm
        run("create trigger tidy before insert on items as ?", (wasm,))
        run("insert into items (id, name) values (1, ' a  b ')")
        self.assertEqual(run("select name from items").fetchall(), [("a b",)])
        with self.assertRaisesRegex(IntegrityError, "not free"):
            run("insert into items (id, price) values (2, 0)")
        for sql, given, message in (
            ("drop class Text", (), "used by trigger: items.tidy"),
            ("drop class Nope", (), "ClassNotFound: Nope"),
            ("create class A as ?", ("x",), "compiled WASM, not str"),
            ("create class A as name", (), ""),
            ("create or replace table A as ?", (b"",), "Expected CLASS"),
            ("create class", (), "a class name"),
            ("create nope", (), "TABLE, INDEX, CLASS or SCHEMA"),
        ):
            with self.subTest(sql), self.assertRaisesRegex(ProgrammingError, message):
                run(sql, given)
        run("drop trigger tidy on items")
        run("drop class Text")
        connection.rollback()
        self.assertEqual(connection._database.classes(), [])
        run("create class Text as ?", (text,))
        connection.commit()
        found = run("select name from catalog.classes").fetchall()
        self.assertEqual(found, [("Text",)])


if __name__ == "__main__":
    unittest.main()
