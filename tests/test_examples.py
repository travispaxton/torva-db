import random
import tempfile
import unittest
from datetime import date
from decimal import Decimal
from pathlib import Path

from torva_db import Column, Database, ForeignKey, Index, Table
from torva_db.errors import TriggerRejected

EXAMPLES = Path(__file__).parent.parent / "examples"
TEXT = EXAMPLES / "text/text.wasm"
TIDY_ORDER = EXAMPLES / "tidy_order/torva/tidy_order.wasm"
CHECK_AVATAR = EXAMPLES / "check_avatar/torva/check_avatar.wasm"
PNG = b"\x89PNG\r\n\x1a\n"
EVERY = ("rust", "torva")
WIT = EXAMPLES / "orders.wit"
DAY = date(2026, 1, 1)
TEXTS = ("desk", "  desk   lamp ", "", "   ", "a\tb\n \v c", " é  ü ", None)
TEXTS += (
    "\u3000desk\u2003\xa0lamp\x85",
    "\u2028\u1680",
    " 🪑  椅子 ",
    "\u200bdesk\ufeff",
)


def create_tables(db: Database) -> tuple[Table, Table]:
    users = db.create_table(
        "Users",
        [
            Column("id", "uint32", auto=True),
            Column("name", "string"),
            Column("email", "string"),
            Column("country", "string"),
            Column("city", "string"),
            Column("avatar", "bytes", nullable=True),
        ],
        primary_key=["id"],
        indexes=[
            Index("by_email", ("email",), unique=True),
            Index("by_place", ("country", "city")),
        ],
    )

    orders = db.create_table(
        "Orders",
        [
            Column("id", "string", auto=True, mask="ORD-#####"),
            Column("userId", "uint32"),
            Column("product", "string"),
            Column("price", "decimal(12,2)"),
            Column("tax", "decimal(12,2)", computed="round(price * 0.2, 2)"),
            Column(
                "shipTo",
                "string",
                computed="user.city || ', ' || user.country",
            ),
            Column("placedOn", "date"),
            Column("note", "string", nullable=True),
        ],
        primary_key=["id"],
        foreign_keys=[
            ForeignKey("user", ("userId",), "Users", ("id",), on_delete="cascade")
        ],
        indexes=[
            Index("by_user", ("userId", "placedOn")),
            Index("by_date", ("placedOn",)),
            Index("by_tax", ("tax",)),
            Index("by_words", ("product", "note"), text=True),
        ],
    )

    db.create_table(
        "OrderLog",
        [
            Column("id", "uint32", auto=True),
            Column("orderId", "string"),
            Column("event", "string"),
            Column("oldPrice", "decimal(12,2)", nullable=True),
            Column("newPrice", "decimal(12,2)", nullable=True),
        ],
        primary_key=["id"],
        indexes=[Index("by_order", ("orderId",))],
    )
    return users, orders


def order_for(user_id: int) -> dict:
    return {
        "userId": user_id,
        "product": "x",
        "price": 1,
        "placedOn": date(2026, 1, 1),
    }


def compiled(example, language):
    return EXAMPLES / example / language / f"{example}.wasm"


class TidyOrderTests(unittest.TestCase):
    def outcome(self, table, rows, change):
        try:
            change(rows)
        except TriggerRejected as e:
            return [(error.message, error.key) for error in e.errors]
        return list(table.scan())

    def check(self, *languages):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        tables = []
        for i, language in enumerate(languages):
            db = Database.create(Path(directory.name) / f"db{i}", sync=False)
            self.addCleanup(db.close)
            users, orders = create_tables(db)
            self.assertEqual(orders.trigger_wit(["OrderLog"]), WIT.read_text())
            user = {"name": "a", "email": "b", "country": "c", "city": "d"}
            users.insert([user])
            if language == "torva":
                db.create_class("Text", TEXT.read_bytes())
                torva = TIDY_ORDER.with_name("orders.wit").read_text()
                self.assertEqual(orders.trigger_wit(classes=["Text"]), torva)
            wasm = compiled("tidy_order", language).read_bytes()
            events = ["insert", "update"]
            db.create_trigger("Orders", "tidy", wasm, events)
            tables.append(orders)
        for table in tables:
            row = {"userId": 1, "product": "  desk   lamp ", "placedOn": DAY}
            [key] = table.insert([{**row, "price": 1, "note": "  "}])
            saved = table.get(key, ["product", "price", "note"])
            self.assertEqual(saved, {"product": "desk lamp", "price": 1, "note": None})
            for i, price in enumerate(("0", "-0.01"), 2):
                message = rf"above zero: \('ORD-0000{i}',\)$"
                with self.assertRaisesRegex(TriggerRejected, message):
                    table.insert([{**row, "price": Decimal(price)}])
            bad = [
                {**row, "id": f"ORD-{i}", "price": i % 2} for i in range(90001, 90005)
            ]
            keys = [("ORD-90002",), ("ORD-90004",)]
            expected = [("the price must be above zero", key) for key in keys]
            self.assertEqual(self.outcome(table, bad, table.insert), expected)
        rng = random.Random(4)
        rejected = 0
        for size in (*[5] * 40, 3000):
            low = 1 if size > 5 else -30
            rows = [
                {
                    "id": f"ORD-{rng.randrange(1, 5000):05}",
                    "userId": 1,
                    "placedOn": DAY,
                    "product": rng.choice([text for text in TEXTS if text is not None]),
                    "price": Decimal(rng.randint(low, 90)) / 100,
                    "note": rng.choice(TEXTS),
                }
                for _ in range(size)
            ]
            found = [self.outcome(table, rows, table.upsert) for table in tables]
            rejected += len(found[0]) > 1 and isinstance(found[0][0], tuple)
            self.assertEqual(found, [found[0]] * len(found))
        self.assertGreater(rejected, 5)

    def test_same_in_each_language(self):
        self.check(*EVERY)


class LogOrdersTests(unittest.TestCase):
    def check(self, language):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        db = Database.create(Path(directory.name) / "db", sync=False)
        self.addCleanup(db.close)
        users, orders = create_tables(db)
        user = {"name": "a", "email": "b", "country": "c", "city": "d"}
        users.insert([user])
        events = ["insert", "update", "delete"]
        wasm = compiled("log_orders", language).read_bytes()
        db.create_trigger("Orders", "log_orders", wasm, events, "after", ["price"])
        first, second = orders.insert([order_for(1), order_for(1)])
        orders.update(first, {"price": 5})
        orders.update(first, {"note": "same price"})
        orders.delete([second])
        users.delete([(1,)])
        found = [tuple(row.values())[1:] for row in db.table("OrderLog").scan()]
        self.assertEqual(
            found,
            [
                ("ORD-00001", "insert", None, 1),
                ("ORD-00002", "insert", None, 1),
                ("ORD-00001", "update", 1, 5),
                ("ORD-00002", "delete", 1, None),
                ("ORD-00001", "delete", 5, None),
            ],
        )
        [user] = users.insert([user])
        log = db.table("OrderLog")
        log.insert([{"id": 2**32 - 1, "orderId": "x", "event": "x"}])
        lines = list(log.scan())
        with self.assertRaisesRegex(TriggerRejected, "id"):
            orders.insert([order_for(user[0])])
        self.assertEqual(list(orders.scan()), [])
        self.assertEqual(list(log.scan()), lines)

    def test_each_language(self):
        for language in EVERY:
            with self.subTest(language=language):
                self.check(language)


class CheckAvatarTests(unittest.TestCase):
    def test_only_a_png_is_accepted(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        db = Database.create(Path(directory.name) / "db", sync=False)
        self.addCleanup(db.close)
        users, _ = create_tables(db)
        wit = CHECK_AVATAR.with_name("users.wit").read_text()
        self.assertEqual(users.trigger_wit(), wit)
        wasm = CHECK_AVATAR.read_bytes()
        db.create_trigger("Users", "check_avatar", wasm, ["insert", "update"])
        user = {"name": "a", "country": "c", "city": "d"}
        good = (None, PNG, PNG + b"\x00\xff")
        users.insert(
            {**user, "email": str(i), "avatar": avatar} for i, avatar in enumerate(good)
        )
        self.assertEqual([row["avatar"] for row in users.scan()], list(good))
        bad = (
            b"",
            PNG[:-1],
            b"GIF89a--",
            b"\x00" + PNG,
            PNG[:-1] + b"x",
        )
        for avatar in bad:
            with self.subTest(avatar):
                with self.assertRaisesRegex(TriggerRejected, "must be a PNG"):
                    users.insert([{**user, "email": "x", "avatar": avatar}])
                with self.assertRaisesRegex(TriggerRejected, "must be a PNG"):
                    users.update((1,), {"avatar": avatar})
        self.assertEqual([row["avatar"] for row in users.scan()], list(good))


if __name__ == "__main__":
    unittest.main()
