import math
import random
import tempfile
import unittest
from datetime import UTC, date, datetime, time, timedelta
from decimal import Decimal
from pathlib import Path

import torva_db
from torva_db import dbapi
from torva_db._rust import Statement
from torva_db.dbapi import (
    DataError,
    IntegrityError,
    NotSupportedError,
    ProgrammingError,
)

from .disk import unsynced
from .engine import check_indexes, every_plan, failing, settings


class SqlTestCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.enterContext(unsynced())
        self.path = Path(directory.name) / "db"
        self.connection = torva_db.connect(self.path, autocommit=True)
        self.addCleanup(lambda: self.connection.close())

    def run_sql(self, sql, *parameters):
        return self.connection.execute(sql, parameters)

    def rows(self, sql, *parameters):
        return self.run_sql(sql, *parameters).fetchall()

    def one(self, expression, *parameters):
        [(value,)] = self.rows(f"select {expression}", *parameters)
        return value

    def fails(self, error, message, sql, *parameters):
        with self.assertRaisesRegex(error, message, msg=sql):
            self.run_sql(sql, *parameters)

    def described(self, sql):
        description = self.run_sql(sql).description
        assert description is not None
        return description

    def value(self, table, key, column):
        row = self.connection._database.table(table).get((key,))
        assert row is not None
        return row[column]

    def plan(self, sql, *parameters):
        return [line for (line,) in self.rows(f"explain {sql}", *parameters)]

    def shop(self):
        self.run_sql("""
            create table users (
                id uint32 auto primary key,
                name text not null constraint name_key unique,
                born date
            )""")
        self.run_sql("""
            create table orders (
                id text auto mask 'ORD-###' primary key,
                user_id uint32 not null constraint user_id_fkey references users on delete cascade,
                price decimal(10,2) not null default 1.50,
                quantity int not null default 1,
                note text,
                total decimal(12,2) as (price * quantity)
            )""")
        self.run_sql("create index by_price on orders (price)")
        self.run_sql("create text index notes on orders (note)")
        self.run_sql(
            "insert into users (name, born) values "
            "('Ada', '1990-01-02'), ('Bob', null), ('Cy', date '2001-05-06')"
        )
        self.run_sql(
            "insert into orders (user_id, price, quantity, note) values "
            "(1, 10, 2, 'red apple'), (1, 20.25, 1, 'green pear'), "
            "(2, default, default, 'Red pear')"
        )


class ParserTests(SqlTestCase):
    def test_errors_give_the_line_and_column(self):
        self.fails(ProgrammingError, r"line 2, column 6", "select 1\nfrom 5")
        self.fails(ProgrammingError, r"found the end \(line 1, column 7\)", "select")
        self.fails(ProgrammingError, r"Unexpected character: '\$'", "select $1")

    def test_statements_that_are_not_supported(self):
        self.shop()
        for sql, message in (
            ("select 1 union select 2", "UNION"),
            ("select (select 1)", "Subqueries"),
            ("select 1 where 1 in (select 1)", "Subqueries"),
            ("select 1; select 2", "end of the statement"),
            ("grant all", "a statement"),
            ("explain insert into users (name) values ('x')", "EXPLAIN requires"),
        ):
            self.fails(ProgrammingError, message, sql)

    def test_precedence(self):
        for text, value in (
            ("1 + 2 * 3", 7),
            ("(1 + 2) * 3", 9),
            ("10 - 2 - 3", 5),
            ("- 2 * - 3", 6),
            ("not true or true", True),
            ("not (true or true)", False),
            ("true or false and false", True),
            ("not 1 = 2", True),
            ("not not true", True),
            ("1 between 0 and 2 and false", False),
            ("1 + 1 in (2)", True),
            ("'a' || 'b' = 'ab'", True),
            ("null is null", True),
            ("1 is not null", True),
        ):
            self.assertEqual(self.one(text), value, text)

    def test_literals(self):
        for text, value in (
            ("'it''s'", "it's"),
            ("1.50", Decimal("1.50")),
            (".5", Decimal("0.5")),
            ("1e3", 1000.0),
            ("x'00ff'", b"\x00\xff"),
            ("date '2024-02-29'", date(2024, 2, 29)),
            ("time '01:02:03'", time(1, 2, 3)),
            ("TIMESTAMP '2024-01-01 01:00+01:00'", datetime(2024, 1, 1, tzinfo=UTC)),
            ("1 -- a comment\n", 1),
            ("/* another\none */ 2", 2),
            ("-9223372036854775808", -(2**63)),
        ):
            self.assertEqual(self.one(text), value, text)
        self.fails(ProgrammingError, "Invalid date", "select date '2024-02-30'")
        self.fails(ProgrammingError, "too many digits", f"select {'9' * 5000}")
        self.fails(ProgrammingError, "out of range", "select 1e999")

    def test_sums_of_large_floats(self):
        self.run_sql("create table t (id int primary key auto, x double)")
        for values, total in (
            ((1e308, 1e308, math.inf), math.inf),
            ((-math.inf, 1e308, 1e308), -math.inf),
            ((1e308, 1e308, -1e308), 1e308),
            ((math.inf, 1e308, -math.inf), math.nan),
            ((math.nan, 1e308, 1e308), math.nan),
            ((1e308, 1e308), None),
        ):
            with self.subTest(values):
                self.run_sql("delete from t")
                for value in values:
                    self.run_sql("insert into t (x) values (?)", value)
                if total is None:
                    for name in ("sum", "avg"):
                        self.fails(
                            DataError, "out of range", f"select {name}(x) from t"
                        )
                    continue
                [found] = self.rows("select sum(x), avg(x) from t")
                self.assertEqual(repr(found), repr((total, total / len(values))))

    def test_dates_and_times_must_be_in_iso_8601_format(self):
        for kind, texts in {
            "date": ("20240101", "2024-W01-1", "2024W011", "2024-W01"),
            "time": ("10", "10:00", "1000", "T10:00:00.5", "100000,123456"),
            "timestamp": (
                "2024-01-01T10:00Z",
                "20240101 100000+0100",
                "2024-W01-1T10:00:00.5-01:30",
            ),
        }.items():
            for text in texts:
                with self.subTest(text):
                    self.assertIsNotNone(self.one(f"{kind} '{text}'"))
                    self.assertIsNotNone(self.one(f"cast('{text}' as {kind})"))
        for kind, texts in {
            "date": ("20240101--", "2024-01-01--", "2024-0101", "202401-01", ""),
            "time": ("10:", "10:+01:00", "10:00;", "10:00;+01:00", "10:0000", ""),
            "timestamp": (
                "2024-01-01T10:+01:00",
                "2024-01-01T10:00;+01:00",
                "2024-01-01T10:00+01:",
                "20240101--T10:00Z",
                "2024-01-01x10:00Z",
                "2024-W01-10Z",
                "2024-01-00 24:00Z",
            ),
        }.items():
            for text in texts:
                with self.subTest(text):
                    self.fails(
                        ProgrammingError, f"Invalid {kind}", f"select {kind} '{text}'"
                    )
                    self.fails(
                        DataError,
                        f"Not a valid {kind}",
                        "select cast(? as " + kind + ")",
                        text,
                    )

    def test_long_statements(self):
        many = " or ".join(["1 = 2"] * 20_000)
        self.fails(NotSupportedError, "too complex", f"select {many}")
        nested = "(" * 1000 + "1" + ")" * 1000
        self.fails(ProgrammingError, "nested too deeply", f"select {nested}")

    def test_parameters(self):
        self.assertEqual(self.rows("select ?, ? + 1", "a", 2), [("a", 3)])
        self.fails(ProgrammingError, "Expected 1 parameters, found 0", "select ?")
        self.fails(ProgrammingError, "Unsupported type: list", "select ?", [])
        self.fails(DataError, "finite", "select ?", Decimal("nan"))
        self.fails(DataError, "time zone", "select ?", datetime(2024, 1, 1))


class NameTests(SqlTestCase):
    def test_names_are_case_sensitive(self):
        self.run_sql('create table t (id int primary key, "order" text)')
        self.run_sql("INSERT INTO t VALUES (1, 'a')")
        self.assertEqual(self.rows('SELECT id, "order" FROM t'), [(1, "a")])
        self.assertEqual(self.rows('select "id" from t'), [(1,)])
        for sql in (
            "select ID from t",
            'select "Id" from t',
            "select t.ID from t",
            "insert into t (ID) values (2)",
            "update t set ID = 3",
        ):
            self.fails(ProgrammingError, "case sensitive; did you mean id", sql)
        self.fails(ProgrammingError, "did you mean t?", "select id from T")
        self.fails(ProgrammingError, "No such table: T", "select T.id from t")
        self.fails(ProgrammingError, "did you mean x", "select X.id from t x")

    def test_capital_letters(self):
        self.run_sql("create table Users (Id int primary key, fullName text)")
        self.run_sql(
            """create table lineItems (
                itemId int primary key,
                userId int constraint line_user references Users,
                Price decimal(9,2),
                total decimal(9,2) as (Price * 2),
                owner text as (line_user.fullName),
                index by_total (total)
            )"""
        )
        self.run_sql("insert into Users (Id, fullName) values (1, 'Ada')")
        self.run_sql("insert into lineItems (itemId, userId, Price) values (1, 1, 2)")
        sql = "select l.itemId, u.fullName, total, owner from lineItems l "
        sql += "join Users u on l.userId = u.Id where total = 4"
        self.assertEqual(self.rows(sql), [(1, "Ada", Decimal("4.00"), "Ada")])
        self.run_sql("alter table lineItems rename column Price to unitPrice")
        self.run_sql("alter table Users rename column fullName to FullName")
        self.run_sql("update lineItems set unitPrice = 3")
        found = self.rows("select unitPrice, total, owner from lineItems")
        self.assertEqual(found, [(3, 6, "Ada")])
        for sql in ("select fullname from Users", "select ID from Users"):
            self.fails(ProgrammingError, "case sensitive; did you mean", sql)
        self.fails(ProgrammingError, "did you mean Users", "select * from users")
        for sql in (
            "create table users (id int primary key)",
            "create table t (id int primary key, ID int)",
            "alter table Users add fullname text",
            "alter table lineItems rename to USERS",
        ):
            self.fails(ProgrammingError, "cannot differ only in case", sql)
        for sql in (
            'alter table Users add "full name" text',
            'alter table Users add "full-name" text',
            'alter table Users add "2nd" text',
        ):
            self.fails(ProgrammingError, "Invalid column name", sql)
        self.run_sql("alter table Users rename to users")
        self.assertEqual(
            [c[0] for c in self.described("select * from users")], ["Id", "FullName"]
        )

    def test_package_tables(self):
        for sql in (
            "create schema acme",
            "create table acme.crm__Account (id int primary key, name text)",
            """create table acme.crm__Invoice (
                id int primary key,
                account int constraint account_fkey references acme.crm__Account)""",
            "insert into acme.crm__Account values (1, 'Ada'), (2, 'Bob')",
            "insert into acme.crm__Invoice values (7, 1), (8, 2)",
            "update acme.crm__Account set name = 'Eve' where id = 1",
            "delete from acme.crm__Invoice where id = 8",
        ):
            self.run_sql(sql)
        joined = """select i.id, a.name from acme.crm__Invoice i
            join acme.crm__Account a on i.account = a.id"""
        self.assertEqual(self.rows(joined), [(7, "Eve")])
        found = self.rows("select crm__Account.id from acme.crm__Account")
        self.assertEqual(found, [(1,), (2,)])
        self.fails(IntegrityError, "", "insert into acme.crm__Invoice values (9, 5)")
        self.run_sql("alter table acme.crm__Invoice rename to acme.crm__Bill")
        self.assertEqual(self.rows("select id from acme.crm__Bill"), [(7,)])
        for name in ("a__b__c", "__a", "a__", "a___b"):
            sql = f"create table {name} (id int primary key)"
            self.fails(ProgrammingError, "Invalid table name", sql)

    def test_other_names_are_lower_case(self):
        self.run_sql("create schema sales")
        self.run_sql("create table sales.t (id int primary key)")
        for sql in (
            "create schema Sales",
            "create index byId on sales.t (id)",
            "create table x (id int constraint xId references sales.t primary key)",
        ):
            self.fails(ProgrammingError, "characters a-z(,| and) 0-9", sql)
        self.fails(
            ProgrammingError,
            "SchemaNotFound",
            "create table Sales.x (id int primary key)",
        )
        self.fails(ProgrammingError, "did you mean sales.t", "select * from Sales.t")

    def test_keywords_types_and_functions_ignore_case(self):
        self.run_sql("Create Table t (a INT Primary Key, b VarChar)")
        self.run_sql("Insert Into t Values (1, 'x')")
        found = self.rows("SELECT Upper(b), COUNT(*) FROM t GROUP BY b")
        self.assertEqual(found, [("X", 1)])


class JoinTests(SqlTestCase):
    def setUp(self):
        super().setUp()
        self.shop()

    def test_joins_follow_foreign_keys(self):
        for on in ("o.user_id = u.id", "u.id = o.user_id"):
            for tables in ("orders o join users u", "users u inner join orders o"):
                sql = f"select u.name, o.id from {tables} on {on} order by 2"
                self.assertEqual(
                    self.rows(sql),
                    [("Ada", "ORD-001"), ("Ada", "ORD-002"), ("Bob", "ORD-003")],
                )

    def test_any_other_join_is_refused(self):
        message = "o can only be joined on a foreign key: o.user_id = u.id"
        for on in (
            "o.quantity = u.id",
            "o.user_id > u.id",
            "o.user_id = u.id and o.quantity = 1",
            "o.user_id = u.id or true",
            "o.user_id = u.id and o.quantity = u.id",
            "o.user_id = 1",
            "u.id = u.id",
            "o.user_id = o.user_id",
            "true",
        ):
            for kind in ("join", "left join"):
                sql = f"select 1 from users u {kind} orders o on {on}"
                self.fails(ProgrammingError, message, sql)
        self.fails(
            ProgrammingError,
            "none links it",
            "select 1 from users a join users b on a.id = b.id",
        )

    def test_joins_without_a_condition_are_refused(self):
        for sql in (
            "select 1 from users, orders",
            "select 1 from users cross join orders",
            "select 1 from users natural join orders",
            "select 1 from users join orders",
            "select 1 from users right join orders on user_id = users.id",
            "select 1 from users full join orders on user_id = users.id",
        ):
            with self.assertRaises(ProgrammingError, msg=sql):
                self.run_sql(sql)

    def test_a_dropped_foreign_key_cannot_be_joined(self):
        sql = "select count(*) from orders o join users u on o.user_id = u.id"
        self.assertEqual(self.rows(sql), [(3,)])
        self.run_sql("alter table orders drop constraint user_id_fkey")
        self.fails(ProgrammingError, "none links it", sql)
        self.run_sql(
            "alter table orders add constraint user_id_fkey foreign key (user_id) references users"
        )
        self.assertEqual(self.rows(sql), [(3,)])

    def test_composite_foreign_keys(self):
        self.run_sql("create table a (x int, y int, primary key (x, y))")
        self.run_sql(
            "create table b (id int primary key, y int, x int, "
            "constraint x_y_fkey foreign key (x, y) references a (x, y))"
        )
        self.run_sql("insert into a values (1, 2), (2, 1)")
        self.run_sql("insert into b values (1, 2, 1), (2, null, 2), (3, 1, 2)")
        sql = "select b.id, a.x from b left join a on {} order by 1"
        found = self.rows(sql.format("b.y = a.y and a.x = b.x"))
        self.assertEqual(found, [(1, 1), (2, None), (3, 2)])
        for on in ("a.x = b.x", "a.x = b.y and a.y = b.x"):
            self.fails(
                ProgrammingError, "b.x = a.x and b.y = a.y|joined", sql.format(on)
            )

    def test_masked_keys(self):
        self.run_sql(
            "create table items (id int primary key, order_id text constraint order_id_fkey references orders)"
        )
        self.run_sql("insert into items values (1, 'ORD-002'), (2, null)")
        found = self.rows(
            "select i.id, o.price from items i "
            "left join orders o on i.order_id = o.id order by i.id"
        )
        self.assertEqual(found, [(1, Decimal("20.25")), (2, None)])


class ExpressionTests(SqlTestCase):
    def test_unknown_values(self):
        for text, value in (
            ("null = null", None),
            ("null and false", False),
            ("null and true", None),
            ("null or true", True),
            ("null or false", None),
            ("not null", None),
            ("1 in (2, null)", None),
            ("1 in (1, null)", True),
            ("null + 1", None),
            ("null || 'a'", None),
            ("null like 'a'", None),
            ("null ilike 'a'", None),
            ("'A' ilike null", None),
            ("'Anna' ilike 'aNN_'", True),
            ("'Anna' not ilike 'aNN_'", False),
            ("'Anna' ILIKE 'b%'", False),
            ("case when null then 1 else 2 end", 2),
            ("case when false then 1 end", None),
        ):
            self.assertIs(self.one(text), value) if value is None else (
                self.assertEqual(self.one(text), value, text)
            )

    def test_numbers(self):
        for text, value in (
            ("7 / 2", 3),
            ("-7 / 2", -3),
            ("-7 % 3", -1),
            ("7.0 / 2", Decimal("3.5")),
            ("0.1 + 0.2", Decimal("0.3")),
            ("1e-1 + 0.2", 0.1 + 0.2),
            ("1 = 1.0", True),
            ("9007199254740993 = 9007199254740992e0", False),
        ):
            found = self.one(text)
            self.assertEqual((type(found), found), (type(value), value), text)
        for text in ("1 / 0", "1 % 0", "1.5 / 0", "1e0 / 0"):
            self.fails(DataError, "Division by zero", f"select {text}")
        self.fails(DataError, "out of range", "select 18446744073709551615 + 1")
        self.fails(ProgrammingError, "CAST", "select ? + 1e0", Decimal(1))

    def test_types_are_not_mixed(self):
        for text in (
            "1 = 'a'",
            "true = 1",
            "'a' || 1",
            "'a' + 1",
            "1 and true",
            "not 1",
            "coalesce(1, 'a')",
            "case when true then 1 else 'a' end",
            "date '2024-01-01' = timestamp '2024-01-01 00:00+00:00'",
            "1 like 'a'",
            "1 ilike 'a'",
        ):
            with self.assertRaises(ProgrammingError, msg=text):
                self.one(text)
        self.fails(ProgrammingError, "WHERE requires a bool", "select 1 where 1")

    def test_casts(self):
        for text, value in (
            ("cast('12' as int)", 12),
            ("cast(1.0 as int)", 1),
            ("cast(1.5 as text)", "1.5"),
            ("cast(true as text)", "true"),
            ("cast('1.5' as decimal(5,2))", Decimal("1.50")),
            ("cast(0.1 as double)", 0.1),
            ("cast(0.5e0 as decimal(5,2))", Decimal("0.50")),
            ("cast('2024-01-02' as date)", date(2024, 1, 2)),
            ("cast(timestamp '2024-01-02 23:00-02:00' as date)", date(2024, 1, 3)),
            ("cast(date '2024-01-02' as timestamp)", datetime(2024, 1, 2, tzinfo=UTC)),
            ("cast(null as int)", None),
        ):
            self.assertEqual(self.one(text), value, text)
        for text in (
            "cast(1.5 as int)",
            "cast('x' as int)",
            "cast(300 as uint8)",
            "cast(1.234 as decimal(5,2))",
            "cast('nan' as decimal(5,2))",
            "cast('1_0' as int)",
        ):
            self.fails(DataError, "Cannot cast", f"select {text}")
        self.fails(ProgrammingError, "Cannot cast", "select cast(1 as date)")
        self.fails(ProgrammingError, "Unsupported type", "select cast(1 as nope)")

    def test_functions(self):
        for text, value in (
            ("abs(-2)", 2),
            ("abs(-2.50)", Decimal("2.50")),
            ("round(2.345, 2)", Decimal("2.35")),
            ("round(-2.5)", Decimal(-3)),
            ("round(1250, -2)", 1300),
            ("floor(-1.5)", Decimal(-2)),
            ("ceil(-1.5)", Decimal(-1)),
            ("ceiling(1.2e0)", 2.0),
            ("trunc(-1.9)", Decimal(-1)),
            ("sign(-0.5)", Decimal(-1)),
            ("mod(-7, 3)", -1),
            ("power(2, 10)", 1024.0),
            ("sqrt(16)", 4.0),
            ("greatest(1, null, 3)", 3),
            ("least(2, 1.5)", Decimal("1.5")),
            ("greatest(null, null)", None),
            ("nullif(1, 1)", None),
            ("nullif(1, 2)", 1),
            ("coalesce(null, 2, 3)", 2),
            ("lower('ÀB')", "àb"),
            ("upper('ab')", "AB"),
            ("length('né')", 2),
            ("length(x'0001')", 2),
            ("trim('  a ')", "a"),
            ("trim('xax', 'x')", "a"),
            ("ltrim('xax', 'x')", "ax"),
            ("rtrim('xax', 'x')", "xa"),
            ("substr('hello', 2)", "ello"),
            ("substring('hello', 2, 3)", "ell"),
            ("substr('hello', -1, 3)", "h"),
            ("replace('abab', 'a', 'c')", "cbcb"),
            ("replace('ab', '', 'c')", "ab"),
            ("instr('hello', 'l')", 3),
            ("instr('hello', 'z')", 0),
            ("year(date '2024-05-06')", 2024),
            ("month(date '2024-05-06')", 5),
            ("day(date '2024-05-06')", 6),
            ("hour(timestamp '2024-01-01 05:06:07+02:00')", 3),
            ("minute(time '05:06:07')", 6),
            ("second(time '05:06:07')", 7),
            ("date_trunc('week', date '2024-05-09')", date(2024, 5, 6)),
            ("date_trunc('year', date '2024-05-09')", date(2024, 1, 1)),
            (
                "date_trunc('hour', timestamp '2024-05-09 01:02:03+00:00')",
                datetime(2024, 5, 9, 1, tzinfo=UTC),
            ),
            (
                "date_trunc('month', timestamp '2024-05-09 01:02:03+00:00')",
                datetime(2024, 5, 1, tzinfo=UTC),
            ),
            ("upper(null)", None),
        ):
            found = self.one(text)
            self.assertEqual((type(found), found), (type(value), value), text)
        for text in ("sqrt(-1)", "substr('a', 1, -1)", "date_trunc('x', now())"):
            self.fails(DataError, "", f"select {text}")
        for text in ("nope(1)", "upper(1)", "upper()", "round(1, 2, 3)", "mod(1)"):
            self.fails(ProgrammingError, "function|requires", f"select {text}")

    def test_now_is_the_same_within_a_statement(self):
        before = datetime.now(UTC)
        [(first, second)] = self.rows("select now(), now()")
        self.assertEqual(first, second)
        self.assertLess(first - before, timedelta(minutes=1))
        self.assertGreaterEqual(first, before)


class QueryTests(SqlTestCase):
    def setUp(self):
        super().setUp()
        self.shop()

    def test_groups(self):
        found = self.rows("""
            select u.name, count(o.id) n, sum(o.total), avg(o.price)
            from users u left join orders o on o.user_id = u.id
            group by u.name having count(*) > 0 order by n desc, u.name""")
        self.assertEqual(
            found,
            [
                ("Ada", 2, Decimal("40.25"), Decimal("15.125")),
                ("Bob", 1, Decimal("1.50"), Decimal("1.50")),
                ("Cy", 0, None, None),
            ],
        )
        found = self.rows(
            "select count(*), sum(price), min(id) from orders where false"
        )
        self.assertEqual(found, [(0, None, None)])
        found = self.rows("select count(*) from orders where false group by user_id")
        self.assertEqual(found, [])
        found = self.rows(
            "select upper(name) x, count(*) from users group by x order by 1"
        )
        self.assertEqual(found, [("ADA", 1), ("BOB", 1), ("CY", 1)])
        for sql in (
            "select name, count(*) from users",
            "select name from users group by born",
            "select 1 from users where count(*) > 1",
            "select sum(count(*)) from users",
            "select count(*) from users group by count(*)",
        ):
            self.fails(ProgrammingError, "", sql)

    def test_masks(self):
        self.run_sql("insert into orders (id, user_id) values ('ORD-1000', 3)")
        found = self.rows(
            "select id from orders where id >= 'ORD-003' order by id desc"
        )
        self.assertEqual(found, [("ORD-1000",), ("ORD-003",)])
        found = self.rows("select max(id), min(id) from orders")
        self.assertEqual(found, [("ORD-1000", "ORD-001")])
        found = self.rows("select id from orders where id like '%00'")
        self.assertEqual(found, [("ORD-1000",)])
        found = self.rows("select id from orders where cast(id as text) = 'nope'")
        self.assertEqual(found, [])
        self.fails(
            DataError, "must look like", "select * from orders where id = 'nope'"
        )
        self.fails(
            DataError,
            "must look like",
            "insert into orders (id, user_id) values ('x', 1)",
        )

    def test_text_search(self):
        found = self.rows("select id from orders where match(notes, 'RED') order by id")
        self.assertEqual(found, [("ORD-001",), ("ORD-003",)])
        found = self.rows("select id from orders where not match(notes, ?)", "red")
        self.assertEqual(found, [("ORD-002",)])
        for text in ("pear RED", "Red, pear!"):
            for sql in ("match(notes, ?)", "coalesce(match(notes, ?), false)"):
                found = self.rows(f"select id from orders where {sql}", text)
                self.assertEqual(found, [("ORD-003",)])
        found = self.plan("select id from orders where match(notes, 'red')")
        self.assertIn("search orders by notes: 'red'", found)
        for text in ("match(nope, 'a')", "match(notes, '!')", "match(notes, note)"):
            self.fails(ProgrammingError, "", f"select 1 from orders where {text}")
        for text in ("null", "?", "cast(null as text)", "upper(null)"):
            given = [None] * text.count("?")
            for sql, count in (
                (f"match(notes, {text})", 0),
                (f"not match(notes, {text})", 0),
                (f"match(notes, {text}) is null", 3),
                (f"match(orders.notes, {text}) or match(notes, 'red')", 2),
            ):
                with self.subTest(sql):
                    found = self.rows(f"select id from orders where {sql}", *given)
                    self.assertEqual(len(found), count)
        for sql in ("match(nope, null)", "match(notes)", "match(notes, 5)"):
            self.fails(
                ProgrammingError, "match|No such", f"delete from orders where {sql}"
            )

    def test_plans(self):
        self.assertEqual(
            self.plan("select id from orders where id in ('ORD-002', 'ORD-001')")[0],
            "read orders by primary key: id in ('ORD-001', 'ORD-002')",
        )
        found = self.plan("select * from orders where price > 5 order by price desc")
        self.assertEqual(found[0], "read orders by by_price backwards: price > 5")
        self.assertFalse([line for line in found if line.startswith("sort")])
        found = self.plan("select * from users where name like 'A%'")
        self.assertEqual(found[0], "read users by name_key: name like 'A%'")
        found = self.plan("select * from users where name ilike 'A%'")
        self.assertEqual(found[0], "scan users by primary key")
        self.assertIn("name ilike 'A%'", " ".join(found))
        found = self.plan("select * from users where id = ?", 1.5)
        self.assertEqual(found[0], "scan users by primary key")
        self.assertEqual(self.rows("select * from users where id = 1.5"), [])
        self.assertEqual(self.plan("select 1"), ["one row"])

    def test_every_plan_gives_the_same_rows(self):
        for sql in (
            "select id from orders where match(notes, 'pear') and price > 1 order by id",
            """select o.id, u.name from orders o join users u on u.id = o.user_id
            where o.id in ('ORD-003', 'ORD-001') and u.name <> 'Cy'
            order by o.id desc""",
            "select total from orders where total between 2 and 30 order by total",
        ):
            database = self.connection._database
            results = [rows for _, rows, *_ in every_plan(database, Statement(sql))]
            self.assertGreater(len(results), 1)
            self.assertTrue(results[0])
            self.assertEqual(results, [results[0]] * len(results), sql)

    def test_order_and_limit(self):
        found = self.rows("select born from users order by born")
        self.assertEqual(found, [(None,), (date(1990, 1, 2),), (date(2001, 5, 6),)])
        found = self.rows("select id from users order by id limit ? offset ?", 1, 1)
        self.assertEqual(found, [(2,)])
        self.assertEqual(self.rows("select id from users limit 0"), [])
        for text in ("limit -1", "limit id", "limit 'a'", "order by 5"):
            self.fails(ProgrammingError, "", f"select id from users {text}")
        self.fails(
            ProgrammingError, "DISTINCT", "select distinct name from users order by id"
        )

    def test_ambiguous_names(self):
        tables = "from users u join orders o on o.user_id = u.id"
        self.fails(ProgrammingError, "Ambiguous column: id", f"select id {tables}")
        self.assertEqual(len(self.rows(f"select name, price {tables}")), 3)
        self.fails(
            ProgrammingError,
            "Two tables are called users",
            "select 1 from users join users on users.id = users.id",
        )


class ChangeTests(SqlTestCase):
    def setUp(self):
        super().setUp()
        self.shop()

    def test_insert(self):
        found = self.rows(
            "insert into orders (user_id, note) values (3, ?) returning id, total, note",
            "new",
        )
        self.assertEqual(found, [("ORD-004", Decimal("1.50"), "new")])
        done = self.run_sql(
            "insert into users (name) select name || '!' from users where id < 3"
        )
        self.assertEqual(done.rowcount, 2)
        found = self.rows("select id, name from users where id > 3 order by id")
        self.assertEqual(found, [(4, "Ada!"), (5, "Bob!")])

    def test_bad_inserts_change_nothing(self):
        for error, sql in (
            (IntegrityError, "insert into users (name) values ('New'), ('Ada')"),
            (IntegrityError, "insert into users (name) values ('New'), (null)"),
            (IntegrityError, "insert into users (born) values (null)"),
            (IntegrityError, "insert into orders (user_id) values (1), (9)"),
            (
                DataError,
                "insert into orders (user_id, price) values (1, 1), (1, 1.234)",
            ),
            (ProgrammingError, "insert into users (name) values (1)"),
            (ProgrammingError, "insert into users (name) values ('a', 'b')"),
            (ProgrammingError, "insert into users (name, name) values ('a', 'b')"),
            (ProgrammingError, "insert into users (name) values (name)"),
            (ProgrammingError, "insert into catalog.schemas values (9, 'x')"),
        ):
            self.fails(error, "", sql)
        self.assertEqual(self.rows("select count(*) from users"), [(3,)])
        self.assertEqual(self.rows("select count(*) from orders"), [(3,)])

    def test_update(self):
        done = self.run_sql("update orders set price = price * 2 where user_id = 1")
        self.assertEqual(done.rowcount, 2)
        found = self.rows("select price, total from orders order by id limit 1")
        self.assertEqual(found, [(Decimal("20.00"), Decimal("40.00"))])
        self.run_sql("update orders set price = default, note = null")
        found = self.rows("select distinct price, note from orders")
        self.assertEqual(found, [(Decimal("1.50"), None)])

    def test_nulls_found_while_running(self):
        for sql in (
            "update orders set price = nullif(price, 10)",
            "insert into users (name) select note from orders where id > 'ORD-003'",
            "insert into users (name) select nullif(name, 'Bob') || '!' from users",
        ):
            self.run_sql("insert into orders (user_id) values (1)")
            self.fails(IntegrityError, "cannot be null", sql)
        self.assertEqual(self.rows("select count(*) from users"), [(3,)])

    def test_an_update_applies_all_at_once(self):
        self.run_sql(
            "create table t (id int primary key, a int, b int, constraint a_key unique (a))"
        )
        self.run_sql("insert into t values (1, 1, 10), (2, 2, 20), (3, 3, 30)")
        self.run_sql("update t set id = id + 1, a = 4 - a, b = a")
        found = self.rows("select * from t order by id")
        self.assertEqual(found, [(2, 3, 1), (3, 2, 2), (4, 1, 3)])
        self.fails(IntegrityError, "", "update t set a = 1 where id > 2")
        self.fails(IntegrityError, "", "update t set id = 1")
        self.assertEqual(self.rows("select * from t order by id"), found)

    def test_a_bad_update_changes_nothing(self):
        before = self.rows("select * from orders order by id")
        for error, sql in (
            (DataError, "update orders set quantity = 10 / (quantity - 1)"),
            (IntegrityError, "update orders set user_id = 9 where id = 'ORD-003'"),
            (IntegrityError, "update orders set price = null"),
            (IntegrityError, "update users set id = 9 where id = 1"),
            (ProgrammingError, "update orders set price = 'a'"),
            (ProgrammingError, "update orders set price = 1, price = 2"),
            (ProgrammingError, "update orders set id = default"),
        ):
            self.fails(error, "", sql)
        self.assertEqual(self.rows("select * from orders order by id"), before)

    def test_delete(self):
        self.assertEqual(self.run_sql("delete from users where id = 1").rowcount, 1)
        self.assertEqual(self.rows("select id from orders"), [("ORD-003",)])
        self.assertEqual(self.run_sql("delete from orders").rowcount, 1)


class DefinitionTests(SqlTestCase):
    def test_tables(self):
        self.run_sql("create schema s")
        self.run_sql("create table s.a (id int primary key, b text)")
        self.run_sql(
            "alter table s.a add column c decimal(5,2) not null default 1, drop b"
        )
        self.run_sql("insert into s.a (id) values (1)")
        self.assertEqual(self.rows("select * from s.a"), [(1, Decimal("1.00"))])
        self.assertEqual(self.rows("select s.a.id from s.a"), [(1,)])
        self.run_sql("alter table s.a rename to s.z")
        self.fails(ProgrammingError, "SchemaNotEmpty", "drop schema s")
        self.run_sql("drop table s.z")
        self.run_sql("drop schema s")

    def test_indexes(self):
        self.run_sql("create table t (id int primary key, a int, b text)")
        self.run_sql("insert into t values (1, 1, 'x'), (2, 1, 'y')")
        self.fails(IntegrityError, "", "create unique index u on t (a)")
        self.run_sql("create unique index u on t (a, b)")
        self.fails(ProgrammingError, "IndexExists", "create index u on t (b)")
        self.run_sql("drop index u on t")
        self.fails(ProgrammingError, "IndexNotFound", "drop index u on t")

    def test_constraints_need_names(self):
        self.run_sql("create table p (id int primary key)")
        start = "create table t (id int primary key, a int"
        for sql, message in (
            (f"{start} unique)", "UNIQUE needs a name"),
            (f"{start}, unique (a))", "UNIQUE needs a name"),
            (f"{start} references p)", "A foreign key needs a name"),
            (f"{start}, foreign key (a) references p)", "A foreign key needs a name"),
            ("alter table p add foreign key (id) references p", "needs a name"),
            (f"{start} constraint unique)", "constraint name"),
            (f"{start} constraint k)", "UNIQUE or REFERENCES"),
        ):
            self.fails(ProgrammingError, message, sql)
        self.run_sql(
            f"{start} constraint one unique constraint up references p, "
            "constraint two unique (a, id), "
            "constraint self foreign key (a) references t (id))"
        )
        table = self.connection._database.table("t")
        self.assertEqual({f.name for f in table.foreign_keys}, {"up", "self"})
        unique = {index.name for index in table.indexes if index.unique}
        self.assertEqual(unique, {"one", "two"})

    def test_a_bad_table_leaves_nothing_behind(self):
        for sql in (
            "create table t (id int primary key, a int, constraint nope_key unique (nope))",
            "create table t (id int primary key, a int, constraint a_a_key unique (a, a))",
            "create table t (id int primary key, a int constraint a_key unique, constraint a_key unique (a))",
            "create table t (id int primary key, a int constraint a_fkey references nope)",
            "create table t (id int primary key, a nope)",
            "create table t (id int primary key, a int default 'x')",
            "create table t (id int primary key, a int default id)",
            "create table t (id int)",
        ):
            self.fails(ProgrammingError, "", sql)
            self.fails(ProgrammingError, "No such table", "select * from t")


class ComputedTests(SqlTestCase):
    def setUp(self):
        super().setUp()
        self.shop()

    def test_values_follow_the_row(self):
        sql = "select total from orders where id = 'ORD-001'"
        self.assertEqual(self.rows(sql), [(Decimal("20.00"),)])
        self.run_sql("update orders set quantity = 3 where id = 'ORD-001'")
        self.assertEqual(self.rows(sql), [(Decimal("30.00"),)])
        self.assertEqual(
            self.rows("select id from orders where total = 30"), [("ORD-001",)]
        )
        table = self.connection._database.table("orders")
        self.assertEqual(self.value("orders", "ORD-001", "total"), Decimal("30.00"))
        self.assertEqual(
            sorted(row["total"] for row in table.scan(columns=["total"])),
            [Decimal("1.50"), Decimal("20.25"), Decimal("30.00")],
        )

    def test_values_cannot_be_set(self):
        for sql in (
            "insert into orders (user_id, total) values (1, 2)",
            "update orders set total = 1",
        ):
            self.fails(ProgrammingError, "computed and cannot be set", sql)
        table = self.connection._database.table("orders")
        with self.assertRaisesRegex(ValueError, "computed and cannot be set"):
            table.insert([{"user_id": 1, "total": Decimal(1)}])
        with self.assertRaisesRegex(ValueError, "computed and cannot be set"):
            table.update(("ORD-001",), {"total": Decimal(1)})

    def test_rows_that_cannot_be_computed_are_refused(self):
        self.run_sql(
            "alter table orders add each decimal(10,2) as (round(price / quantity, 2))"
        )
        before = self.rows("select * from orders order by id")
        self.fails(DataError, "Division by zero", "update orders set quantity = 0")
        self.fails(
            DataError,
            "Division by zero",
            "insert into orders (user_id, quantity) values (1, 1), (1, 0)",
        )
        self.fails(
            DataError,
            "total is out of range",
            "update orders set price = 99999999.99, quantity = 1000",
        )
        self.assertEqual(self.rows("select * from orders order by id"), before)

    def test_existing_rows_are_checked(self):
        self.fails(
            ProgrammingError,
            "too many decimal places",
            "alter table orders add third decimal(10,2) as (price / 7)",
        )
        self.run_sql("alter table orders add code text as (lower(id) || ':' || note)")
        found = self.rows("select code from orders order by id")
        self.assertEqual(found[0], ("ord-001:red apple",))
        self.fails(
            ProgrammingError,
            "cannot be null",
            "alter table users add y int not null as (year(born))",
        )

    def test_renamed_and_dropped_columns(self):
        self.run_sql('alter table orders rename column quantity to "order"')
        self.run_sql("alter table orders rename column price to cost")
        found = self.rows(
            "select computed from catalog.columns where computed <> '' and table_id > 99"
        )
        self.assertEqual(found, [('cost * "order"',)])
        self.assertEqual(
            self.rows("select sum(total) from orders"), [(Decimal("41.75"),)]
        )
        self.fails(ProgrammingError, "total", "alter table orders drop cost")
        self.run_sql("drop index by_price on orders")
        self.run_sql("alter table orders drop total, drop cost")

    def test_values_survive_reopening_and_compaction(self):
        before = self.rows("select * from orders order by id")
        for _ in range(10):
            self.run_sql("update orders set note = note")
            self.connection._database.flush()
        self.connection.close()
        self.connection = torva_db.connect(self.path, autocommit=True)
        self.assertEqual(self.rows("select * from orders order by id"), before)

    def test_expressions_that_are_not_allowed(self):
        for text in (
            "total + 1",
            "nope",
            "orders.price",
            "count(*)",
            "match(notes, 'a')",
            "now()",
            "note",
        ):
            sql = f"alter table orders add x int as ({text})"
            self.fails(ProgrammingError, "Invalid computed column x", sql)
        for text in (
            "x int as (?)",
            "x int as (quantity) stored",
            "x int default 1 as (quantity)",
            "x text mask 'A-#' as (note)",
        ):
            self.fails(
                ProgrammingError,
                "",
                f"alter table orders add {text}",
                *[1] * ("?" in text),
            )

    def test_keys_are_not_allowed(self):
        for sql in (
            "create table t (a int, b int not null as (a), primary key (b))",
            "create table t (id int primary key, b uint32 as (id) constraint b_fkey references users)",
        ):
            self.fails(ProgrammingError, "computed", sql)
        self.fails(ProgrammingError, "No such table", "select * from t")


class ParentColumnTests(SqlTestCase):
    def setUp(self):
        super().setUp()
        self.run_sql("""
            create table products (
                id text auto mask 'P-##' primary key,
                name text not null,
                price decimal(8,2) not null,
                rate decimal(4,2)
            )""")
        self.run_sql("""
            create table lines (
                id int auto primary key,
                product_id text constraint product_id_fkey references products on delete set null,
                quantity int not null,
                total decimal(8,2) as (quantity * product_id_fkey.price),
                label text as (product_id_fkey.id || ' ' || upper(product_id_fkey.name))
            )""")
        self.run_sql(
            "insert into products (name, price) values ('pen', 1.50), ('ink', 20)"
        )
        self.run_sql(
            "insert into lines (product_id, quantity) values "
            "('P-01', 2), ('P-02', 3), (null, 4)"
        )

    def lines(self):
        return self.rows("select id, total, label from lines order by id")

    def test_values_follow_the_parent(self):
        before = [
            (1, Decimal("3.00"), "P-01 PEN"),
            (2, Decimal("60.00"), "P-02 INK"),
            (3, None, None),
        ]
        self.assertEqual(self.lines(), before)
        self.run_sql("update products set price = 2, name = 'nib' where id = 'P-01'")
        self.run_sql("update lines set product_id = 'P-01' where id = 3")
        after = [
            (1, Decimal("4.00"), "P-01 NIB"),
            (2, Decimal("60.00"), "P-02 INK"),
            (3, Decimal("8.00"), "P-01 NIB"),
        ]
        self.assertEqual(self.lines(), after)
        table = self.connection._database.table("lines")
        self.assertEqual(self.value("lines", 3, "total"), Decimal("8.00"))
        self.assertEqual([row["label"] for row in table.scan()], [r[2] for r in after])
        found = self.rows("select id from lines where total > 5 order by total desc")
        self.assertEqual(found, [(2,), (3,)])
        self.run_sql("delete from products where id = 'P-01'")
        self.assertEqual(self.lines(), [(1, None, None), after[1], (3, None, None)])

    def test_a_parent_change_that_breaks_a_child_is_refused(self):
        for sql in (
            "update products set price = 999999 where id = 'P-02'",
            "update products set price = price * 40000",
        ):
            self.fails(DataError, "Cannot compute lines.total: .* out of range", sql)
        self.assertEqual(
            self.rows("select price from products order by id"),
            [(Decimal("1.50"),), (Decimal("20.00"),)],
        )
        self.run_sql("update products set price = 400000 where id = 'P-01'")
        self.fails(
            DataError, "lines.total", "update lines set quantity = 3 where id = 1"
        )
        database = self.connection._database
        with database.transaction():
            database.table("lines").update((1,), {"quantity": 1})
            database.table("products").update(("P-01",), {"price": 999999})
        self.assertEqual(self.lines()[0][1], Decimal("999999.00"))

    def test_only_used_columns_are_checked(self):
        with failing("reference", AssertionError()):
            self.run_sql("update products set rate = 1")
            self.run_sql("update products set price = price")
            self.run_sql("insert into products (name, price) values ('new', 1)")

    def test_a_child_that_needs_its_parent(self):
        self.run_sql("""
            create table notes (
                id int primary key,
                product_id text constraint product_id_fkey references products on delete set null,
                name text not null as (product_id_fkey.name)
            )""")
        self.run_sql("insert into notes values (1, 'P-01')")
        self.fails(DataError, "notes.name", "insert into notes values (2, null)")
        self.fails(DataError, "notes.name", "delete from products where id = 'P-01'")
        self.run_sql("delete from products where id = 'P-02'")
        self.assertEqual(self.rows("select name from notes"), [("pen",)])

    def test_two_keys_to_the_same_parent(self):
        self.run_sql("""
            create table swaps (
                id int primary key,
                old text constraint old_fkey references products,
                new text constraint new_fkey references products,
                extra decimal(8,2) as (new_fkey.price - old_fkey.price)
            )""")
        self.run_sql(
            "insert into swaps values (1, 'P-01', 'P-02'), (2, 'P-02', 'P-02')"
        )
        found = self.rows("select extra from swaps order by id")
        self.assertEqual(found, [(Decimal("18.50"),), (Decimal("0.00"),)])
        self.run_sql("alter table products rename column price to cost")
        self.assertEqual(self.rows("select extra from swaps order by id"), found)

    def test_a_table_that_is_its_own_parent(self):
        self.run_sql("""
            create table people (
                id int primary key,
                name text not null,
                boss_id int constraint boss_id_fkey references people,
                title text as (name || ' under ' || boss_id_fkey.name)
            )""")
        self.run_sql(
            "insert into people values (2, 'Bo', 1), (1, 'Al', null), (3, 'Cy', 3)"
        )
        sql = "select title from people order by id"
        self.assertEqual(self.rows(sql), [(None,), ("Bo under Al",), ("Cy under Cy",)])
        self.run_sql("update people set name = lower(name)")
        self.assertEqual(self.rows(sql), [(None,), ("bo under al",), ("cy under cy",)])
        self.run_sql("alter table people rename column name to called")
        self.assertEqual(self.rows(sql), [(None,), ("bo under al",), ("cy under cy",)])
        self.fails(
            ProgrammingError, "used by computed", "alter table people drop called"
        )

    def test_a_parent_and_its_child_change_together(self):
        self.run_sql(
            "create table t (id int primary key, up int constraint up_fkey references t, v int8 not null, "
            "total int8 as (v + up_fkey.v))"
        )
        self.run_sql("insert into t values (1, null, 100), (2, 1, 20)")
        self.run_sql("update t set v = case id when 1 then 120 else 1 end")
        self.assertEqual(self.rows("select total from t where id = 2"), [(121,)])
        self.fails(DataError, "t.total", "update t set v = 100")
        self.assertEqual(self.rows("select total from t where id = 2"), [(121,)])

    def test_a_composite_key(self):
        self.run_sql("create table a (x int, y int, v int, primary key (x, y))")
        self.run_sql(
            "create table b (id int primary key, y int, x int, "
            "v int as (k.v * 2), constraint k foreign key (x, y) references a (x, y))"
        )
        self.run_sql("insert into a values (1, 2, 5), (2, 1, 7)")
        self.run_sql("insert into b values (1, 2, 1), (2, 1, 2), (3, null, 2)")
        sql = "select v from b order by id"
        self.assertEqual(self.rows(sql), [(10,), (14,), (None,)])
        self.run_sql("update a set v = 1 where x = 2")
        self.assertEqual(self.rows(sql), [(10,), (2,), (None,)])

    def test_renamed_parent_columns(self):
        before = self.lines()
        self.run_sql(
            "alter table products rename column price to name2, "
            'rename column name to price, rename column name2 to "order"'
        )
        self.run_sql("alter table lines rename column product_id to price")
        self.assertEqual(self.lines(), before)
        self.connection.close()
        self.connection = torva_db.connect(self.path, autocommit=True)
        self.assertEqual(self.lines(), before)
        found = self.rows("""
            select c.computed, t.version from catalog.columns c
            join catalog.tables t on c.table_id = t.id where c.name = 'total'""")
        self.assertEqual(found, [('quantity * product_id_fkey."order"', 2)])

    def test_used_parts_cannot_be_dropped(self):
        before = self.lines()
        for sql in (
            "alter table products drop price",
            "alter table products drop price, add price decimal(8,2) not null default 1",
            "alter table lines drop constraint product_id_fkey",
        ):
            self.fails(ProgrammingError, "computed column", sql)
        self.run_sql("alter table products drop rate")
        self.assertEqual(self.lines(), before)
        self.run_sql("alter table lines drop total, drop label")
        self.run_sql("alter table lines drop constraint product_id_fkey")
        self.run_sql("alter table products drop price")

    def test_adding_a_column_checks_existing_rows(self):
        sql = "alter table lines add big decimal(8,2) as (product_id_fkey.price * {})"
        self.fails(ProgrammingError, "Cannot compute lines.big", sql.format(100_000))
        self.run_sql(sql.format(2))
        found = self.rows("select big from lines order by id")
        self.assertEqual(found, [(Decimal("3.00"),), (Decimal("40.00"),), (None,)])

    def test_expressions_that_are_not_allowed(self):
        self.run_sql("alter table products add twice decimal(8,2) as (price * 2)")
        for text, message in (
            ("products.price", "No such foreign key: products"),
            ("product_id_fkey.nope", "No such column: product_id_fkey.nope"),
            ("product_id_fkey.Price", "did you mean price"),
            ("product_id_fkey.twice", "is also computed"),
            ("a_fkey.b_fkey.c", "Only a direct parent"),
            ("price", "No such column: price"),
            ("count(product_id_fkey.price)", "not allowed here"),
        ):
            sql = f"alter table lines add x decimal(8,2) as ({text})"
            self.fails(ProgrammingError, message, sql)

    def test_open_scans_keep_the_old_parent(self):
        database = self.connection._database
        lines, products = database.table("lines"), database.table("products")
        rows = lines.scan(columns=["total"])
        first = next(rows)
        products.update_many([(("P-01",), {"price": 9}), (("P-02",), {"price": 9})])
        database.flush()
        found = [first, *rows]
        self.assertEqual(
            [row["total"] for row in found], [Decimal("3.00"), Decimal("60.00"), None]
        )

    def test_another_connection_sees_parent_changes(self):
        other = torva_db.connect(self.path, autocommit=True)
        self.addCleanup(other.close)
        sql = "select total from lines where id = 1"
        self.assertEqual(other.execute(sql).fetchall(), [(Decimal("3.00"),)])
        self.run_sql("update products set price = 5")
        self.assertEqual(other.execute(sql).fetchall(), [(Decimal("10.00"),)])
        self.run_sql("alter table products rename column price to cost")
        self.run_sql("update products set cost = 6")
        self.assertEqual(other.execute(sql).fetchall(), [(Decimal("12.00"),)])

    def test_random_changes_match_a_join(self):
        numbers = random.Random(1)
        refused = 0
        for i in range(300):
            product = f"P-{numbers.randint(1, 8):02}"
            price = numbers.choice((1, 2.5, 30, 60_000, 200_000))
            sql, given = numbers.choice(
                (
                    ("update products set price = ? where id = ?", (price, product)),
                    ("update products set price = ? where id < ?", (price, product)),
                    ("insert into products (name, price) values ('x', ?)", (price,)),
                    ("delete from products where id = ?", (product,)),
                    (
                        "insert into lines (product_id, quantity) values (?, ?)",
                        (product, numbers.randint(1, 20)),
                    ),
                    ("update lines set product_id = ? where id % 5 = 1", (product,)),
                    ("update lines set quantity = quantity % 9 + 1", ()),
                    ("delete from lines where id % 7 = ?", (i % 7,)),
                )
            )
            given = tuple(Decimal(str(v)) if isinstance(v, float) else v for v in given)
            try:
                self.run_sql(sql, *given)
            except DataError, IntegrityError:
                refused += 1
            if i % 40 == 0:
                self.connection._database.flush()
            joined = self.rows("""
                select l.id, l.quantity * p.price, p.id || ' ' || upper(p.name)
                from lines l left join products p on l.product_id = p.id
                order by l.id""")
            self.assertEqual(self.lines(), joined)
            self.assertFalse([r for r in joined if r[1] and r[1] >= 1_000_000])
        self.assertGreater(refused, 20)
        self.assertLess(refused, 200)


class CreateTableTests(SqlTestCase):
    def test_indexes_and_ttl(self):
        self.run_sql("create table users (id int primary key, name text)")
        self.run_sql("""
            create table sessions (
                id int primary key,
                index by_user (user_id, seen),
                user_id int constraint user references users,
                seen timestamp not null,
                ends timestamp not null as (seen),
                note text,
                ttl 30 minutes on ends,
                unique index by_note (note, id),
                text index words (note),
                INDEX by_ends (ends),
                constraint one unique (seen, note)
            )""")
        table = self.connection._database.table("sessions")
        self.assertEqual(
            table.indexes,
            (
                torva_db.Index("by_user", ("user_id", "seen")),
                torva_db.Index("by_note", ("note", "id"), unique=True),
                torva_db.Index("words", ("note",), text=True),
                torva_db.Index("by_ends", ("ends",)),
                torva_db.Index("one", ("seen", "note"), unique=True),
            ),
        )
        self.assertEqual(table.ttl, torva_db.TTL("ends", timedelta(minutes=30)))
        now = datetime.now(UTC)
        self.run_sql("insert into users values (1, 'Ada')")
        sql = "insert into sessions (id, user_id, seen, note) values (?, 1, ?, 'a b')"
        self.run_sql(sql, 1, now)
        self.run_sql(sql, 2, now - timedelta(minutes=31))
        self.assertEqual(self.rows("select id from sessions"), [(1,)])
        found = self.rows("select id from sessions where match(words, 'B')")
        self.assertEqual(found, [(1,)])
        self.fails(IntegrityError, "one", sql, 3, now)

    def test_columns_named_like_the_clauses(self):
        self.run_sql("""
            create table t (
                index decimal(5,2) primary key,
                ttl timestamp not null,
                text text,
                index by_ttl (ttl),
                index by_index (index, text),
                ttl 1 day on ttl
            )""")
        table = self.connection._database.table("t")
        names = [f.name for f in table.schema.fields]
        self.assertEqual(names, ["index", "ttl", "text"])
        self.assertEqual([i.name for i in table.indexes], ["by_ttl", "by_index"])
        self.assertEqual(table.ttl, torva_db.TTL("ttl", timedelta(days=1)))

    def test_bad_tables(self):
        for clauses, message in (
            ("index a (a)", "cannot be both a column and an index"),
            ("index i (nope)", "Unknown column: nope"),
            ("index i (a, a)", "distinct columns"),
            ("index i ()", "a name"),
            ("index (a)", "an index name"),
            ("unique index (a)", "an index name"),
            ("unique text index i (a)", "UNIQUE needs a name"),
            ("text index i (a)", "string columns: a"),
            ("index i (a), index i (at)", "the same name"),
            ("index i (a), constraint i unique (at)", "the same name"),
            ("ttl 1 day on at", "needs an index"),
            ("index i (at), ttl 1 day on at, ttl 2 days on at", "only one TTL"),
            ("index i (a), ttl 1 day on a", "needs a timestamp"),
            ("index i (maybe), ttl 1 day on maybe", "cannot be null"),
            ("ttl 1 day on nope", "Unknown column: nope"),
        ):
            self.fails(
                ProgrammingError,
                message,
                "create table t (id int primary key, a int, at timestamp not null, "
                f"maybe timestamp, {clauses})",
            )
        self.assertEqual(self.connection._database.tables(), [])


class TTLTests(SqlTestCase):
    def test_rows_expire(self):
        self.run_sql("""
            create table sessions (
                id int primary key,
                ttl timestamp not null,
                shown timestamp not null as (ttl)
            )""")
        self.run_sql("create index by_ttl on sessions (ttl)")
        self.run_sql("create index by_shown on sessions (shown)")
        now = datetime.now(UTC)
        self.run_sql(
            "insert into sessions (id, ttl) values (1, ?), (2, ?)",
            now - timedelta(minutes=30),
            now - timedelta(minutes=90),
        )
        table = self.connection._database.table("sessions")
        for sql, column, after in (
            ("set ttl 90 days on ttl", "ttl", timedelta(days=90)),
            ("SET TTL 1 DAY ON ttl", "ttl", timedelta(days=1)),
            ("set ttl 7200 seconds on shown", "shown", timedelta(hours=2)),
            ("set ttl 60 minutes on shown", "shown", timedelta(hours=1)),
        ):
            self.run_sql(f"alter table sessions {sql}")
            self.assertEqual(table.ttl, torva_db.TTL(column, after))
        self.assertEqual(self.rows("select id from sessions"), [(1,)])
        self.run_sql("alter table sessions set ttl off")
        self.assertIsNone(table.ttl)
        self.run_sql("drop index by_shown on sessions")

    def test_bad_definitions(self):
        self.run_sql("create table t (id int primary key, a timestamp not null)")
        self.run_sql("create index by_a on t (a)")
        for sql, message in (
            ("ttl", "line 1"),
            ("ttl days on a", "a whole number"),
            ("ttl -1 days on a", "a whole number"),
            ("ttl 1.5 days on a", "a whole number"),
            ("ttl 1 fortnight on a", "SECONDS, MINUTES, HOURS or DAYS"),
            ("ttl 1 day", "ON"),
            ("ttl 9999999999 days on a", "too long"),
            ("ttl 1 day on b", "Unknown column: b"),
            ("ttl 1 day on id", "needs a timestamp: id"),
        ):
            self.fails(ProgrammingError, message, f"alter table t set {sql}")
        self.run_sql("alter table t set ttl 1 day on a")
        self.fails(ProgrammingError, "TTL of t needs an index", "drop index by_a on t")


class SharedNameTests(SqlTestCase):
    def test_columns_and_indexes_have_different_names(self):
        self.shop()
        message = "cannot be both a column and an index"
        for sql in (
            "create index price on orders (quantity)",
            "create unique index price on orders (quantity)",
            "create text index note on orders (note)",
            "create index total on orders (price)",
            "alter table orders add by_price int",
            "alter table orders add notes text as (lower(note))",
            "alter table orders rename column quantity to by_price",
            "create table t (id int primary key, a int constraint a_key unique, a_key int)",
        ):
            self.fails(ProgrammingError, message, sql)
        message = "user_id_fkey cannot be both a column and a foreign key"
        sql = "alter table orders rename column quantity to user_id_fkey"
        self.fails(ProgrammingError, message, sql)
        self.run_sql("create index by_user on orders (user_id)")
        self.run_sql("drop index user_id_fkey on orders")
        self.fails(ProgrammingError, message, sql)
        self.fails(
            ProgrammingError,
            "cannot be both",
            "create table t (id int primary key, a uint32 constraint a_fkey references users, a_fkey int)",
        )
        self.assertEqual(self.connection._database.tables(), ["orders", "users"])

    def test_names_can_be_used_again(self):
        self.shop()
        self.run_sql("create index quantity on users (born)")
        self.run_sql("alter table orders rename column quantity to amount")
        self.run_sql("create index quantity on orders (amount)")
        self.run_sql("drop index by_price on orders")
        self.run_sql("alter table orders add by_price int")
        self.assertEqual(self.rows("select count(*) from orders"), [(3,)])


class ComputedIndexTests(SqlTestCase):
    def setUp(self):
        super().setUp()
        self.run_sql("""
            create table products (
                id int primary key, name text, price decimal(8,2) not null
            )""")
        self.run_sql("""
            create table lines (
                id int primary key,
                product_id int constraint product_id_fkey references products on delete set null,
                gift_id int constraint gift_id_fkey references products on delete cascade,
                next_id int constraint next_id_fkey references lines on delete set null,
                quantity int,
                double int as (quantity * 2),
                total decimal(10,2) as (quantity * product_id_fkey.price),
                label text as (lower(product_id_fkey.name) || ' ' || gift_id_fkey.name),
                later int as (quantity + next_id_fkey.quantity)
            )""")

    def add_indexes(self):
        self.run_sql("create index by_double on lines (double)")
        self.run_sql("create index by_total on lines (total, quantity)")
        self.run_sql("create index by_product on lines (product_id, total)")
        self.run_sql("create index by_later on lines (later)")
        self.run_sql("create text index by_words on lines (label)")

    def fill(self):
        self.run_sql(
            "insert into products values (1, 'Pen', 1.5), (2, 'Ink', 20), (3, null, 3)"
        )
        self.run_sql(
            "insert into lines (id, product_id, gift_id, next_id, quantity) values "
            "(1, 1, 2, 2, 4), (2, 2, 1, null, 1), (3, null, 1, 3, 5), (4, 3, 3, 1, null)"
        )

    def check_indexes(self):
        database = self.connection._database
        for name in database.tables():
            check_indexes(database.table(name))

    def every_plan(self, sql):
        database = self.connection._database
        results = [tuple(rows) for _, rows, *_ in every_plan(database, Statement(sql))]
        self.assertEqual(results, [results[0]] * len(results), sql)
        return results[0]

    def test_indexes_built_before_and_after_the_rows(self):
        for steps in ((self.add_indexes, self.fill), (self.fill, self.add_indexes)):
            for step in steps:
                step()
            self.check_indexes()
            found = self.every_plan("select id, total from lines order by total, id")
            self.assertEqual(
                found,
                (
                    (3, None),
                    (4, None),
                    (1, Decimal("6.00")),
                    (2, Decimal("20.00")),
                ),
            )
            self.run_sql("delete from products")
            self.run_sql("delete from lines")
            for name in ("by_double", "by_total", "by_product", "by_later", "by_words"):
                self.run_sql(f"drop index {name} on lines")

    def test_queries_use_the_index(self):
        self.fill()
        self.add_indexes()
        plan = self.plan("select id from lines where total > 5 order by total desc")
        self.assertEqual(plan[0], "read lines by by_total backwards: total > 5")
        plan = self.plan("select id from lines where double = 8")
        self.assertEqual(plan[0], "read lines by by_double: double = 8")
        found = self.every_plan(
            "select id from lines where match(by_words, 'PEN ink') order by id"
        )
        self.assertEqual(found, ((1,), (2,)))

    def test_covered_queries_read_the_stored_value(self):
        self.fill()
        self.add_indexes()
        table = self.connection._database.table("lines")
        with failing("compute", AssertionError()):
            rows = list(table.scan(columns=["id", "total"], index="by_total"))
        self.assertEqual(rows[-1], {"id": 2, "total": Decimal("20.00")})

    def test_a_parent_change_moves_the_entries(self):
        self.fill()
        self.add_indexes()
        self.run_sql("update products set price = 100, name = 'Nib' where id = 1")
        self.check_indexes()
        found = self.every_plan("select id from lines where total >= 100")
        self.assertEqual(found, ((1,),))
        found = self.rows(
            "select id from lines where match(by_words, 'nib') order by id"
        )
        self.assertEqual(found, [(1,), (2,)])
        self.run_sql("update lines set quantity = 7 where id = 2")
        self.check_indexes()
        self.assertEqual(self.rows("select id from lines where later = 11"), [(1,)])
        self.run_sql("delete from products where id = 2")
        self.check_indexes()
        self.assertEqual(self.rows("select id from lines where total = 0"), [])

    def test_unique_computed_values(self):
        self.run_sql("""
            create table codes (
                id int primary key,
                product_id int not null constraint product_id_fkey references products,
                code text as (lower(product_id_fkey.name)) constraint code_key unique
            )""")
        self.fill()
        self.run_sql("insert into codes values (1, 1), (2, 2)")
        for sql in (
            "insert into codes values (3, 1)",
            "update codes set product_id = 1",
            "update products set name = 'PEN' where id = 2",
            "update products set name = 'same'",
        ):
            self.fails(IntegrityError, "code_key", sql)
        self.check_indexes()
        self.run_sql(
            "update products set name = case id when 1 then 'INK' else 'PEN' end "
            "where id < 3"
        )
        self.check_indexes()
        found = self.rows("select id, code from codes order by code")
        self.assertEqual(found, [(1, "ink"), (2, "pen")])

    def test_rolled_back_changes(self):
        self.fill()
        self.add_indexes()
        before = self.rows("select id, total from lines order by total, id")
        self.run_sql("begin")
        self.run_sql("update products set price = price + 1")
        self.run_sql("update lines set quantity = 9")
        self.check_indexes()
        self.run_sql("rollback")
        self.check_indexes()
        found = self.rows("select id, total from lines order by total, id")
        self.assertEqual(found, before)

    def test_dropping_and_renaming(self):
        self.fill()
        self.add_indexes()
        self.fails(ProgrammingError, "index", "alter table lines drop total")
        self.run_sql("alter table products rename column price to cost")
        self.run_sql("alter table lines rename column total to amount")
        self.run_sql("update products set cost = 2")
        self.check_indexes()
        found = self.every_plan("select id from lines where amount = 8")
        self.assertEqual(found, ((1,),))

    def test_functions_that_may_change(self):
        self.fill()
        self.run_sql("alter table lines add risky double as (power(quantity, 2))")
        self.run_sql("alter table lines add risky2 double as (pow(quantity, 2))")
        for name in ("risky", "risky2"):
            sql = f"create index i on lines ({name})"
            self.fails(ProgrammingError, "power can give different", sql)
        self.add_indexes()
        self.connection.close()
        with settings(unicode="99.0.0"):
            self.connection = torva_db.connect(self.path, autocommit=True)
            self.assertEqual(self.rows("select id from lines where total = 20"), [(2,)])
            message = "by_words was built with .*drop and recreate it"
            for sql in (
                "select id from lines where match(by_words, 'pen')",
                "update lines set quantity = 1",
                "update products set name = 'x'",
            ):
                self.fails(ProgrammingError, message, sql)
            self.run_sql("drop index by_words on lines")
            self.run_sql("create text index by_words on lines (label)")
            self.run_sql("update products set name = 'x'")
            self.check_indexes()

    def test_random_changes_keep_indexes_right(self):
        numbers = random.Random(3)
        self.fill()
        self.add_indexes()
        failed = 0
        for i in range(250):
            a, b, c = (numbers.randint(1, 12) for _ in range(3))
            sql, given = numbers.choice(
                (
                    ("insert into products values (?, ?, ?)", (a, "Pen Ink"[:b], c)),
                    ("update products set price = ? where id >= ?", (a, b)),
                    ("update products set name = upper(name), price = ?", (a,)),
                    ("update products set id = ? where id = ?", (a, b)),
                    ("delete from products where id = ?", (a,)),
                    (
                        """insert into lines (id, product_id, gift_id, next_id, quantity)
                        values (?, ?, ?, ?, ?)""",
                        (a + 12 * (i % 3), b, numbers.choice((None, c)), a, c),
                    ),
                    ("update lines set quantity = ? where id % 3 = ?", (a, b % 3)),
                    ("update lines set quantity = null where id = ?", (a,)),
                    (
                        "update lines set next_id = ?, product_id = ? where id > ?",
                        (a, b, c),
                    ),
                    ("delete from lines where id = ?", (a,)),
                )
            )
            try:
                self.run_sql(sql, *given)
            except IntegrityError:
                failed += 1
            if i % 30 == 0:
                self.connection._database.flush()
            if i % 70 == 0:
                self.connection.close()
                self.connection = torva_db.connect(self.path, autocommit=True)
            self.check_indexes()
            low = numbers.randint(0, 60)
            for query in (
                f"select id, total from lines where total > {low} order by total, id",
                f"select id, later from lines where later <= {low} order by later desc, id",
                f"select * from lines where double in ({a}, {b}, {c}) order by id",
                "select id from lines where match(by_words, 'pen') order by id",
            ):
                self.every_plan(query)
        self.assertLess(failed, 150)


class DescriptionTests(SqlTestCase):
    def test_description(self):
        self.shop()
        found = self.described(
            "select id, name n, born, count(*), id + 1, born is null "
            "from users group by id, name, born"
        )
        self.assertEqual(
            [column[0] for column in found],
            ["id", "n", "born", "count", "users.id + 1", "users.born is null"],
        )
        self.assertEqual(found[0][1], dbapi.NUMBER)
        self.assertEqual(found[1][1], dbapi.STRING)
        self.assertEqual(found[2][1], dbapi.DATETIME)
        self.assertNotEqual(found[0][1], dbapi.STRING)


if __name__ == "__main__":
    unittest.main()
