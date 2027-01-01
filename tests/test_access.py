import tempfile
import threading
import unittest
from datetime import UTC, datetime, timedelta
from decimal import Decimal
from pathlib import Path
from typing import Any

from torva_db import (
    TTL,
    Access,
    AddColumn,
    Column,
    Database,
    DropColumn,
    FieldAccess,
    ForeignKey,
    Grant,
    Group,
    Index,
    KeyRange,
    RenameColumn,
    User,
    connect,
)
from torva_db._rust import Catalog, Statement
from torva_db.dbapi import Connection, ProgrammingError
from torva_db.errors import (
    AccessDenied,
    AccessRequired,
    AccessTooDeep,
    CorruptionError,
    DuplicateKey,
    ForeignKeyViolation,
    GroupExists,
    GroupNotFound,
    ReadOnlyTable,
    RowNotFound,
    UserExists,
    UserNotFound,
)

from .engine import every_plan, watched
from .trigger_tables import AFTER_ITEMS, ITEMS

TESTS = Path(__file__).parent
BEFORE = (TESTS / "trigger" / "trigger.wasm").read_bytes()
AFTER = (TESTS / "after_trigger" / "trigger.wasm").read_bytes()
ID = Column("Id", "int64")
OWNER = Column("OwnerId", "int64", True)
OWNED = ForeignKey("owner", ("OwnerId",), "catalog.users", ("id",), "set null")


class AccessTestCase(unittest.TestCase):
    now: Any = None

    def clock(self):
        return self.now or datetime.now(UTC)

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "db"
        self.db = Database.create(
            self.path, clock=self.clock, sync=False, full_access=True
        )
        self.addCleanup(lambda: self.db.close())

    def reopen(self):
        self.db.close()
        self.db = Database.open(
            self.path, clock=self.clock, sync=False, full_access=True
        )
        return self.db

    def people(self, *names):
        return [self.db.create_user(name) for name in names]

    def as_user(self, user, table):
        return self.db.as_user(user).table(table)

    def ids(self, user, table):
        return [row["Id"] for row in self.as_user(user, table).scan(columns=["Id"])]

    def found(self, table, *key):
        row = table.get(key)
        assert row is not None
        return row

    def access(self, table):
        access = self.db.table(table).access
        assert access is not None
        return access

    def sql(self, user, sql, parameters=()):
        connection = Connection(self.db.as_user(user), autocommit=True)
        return connection.execute(sql, parameters)

    def rows(self, user, sql, parameters=()):
        return self.sql(user, sql, parameters).fetchall()


class UserTests(AccessTestCase):
    def test_users(self):
        db = self.db
        ada = db.create_user("Ada")
        bob = db.create_user("bob", disabled=True)
        self.assertEqual(db.user(ada), User(ada, "Ada", False))
        self.assertEqual(db.find_user("BOB"), User(bob, "bob", True))
        self.assertIsNone(db.find_user("carl"))
        for name in ("ada", "ADA", "Ａda"):
            with self.assertRaises(UserExists):
                db.create_user(name)
        with self.assertRaises(UserExists):
            db.rename_user(bob, "aDa")
        db.rename_user(ada, "ADA")
        db.rename_user(ada, "Grace")
        db.enable_user(bob)
        db.disable_user(ada)
        db = self.reopen()
        self.assertEqual(db.user(ada), User(ada, "Grace", True))
        self.assertEqual(db.user(bob), User(bob, "bob", False))
        db.drop_user(ada)
        for action in (
            lambda: db.user(ada),
            lambda: db.drop_user(ada),
            lambda: db.rename_user(ada, "x"),
            lambda: db.disable_user(ada),
            lambda: db.groups_of(user=ada),
            lambda: db.as_user(ada),
        ):
            with self.assertRaises(UserNotFound):
                action()
        self.assertGreater(db.create_user("Ada"), bob)

    def test_ids_are_never_reused(self):
        first = self.db.create_user("a")
        self.db.drop_user(first)
        with self.assertRaises(ZeroDivisionError), self.db.transaction():
            second = self.db.create_user("a")
            raise ZeroDivisionError
        self.reopen()
        self.assertIsNone(self.db.find_user("a"))
        self.assertGreater(self.db.create_user("a"), second)
        self.assertGreater(second, first)

    def test_names(self):
        for name in ("", " a", "a ", "a\nb", "\u200b", "a" * 256):
            with self.subTest(name=name), self.assertRaises(ValueError):
                self.db.create_user(name)
            with self.subTest(name=name), self.assertRaises(ValueError):
                self.db.create_group(name)
        user = self.db.create_user("a" * 255)
        with self.assertRaises(ValueError):
            self.db.rename_user(user, "")

    def test_groups(self):
        db = self.db
        ada, bob = self.people("ada", "bob")
        staff, sales, west = map(db.create_group, ("Staff", "Sales", "West"))
        self.assertEqual(db.group(staff), Group(staff, "Staff"))
        self.assertEqual(db.find_group("sales"), Group(sales, "Sales"))
        with self.assertRaises(GroupExists):
            db.create_group("STAFF")
        self.assertTrue(db.add_member(west, user=ada))
        self.assertFalse(db.add_member(west, user=ada))
        self.assertTrue(db.add_member(sales, group=west))
        self.assertTrue(db.add_member(staff, group=sales))
        self.assertTrue(db.add_member(staff, user=bob))
        self.assertEqual(db.groups_of(user=ada), [staff, sales, west])
        self.assertEqual(db.groups_of(group=west), [staff, sales])
        self.assertEqual(db.members(staff), ([bob], [sales]))
        for outer, inner in ((west, staff), (west, west), (sales, staff)):
            with self.assertRaises(ValueError):
                db.add_member(outer, group=inner)
        db = self.reopen()
        self.assertTrue(db.remove_member(staff, group=sales))
        self.assertFalse(db.remove_member(staff, group=sales))
        self.assertEqual(db.groups_of(user=ada), [sales, west])
        db.rename_group(west, "East")
        db.drop_group(sales)
        self.assertEqual(db.groups_of(user=ada), [west])
        db.drop_user(ada)
        self.assertEqual(db.members(west), ([], []))
        for action in (
            lambda: db.group(sales),
            lambda: db.drop_group(sales),
            lambda: db.add_member(sales, user=bob),
            lambda: db.add_member(staff, group=sales),
        ):
            with self.assertRaises(GroupNotFound):
                action()
        for given in ({}, {"user": bob, "group": staff}):
            with self.assertRaises(TypeError):
                db.add_member(staff, **given)

    def test_transactions(self):
        with self.db.transaction():
            ada = self.db.create_user("ada")
            with self.assertRaises(ZeroDivisionError), self.db.savepoint():
                self.db.rename_user(ada, "bob")
                self.db.create_group("staff")
                raise ZeroDivisionError
            self.assertEqual(self.db.user(ada).name, "ada")
        self.assertIsNone(self.db.find_group("staff"))
        self.assertEqual(self.db.find_user("ada"), User(ada, "ada"))

    def test_only_changed_through_calls(self):
        ada = self.db.create_user("ada")
        users = self.db.table("catalog.users")
        self.assertEqual([row["name"] for row in users.scan()], ["ada"])
        connection = Connection(self.db, autocommit=True)
        for sql in (
            "update catalog.users set name = 'x'",
            "delete from catalog.users",
            "insert into catalog.user_grants values (1, 1, 'x', x'00')",
            "drop table catalog.users",
        ):
            with self.subTest(sql=sql), self.assertRaises(ProgrammingError):
                connection.execute(sql)
        with self.assertRaises(ReadOnlyTable):
            users.delete([(ada,)])

    def test_rows_that_refer_to_users(self):
        ada, bob = self.people("ada", "bob")
        name = Column("Name", "string", True, computed="upper(owner.name)")
        for action in ("set null", "cascade", "restrict"):
            table = self.db.create_table(
                "T",
                [ID, OWNER, name],
                ["Id"],
                [ForeignKey("owner", ("OwnerId",), "catalog.users", ("id",), action)],
                [Index("by_name", ("Name",))],
            )
            carl = self.db.create_user("carl")
            table.insert([{"Id": 1, "OwnerId": carl}, {"Id": 2, "OwnerId": bob}])
            with self.assertRaises(ForeignKeyViolation):
                table.insert([{"Id": 3, "OwnerId": 999}])
            self.db.rename_user(carl, "dora")
            found = table.scan(KeyRange.prefix("DORA"), index="by_name")
            self.assertEqual([row["Id"] for row in found], [1])
            table._engine.inspect().check_indexes(table._id)
            if action == "restrict":
                with self.assertRaises(ForeignKeyViolation):
                    self.db.drop_user(carl)
                table.delete([(1,)])
            self.db.drop_user(carl)
            left = {row["Id"]: row["OwnerId"] for row in table.scan()}
            kept = {1: None} if action == "set null" else {}
            self.assertEqual(left, kept | {2: bob})
            self.db.drop_table("T")
        self.db.drop_user(ada)


class SharingTestCase(AccessTestCase):
    def setUp(self):
        super().setUp()
        self.ada, self.bob, self.carl = self.people("ada", "bob", "carl")
        self.staff = self.db.create_group("staff")
        self.db.add_member(self.staff, user=self.carl)
        self.accounts = self.db.create_table(
            "Accounts",
            [ID, OWNER, Column("Name", "string")],
            ["Id"],
            [OWNED],
        )
        self.orders = self.db.create_table(
            "Orders",
            [
                Column("Id", "int64", auto=True),
                Column("AccountId", "int64"),
                Column("Status", "string", default="new"),
                Column("Price", "int64", True),
                Column("Cost", "int64", True),
                Column("Margin", "int64", True, computed="Price - Cost"),
            ],
            ["Id"],
            [ForeignKey("account", ("AccountId",), "Accounts", ("Id",), "cascade")],
            [Index("by_cost", ("Cost",)), Index("by_status", ("Status",))],
        )
        self.db.create_text_index("Orders", "words", ["Status"])
        self.db.set_access(
            "Accounts",
            Access(
                relations={"admin": "", "editor": "manage", "viewer": "edit"},
                permissions={
                    "manage": "owner or admin",
                    "edit": "manage or editor",
                    "view": "viewer or edit",
                    "create": "true",
                    "delete": "manage",
                },
                creator="admin",
            ),
        )
        self.db.set_access(
            "Orders",
            Access(
                relations={"viewer": "edit", "editor": "account.manage"},
                permissions={
                    "view": "viewer or edit or account.view",
                    "edit": "editor or account.edit",
                    "create": "account.edit",
                    "delete": "account.manage",
                    "money": "account.manage",
                },
                fields={"Cost": FieldAccess(view="money", edit="money")},
            ),
        )
        self.accounts.insert(
            [
                {"Id": 1, "OwnerId": self.ada, "Name": "A"},
                {"Id": 2, "OwnerId": self.bob, "Name": "B"},
                {"Id": 3, "Name": "C"},
            ]
        )
        self.orders.insert(
            {"AccountId": i % 3 + 1, "Status": f"s{i}", "Price": 10 * i, "Cost": i}
            for i in range(9)
        )


class RuleTests(SharingTestCase):
    def test_who_sees_what(self):
        self.assertEqual(self.ids(self.ada, "Accounts"), [1])
        self.assertEqual(self.ids(self.ada, "Orders"), [1, 4, 7])
        self.assertEqual(self.ids(self.bob, "Orders"), [2, 5, 8])
        self.assertEqual(self.ids(self.carl, "Orders"), [])
        self.assertTrue(self.accounts.grant((3,), "viewer", group=self.staff))
        self.assertFalse(self.accounts.grant((3,), "viewer", group=self.staff))
        self.assertEqual(self.ids(self.carl, "Orders"), [3, 6, 9])
        self.assertTrue(self.orders.grant((1,), "viewer", user=self.carl))
        self.assertEqual(self.ids(self.carl, "Orders"), [1, 3, 6, 9])
        self.reopen()
        self.assertEqual(self.ids(self.carl, "Orders"), [1, 3, 6, 9])
        self.accounts = self.db.table("Accounts")
        self.assertTrue(self.accounts.revoke((3,), "viewer", group=self.staff))
        self.assertFalse(self.accounts.revoke((3,), "viewer", group=self.staff))
        self.assertEqual(self.ids(self.carl, "Orders"), [1])
        self.accounts.grant(None, "viewer", user=self.carl)
        self.assertEqual(self.ids(self.carl, "Accounts"), [1, 2, 3])
        self.assertEqual(len(self.ids(self.carl, "Orders")), 9)

    def test_disabled_and_dropped_users(self):
        handle = self.db.as_user(self.ada)
        orders = handle.table("Orders")
        self.db.disable_user(self.ada)
        self.assertEqual(list(orders.scan()), [])
        self.assertFalse(orders.allows((1,), "view"))
        self.assertEqual(self.orders.allowed_users((1,), "view"), [])
        self.db.enable_user(self.ada)
        self.assertEqual(len(list(orders.scan())), 3)
        self.db.drop_user(self.ada)
        with self.assertRaises(UserNotFound):
            list(orders.scan())

    def test_reads(self):
        orders = self.as_user(self.ada, "Orders")
        accounts = self.as_user(self.ada, "Accounts")
        self.assertIsNone(orders.get((2,)))
        self.assertEqual(orders.get((4,), ["Id", "Cost"]), {"Id": 4, "Cost": 3})
        self.assertEqual([r["Id"] for r in orders.scan(reverse=True)], [7, 4, 1])
        found = orders.scan(index="by_status", like={"Status": "s%"})
        self.assertEqual([r["Id"] for r in found], [1, 4, 7])
        self.assertEqual([r["Id"] for r in orders.search("words", "s3")], [4])
        self.assertEqual(list(orders.search("words", "s1")), [])
        self.assertIsNone(orders.parent({"AccountId": 2}, "account"))
        parent = orders.parent({"AccountId": 1}, "account")
        self.assertEqual(parent, {"Id": 1, "OwnerId": self.ada, "Name": "A"})
        children = accounts.children({"Id": 2}, "Orders", "account")
        self.assertEqual(list(children), [])
        children = accounts.children({"Id": 1}, "Orders", "account")
        self.assertEqual([r["Id"] for r in children], [1, 4, 7])
        self.orders.grant((2,), "viewer", user=self.ada)
        self.assertEqual(self.found(orders, 2)["AccountId"], 2)
        self.assertIsNone(orders.parent({"AccountId": 2}, "account"))
        for action in (
            orders.estimated_rows,
            lambda: list(self.as_user(self.ada, "catalog.users").scan()),
            lambda: self.rows(self.ada, "explain select Id from Orders"),
        ):
            with self.assertRaises((AccessDenied, ProgrammingError)):
                action()

    def test_sql(self):
        ada, carl = self.ada, self.carl
        self.orders.grant((2,), "viewer", user=ada)
        count = "select count(*), sum(Price) from Orders"
        self.assertEqual(self.rows(ada, count), [(4, 100)])
        self.assertEqual(self.rows(carl, count), [(0, None)])
        inner = (
            "select o.Id, a.Name from Orders o join Accounts a on o.AccountId = a.Id"
        )
        self.assertEqual(self.rows(ada, inner), [(1, "A"), (4, "A"), (7, "A")])
        outer = inner.replace("join", "left join") + " order by o.Id limit 2"
        self.assertEqual(self.rows(ada, outer), [(1, "A"), (2, None)])
        failing = "select Id from Orders where 10 / (Id - 3) > 0 order by Id"
        self.assertEqual(self.rows(ada, failing), [(4,), (7,)])
        with self.assertRaises(ProgrammingError):
            self.rows(ada, "select * from catalog.tables")

    def test_hidden_fields(self):
        self.orders.grant((1,), "editor", user=self.carl)
        self.orders.grant((4,), "viewer", user=self.carl)
        orders = self.as_user(self.carl, "Orders")
        row = self.found(orders, 4)
        self.assertEqual((row["Price"], row["Cost"], row["Margin"]), (30, None, None))
        self.assertEqual(self.found(self.orders, 4)["Margin"], 27)
        self.accounts.update((1,), {"OwnerId": self.carl})
        self.orders.grant((2,), "viewer", user=self.carl)
        everything = "select Id, Cost, Margin from Orders order by Cost, Id"
        self.assertEqual(
            self.rows(self.carl, everything),
            [(2, None, None), (1, 0, 0), (4, 3, 27), (7, 6, 54)],
        )
        description = self.sql(self.carl, everything).description or []
        self.assertTrue(description[1][6])
        for where, wanted in (
            ("Cost = 1", []),
            ("Cost = 3", [4]),
            ("Cost is null", [2]),
            ("Cost in (0, 1, 3)", [1, 4]),
            ("Margin > 0", [4, 7]),
        ):
            sql = f"select Id from Orders where {where} order by Id"
            with self.subTest(where=where):
                self.assertEqual(self.rows(self.carl, sql), [(id,) for id in wanted])
        for action in (
            lambda: list(orders.scan(index="by_cost")),
            lambda: list(orders.scan(KeyRange.prefix(1), index="by_cost")),
        ):
            with self.assertRaises(AccessDenied):
                action()
        self.assertEqual([r["Id"] for r in orders.scan(like={"Status": "s1"})], [2])

    def test_no_access_rules(self):
        self.db.create_table("Plain", [ID], ["Id"])
        plain = self.as_user(self.ada, "Plain")
        for action in (
            lambda: list(plain.scan()),
            lambda: plain.get((1,)),
            lambda: plain.insert([{"Id": 1}]),
            lambda: plain.upsert([{"Id": 1}]),
            lambda: plain.update((1,), {}),
            lambda: plain.delete([(1,)]),
            lambda: self.db.as_user(self.ada).create_table("U", [ID], ["Id"]),
            lambda: self.db.as_user(self.ada).drop_table("Plain"),
            lambda: self.db.as_user(self.ada).create_user("x"),
            lambda: self.db.as_user(self.ada).drop_access("Orders"),
            lambda: self.db.as_user(self.ada).with_full_access(),
            lambda: self.db.as_user(self.ada).as_user(self.bob),
        ):
            with self.assertRaises(AccessDenied):
                action()
        with self.assertRaises(ProgrammingError):
            self.rows(self.ada, "drop table Orders")

    def test_someone_must_be_named(self):
        self.db.close()
        db = Database.open(self.path)
        self.addCleanup(db.close)
        orders = db.table("Orders")
        for action in (
            lambda: list(orders.scan()),
            lambda: orders.get((1,)),
            lambda: orders.delete([(1,)]),
            lambda: db.create_table("U", [ID], ["Id"]),
            lambda: db.user(self.ada),
        ):
            with self.assertRaises(AccessRequired):
                action()
        self.assertEqual(len(list(db.as_user(self.ada).table("Orders").scan())), 3)
        full = db.with_full_access()
        self.assertEqual(len(list(full.table("Orders").scan())), 9)
        full.close()
        full.drop_access("Orders")
        full.drop_access("Accounts")
        self.assertEqual(len(list(orders.scan())), 9)

    def test_connect(self):
        self.db.close()
        sql = "select count(*) from Orders"
        with connect(self.path) as connection, self.assertRaises(ProgrammingError):
            connection.execute(sql)
        with connect(self.path, user=self.ada) as connection:
            self.assertEqual(connection.execute(sql).fetchall(), [(3,)])
        with connect(self.path, full_access=True) as connection:
            self.assertEqual(connection.execute(sql).fetchall(), [(9,)])
        with self.assertRaises(ProgrammingError):
            connect(self.path, user=self.ada, full_access=True)
        with self.assertRaises(connection.Error):
            connect(self.path, user=999)
        self.db = Database.open(self.path, full_access=True)

    def test_definitions(self):
        access = self.access("Orders")
        self.assertEqual(self.reopen().table("Orders").access, access)
        self.assertEqual(access.fields, {"Cost": FieldAccess("money", "money")})
        for wrong in (
            Access({}),
            Access({"view": ""}),
            Access({"view": "nobody"}),
            Access({"view": "account.nobody"}),
            Access({"view": "missing.view"}),
            Access({"view": "account.account.view"}),
            Access({"view": "1 = 1"}),
            Access({"view": "a or"}),
            Access({"view": "not view"}),
            Access({"view": "not edit", "edit": "true or view"}),
            Access({"View-1": "true"}),
            Access({"account": "true"}),
            Access({"view": "true"}, {"view": ""}),
            Access({"view": "true"}, creator="owner"),
            Access({"view": "true"}, fields={"Nope": FieldAccess("view")}),
            Access({"view": "true"}, fields={"Id": FieldAccess("view")}),
            Access({"view": "true"}, fields={"Cost": FieldAccess()}),
            Access({"view": "true"}, fields={"Margin": FieldAccess(edit="view")}),
        ):
            with self.subTest(access=wrong), self.assertRaises(ValueError):
                self.db.set_access("Orders", wrong)
        with self.assertRaises(ValueError):
            self.db.set_access("Accounts", Access({"view": "true"}))
        with self.assertRaises(ValueError):
            self.db.drop_access("Accounts")
        with self.assertRaises(ValueError):
            self.db.drop_foreign_key("Orders", "account")
        self.db.alter_table("Orders", RenameColumn("Cost", "Paid"))
        self.assertEqual(self.access("Orders").fields.keys(), {"Paid"})
        self.db.alter_table("Orders", AddColumn(Column("Extra", "int8", True)))
        with self.assertRaises(ValueError):
            self.db.alter_table("Orders", DropColumn("Paid"))
        self.assertEqual(self.access("Orders").permissions, access.permissions)

    def test_redefined_rules_drop_old_grants(self):
        self.orders.grant((1,), "viewer", user=self.carl)
        self.orders.grant((1,), "editor", user=self.carl)
        self.db.set_access("Orders", Access({"view": "viewer"}, {"viewer": ""}))
        self.assertEqual(self.orders.grants((1,)), [Grant("viewer", self.carl)])
        self.db.drop_access("Orders")
        self.assertEqual(list(self.db.table("catalog.user_grants").scan()), [])

    def test_damaged_definitions_are_detected(self):
        rows = self.db._engine.inspect().catalog.dump()
        self.assertEqual(Catalog.load(rows), self.db._engine.inspect().catalog)
        for name, change in (
            ("relations", None),
            ("relations", {"granted_by": "nope"}),
            ("relations", {"table_id": 999}),
            ("permissions", {"rule": "a or"}),
            ("permissions", {"rule": "nope"}),
            ("permissions", {"name": "viewer"}),
            ("column_rules", {"column_id": 999}),
            ("column_rules", {"view_rule": "nope"}),
            ("column_rules", {"view_rule": "", "edit_rule": ""}),
        ):
            found = rows[name]
            changed = [] if change is None else [found[0] | change]
            damaged = {**rows, name: changed + found[1:]}
            with (
                self.subTest(name=name, change=change),
                self.assertRaises(CorruptionError),
            ):
                Catalog.load(damaged)

    def test_too_many_rows(self):
        parent = ForeignKey("parent", ("ParentId",), "Folders", ("Id",))
        columns = [ID, Column("ParentId", "int64", True)]
        folders = self.db.create_table("Folders", columns, ["Id"], [parent])
        rules = Access({"view": "viewer or parent.view"}, {"viewer": ""})
        self.db.set_access("Folders", rules)
        folders.insert({"Id": i, "ParentId": i - 1 or None} for i in range(1, 91))
        folders.grant((1,), "viewer", user=self.ada)
        self.assertEqual(len(self.ids(self.ada, "Folders")), 90)
        self.assertEqual(self.ids(self.bob, "Folders"), [])
        folders.update((1,), {"ParentId": 90})
        self.assertEqual(len(self.ids(self.ada, "Folders")), 90)
        self.assertEqual(self.ids(self.bob, "Folders"), [])
        folders.update((1,), {"ParentId": None})
        folders.insert({"Id": i, "ParentId": i - 1} for i in range(91, 200))
        with self.assertRaises(AccessTooDeep):
            self.as_user(self.ada, "Folders").get((199,))
        self.assertTrue(self.as_user(self.ada, "Folders").get((95,)))

    def test_ttl(self):
        now = datetime(2026, 1, 1, tzinfo=UTC)
        self.now = now
        table = self.db.create_table(
            "Links",
            [ID, Column("At", "timestamp")],
            ["Id"],
            indexes=[Index("by_at", ("At",))],
            ttl=TTL("At", timedelta(hours=1)),
        )
        self.db.set_access("Links", Access({"view": "viewer"}, {"viewer": ""}))
        table.insert([{"Id": 1, "At": now}])
        table.grant((1,), "viewer", user=self.ada)
        self.assertEqual(self.ids(self.ada, "Links"), [1])
        later = now + timedelta(hours=2)
        self.now = later
        self.assertFalse(table.allows((1,), "view", user=self.ada))
        self.assertEqual(list(self.db.table("catalog.user_grants").scan()), [])


class WritingTests(SharingTestCase):
    def test_insert(self):
        orders = self.as_user(self.ada, "Orders")
        [(id,)] = orders.insert([{"AccountId": 1, "Price": 5, "Cost": 2}])
        self.assertEqual(self.found(orders, id)["Margin"], 3)
        before = list(self.orders.scan())
        for account in (2, 99):
            with self.assertRaises(ForeignKeyViolation) as caught:
                orders.insert([{"AccountId": account}])
            message = str(caught.exception)
            self.assertEqual(
                message,
                f"Orders.account refers to a missing row: Accounts ({account},)",
            )
        self.accounts.grant((2,), "viewer", user=self.ada)
        with self.assertRaises(AccessDenied):
            orders.insert([{"AccountId": 2}])
        self.accounts.grant((2,), "editor", user=self.ada)
        orders.insert([{"AccountId": 2, "Price": 1}])
        with self.assertRaises(AccessDenied):
            orders.insert([{"AccountId": 2, "Cost": 1}])
        self.assertEqual(len(list(self.orders.scan())), len(before) + 1)

    def test_creator(self):
        accounts = self.as_user(self.carl, "Accounts")
        accounts.insert([{"Id": 10, "Name": "mine"}])
        self.assertEqual(self.accounts.grants((10,)), [Grant("admin", self.carl)])
        self.assertEqual(self.ids(self.carl, "Accounts"), [10])
        accounts.grant((10,), "viewer", user=self.bob)
        self.assertEqual(self.ids(self.bob, "Accounts"), [2, 10])
        self.accounts.insert([{"Id": 11, "Name": "none"}])
        self.assertEqual(self.accounts.grants((11,)), [])
        accounts.delete([(10,)])
        self.accounts.insert([{"Id": 10, "Name": "again"}])
        self.assertEqual(self.accounts.grants((10,)), [])

    def test_update(self):
        orders = self.as_user(self.ada, "Orders")
        self.assertTrue(orders.update((1,), {"Price": 1, "Cost": 1}))
        self.assertFalse(orders.update((2,), {"Price": 1}))
        self.assertFalse(orders.update((99,), {"Price": 1}))
        self.orders.grant((2,), "viewer", user=self.ada)
        with self.assertRaises(AccessDenied):
            orders.update((2,), {"Price": 1})
        self.orders.grant((2,), "editor", user=self.ada)
        self.assertTrue(orders.update((2,), {"Price": 1}))
        with self.assertRaises(AccessDenied):
            orders.update((2,), {"Cost": 1})
        with self.assertRaises(ForeignKeyViolation):
            orders.update((1,), {"AccountId": 2})
        self.accounts.grant((2,), "viewer", user=self.ada)
        with self.assertRaises(AccessDenied):
            orders.update((1,), {"AccountId": 2})
        self.assertEqual(self.found(self.orders, 1)["AccountId"], 1)

    def test_upsert(self):
        orders = self.as_user(self.ada, "Orders")
        orders.upsert([{"Id": 1, "AccountId": 1, "Price": 7}])
        self.assertIsNone(self.found(self.orders, 1)["Cost"])
        with self.assertRaises(DuplicateKey):
            orders.upsert([{"Id": 2, "AccountId": 1}])
        self.orders.grant((2,), "editor", user=self.ada)
        self.accounts.grant((2,), "editor", user=self.ada)
        with self.assertRaises(AccessDenied):
            orders.upsert([{"Id": 2, "AccountId": 2, "Price": 1}])
        orders.upsert([{"Id": 50, "AccountId": 1}])
        self.assertEqual(self.found(self.orders, 2)["Cost"], 1)

    def test_delete(self):
        orders = self.as_user(self.ada, "Orders")
        self.orders.grant((2,), "editor", user=self.ada)
        self.assertEqual(orders.delete([(1,), (3,)]), 1)
        with self.assertRaises(AccessDenied):
            orders.delete([(2,)])
        self.assertIsNone(self.orders.get((1,)))
        self.assertIsNotNone(self.orders.get((3,)))
        self.assertEqual(self.as_user(self.ada, "Accounts").delete([(1,)]), 1)
        self.assertEqual({r["AccountId"] for r in self.orders.scan()}, {2, 3})

    def test_partial_saves(self):
        orders = self.as_user(self.ada, "Orders")
        self.accounts.grant((2,), "viewer", user=self.ada)
        rows = [{"AccountId": 1}, {"AccountId": 2}, {"AccountId": 3}, {"AccountId": 1}]
        results = orders.insert(rows, all_or_none=False)
        self.assertEqual([r.success for r in results], [True, False, False, True])
        self.assertIn("AccessDenied", results[1].errors[0].message)
        self.assertIn("ForeignKeyViolation", results[2].errors[0].message)
        changes = [((1,), {"Price": 1}), ((2,), {"Price": 1}), ((3,), {"Price": 1})]
        results = orders.update_many(changes, all_or_none=False)
        self.assertEqual([r.success for r in results], [True, False, False])
        self.assertIn("AccessDenied", results[1].errors[0].message)
        self.assertEqual(results[2].errors[0].message, "No such row")
        results = orders.delete([(1,), (2,), (3,)], all_or_none=False)
        self.assertEqual([r.success for r in results], [True, False, False])

    def test_sql(self):
        ada = self.ada
        self.assertEqual(self.sql(ada, "update Orders set Price = 1").rowcount, 3)
        self.assertEqual(sum(r["Price"] == 1 for r in self.orders.scan()), 3)
        returned = (
            "insert into Orders (AccountId, Cost) values (1, 4) returning Id, Cost"
        )
        [(_, cost)] = self.rows(ada, returned)
        self.assertEqual(cost, 4)
        with self.assertRaises(self.sql(ada, "select 1").connection.IntegrityError):
            self.sql(ada, "insert into Orders (AccountId) values (2)")
        self.assertEqual(self.sql(ada, "delete from Orders").rowcount, 4)
        self.assertEqual(len(list(self.orders.scan())), 6)
        self.db.set_access("Orders", Access({"view": "false", "create": "true"}))
        with self.assertRaises(ProgrammingError):
            self.sql(ada, returned.replace("Cost)", "Price)"))
        self.assertEqual(len(list(self.orders.scan())), 6)

    def test_restrict_does_not_name_the_rows(self):
        self.db.drop_access("Orders")
        self.db.drop_foreign_key("Orders", "account")
        key = ForeignKey("account", ("AccountId",), "Accounts", ("Id",))
        self.db.add_foreign_key("Orders", key)
        with self.assertRaises(ForeignKeyViolation) as caught:
            self.as_user(self.ada, "Accounts").delete([(1,)])
        self.assertEqual(
            str(caught.exception), "Accounts (1,) is referenced by other rows"
        )

    def test_grants_follow_the_row(self):
        self.orders.delete([*((i,) for i in range(1, 10))])
        self.accounts.grant((3,), "viewer", user=self.carl)
        self.accounts.grant((1,), "editor", group=self.staff)
        self.accounts.update((3,), {"Id": 30})
        self.assertEqual(self.accounts.grants((30,)), [Grant("viewer", self.carl)])
        self.accounts.update_many([((30,), {"Id": 1}), ((1,), {"Id": 30})])
        self.assertEqual(self.accounts.grants((1,)), [Grant("viewer", self.carl)])
        moved = Grant("editor", group=self.staff)
        self.assertEqual(self.accounts.grants((30,)), [moved])
        with self.assertRaises(ZeroDivisionError), self.db.transaction():
            self.accounts.delete([(30,)])
            raise ZeroDivisionError
        self.assertEqual(self.accounts.grants((30,)), [moved])
        self.db.drop_group(self.staff)
        self.assertEqual(self.accounts.grants((30,)), [])
        self.db.drop_access("Orders")
        self.db.drop_table("Orders")
        self.db.drop_table("Accounts")
        self.assertEqual(list(self.db.table("catalog.user_grants").scan()), [])

    def test_sharing(self):
        accounts = self.as_user(self.ada, "Accounts")
        accounts.grant((1,), "editor", user=self.bob)
        self.assertEqual(
            self.accounts.allowed_users((1,), "edit"), [self.ada, self.bob]
        )
        others = self.as_user(self.bob, "Accounts")
        others.grant((1,), "viewer", user=self.carl)
        self.assertEqual(len(others.grants((1,))), 2)
        self.assertTrue(others.revoke((1,), "viewer", user=self.carl))
        for action, error in (
            (lambda: others.grant((1,), "editor", user=self.carl), AccessDenied),
            (lambda: others.grant((1,), "admin", user=self.bob), AccessDenied),
            (lambda: others.revoke((1,), "editor", user=self.bob), AccessDenied),
            (lambda: others.grant(None, "viewer", user=self.bob), AccessDenied),
            (lambda: others.grant((3,), "viewer", user=self.bob), RowNotFound),
            (lambda: others.grant((99,), "viewer", user=self.bob), RowNotFound),
            (lambda: accounts.grant((1,), "nope", user=self.bob), ValueError),
            (lambda: accounts.grant((1,), "edit", user=self.bob), ValueError),
            (lambda: accounts.grant((1,), "viewer", user=999), UserNotFound),
            (lambda: accounts.grant((1,), "viewer", group=999), GroupNotFound),
            (lambda: others.allows((1,), "view", user=self.ada), AccessDenied),
            (lambda: others.allowed_users((1,), "view"), AccessDenied),
            (lambda: others.allows((1,), "nope"), ValueError),
            (lambda: self.accounts.allows((1,), "view"), ValueError),
        ):
            with self.assertRaises(error):
                action()
        orders = self.as_user(self.bob, "Orders")
        self.assertTrue(orders.allows((1,), "edit"))
        self.assertFalse(orders.allows((1,), "view", field="Cost"))
        self.assertFalse(orders.allows((1,), "edit", field="Margin"))
        self.assertTrue(orders.allows((1,), "edit", field="Price"))
        self.assertFalse(orders.allows((3,), "view"))
        self.assertFalse(orders.allows((99,), "view"))

    def test_no_view_rule(self):
        self.db.set_access("Orders", Access({"create": "true"}))
        orders = self.as_user(self.ada, "Orders")
        orders.insert([{"AccountId": 1}])
        for action in (
            lambda: list(orders.scan()),
            lambda: orders.update((1,), {"Price": 1}),
            lambda: orders.delete([(1,)]),
        ):
            with self.assertRaises(AccessDenied):
                action()


class PlanTests(SharingTestCase):
    def test_every_plan_agrees(self):
        self.orders.grant((3,), "viewer", user=self.ada)
        db = self.db.as_user(self.ada)
        for sql in (
            "select Id, Cost from Orders order by Id desc limit 2",
            "select Status from Orders where Status = 's2'",
            "select a.Name, o.Id from Orders o join Accounts a on o.AccountId = a.Id",
        ):
            results = every_plan(db, Statement(sql))
            self.assertGreater(len(results), 2)
            rows = [sorted(result[1]) for result in results]
            self.assertTrue(all(found == rows[0] for found in rows), sql)

    def test_starts_from_visible_rows(self):
        self.orders.insert({"AccountId": 3, "Status": "x"} for _ in range(3000))
        self.orders.grant((500,), "viewer", user=self.carl)
        sql = "select Id from Orders"
        with watched("entry") as read:
            self.assertEqual(self.rows(self.carl, sql), [(500,)])
        self.assertLess(len(read), 100)


class ChangeTests(SharingTestCase):
    def test_change_numbers(self):
        def read(sql="select Id from Orders"):
            changes = self.sql(self.ada, sql).changes
            assert changes is not None
            return changes

        first = read()
        self.assertEqual(
            set(first),
            {
                "catalog",
                "Orders",
                "Accounts",
                *(f"catalog.{name}" for name in ("users", "groups", "group_members")),
                "catalog.user_grants",
                "catalog.group_grants",
            },
        )
        self.assertEqual(read(), first)
        self.assertEqual(self.db.table_changes(first), first)
        changed = []
        for action in (
            lambda: self.orders.update((1,), {"Price": 3}),
            lambda: self.accounts.grant((3,), "viewer", user=self.ada),
            lambda: self.db.add_member(self.staff, user=self.ada),
            lambda: self.db.drop_index("Orders", "by_status"),
            lambda: self.db.disable_user(self.bob),
        ):
            before = read()
            action()
            after = read()
            changed.append({name for name in after if after[name] != before[name]})
        self.assertEqual(
            changed,
            [
                {"Orders"},
                {"catalog.user_grants"},
                {"catalog.group_members"},
                {"catalog"},
                {"catalog.users"},
            ],
        )
        after = read()
        self.reopen()
        self.assertEqual(read(), after)
        with self.db.transaction():
            self.db.table("Orders").update((1,), {"Price": 4})
            changes = self.db.table_changes()
            self.assertIsNone(changes["Orders"])
            self.assertEqual(changes["Accounts"], after["Accounts"])
        self.assertGreater(read()["Orders"] or 0, after["Orders"] or 0)

    def test_dropped_tables(self):
        self.db.create_table("T", [ID], ["Id"]).insert([{"Id": 1}])
        before = self.db.table_changes(["T"])["T"] or 0
        self.db.drop_table("T")
        self.db.create_table("T", [ID], ["Id"]).insert([{"Id": 1}])
        self.assertGreater(self.db.table_changes(["T"])["T"] or 0, before)


class TriggerTests(AccessTestCase):
    def test_triggers_have_full_access(self):
        user, *_ = self.people("ada")
        items = self.db.create_table("items", ITEMS, ["id"])
        self.db.create_table(
            "log", [Column("id", "int32"), Column("line", "string", True)], ["id"]
        )
        self.db.set_access(
            "items",
            Access(
                dict.fromkeys(("view", "create", "edit"), "true") | {"secret": "false"},
                fields={
                    name: FieldAccess("secret", "secret") for name in ("log", "was")
                },
            ),
        )
        self.db.create_trigger("items", "clean", BEFORE, ["insert"])
        mine = self.as_user(user, "items")
        mine.insert([{"id": 1, "name": " A "}])
        stored = self.found(items, 1)
        self.assertEqual(stored["name"], "a")
        self.assertIsNotNone(stored["log"])
        self.assertEqual(self.found(mine, 1), stored | {"log": None, "was": None})
        with self.assertRaises(AccessDenied):
            mine.insert([{"id": 2, "name": "B", "log": "x"}])

    def test_after_triggers_have_full_access(self):
        user, *_ = self.people("ada")
        names = ("on_table", "event", "sql", "parameters")
        steps = self.db.create_table(
            "steps",
            [
                Column("id", "int32", auto=True),
                *(Column(name, "string") for name in names),
                Column("many", "bool", default=True),
                Column("logged", "bool", default=False),
            ],
            ["id"],
        )
        log = self.db.create_table(
            "log", [Column("id", "int32"), Column("line", "string")], ["id"]
        )
        self.db.create_table("items", AFTER_ITEMS, ["id"])
        self.db.set_access("items", Access({"view": "true", "create": "true"}))
        self.db.create_trigger("items", "act", AFTER, ["insert"], "after")
        sql = "insert into log values (?, ?)"
        given = ("items", "insert", sql, "new.id new.name")
        steps.insert([dict(zip(names, given))])
        self.as_user(user, "items").insert([{"id": 1, "name": "a"}])
        self.assertEqual(list(log.scan()), [{"id": 1, "line": "a"}])
        with self.assertRaises(AccessDenied):
            list(self.as_user(user, "log").scan())


class HandleTests(SharingTestCase):
    def test_other_handles(self):
        other = Database.open(self.path, sync=False, full_access=True)
        self.addCleanup(other.close)
        orders = other.as_user(self.carl).table("Orders")
        self.assertEqual(list(orders.scan()), [])
        self.accounts.grant((1,), "viewer", group=self.staff)
        self.assertEqual([row["Id"] for row in orders.scan()], [1, 4, 7])
        self.db.remove_member(self.staff, user=self.carl)
        self.assertEqual(list(orders.scan()), [])
        self.db.set_access("Orders", Access({"view": "true"}))
        self.assertEqual(len(list(orders.scan())), 9)

    def test_transactions(self):
        carl = self.as_user(self.carl, "Orders")
        with self.db.transaction():
            self.orders.grant((1,), "viewer", user=self.carl)
            self.assertEqual([row["Id"] for row in carl.scan()], [1])
            with self.assertRaises(ZeroDivisionError), self.db.savepoint():
                self.orders.grant((2,), "viewer", user=self.carl)
                self.db.add_member(self.staff, user=self.ada)
                self.accounts.grant((3,), "viewer", group=self.staff)
                self.assertEqual([row["Id"] for row in carl.scan()], [1, 2, 3, 6, 9])
                self.assertEqual(len(self.ids(self.ada, "Orders")), 6)
                raise ZeroDivisionError
            self.assertEqual([row["Id"] for row in carl.scan()], [1])
            self.assertEqual(self.ids(self.ada, "Orders"), [1, 4, 7])
        self.assertEqual(self.ids(self.carl, "Orders"), [1])

    def test_threads(self):
        failures = []

        def read():
            orders = self.as_user(self.carl, "Orders")
            for _ in range(200):
                found = {row["Id"] for row in orders.scan()}
                if found not in (set(), {1, 4, 7}):
                    failures.append(found)

        threads = [threading.Thread(target=read) for _ in range(4)]
        for thread in threads:
            thread.start()
        for _ in range(50):
            self.accounts.grant((1,), "viewer", group=self.staff)
            self.accounts.revoke((1,), "viewer", group=self.staff)
        for thread in threads:
            thread.join()
        self.assertEqual(failures, [])


class ShapeTests(SharingTestCase):
    def test_keys_of_every_shape(self):
        rules = Access({"view": "viewer"}, {"viewer": ""})
        number = Column("Id", "string", auto=True, mask="N-###")
        masked = self.db.create_table("Masked", [number], ["Id"])
        parts = [
            Column("A", "string"),
            Column("B", "decimal(5,2)"),
            Column("C", "bytes"),
        ]
        wide = self.db.create_table("Wide", parts, ["A", "B", "C"])
        for name in ("Masked", "Wide"):
            self.db.set_access(name, rules)
        masked.insert([{}, {}])
        keys = [
            ("a", Decimal("1.00"), b""),
            ("a", Decimal("1.00"), b"\0"),
            ("", 0, b""),
        ]
        wide.insert({"A": a, "B": b, "C": c} for a, b, c in keys)
        masked.grant(("N-002",), "viewer", user=self.ada)
        wide.grant(("a", Decimal(1), b"\0"), "viewer", user=self.ada)
        self.reopen()
        self.assertEqual(self.ids(self.ada, "Masked"), ["N-002"])
        seen = list(self.as_user(self.ada, "Wide").scan())
        self.assertEqual([tuple(row.values()) for row in seen], [keys[1]])
        with self.assertRaises(ValueError):
            self.db.table("Wide").grant(("a",), "viewer", user=self.ada)

    def test_computed_from_a_ruled_parent(self):
        self.db.create_table(
            "Lines",
            [
                ID,
                Column("OrderId", "int64"),
                Column("Cost", "int64", True, computed="order_of.Cost"),
                Column("Price", "int64", True, computed="order_of.Price"),
            ],
            ["Id"],
            [ForeignKey("order_of", ("OrderId",), "Orders", ("Id",))],
            [Index("by_price", ("Price",))],
        ).insert({"Id": i, "OrderId": i} for i in (1, 2))
        self.db.set_access("Lines", Access({"view": "true"}))
        lines = [tuple(r.values()) for r in self.as_user(self.ada, "Lines").scan()]
        self.assertEqual(lines, [(1, 1, 0, 0), (2, 2, None, 10)])

    def test_children_by_an_index_with_a_ruled_field(self):
        self.db.create_index("Orders", "by_account", ["AccountId", "Cost"])
        self.orders.grant((1,), "viewer", user=self.carl)
        self.accounts.grant((1,), "viewer", user=self.carl)
        accounts = self.as_user(self.carl, "Accounts")
        found = list(accounts.children({"Id": 1}, "Orders", "account"))
        self.assertEqual(
            [(r["Id"], r["Cost"]) for r in found], [(1, None), (4, None), (7, None)]
        )

    def test_executemany(self):
        cursor = self.sql(self.ada, "select 1")
        cursor.executemany(
            "insert into Orders (AccountId, Price) values (?, ?)",
            [(1, 1), (2, 1), (1, 2)],
            all_or_none=False,
        )
        self.assertEqual([r.success for r in cursor.results or ()], [True, False, True])
        self.assertEqual(len(list(self.orders.scan())), 11)
