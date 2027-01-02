import multiprocessing
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any

import torva_db
from torva_db import Access, Database, dbapi
from torva_db.dbapi import (
    Connection,
    DatabaseError,
    IntegrityError,
    InterfaceError,
    OperationalError,
    ProgrammingError,
)

from .disk import unsynced


def add_many(path, count):
    with torva_db.connect(path) as connection:
        for _ in range(count):
            connection.execute("update t set n = n + 1 where id = 1")
            connection.execute("insert into log (note) values ('x')")
            connection.commit()


class ConnectionTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.enterContext(unsynced())
        self.path = Path(directory.name) / "db"
        self.connection = self.connect()
        self.connection.execute("create table t (id int primary key, n int)")
        self.connection.execute("create table log (id int auto primary key, note text)")
        self.connection.execute("insert into t values (1, 0)")
        self.connection.commit()

    def connect(self, **options):
        connection = torva_db.connect(self.path, **options)
        self.addCleanup(connection.close)
        return connection

    def rows(self, sql="select id, n from t order by id", connection=None):
        return (connection or self.connection).execute(sql).fetchall()

    def test_module(self):
        self.assertEqual(dbapi.apilevel, "2.0")
        self.assertEqual(dbapi.threadsafety, 1)
        self.assertEqual(dbapi.paramstyle, "qmark")
        for name in ("Warning", "Error", "DataError", "NotSupportedError"):
            self.assertIs(getattr(dbapi.Connection, name), getattr(dbapi, name))
        self.assertTrue(issubclass(InterfaceError, dbapi.Error))
        self.assertFalse(hasattr(dbapi, "ROWID"))
        self.assertFalse(hasattr(self.connection.cursor(), "lastrowid"))

    def test_the_first_change_starts_a_transaction(self):
        self.rows()
        self.assertFalse(self.connection.in_transaction)
        self.connection.execute("insert into t values (2, 0)")
        self.assertTrue(self.connection.in_transaction)
        self.assertEqual(self.rows(), [(1, 0), (2, 0)])
        self.connection.rollback()
        self.assertFalse(self.connection.in_transaction)
        self.assertEqual(self.rows(), [(1, 0)])
        self.connection.execute("insert into t values (3, 0)")
        self.connection.commit()
        self.assertEqual(self.rows(connection=self.connect()), [(1, 0), (3, 0)])

    def test_a_failed_first_change_keeps_no_lock(self):
        for sql in (
            "insert into t values (1, 1)",
            "create table t (id int primary key)",
        ):
            with self.assertRaises(dbapi.Error):
                self.connection.execute(sql)
            self.assertFalse(self.connection.in_transaction)

    def test_a_failed_statement_leaves_the_transaction_open(self):
        self.connection.execute("insert into t values (2, 0)")
        with self.assertRaises(IntegrityError):
            self.connection.execute("insert into t values (3, 0), (1, 0)")
        self.assertTrue(self.connection.in_transaction)
        self.connection.execute("insert into t values (4, 0)")
        self.connection.commit()
        self.assertEqual(self.rows(), [(1, 0), (2, 0), (4, 0)])

    def test_a_failed_definition_leaves_nothing_in_the_transaction(self):
        self.connection.execute("insert into t values (2, 0)")
        for name, unique in (("u", "nope"), ("u", "a, a"), ("x" * 256, "a")):
            with self.assertRaises(ProgrammingError):
                self.connection.execute(
                    f"create table x (id int primary key, a int, constraint {name} unique ({unique}))"
                )
        self.connection.commit()
        with self.assertRaisesRegex(ProgrammingError, "No such table"):
            self.rows("select * from x")
        self.assertEqual(self.rows(), [(1, 0), (2, 0)])

    def test_definitions_roll_back(self):
        self.connection.execute(
            "create table x (id int primary key, a int constraint a_key unique)"
        )
        self.connection.execute("alter table t add column m int")
        self.connection.execute("insert into x values (1, 1)")
        self.connection.rollback()
        self.assertEqual(self.rows("select * from t"), [(1, 0)])
        with self.assertRaisesRegex(ProgrammingError, "No such table"):
            self.rows("select * from x")

    def test_executemany_in_a_transaction_is_all_or_none(self):
        run, many = self.connection.execute, self.connection.executemany
        insert = "insert into t values (?, 0)"
        run("insert into t values (10, 0)")
        self.connection.commit()
        for begin in (False, True):
            if begin:
                run("insert into t values (2, 0)")
                run("savepoint a")
                run("insert into t values (3, 0)")
            before = self.rows()
            for sql, rows in (
                (insert, [(8,), (9,), (1,)]),
                ("update t set n = 10 / ?", [(1,), (0,)]),
                ("delete from t where id = 10 / ?", [(10,), (0,)]),
            ):
                with self.assertRaises(DatabaseError):
                    many(sql, rows)
                self.assertEqual(self.connection.in_transaction, begin)
                self.assertEqual(self.rows(), before)
        self.assertEqual(many(insert, [(4,), (5,)]).rowcount, 2)
        run("rollback to a")
        self.assertEqual(many(insert, [(6,), (7,)]).rowcount, 2)
        self.connection.commit()
        self.assertEqual([id for id, _ in self.rows()], [1, 2, 6, 7, 10])

    def test_savepoints(self):
        run = self.connection.execute
        run("savepoint a")
        self.assertTrue(self.connection.in_transaction)
        run("insert into t values (2, 0)")
        run("SAVEPOINT b")
        run("insert into t values (3, 0)")
        run("savepoint a")
        run("insert into t values (4, 0)")
        run("rollback to a")
        self.assertEqual(self.rows(), [(1, 0), (2, 0), (3, 0)])
        run("insert into t values (5, 0)")
        run("rollback transaction to savepoint a")
        self.assertEqual(self.rows(), [(1, 0), (2, 0), (3, 0)])
        run("release a")
        run("rollback to savepoint a")
        self.assertEqual(self.rows(), [(1, 0)])
        for sql in ("rollback to b", "release b", "release savepoint A"):
            with self.assertRaisesRegex(ProgrammingError, "No such savepoint: [bA]"):
                run(sql)
        run("insert into t values (6, 0)")
        run("savepoint c")
        run("release savepoint a")
        with self.assertRaisesRegex(ProgrammingError, "No such savepoint: c"):
            run("rollback to c")
        self.connection.commit()
        self.assertEqual(self.rows(), [(1, 0), (6, 0)])

    def test_savepoints_end_with_the_transaction(self):
        for end in ("commit", "rollback"):
            self.connection.execute("savepoint a")
            self.connection.execute(end)
            self.assertFalse(self.connection.in_transaction)
            with self.assertRaisesRegex(ProgrammingError, "No such savepoint: a"):
                self.connection.execute("rollback to a")
            self.assertFalse(self.connection.in_transaction)
        connection = self.connect(autocommit=True)
        with self.assertRaisesRegex(ProgrammingError, "use BEGIN"):
            connection.execute("savepoint a")
        connection.execute("begin")
        connection.execute("create table x (id int primary key)")
        connection.execute("savepoint a")
        connection.execute("drop table t")
        connection.execute("rollback to a")
        connection.execute("commit")
        self.assertEqual(self.rows(), [(1, 0)])
        self.assertEqual(self.rows("select * from x"), [])

    def test_autocommit_joins_a_transaction(self):
        with Database.open(self.path, full_access=True) as db:
            user = db.create_user("ada")
            db.set_access("t", Access(permissions={"view": "true", "create": "true"}))
            own = Connection(db.as_user(user), autocommit=True)
            with self.assertRaises(KeyError), db.transaction():
                db.table("t").insert([{"id": 5, "n": 5}])
                own.execute("insert into t values (6, 6)")
                found = own.execute("select id from t order by id").fetchall()
                self.assertEqual(found, [(1,), (5,), (6,)])
                with self.assertRaises(IntegrityError):
                    own.execute("insert into t values (6, 7)")
                self.assertFalse(own.in_transaction)
                with self.assertRaisesRegex(OperationalError, "another transaction"):
                    own.execute("begin")
                with self.assertRaisesRegex(OperationalError, "another transaction"):
                    Connection(db).execute("select id from t")
                raise KeyError
            self.assertEqual(own.execute("select id from t").fetchall(), [(1,)])
            own.execute("insert into t values (7, 7)")
            found = Connection(db).execute("select id from t").fetchall()
            self.assertEqual(found, [(1,), (7,)])

    def test_transaction_statements(self):
        connection = self.connect(autocommit=True)
        connection.execute("insert into t values (2, 0)")
        self.assertFalse(connection.in_transaction)
        connection.execute("begin")
        connection.execute("delete from t")
        with self.assertRaises(ProgrammingError):
            connection.execute("BEGIN")
        connection.execute("rollback")
        self.assertEqual(self.rows(), [(1, 0), (2, 0)])
        connection.execute("begin transaction")
        connection.execute("delete from t where id = 2")
        connection.execute("commit")
        self.assertEqual(self.rows(), [(1, 0)])
        connection.commit()
        connection.rollback()

    def test_closing_rolls_back(self):
        self.connection.execute("delete from t")
        self.connection.close()
        self.connection.close()
        self.assertEqual(self.rows(connection=self.connect()), [(1, 0)])
        with self.assertRaisesRegex(ProgrammingError, "closed"):
            self.connection.execute("select 1")

    def test_with_blocks(self):
        with torva_db.connect(self.path) as connection:
            connection.execute("insert into t values (2, 0)")
        with self.assertRaises(KeyError), torva_db.connect(self.path) as connection:
            connection.execute("insert into t values (3, 0)")
            raise KeyError
        self.assertEqual(self.rows(), [(1, 0), (2, 0)])

    def test_a_second_connection_in_the_same_thread(self):
        other = self.connect()
        self.connection.execute("insert into t values (2, 0)")
        with self.assertRaisesRegex(OperationalError, "another handle"):
            self.rows(connection=other)
        self.connection.commit()
        self.assertEqual(self.rows(connection=other), [(1, 0), (2, 0)])

    def test_a_connection_belongs_to_one_thread(self):
        errors = []

        def use():
            for call in (self.connection.commit, self.connection.cursor):
                try:
                    call()
                except ProgrammingError as e:
                    errors.append(str(e))

        thread = threading.Thread(target=use)
        thread.start()
        thread.join()
        self.assertEqual(len(errors), 2)

    def test_threads_and_processes_take_turns(self):
        context = multiprocessing.get_context("spawn")
        workers = [
            *(
                threading.Thread(target=add_many, args=(self.path, 20))
                for _ in range(3)
            ),
            *(context.Process(target=add_many, args=(self.path, 20)) for _ in range(2)),
        ]
        for worker in workers:
            worker.start()
        for worker in workers:
            worker.join()
        self.assertEqual(self.rows(), [(1, 100)])
        found = self.rows("select count(*), count(distinct id), max(id) from log")
        self.assertEqual(found, [(100, 100, 100)])

    def test_cursor(self):
        cursor = self.connection.cursor()
        with self.assertRaises(ProgrammingError):
            cursor.fetchone()
        cursor.executemany("insert into t values (?, ?)", [(i, i) for i in range(2, 6)])
        self.assertEqual(cursor.rowcount, 4)
        self.assertIsNone(cursor.description)
        cursor.execute("select id from t order by id")
        self.assertEqual(cursor.rowcount, 5)
        self.assertEqual(cursor.fetchone(), (1,))
        self.assertEqual(cursor.fetchmany(), [(2,)])
        self.assertEqual(cursor.fetchmany(2), [(3,), (4,)])
        self.assertEqual(list(cursor), [(5,)])
        self.assertIsNone(cursor.fetchone())
        self.assertEqual(cursor.fetchall(), [])
        cursor.close()
        with self.assertRaisesRegex(ProgrammingError, "closed"):
            cursor.execute("select 1")

    def test_executemany_is_all_or_nothing(self):
        connection = self.connect(autocommit=True)
        with self.assertRaises(IntegrityError):
            connection.executemany("insert into t values (?, 0)", [(2,), (1,)])
        self.assertEqual(self.rows(), [(1, 0)])
        for sql in ("select ?", "insert into t values (?, 0) returning id"):
            with self.assertRaises(ProgrammingError):
                connection.executemany(sql, [(2,)])

    def test_parameters_must_be_a_sequence(self):
        cases: list[Any] = ["a", {"a": 1}, 1, {1}]
        for given in cases:
            with self.assertRaisesRegex(ProgrammingError, "tuple or a list"):
                self.connection.execute("select ?", given)

    def test_a_folder_with_other_files_is_refused(self):
        folder = self.path.parent / "other"
        folder.mkdir()
        (folder / "file").write_text("x")
        with self.assertRaisesRegex(OperationalError, "not empty"):
            torva_db.connect(folder)
        self.assertEqual((folder / "file").read_text(), "x")


if __name__ == "__main__":
    unittest.main()
