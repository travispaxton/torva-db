import math
import multiprocessing
import tempfile
import threading
import unittest
from datetime import UTC, date, datetime, time, timedelta
from decimal import Decimal
from pathlib import Path
from typing import Any

import torva_db
from torva_db import (
    Access,
    CalloutResult,
    Column,
    Database,
    TriggerLimits,
    after_commit,
)
from torva_db.compiler import CompileError, compile_source
from torva_db.dbapi import OperationalError, ProgrammingError
from torva_db.errors import (
    AccessDenied,
    CalloutNotFound,
    DatabaseError,
    TriggerFailed,
    TriggerRejected,
    TriggerTooDeep,
)

START = datetime(2026, 1, 1, 12, tzinfo=UTC)
ITEMS = [
    Column("id", "int32"),
    Column("name", "string", default="x"),
    Column("at", "timestamp", default=START),
]
SPIN = """
class {name}({timing}Insert[Item]):
    def {timing_}_insert(self, new: list[Item]) -> None:
        total = 0
        for i in range({turns}):
            total += i % 7
        {then}
"""


GROW = """
class T(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            text = "y"
            for i in range(TIMES):
                text += text
            item.name = str(len(text))
"""


class Crypto:
    def sign(self, text: str, key: bytes) -> bytes:
        return key + text.encode()


class Echo:
    def all(
        self,
        flag: bool,
        number: int,
        ratio: float,
        text: str,
        data: bytes,
        price: Decimal,
        day: date,
        at: datetime,
    ) -> str:
        return repr((flag, number, ratio, text, data, price, day, at))

    def noon(self, hour: time) -> time:
        return hour.replace(minute=30)

    def shout(self, words: list[str]) -> list[str]:
        return [word.upper() for word in words]

    def maybe(self, text: str | None) -> str | None:
        return None if text else "none"

    def half(self, price: Decimal) -> Decimal:
        return price / 2

    def later(self, at: datetime) -> datetime:
        return at + timedelta(hours=1)

    def nothing(self) -> None:
        pass


class Mail:
    def __init__(self):
        self.sent: list[Any] = []
        self.problem: BaseException | None = None
        self.action: Any = None

    @after_commit
    def send(self, to: str, count: int) -> None:
        if self.action is not None:
            self.action()
        if self.problem is not None:
            raise self.problem
        self.sent.append((to, count))

    def check(self, to: str) -> bool:
        return "@" in to


SEND = """
from torva_db.services import Mail


class Notify(AfterInsert[Item]):
    def after_insert(self, new: list[Item]) -> None:
        for item in new:
            Mail.send(item.name, item.id)
"""


class HostingTestCase(unittest.TestCase):
    services: Any = None
    now: Any = START

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "db"
        self.db = self.opened(Database.create)
        self.addCleanup(lambda: self.db.close())
        self.items = self.db.create_table("items", ITEMS, ["id"])

    def clock(self):
        return self.now

    def opened(self, action, **given):
        options = {"clock": self.clock, "services": self.services, **given}
        return action(self.path, sync=False, **options)

    def reopen(self, **given):
        self.db.close()
        self.db = self.opened(Database.open, **given)
        self.items = self.db.table("items")

    def trigger(self, source, *services, table="items", name="t", inserts=()):
        wit = self.db.table(table).trigger_wit(inserts, services=services)
        made = compile_source(source, wit)
        self.db.create_trigger(table, name, made.wasm, made.events, made.timing)

    def before(self, body, *services, name="t"):
        lines = "".join(f"from torva_db.services import {s}\n" for s in services)
        source = f"""{lines}
class T(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            {body}
"""
        self.trigger(source, *services, name=name)

    def spin(self, turns, table="items", then="pass", inserts=()):
        source = SPIN.format(
            name="Spin", timing="After", timing_="after", turns=turns, then=then
        )
        self.trigger(source, table=table, name="spin", inserts=inserts)

    def add(self, *ids, **row):
        self.items.insert({"id": id, **row} for id in ids)

    def names(self):
        return [row["name"] for row in self.items.scan()]


class LimitTests(HostingTestCase):
    def test_limits_of_the_database(self):
        self.spin(200_000)
        self.add(1)
        self.reopen(limits=TriggerLimits(fuel=100_000, fuel_per_row=0))
        with self.assertRaisesRegex(TriggerFailed, "fuel"):
            self.add(2)
        with self.db.trigger_limits(TriggerLimits(fuel=100_000_000)):
            self.add(2)
        with self.assertRaisesRegex(TriggerFailed, "fuel"):
            self.add(3)
        self.assertEqual(len(self.names()), 2)

    def test_limits_of_one_call(self):
        self.spin(200_000)
        low = TriggerLimits(fuel=100_000, fuel_per_row=0)
        with self.db.trigger_limits(low):
            with self.assertRaisesRegex(TriggerFailed, "fuel"):
                self.add(1)
            with self.db.trigger_limits(TriggerLimits(fuel_per_row=50_000_000)):
                self.add(1)
            with self.assertRaisesRegex(TriggerFailed, "fuel"):
                self.add(2)
            other = threading.Thread(target=self.add, args=(3,))
            other.start()
            other.join()
        self.add(2)
        self.assertEqual(len(self.names()), 3)

    def test_an_error_ends_the_limits(self):
        self.spin(200_000)
        with (
            self.assertRaises(ZeroDivisionError),
            self.db.trigger_limits(TriggerLimits(fuel=1, fuel_per_row=0)),
        ):
            raise ZeroDivisionError
        self.add(1)

    def test_every_call_of_a_transaction_has_its_own_allowance(self):
        self.spin(200_000)
        limits = TriggerLimits(fuel=self.needed(), fuel_per_row=0)
        with self.db.trigger_limits(limits), self.db.transaction():
            for i in range(10, 15):
                self.add(i)
        self.assertEqual(len(self.names()), 5)

    def needed(self, *rows):
        low, high = 1, 1 << 30
        while high - low > high // 50:
            middle = (low + high) // 2
            limits = TriggerLimits(fuel=middle, fuel_per_row=0)
            try:
                with self.db.transaction(), self.db.trigger_limits(limits):
                    self.add(1)
                    raise ZeroDivisionError
            except TriggerFailed:
                low = middle
            except ZeroDivisionError:
                high = middle
        return high

    def test_one_call_shares_its_fuel(self):
        self.db.create_table("others", ITEMS, ["id"])
        self.spin(200_000)
        alone = self.needed()
        self.db.drop_trigger("items", "spin")
        then = "Database.insert([Others(id=new[0].id, name='y')])"
        self.spin(200_000, then=then, inserts=["others"])
        chain = self.needed()
        self.assertLess(chain, alone * 1.5)
        self.spin(200_000, table="others")
        both = self.needed()
        self.assertGreater(both, alone * 1.9)
        limits = TriggerLimits(fuel=alone * 3 // 2, fuel_per_row=0)
        with self.db.trigger_limits(limits):
            self.db.table("others").insert([{"id": 1}])
            with self.assertRaisesRegex(TriggerFailed, "fuel"):
                self.add(2)
        per_row = TriggerLimits(fuel=1, fuel_per_row=alone * 3 // 2)
        with self.db.trigger_limits(per_row):
            self.db.table("others").insert([{"id": 9}])
            with self.assertRaisesRegex(TriggerFailed, "fuel"):
                self.add(2)
        self.assertEqual(self.names(), [])

    def test_memory(self):
        self.trigger(GROW.replace("TIMES", "21"))
        self.add(1)
        for memory in (4_000_000, 1):
            limits = TriggerLimits(memory_bytes=memory)
            with self.assertRaises(TriggerFailed), self.db.trigger_limits(limits):
                self.add(2)
        self.add(2)
        self.assertEqual(self.names(), [str(1 << 21)] * 2)

    def test_memory_is_returned(self):
        def fits(memory):
            try:
                with (
                    self.db.transaction(),
                    self.db.trigger_limits(TriggerLimits(memory_bytes=memory << 20)),
                ):
                    self.add(1)
                    raise ZeroDivisionError
            except TriggerFailed:
                return False
            except ZeroDivisionError:
                return True

        source = GROW.replace("TIMES", "20")
        self.trigger(source)
        alone = next(memory for memory in range(1, 256) if fits(memory))
        self.assertGreater(alone, 1)
        for name in ("second", "third"):
            self.trigger(source, name=name)
        self.assertTrue(fits(alone))
        self.assertFalse(fits(alone - 1))

    def test_depth(self):
        for name in ("b", "c"):
            self.db.create_table(name, ITEMS, ["id"])
        for table, into in (("items", "b"), ("b", "c")):
            made = f"Database.insert([{into.upper()}(id=1, name='y')])"
            self.spin(1, table=table, then=made, inserts=[into])
        self.spin(1, table="c")
        for depth in (1, 2):
            with (
                self.db.trigger_limits(TriggerLimits(depth=depth)),
                self.assertRaises(TriggerTooDeep),
            ):
                self.add(1)
        with self.db.trigger_limits(TriggerLimits(depth=3)):
            self.add(1)

    def test_sql(self):
        self.spin(200_000)
        self.db.close()
        low = TriggerLimits(fuel=100_000, fuel_per_row=0)
        high = TriggerLimits(fuel=100_000_000)
        insert = "insert into items (id) values (?)"
        with torva_db.connect(self.path, limits=low) as connection:
            with self.assertRaisesRegex(OperationalError, "fuel"):
                connection.execute(insert, (1,))
            connection.execute(insert, (1,), limits=high)
            connection.executemany(insert, [(2,), (3,)], limits=high)
            with self.assertRaisesRegex(OperationalError, "fuel"):
                connection.executemany(insert, [(4,)])
            found = connection.execute("select count(*) from items", limits=low)
            self.assertEqual(found.fetchall(), [(3,)])

    def test_expiry_keeps_the_limits_of_the_database(self):
        self.db.create_index("items", "by_at", ["at"])
        self.db.set_ttl("items", "at", timedelta(hours=1))
        source = """class T(AfterDelete[Item]):
    def after_delete(self, old: list[Item]) -> None:
        pass
"""
        self.trigger(source)
        self.add(1, at=START)
        self.now = START + timedelta(hours=2)
        with self.db.trigger_limits(TriggerLimits(fuel=1, fuel_per_row=0)):
            self.assertEqual(self.names(), [])

    def test_wrong_limits(self):
        cases: Any = (
            ("fuel", 0, ValueError),
            ("fuel", 1 << 63, ValueError),
            ("memory_bytes", 0, ValueError),
            ("fuel_per_row", -1, ValueError),
            ("depth", 0, ValueError),
            ("depth", 1.5, TypeError),
            ("depth", True, TypeError),
        )
        for name, value, error in cases:
            with self.subTest(name, value=value), self.assertRaises(error):
                TriggerLimits(**{name: value})
        wrong: Any = 5
        with self.assertRaises(TypeError):
            self.reopen(limits=wrong)
        self.reopen()
        with self.assertRaises(TypeError), self.db.trigger_limits(wrong):
            pass
        largest = TriggerLimits(fuel=(1 << 63) - 1, fuel_per_row=(1 << 63) - 1)
        self.spin(1)
        with self.db.trigger_limits(largest):
            self.add(*range(10))


class ClockTests(HostingTestCase):
    def test_sql(self):
        self.db.close()
        with torva_db.connect(self.path, clock=self.clock) as connection:
            found = connection.execute("select now(), now() = now() from items")
            self.assertEqual(found.fetchall(), [])
            connection.execute("insert into items (id, at) values (1, now())")
            found = connection.execute("select at, now() = at from items")
            self.assertEqual(found.fetchall(), [(START, True)])

    def test_triggers(self):
        readings = iter(range(100))
        self.before("item.at = Clock.now()", "Clock")
        self.reopen(clock=lambda: START + timedelta(hours=next(readings)))
        self.add(1, 2, 3)
        self.add(4)
        found = [row["at"] for row in self.items.scan()]
        self.assertEqual(len(set(found)), 2)
        self.assertEqual(len(set(found[:3])), 1)
        log = [Column("id", "int32"), Column("at", "timestamp")]
        self.db.create_table("log", log, ["id"])
        source = """
from torva_db.services import Clock


class After(AfterInsert[Item]):
    def after_insert(self, new: list[Item]) -> None:
        log: list[Log] = []
        for item in new:
            log.append(Log(id=item.id, at=Clock.now()))
        Database.insert(log)
"""
        self.trigger(source, "Clock", name="after", inserts=["log"])
        self.add(5)
        self.assertEqual(len(list(self.db.table("log").scan())), 1)

    def test_the_time_of_the_system(self):
        self.before("item.at = Clock.now()", "Clock")
        self.reopen(clock=None)
        before = datetime.now(UTC)
        self.add(1)
        [row] = self.items.scan()
        self.assertTrue(before <= row["at"] <= datetime.now(UTC))

    def test_time_zones(self):
        self.now = datetime.fromisoformat("2026-01-01T14:00+02:00")
        self.before("item.at = Clock.now()", "Clock")
        self.add(1)
        [row] = self.items.scan()
        self.assertEqual(row["at"], START)

    def test_wrong_clocks(self):
        wrong: Any = START
        with self.assertRaises(TypeError):
            self.reopen(clock=wrong)
        self.reopen()
        self.db.create_index("items", "by_at", ["at"])
        self.db.set_ttl("items", "at", timedelta(hours=1))
        self.add(1, at=START)

        def broken():
            raise LookupError("no clock")

        for clock, error, message in (
            (lambda: START.replace(tzinfo=None), TypeError, "time zone"),
            (lambda: 5, TypeError, "time zone"),
            (broken, LookupError, "no clock"),
        ):
            with self.subTest(message):
                with self.assertRaisesRegex(error, message):
                    self.reopen(clock=clock)
                self.reopen()
                self.assertEqual(len(self.names()), 1)

    def test_a_clock_cannot_use_the_database(self):
        self.db.create_index("items", "by_at", ["at"])
        self.db.set_ttl("items", "at", timedelta(hours=1))
        self.now = None

        def clock():
            if self.now is not None:
                self.names()
            return START

        self.reopen(clock=clock)
        self.now = START
        with self.assertRaisesRegex(DatabaseError, "cannot use the database"):
            self.add(1)
        self.now = None
        self.add(1)
        self.assertEqual(len(self.names()), 1)


class ServiceTests(HostingTestCase):
    def setUp(self):
        self.mail = Mail()
        self.services = {"Crypto": Crypto(), "Echo": Echo(), "Mail": self.mail}
        super().setUp()

    def test_call(self):
        self.before('item.name = Crypto.sign(item.name, b"k-").decode()', "Crypto")
        self.add(1, 2, name="a")
        self.assertEqual(self.names(), ["k-a"] * 2)

        class Fake:
            def sign(self, text: str, key: bytes) -> bytes:
                return b"fake"

        self.reopen(services={"Crypto": Fake()})
        self.add(3)
        self.assertEqual(self.names()[-1], "fake")

    def test_every_type(self):
        arguments = 'True, -5, 0.1, "é\\0", b"\\x00\\xff", Decimal("1.50"), day, at'
        source = f"""
from torva_db.services import Clock, Echo


class T(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        at = Clock.now()
        day = at.date()
        Echo.nothing()
        for item in new:
            item.name = Echo.all({arguments})
            words = Echo.shout(["a", "b"])
            for word in Echo.shout([]):
                words.append(word)
            empty = Echo.maybe("x")
            full = Echo.maybe(None)
            if empty is None and full is not None:
                words.append(full)
            words.append(Echo.noon("10:00:00"))
            words.append(str(Echo.half(Decimal("3"))))
            item.name += " " + " ".join(words)
            item.at = Echo.later(at)
"""
        self.trigger(source, "Clock", "Echo")
        self.add(1)
        given = (True, -5, 0.1, "é\0", b"\0\xff", Decimal("1.50"), START.date(), START)
        expected = f"{given!r} A B none 10:30:00 1.5"
        [row] = self.items.scan()
        self.assertEqual(
            row, {"id": 1, "name": expected, "at": START + timedelta(hours=1)}
        )

    def test_wit(self):
        wit = self.items.trigger_wit(services=["Mail", "Clock"])
        for part in (
            (
                "interface service-mail {\n"
                "  check: func(to: string) -> result<bool, string>;\n"
                "  send: func(to: string, count: s64) -> result<_, string>;\n}\n"
            ),
            (
                "interface service-clock {\n  record timestamp {\n    timestamp: string,\n"
                "  }\n\n  now: func() -> result<timestamp, string>;\n}\n"
            ),
        ):
            self.assertIn(part, wit)
        self.assertEqual(wit.count("import service-mail;"), 2)
        with self.assertRaisesRegex(ValueError, "without the service Nope"):
            self.items.trigger_wit(services=["Nope"])

    def test_errors(self):
        class Broken:
            def fail(self, kind: str) -> str:
                if kind == "empty":
                    raise LookupError
                if kind == "stop":
                    raise KeyboardInterrupt
                raise ValueError(f"bad {kind}")

            def wrong(self) -> int:
                result: Any = "5"
                return result

            def nothing(self) -> int:
                result: Any = None
                return result

            def large(self) -> int:
                return 1 << 64

        self.reopen(services={"Broken": Broken()})
        source = """
from torva_db.services import Broken


class T(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            if item.name == "wrong":
                Broken.wrong()
            if item.name == "nothing":
                Broken.nothing()
            if item.name == "large":
                Broken.large()
            if item.name == "caught":
                try:
                    Broken.fail("caught")
                except RuntimeError as e:
                    item.name = str(e)
            else:
                Broken.fail(item.name)
"""
        self.trigger(source, "Broken")
        self.add(1, name="caught")
        self.assertEqual(self.names(), ["bad caught"])
        for name, message in (
            ("x", "bad x"),
            ("empty", "LookupError"),
            ("wrong", "Broken.wrong requires an int"),
            ("nothing", "Broken.nothing returned None"),
            ("large", "outside of int64"),
        ):
            with self.subTest(name), self.assertRaisesRegex(TriggerRejected, message):
                self.add(2, name=name)
        with self.assertRaises(KeyboardInterrupt):
            self.add(2, name="stop")
        self.add(2, name="caught")
        self.assertEqual(len(self.names()), 2)

    def test_missing_and_changed_services(self):
        wit = self.items.trigger_wit(services=["Crypto"])
        source = """
from torva_db.services import Crypto


class T(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            item.name = Crypto.sign("a", b"b").decode()
"""
        wasm = compile_source(source, wit).wasm
        create = ("items", "t", wasm, ["insert"])
        self.reopen(services={})
        with self.assertRaisesRegex(ValueError, "not opened with: crypto"):
            self.db.create_trigger(*create)
        self.reopen()
        self.db.create_trigger(*create)
        self.reopen(services={})
        with self.assertRaisesRegex(TriggerFailed, "not opened with: crypto"):
            self.add(1)

        class Other:
            def sign(self, text: str) -> bytes:
                return b""

        class Empty:
            def other(self) -> None:
                pass

        for service, message in (
            (Other(), "uses Crypto.sign as func"),
            (Empty(), "service Crypto has no function sign"),
        ):
            self.reopen(services={"Crypto": service})
            with self.assertRaisesRegex(TriggerFailed, message):
                self.add(1)
        self.reopen()
        self.add(1)

    def test_a_service_cannot_use_its_database(self):
        self.db.create_table("others", ITEMS, ["id"])
        others = self.db.table("others")
        problems = []

        class Nosy:
            def look(self) -> None:
                action()

        self.reopen(services={"Nosy": Nosy()})
        others = self.db.table("others")
        self.before("Nosy.look()", "Nosy")
        engine = self.db._engine
        for action in (
            lambda: list(others.scan()),
            lambda: others.insert([{"id": 1}]),
            lambda: self.db.create_user("x"),
            lambda: self.db.run_callouts(),
            lambda: self.db.close(),
            lambda: engine.begin(),
            lambda: engine.end("done"),
            lambda: engine.end("failed"),
            lambda: engine.mark(),
            lambda: self.opened(Database.open).close(),
        ):
            with self.subTest(len(problems)):
                with (
                    self.assertRaises(TriggerRejected) as caught,
                    self.db.transaction(),
                ):
                    self.add(1)
                problems.append(str(caught.exception))
        self.assertEqual(len(problems), 10)
        for problem in problems[:-1]:
            self.assertRegex(
                problem, "cannot use the database|cannot close|another transaction"
            )
        self.assertRegex(problems[-1], "another handle")
        self.assertEqual(self.names(), [])

        def action():
            pass

        self.add(1)
        self.assertEqual(len(self.names()), 1)

    def test_only_triggers_can_use_services(self):
        source = """
from torva_db.services import Crypto


class Shared:
    @staticmethod
    def f(text: str) -> bytes:
        return Crypto.sign(text, b"")
"""
        with self.assertRaisesRegex(CompileError, "Only a trigger"):
            compile_source(source, self.items.trigger_wit(services=["Crypto"]))
        with self.assertRaisesRegex(CompileError, "no service Nope"):
            compile_source(
                "from torva_db.services import Nope\n\n\n"
                "class T(BeforeInsert[Item]):\n"
                "    def before_insert(self, new: list[Item]) -> None:\n"
                "        Nope.f()\n",
                self.items.trigger_wit(),
            )

    def test_wrong_services(self):
        class Untyped:
            def f(self, a) -> None:
                pass

        class NoReturn:
            def f(self, a: int):
                pass

        class Odd:
            def f(self, a: dict[str, int]) -> None:
                pass

        class Camel:
            def sendMail(self) -> None:
                pass

        class Waiting:
            async def f(self) -> None:
                pass

        class Many:
            def f(self, *a: int) -> None:
                pass

        class Answer:
            @after_commit
            def f(self) -> Any:
                return 5

        class Bare:
            pass

        for service, message in (
            (Untyped(), "S.f needs a type for a"),
            (NoReturn(), "S.f needs a return type"),
            (Odd(), r"S.f cannot use the type dict\[str, int\]"),
            (Camel(), "snake case, not sendMail"),
            (Waiting(), "S.f cannot be async"),
            (Many(), "positional"),
            (Answer(), "cannot use the type"),
            (Bare(), "no public methods"),
            (Crypto, "must be an object, not a class"),
        ):
            with (
                self.subTest(message),
                self.assertRaisesRegex((TypeError, ValueError), message),
            ):
                self.reopen(services={"S": service})
        for services, message in (
            ({"Clock": Crypto()}, "Clock is built in"),
            ({"a b": Crypto()}, "Invalid service name"),
            ({"HttpClient": Crypto(), "HTTPClient": Crypto()}, "same name in WIT"),
            ([Crypto()], "must be a mapping"),
        ):
            with (
                self.subTest(message),
                self.assertRaisesRegex((TypeError, ValueError), message),
            ):
                self.reopen(services=services)

    def test_static_and_class_methods(self):
        class Kinds:
            @staticmethod
            def one(a: int) -> int:
                return a + 1

            @classmethod
            def two(cls, a: int) -> int:
                return a + 2

            @property
            def three(self) -> int:
                raise AssertionError

            def from_(self, in_: int) -> int:
                return in_ + 4

        self.reopen(services={"Kinds": Kinds()})
        sum = "Kinds.one(0) + Kinds.two(0) + Kinds.from_(0)"
        self.before(f"item.name = str({sum})", "Kinds")
        self.add(1)
        self.assertEqual(self.names(), ["7"])


class CalloutTests(HostingTestCase):
    def setUp(self):
        self.mail = Mail()
        self.services = {"Mail": self.mail}
        super().setUp()
        self.trigger(SEND, "Mail")

    def waiting(self):
        return list(self.db.table("catalog.callouts").scan())

    def errors(self):
        return [done.error for done in self.db.run_callouts()]

    def test_run(self):
        self.add(1, 2, name="ada@x")
        self.assertEqual(self.mail.sent, [])
        [first, second] = self.waiting()
        self.assertEqual(
            first,
            {
                "id": first["id"],
                "service": "Mail",
                "function": "send",
                "arguments": '[{"string":"ada@x"},{"s64":1}]',
                "queued": START,
                "attempts": 0,
                "error": None,
            },
        )
        self.reopen()
        done = self.db.run_callouts()
        self.assertEqual(
            done,
            [CalloutResult(row["id"], "Mail", "send") for row in (first, second)],
        )
        self.assertTrue(all(result.success for result in done))
        self.assertEqual(self.mail.sent, [("ada@x", 1), ("ada@x", 2)])
        self.assertEqual(self.waiting(), [])
        self.assertEqual(self.db.run_callouts(), [])

    def test_rollback(self):
        with self.assertRaises(ZeroDivisionError), self.db.transaction():
            self.add(1)
            raise ZeroDivisionError
        self.assertEqual(self.waiting(), [])
        with self.db.transaction():
            self.add(1)
            with self.assertRaises(ZeroDivisionError), self.db.savepoint():
                self.add(2)
                raise ZeroDivisionError
            self.add(3)
        self.errors()
        self.assertEqual([count for _, count in self.mail.sent], [1, 3])

    def test_refused_rows_send_nothing(self):
        found = self.items.insert([{"id": 1}, {"id": 1}, {"id": 2}], all_or_none=False)
        self.errors()
        sent = [count for _, count in self.mail.sent]
        self.assertEqual(sent, [key[0] for r in found if r.success and (key := r.key)])

    def test_failures_wait_for_the_next_run(self):
        self.add(1, 2)
        self.mail.problem = ConnectionError("offline")
        self.assertEqual(self.errors(), ["offline"] * 2)
        self.assertEqual(self.errors(), ["offline"] * 2)
        found = [(row["attempts"], row["error"]) for row in self.waiting()]
        self.assertEqual(found, [(2, "offline")] * 2)
        self.mail.problem = None
        self.db.drop_callout(self.waiting()[0]["id"])
        self.assertEqual(self.errors(), [None])
        self.assertEqual(self.mail.sent, [("x", 2)])
        with self.assertRaises(CalloutNotFound):
            self.db.drop_callout(1)

    def test_stopping_keeps_the_callout(self):
        self.add(1)
        self.mail.problem = KeyboardInterrupt()
        with self.assertRaises(KeyboardInterrupt):
            self.db.run_callouts()
        self.mail.problem = None
        self.assertEqual(self.errors(), [None])

    def test_a_callout_may_use_the_database(self):
        self.add(1)

        def action():
            self.mail.action = None
            self.add(5)

        self.mail.action = action
        self.assertEqual(self.errors(), [None])
        self.assertEqual(len(self.names()), 2)
        self.assertEqual(self.errors(), [None])
        self.assertEqual(self.mail.sent, [("x", 1), ("x", 5)])

    def test_not_inside_a_transaction_or_itself(self):
        self.add(1)
        with (
            self.db.transaction(),
            self.assertRaisesRegex(DatabaseError, "inside a transaction"),
        ):
            self.db.run_callouts()
        self.mail.action = self.db.run_callouts
        [error] = self.errors()
        self.assertRegex(error or "", "already running the callouts")
        self.mail.action = None
        self.assertEqual(self.errors(), [None])

    def test_changed_services(self):
        self.add(1)

        class Renamed:
            @after_commit
            def other(self) -> None:
                pass

        class Retyped:
            @after_commit
            def send(self, to: str, count: str) -> None:
                pass

        class Shorter:
            @after_commit
            def send(self, to: str) -> None:
                pass

        for services, message in (
            ({}, "without the service Mail"),
            ({"Mail": Renamed()}, "Mail has no send"),
            ({"Mail": Retyped()}, "count was saved as s64, but it is now string"),
            ({"Mail": Shorter()}, "send takes 1 arguments, but 2 were saved"),
        ):
            with self.subTest(message):
                self.reopen(services=services)
                [error] = self.errors()
                self.assertRegex(error or "", message)
        self.reopen()
        self.assertEqual(self.errors(), [None])

    def test_every_type(self):
        given = []

        class Keep:
            @after_commit
            def all(
                self,
                ratios: list[float],
                data: bytes,
                price: Decimal,
                at: datetime,
                hour: time,
                names: list[str | None],
                flag: bool | None,
            ) -> None:
                given.append((ratios, data, price, at, hour, names, flag))

        self.reopen(services={"Keep": Keep(), "Mail": self.mail})
        source = """
from torva_db.services import Clock, Keep


class T(AfterInsert[Item]):
    def after_insert(self, new: list[Item]) -> None:
        big = 1e300
        ratios = [0.1, -0.0, 5e-324, big * big, -big * big]
        names: list[str | None] = ["é", None, ""]
        price = Decimal("-0.100")
        Keep.all(ratios, b"\\x00\\xff", price, Clock.now(), "10:00:00.5", names, None)
"""
        self.trigger(source, "Clock", "Keep", name="keep")
        self.add(1)
        self.assertEqual(self.errors(), [None, None])
        [(ratios, *others)] = given
        self.assertEqual(ratios, [0.1, 0.0, 5e-324, math.inf, -math.inf])
        self.assertEqual(math.copysign(1, ratios[1]), -1)
        price = Decimal("-0.100")
        hour = time(10, 0, 0, 500_000)
        self.assertEqual(others, [b"\0\xff", price, START, hour, ["é", None, ""], None])

    def test_a_before_trigger_cannot_queue(self):
        message = "before trigger cannot call Mail.send"
        with self.assertRaisesRegex(ValueError, message):
            self.before("Mail.send(item.name, 1)", "Mail", name="early")
        self.before(
            'if not Mail.check(item.name):\n                item.name += "@"',
            "Mail",
            name="late",
        )
        self.add(1, name="a")
        self.assertEqual(self.names(), ["a@"])

    def test_users(self):
        self.db.set_access("items", Access({"view": "true", "create": "true"}))
        full = self.db.with_full_access()
        ada = full.create_user("ada")
        user = self.db.as_user(ada)
        user.table("items").insert([{"id": 1}])
        for action in (user.run_callouts, lambda: user.drop_callout(1)):
            with self.assertRaises(AccessDenied):
                action()
        with self.assertRaises(AccessDenied):
            list(user.table("catalog.callouts").scan())
        self.assertEqual(len(full.run_callouts()), 1)

    def test_sql(self):
        self.db.close()
        with torva_db.connect(self.path, services=self.services) as connection:
            connection.execute("insert into items (id) values (1)")
            with self.assertRaisesRegex(OperationalError, "inside a transaction"):
                connection.run_callouts()
            connection.commit()
            found = connection.execute("select service, attempts from catalog.callouts")
            self.assertEqual(found.fetchall(), [("Mail", 0)])
            with self.assertRaises(ProgrammingError):
                connection.execute("delete from catalog.callouts")
            connection.rollback()
            [done] = connection.run_callouts()
            self.assertTrue(done.success)

    def test_threads_and_handles_send_once(self):
        self.add(*range(60))
        counts = []

        def work():
            with self.opened(Database.open) as db:
                counts.append(len(db.run_callouts()))

        workers = [threading.Thread(target=work) for _ in range(4)]
        for worker in workers:
            worker.start()
        counts.append(len(self.db.run_callouts()))
        for worker in workers:
            worker.join()
        self.assertEqual(sum(counts), 60)
        self.assertEqual(sorted(count for _, count in self.mail.sent), list(range(60)))

    def test_processes_send_once(self):
        self.add(*range(40))
        log = self.path.with_name("sent")
        log.touch()
        context = multiprocessing.get_context("spawn")
        given = (self.path, log)
        workers = [context.Process(target=deliver, args=given) for _ in range(3)]
        for worker in workers:
            worker.start()
        for worker in workers:
            worker.join()
            self.assertEqual(worker.exitcode, 0)
        sent = [int(line) for line in log.read_text().split()]
        self.assertEqual(sorted(sent), list(range(40)))

    def test_a_killed_process_leaves_the_rest(self):
        self.add(1, 2, 3)
        log = self.path.with_name("sent")
        context = multiprocessing.get_context("spawn")
        worker = context.Process(target=deliver, args=(self.path, log, 2))
        worker.start()
        worker.join()
        self.assertEqual(worker.exitcode, 9)
        self.assertEqual([row["attempts"] for row in self.waiting()], [0, 0])
        self.assertEqual(self.errors(), [None, None])
        self.assertEqual([count for _, count in self.mail.sent], [2, 3])


class FileMail:
    def __init__(self, log, last):
        self.log = log
        self.last = last

    def check(self, to: str) -> bool:
        return True

    @after_commit
    def send(self, to: str, count: int) -> None:
        if count == self.last:
            import os

            os._exit(9)
        with self.log.open("a") as file:
            file.write(f"{count}\n")


def deliver(path, log, last=None):
    with Database.open(path, services={"Mail": FileMail(log, last)}) as db:
        db.run_callouts()
