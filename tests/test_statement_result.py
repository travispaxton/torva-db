import random
import tempfile
import unittest
from pathlib import Path
from typing import Any

import torva_db
from torva_db import RowError, StatementResult
from torva_db.compiler import compile_source
from torva_db.dbapi import Error, IntegrityError, OperationalError, ProgrammingError

from .engine import failing, watched

ITEMS = """create table items (
    id int32 auto primary key,
    name string not null,
    n int8 not null default 0,
    up int32 constraint parent references items on delete cascade,
    constraint by_name unique (name)
)"""
INSERT = "insert into items (id, name, n) values (?, ?, ?)"
CHECK = """class Check(BeforeInsert[Item], BeforeUpdate[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            if item.name == "bad":
                item.add_error("bad name")
            if item.n < 0:
                item.add_error("below zero")

    def before_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            if change.new.n < 0:
                change.new.add_error("below zero")
"""
LATE = """class Late(AfterInsert[Item]):
    def after_insert(self, new: list[Item]) -> None:
        for item in new:
            if item.name == "late":
                item.add_error("too late")
"""
FIRST = """class First(AfterInsert[Item]):
    def after_insert(self, new: list[Item]) -> None:
        found = False
        for item in new:
            if not found:
                item.add_error("first")
            found = True
"""
STATEMENTS = """
insert into items values ({id}, {name}, {n}, {up}), ({id}, {name}, 0, {up})
insert into items (id, name) select id + {id}, name || {name} from items where id < 9
update items set n = {n}, up = {up} where id between {id} and 5
update items set id = {id} where id = {id}
update items set name = {name} where n = {n} or id = {id}
delete from items where id between {id} and {id}
""".strip().splitlines()


class StatementResultTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "db"
        self.connection = self.connect(self.path)
        self.connection.execute(ITEMS)
        self.connection.commit()

    def connect(self, path, **options):
        connection = torva_db.connect(path, sync=False, **options)
        self.addCleanup(connection.close)
        return connection

    def trigger(self, connection, source, *whens):
        wit = connection._database.table("items").trigger_wit()
        for when in whens:
            name = when.replace(" ", "_")
            connection.execute(
                f"create trigger {name} {when} on items as ?",
                (compile_source(source, wit).wasm,),
            )
        connection.commit()

    def triggers(self, connection):
        self.trigger(connection, CHECK, "before insert", "before update")
        self.trigger(connection, LATE, "after insert")

    def run_each(self, sql, given, connection=None):
        cursor = (connection or self.connection).executemany(
            sql, given, all_or_none=False
        )
        results = cursor.results
        assert results is not None
        for result in results:
            self.assertIsInstance(result, StatementResult)
            self.assertEqual(result.success, not result.errors)
            if result.errors:
                self.assertEqual(result.keys, ())
        self.assertEqual(cursor.rowcount, sum(len(r.keys) for r in results))
        return results

    def check(self, results, *expected):
        found = [
            list(r.keys) if r.success else " / ".join(e.message for e in r.errors)
            for r in results
        ]
        self.assertEqual(found, list(expected))

    def rows(self, sql="select id, name, n from items order by id", connection=None):
        return (connection or self.connection).execute(sql).fetchall()

    def test_inserts(self):
        self.triggers(self.connection)
        given = [
            (1, "a", 0),
            (2, "bad", -1),
            (3, None, 0),
            ("x", "c", 0),
            (4, "d", 999),
            (1, "e", 0),
            (5, "a", 0),
            (6, "late", 0),
            (7, "g", 1),
        ]
        with watched() as run:
            results = self.run_each(INSERT, iter(given))
        self.assertEqual([changes for _, _, changes in run], [6, 5, 4, 3, 3, 2, 2])
        self.assertEqual(results[1].errors[0], RowError("bad name", (2,)))
        self.assertIn("n is out of range for int8", results[4].errors[0].message)
        self.check(
            (*results[:4], *results[5:]),
            [(1,)],
            "bad name / below zero",
            "name cannot be null",
            "id requires int32, not string; CAST it (line 1, column 41)",
            "DuplicateKey: items: (1,)",
            "DuplicateKey: by_name: ('a',)",
            "too late",
            [(7,)],
        )
        self.assertEqual(self.rows(), [(1, "a", 0), (7, "g", 1)])

    def test_new_keys(self):
        results = self.run_each(
            "insert into items (name) values (?)", [("a",), (None,), ("b",)]
        )
        self.check(results, [(1,)], "name cannot be null", [(2,)])

    def test_updates_and_deletes(self):
        self.triggers(self.connection)
        self.connection.executemany(INSERT, [(i, f"n{i}", i) for i in range(1, 7)])
        self.check(
            self.run_each(
                "update items set n = 10 / ? where id between ? and ?",
                [(1, 1, 2), (0, 3, 3), (-1, 3, 4), (5, 9, 9), (2, "x", 4), (5, 2, 3)],
            ),
            [(1,), (2,)],
            "Division by zero: 10 / 0",
            "below zero / below zero",
            [],
            "Cannot compare integer with string; CAST one of them (line 1, column 38)",
            [(2,), (3,)],
        )
        self.assertEqual([n for _, _, n in self.rows()], [10, 2, 2, 4, 5, 6])
        self.check(
            self.run_each(
                "update items set id = ? where id = ?", [(20, 1), (2, 3), (30, 3)]
            ),
            [(20,)],
            "DuplicateKey: items: (2,)",
            [(30,)],
        )
        self.connection.execute(
            "insert into items (id, name, up) values (7, 'kid', 4), (8, 'kid2', 7)"
        )
        found = self.run_each(
            "delete from items where id >= ? and id < ?", [(4, 6), (9, 9), (20, 21)]
        )
        self.check(found, [(4,), (5,)], [], [(20,)])
        self.assertEqual([id for id, _, _ in self.rows()], [2, 6, 30])

    def test_a_set_with_several_rows_is_all_or_none(self):
        sql = "insert into items (id, name) values (?, ?), (?, 'z')"
        given = [(1, "a", 2), (3, "b", 4), (5, "c", 3)]
        self.connection.execute("insert into items (id, name) values (9, 'c')")
        results = self.run_each(sql.replace("'z'", "? || 'z'"), [(1, "a", 2, "a")])
        self.check(results, [(1,), (2,)])
        self.connection.execute("delete from items where id < 9")
        same = "DuplicateKey: by_name: ('{}',)"
        self.check(
            self.run_each(sql, given),
            [(1,), (2,)],
            same.format("z"),
            same.format("c"),
        )
        self.assertEqual([id for id, _, _ in self.rows()], [1, 2, 9])
        sql = "insert into items (id, name) select id + ?, name || ? from items"
        self.check(
            self.run_each(sql, [(10, "x"), (0, "y"), (100, "y")]),
            [(11,), (12,), (19,)],
            "DuplicateKey: items: (1,)",
            [(i + 100,) for i in (1, 2, 9, 11, 12, 19)],
        )

    def test_a_wrong_statement_fails_the_call(self):
        self.run_each(INSERT, [(1, "a", 0)])
        self.connection.commit()
        for sql, message in (
            ("insert into nope values (?)", "No such table"),
            ("insert into items (nope) values (?)", "No such column"),
            ("update items set n = 'x' where id = ?", "n requires int8"),
            ("delete from items where nope = ?", "No such column"),
            ("select ?", "requires an INSERT"),
            ("insert into items (name) values (?) returning id", "RETURNING"),
            ("delete from catalog.tables where name = ?", "ReadOnlyTable"),
        ):
            for begin in (False, True):
                with self.subTest(sql, begin=begin):
                    if begin:
                        self.connection.execute("update items set n = 1")
                    with self.assertRaisesRegex(ProgrammingError, message):
                        self.run_each(sql, [("x",), (1,)])
                    self.assertEqual(self.connection.in_transaction, begin)
                    self.assertEqual(self.rows(), [(1, "a", int(begin))])
                    self.connection.rollback()
        with self.assertRaisesRegex(ProgrammingError, "Expected 3 parameters"):
            self.run_each(INSERT, [(2, "b", 0), (3,)])
        self.assertEqual(self.rows(), [(1, "a", 0)])

    def test_a_wrong_parameter_of_a_text_search(self):
        self.connection.execute("create text index words on items (name)")
        self.run_each(INSERT, [(1, "red desk", 0), (2, "blue lamp", 0)])
        sql = "delete from items where match(words, ?)"
        message = "match requires the words as a string (line 1, column 25)"
        self.check(self.run_each(sql, [(5,), ("lamp",)]), message, [(2,)])
        self.check(self.run_each(sql, [(5,), (6,)]), message, message)
        results = self.run_each(sql, [("!",), (None,)])
        self.assertIn("(line 1, column 25)", results[0].errors[0].message)
        self.check(results[1:], [])
        self.assertEqual(self.rows(), [(1, "red desk", 0)])
        with self.assertRaisesRegex(ProgrammingError, "No such text index"):
            self.run_each("delete from items where match(nope, ?)", [(5,), (6,)])

    def test_a_used_up_sequence(self):
        self.connection.execute("create table s (id int8 auto primary key, n int8)")
        self.connection.execute("insert into s values (125, 0)")
        results = self.run_each("insert into s (n) values (?), (0)", [(1,), (2,)])
        self.check(results[:1], [(126,), (127,)])
        [error] = results[1].errors
        self.assertRegex(error.message, "^SequenceExhausted: ")

    def test_nothing_or_nothing_good(self):
        for sql in (INSERT, "update items set n = 1", "delete from items"):
            self.assertEqual(self.run_each(sql, []), ())
        results = self.run_each(INSERT, [("x", "a", 0), (None, "b", 0)])
        self.check(
            results,
            "id requires int32, not string; CAST it (line 1, column 41)",
            "id cannot be null",
        )
        sql = "insert into items (id) values (?)"
        self.check(self.run_each(sql, [(1,)]), "Missing values for items: name")
        self.assertEqual(self.rows(), [])

    def test_all_or_none_is_the_default(self):
        cursor = self.connection.cursor()
        cursor.executemany(INSERT, [(1, "a", 0)], all_or_none=False)
        self.assertIsNotNone(cursor.results)
        options: dict[str, Any]
        for options in ({}, {"all_or_none": True}):
            with self.assertRaises(IntegrityError):
                cursor.executemany(INSERT, [(2, "b", 0), (3, "b", 0)], **options)
            self.assertIsNone(cursor.results)
        cursor.executemany(INSERT, [(2, "b", 0)])
        self.assertEqual((cursor.results, cursor.rowcount), (None, 1))

    def test_transactions(self):
        rows = [(1, "a", 0), (1, "b", 0), (2, "c", 0)]
        self.run_each(INSERT, rows)
        self.assertTrue(self.connection.in_transaction)
        self.connection.rollback()
        self.assertEqual(self.rows(), [])
        self.connection.execute(INSERT, (5, "e", 0))
        self.connection.execute("savepoint s")
        self.run_each(INSERT, rows)
        self.connection.execute("rollback to s")
        self.run_each("update items set n = ?", [(1,), (999,)])
        self.connection.commit()
        self.assertEqual(self.rows(), [(5, "e", 1)])
        self.connection.close()
        connection = self.connect(self.path, autocommit=True)
        self.run_each(INSERT, rows, connection)
        self.assertFalse(connection.in_transaction)
        connection.close()
        rows = self.rows(connection=self.connect(self.path))
        self.assertEqual([id for id, _, _ in rows], [1, 2, 5])

    def test_too_many_retries_fail_the_call(self):
        self.trigger(self.connection, FIRST, "after insert")
        rows = [(i, f"n{i}", 0) for i in range(4)]
        for begin in (False, True):
            if begin:
                self.connection.execute("delete from items where id = 9")
            with self.assertRaisesRegex(OperationalError, "refused on attempt 3"):
                self.run_each(INSERT, rows)
            self.assertEqual(self.connection.in_transaction, begin)
            self.assertEqual(self.rows(), [])

    def test_a_broken_trigger(self):
        self.run_each(INSERT, [(1, "a", 0), (2, "b", 0)])
        source = """class Loop(BeforeUpdate[Item]):
    def before_update(self, changes: list[Change[Item]]) -> None:
        for change in changes:
            if change.new.n == 1:
                self.again()

    def again(self) -> None:
        self.again()
"""
        self.trigger(self.connection, source, "before update")
        sql = "update items set n = ? where id = ?"
        broken, fine = self.run_each(sql, [(1, 1), (2, 2)])
        self.assertRegex(broken.errors[0].message, "^TriggerFailed: items.before_upd")
        self.assertEqual(fine.keys, ((2,),))
        self.assertEqual(self.rows(), [(1, "a", 0), (2, "b", 2)])

    def test_failures_of_the_database_are_raised(self):
        self.run_each(INSERT, [(1, "a", 0)])
        with (
            failing("write", OSError("disk")),
            self.assertRaisesRegex(OperationalError, "disk"),
        ):
            self.run_each("update items set n = ?", [(1,), (2,)])
        self.assertEqual(self.rows(), [(1, "a", 0)])

    def attempt(self, seed):
        rng = random.Random(seed)
        paths = [self.path.parent / f"{name}{seed}" for name in ("each", "one")]
        each, one = [self.connect(path) for path in paths]
        for connection in (each, one):
            connection.execute(ITEMS)
            self.triggers(connection)
        names = ["bad", "late", None, *(f"n{i}" for i in range(9))]
        refused = saved = 0

        def given(sql):
            values = {
                "id": lambda: rng.choice([*range(9), "x"]),
                "name": lambda: rng.choice(names),
                "n": lambda: rng.choice([-1, 0, 1, 2, 999]),
                "up": lambda: rng.choice([None, None, *range(9)]),
            }
            order = [p.split("}")[0] for p in sql.split("{")[1:]]
            return tuple(values[name]() for name in order)

        for _ in range(8):
            template = rng.choice(STATEMENTS)
            sql = template.format(id="?", name="?", n="?", up="?")
            sets = [given(template) for _ in range(rng.randrange(1, 7))]
            results = self.run_each(sql, sets, each)
            for parameters, result in zip(sets, results, strict=True):
                one.execute("begin") if not one.in_transaction else None
                one.execute("savepoint s")
                try:
                    count = one.execute(sql, parameters).rowcount
                except Error as e:
                    self.assertFalse(result.success, (seed, sql, parameters, str(e)))
                    one.execute("rollback to s")
                    refused += 1
                else:
                    self.assertEqual(len(result.keys), count, (seed, sql, parameters))
                    saved += 1
            query = "select id, name, n, up from items order by id"
            self.assertEqual(self.rows(query, each), self.rows(query, one), seed)
            for connection in (each, one):
                connection.commit()
        each.close()
        one.close()
        return refused, saved

    def test_random_statements(self):
        found = [self.attempt(seed) for seed in range(25)]
        refused, saved = (sum(counts) for counts in zip(*found))
        self.assertGreater(refused, 100)
        self.assertGreater(saved, 100)


if __name__ == "__main__":
    unittest.main()
