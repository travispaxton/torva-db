import random
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest import mock

from torva_db import AddColumn, Column, Database, DropColumn, ForeignKey, RenameColumn
from torva_db.errors import (
    DatabaseError,
    DuplicateKey,
    ForeignKeyViolation,
    OutcomeUnknown,
    TableNotFound,
)

from .disk import faked, unsynced
from .engine import failing, settings

ACCOUNT = [Column("id", "uint32"), Column("balance", "int64")]
NUMBERED = [Column("id", "string", auto=True, mask="N-#"), Column("v", "int64", True)]


class Stop(Exception):
    pass


class TransactionTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "db"
        self.db = Database.create(self.path)
        self.addCleanup(lambda: self.db.close())
        self.accounts = self.db.create_table("a", ACCOUNT, ["id"])
        self.accounts.insert({"id": i, "balance": 100} for i in range(3))

    def open(self, **options):
        db = Database.open(self.path, **options)
        self.addCleanup(db.close)
        return db

    def balances(self, db=None):
        return [r["balance"] for r in (db or self.db).table("a").scan()]

    def test_commit(self):
        other, size = self.open(), self.db._engine.inspect().log_path.stat().st_size
        with self.db.transaction():
            self.accounts.update((0,), {"balance": 50})
            self.accounts.update((1,), {"balance": 150})
            self.assertEqual(self.balances(), [50, 150, 100])
            self.accounts.delete([(2,)])
            self.accounts.insert([{"id": 2, "balance": 7}])
            self.assertEqual(self.db._engine.inspect().log_path.stat().st_size, size)
        for db in (self.db, other, self.open()):
            self.assertEqual(self.balances(db), [50, 150, 7])

    def test_rollback(self):
        size = self.db._engine.inspect().log_path.stat().st_size
        with self.assertRaises(Stop), self.db.transaction():
            self.accounts.update((0,), {"balance": 0})
            self.accounts.insert([{"id": 9, "balance": 9}])
            self.accounts.delete([(1,)])
            raise Stop
        self.assertEqual(self.db._engine.inspect().log_path.stat().st_size, size)
        for db in (self.db, self.open()):
            self.assertEqual(self.balances(db), [100, 100, 100])
        self.accounts.update((0,), {"balance": 1})
        self.assertEqual(self.balances(self.open()), [1, 100, 100])

    def test_reading_writes_nothing(self):
        with faked(pwrite=mock.Mock(side_effect=AssertionError)):
            with self.db.transaction():
                pass
            with self.db.transaction():
                self.assertEqual(self.balances(), [100] * 3)

    def test_a_failed_call_can_be_handled_inside(self):
        with self.db.transaction():
            self.accounts.insert([{"id": 5, "balance": 5}])
            with self.assertRaises(DuplicateKey):
                self.accounts.insert([{"id": 6, "balance": 6}, {"id": 5, "balance": 5}])
            self.accounts.insert([{"id": 7, "balance": 7}])
        self.assertEqual(self.balances(self.open()), [100, 100, 100, 5, 7])

    def test_unfinished_commit_is_all_or_nothing(self):
        self.db.create_table("n", NUMBERED, ["id"])
        size = self.db._engine.inspect().log_path.stat().st_size
        with self.db.transaction():
            self.accounts.update((0,), {"balance": 50})
            self.db.table("n").insert([{"v": 1}])
            self.db.create_table("b", ACCOUNT, ["id"]).insert([{"id": 1, "balance": 2}])
            self.accounts.update((1,), {"balance": 150})
        log = self.db._engine.inspect().log_path
        self.db.close()
        complete = log.read_bytes()
        for end in range(size, len(complete) + 1):
            log.write_bytes(complete[:end])
            with Database.open(self.path) as db:
                done = end == len(complete)
                expected = [50, 150, 100] if done else [100] * 3
                self.assertEqual(self.balances(db), expected)
                self.assertEqual(db.tables(), ["a", "b", "n"] if done else ["a", "n"])
                self.assertEqual(len(list(db.table("n").scan())), int(done))

    def test_schema_changes(self):
        def change():
            t = self.db.create_table("t", NUMBERED, ["id"])
            t.insert([{"v": 3}, {"v": 1}])
            self.db.create_index("t", "by_v", ["v"], unique=True)
            t.insert([{"v": 2}])
            self.db.alter_table("t", RenameColumn("v", "w"), AddColumn(NUMBERED[1]))
            t.update(("N-1",), {"v": 8})
            self.db.alter_table("a", AddColumn(Column("n", "int8", default=4)))
            self.db.create_index("a", "by_balance", ["balance"])
            self.db.create_schema("s")
            self.db.rename_table("t", "u")
            self.db.create_table("gone", ACCOUNT, ["id"]).insert(
                [{"id": 1, "balance": 1}]
            )
            self.db.drop_table("gone")

        for flushed in (False, True):
            with self.subTest(flushed=flushed):
                if flushed:
                    self.db.flush()
                before = self.db._engine.inspect().catalog
                with self.assertRaises(Stop), self.db.transaction():
                    change()
                    raise Stop
                self.assertEqual(self.db.tables(), ["a"])
                self.assertEqual(self.db.schemas(), ["catalog", "public"])
                self.assertEqual(
                    self.db._engine.inspect().catalog.tables, before.tables
                )
                self.assertGreater(
                    self.db._engine.inspect().catalog.next_id, before.next_id
                )
        with self.db.transaction():
            change()
        for db in (self.db, self.open()):
            self.assertEqual(db.tables(), ["a", "u"])
            rows = list(db.table("u").scan(index="by_v"))
            self.assertEqual([r["w"] for r in rows], [1, 2, 3])
            self.assertEqual(rows[2], {"id": "N-1", "w": 3, "v": 8})
            self.assertEqual({r["n"] for r in db.table("a").scan()}, {4})
            self.assertEqual(
                db._engine.inspect().saved_catalog(), db._engine.inspect().catalog
            )

    def test_dropping_flushed_tables(self):
        self.db.flush()
        with self.assertRaises(Stop), self.db.transaction():
            self.db.drop_table("a")
            raise Stop
        self.assertEqual(self.balances(), [100] * 3)
        with self.db.transaction():
            self.db.drop_table("a")
            self.db.create_table("a", ACCOUNT, ["id"])
            self.db.table("a").insert([{"id": 1, "balance": 5}])
        for db in (self.db, self.open()):
            self.assertEqual(self.balances(db), [5])
        with self.assertRaises(TableNotFound):
            self.accounts.scan()

    def test_tables_that_were_rolled_back_do_not_come_back(self):
        with self.assertRaises(Stop), self.db.transaction():
            lost = self.db.create_table("lost", ACCOUNT, ["id"])
            raise Stop
        self.db.create_table("new", ACCOUNT, ["id"])
        with self.assertRaises(TableNotFound):
            lost.insert([{"id": 1, "balance": 1}])

    def test_sequences_do_not_roll_back(self):
        table = self.db.create_table("n", NUMBERED, ["id"])
        with self.assertRaises(Stop), self.db.transaction():
            self.assertEqual(table.insert([{}, {}]), [("N-1",), ("N-2",)])
            raise Stop
        self.assertEqual(self.open().table("n").insert([{}]), [("N-3",)])
        with self.assertRaises(Stop), self.db.transaction():
            table.insert([{"id": "N-50"}])
            raise Stop
        self.assertEqual(table.insert([{}]), [("N-4",)])
        with self.db.transaction():
            with self.assertRaises(DuplicateKey):
                table.insert([{}, {"id": "N-1"}, {"id": "N-1"}])
            self.assertEqual(table.insert([{}]), [("N-6",)])
        with self.assertRaises(Stop), self.db.transaction():
            table.insert([{}])
            self.db.drop_table("n")
            raise Stop
        self.assertEqual(self.open().table("n").insert([{}]), [("N-8",)])

    def test_constraints_are_checked_by_each_call(self):
        self.db.create_table(
            "c",
            [Column("id", "uint32"), Column("a", "uint32")],
            ["id"],
            [ForeignKey("a_fkey", ("a",), "a", ("id",))],
        )
        children = self.db.table("c")
        with self.db.transaction():
            self.accounts.insert([{"id": 9, "balance": 0}])
            children.insert([{"id": 1, "a": 9}])
            with self.assertRaises(ForeignKeyViolation):
                self.accounts.delete([(9,)])
            with self.assertRaises(ForeignKeyViolation):
                children.insert([{"id": 2, "a": 10}])
        self.assertEqual(list(self.open().table("c").scan()), [{"id": 1, "a": 9}])

    def test_scans_inside_a_transaction(self):
        with self.db.transaction():
            for row in self.accounts.scan():
                self.accounts.update((row["id"],), {"balance": row["balance"] + 1})
                self.accounts.upsert([{"id": row["id"] + 10, "balance": 0}])
        self.assertEqual(self.balances(self.open()), [101] * 3 + [0] * 3)

    def test_not_allowed_inside(self):
        other = self.open()
        with self.db.transaction():
            self.accounts.update((0,), {"balance": 1})
            for use in (
                self.db.flush,
                self.db.close,
                other.tables,
                lambda: Database.open(self.path),
                lambda: self.db.transaction().__enter__(),
                lambda: other.transaction().__enter__(),
            ):
                with self.assertRaises(DatabaseError):
                    use()
        self.assertEqual(self.balances(other), [1, 100, 100])

    def test_a_failed_save_applies_nothing(self):
        self.db.flush()
        for schema_change in (False, True):
            with self.subTest(schema_change=schema_change):
                target = "sync" if schema_change else "pwrite"
                with (
                    faked(**{target: mock.Mock(side_effect=OSError)}),
                    self.assertRaises((OSError, OutcomeUnknown)),
                    self.db.transaction(),
                ):
                    self.accounts.update((0,), {"balance": 1})
                    if schema_change:
                        self.db.create_index("a", "x", ["balance"])
                if not schema_change:
                    with self.assertRaises(DatabaseError):
                        self.accounts.update((0,), {"balance": 2})
                self.assertEqual(self.balances(), [100] * 3)
                self.db.close()
                self.db = self.open()
                self.accounts = self.db.table("a")
                self.assertEqual(self.balances(), [100] * 3)
                self.assertEqual(self.accounts.indexes, ())

    def test_an_interrupted_transaction_cannot_continue(self):
        with (
            self.assertRaisesRegex(DatabaseError, "interrupted"),
            self.db.transaction(),
        ):
            self.accounts.update((0,), {"balance": 1})
            with (
                failing("put", KeyboardInterrupt()),
                self.assertRaises(KeyboardInterrupt),
            ):
                self.accounts.update((1,), {"balance": 1})
            with self.assertRaisesRegex(DatabaseError, "interrupted"):
                self.accounts.scan()
        self.assertEqual(self.balances(), [100] * 3)
        self.accounts.update((0,), {"balance": 5})
        self.assertEqual(self.balances(self.open()), [5, 100, 100])

    def test_a_full_log_is_flushed_before_the_transaction(self):
        for flush_bytes in (0, 1):
            with self.subTest(flush_bytes=flush_bytes):
                self.db.close()
                self.db = self.open(flush_bytes=flush_bytes)
                self.accounts = self.db.table("a")
                start = self.balances()
                for stop in (False, True, False):
                    before = self.balances()
                    try:
                        with self.db.transaction():
                            self.accounts.update((0,), {"balance": before[0] + 1})
                            self.accounts.update((1,), {"balance": before[1] - 1})
                            if stop:
                                raise Stop
                    except Stop:
                        self.assertEqual(self.balances(self.open()), before)
                expected = [start[0] + 2, start[1] - 2, 100]
                self.assertEqual(self.balances(self.open()), expected)

    def test_schema_changes_are_always_synced(self):
        db = self.open(sync=False)
        db.tables()
        with faked(sync=mock.Mock()) as disk:
            with db.transaction():
                db.table("a").update((0,), {"balance": 1})
            self.assertEqual(disk.sync.call_count, 0)
            with db.transaction():
                db.table("a").update((0,), {"balance": 2})
                db.create_table("t", ACCOUNT, ["id"])
            self.assertEqual(disk.sync.call_count, 1)

    def test_no_updates_are_lost(self):
        def work(worker):
            db = self.open(sync=False, flush_bytes=3000) if worker % 2 else self.db
            rng = random.Random(worker)
            for _ in range(60):
                a, b = rng.sample(range(3), 2)
                amount = rng.randrange(50)
                with db.transaction():
                    accounts = db.table("a")
                    source, target = accounts.get((a,)), accounts.get((b,))
                    assert source is not None and target is not None
                    accounts.update((a,), {"balance": source["balance"] - amount})
                    accounts.update((b,), {"balance": target["balance"] + amount})
                self.assertEqual(sum(self.balances(db)), 300)
                with db.transaction():
                    row = db.table("count").get((0,))
                    assert row is not None
                    db.table("count").update((0,), {"balance": row["balance"] + 1})

        self.db.create_table("count", ACCOUNT, ["id"]).insert([{"id": 0, "balance": 0}])
        with unsynced(), ThreadPoolExecutor(6) as pool:
            list(pool.map(work, range(6)))
        self.assertEqual(
            list(self.db.table("count").scan()), [{"id": 0, "balance": 360}]
        )

    def test_others_wait_for_the_transaction(self):
        seen, started = [], threading.Event()
        other = self.open()

        def read(db):
            started.set()
            seen.append(self.balances(db))

        for db in (self.db, other):
            with self.subTest(shared=db is self.db):
                started.clear()
                thread = threading.Thread(target=read, args=(db,))
                with self.db.transaction():
                    self.accounts.update((0,), {"balance": 1})
                    thread.start()
                    started.wait(20)
                    thread.join(0.2)
                    self.assertTrue(thread.is_alive())
                    self.accounts.update((0,), {"balance": 2})
                thread.join(20)
                self.assertEqual(seen.pop(), [2, 100, 100])

    def test_savepoints(self):
        with self.db.transaction():
            self.accounts.update((0,), {"balance": 1})
            with self.assertRaises(Stop), self.db.savepoint():
                self.accounts.update((0,), {"balance": 2})
                self.accounts.delete([(1,)])
                with self.db.savepoint():
                    self.accounts.insert([{"id": 9, "balance": 9}])
                self.assertEqual(self.balances(), [2, 100, 9])
                raise Stop
            self.assertEqual(self.balances(), [1, 100, 100])
            with self.db.savepoint():
                self.accounts.update((1,), {"balance": 3})
                with self.assertRaises(Stop), self.db.savepoint():
                    self.accounts.update((1,), {"balance": 4})
                    raise Stop
            self.assertEqual(self.balances(), [1, 3, 100])
        for db in (self.db, self.open()):
            self.assertEqual(self.balances(db), [1, 3, 100])

    def test_a_savepoint_does_not_outlive_a_rollback(self):
        with self.assertRaises(Stop), self.db.transaction():
            with self.db.savepoint():
                self.accounts.delete([(1,)])
            raise Stop
        self.assertEqual(self.balances(), [100] * 3)

    def test_savepoints_need_a_transaction(self):
        needed = self.assertRaisesRegex(DatabaseError, "needs a transaction")
        with needed, self.db.savepoint():
            self.fail()
        started = threading.Event()

        def save():
            started.set()
            with needed, self.db.savepoint():
                self.fail()
            return True

        with ThreadPoolExecutor(1) as pool:
            with self.db.transaction():
                found = pool.submit(save)
                started.wait(20)
                self.accounts.update((0,), {"balance": 1})
            self.assertTrue(found.result(20))
        self.assertEqual(self.balances(), [1, 100, 100])

    def test_savepoints_and_schema_changes(self):
        with self.db.transaction():
            made = self.db.create_table("made", NUMBERED, ["id"])
            made.insert([{"v": 1}])
            with self.assertRaises(Stop), self.db.savepoint():
                lost = self.db.create_table("lost", ACCOUNT, ["id"])
                self.db.drop_table("a")
                self.db.create_index("made", "by_v", ["v"])
                self.db.alter_table("made", AddColumn(Column("w", "int8", True)))
                raise Stop
            self.assertEqual(self.db.tables(), ["a", "made"])
            self.assertEqual(list(made.scan()), [{"id": "N-1", "v": 1}])
            self.assertEqual(made.indexes, ())
            self.db.create_table("found", ACCOUNT, ["id"])
            with self.assertRaises(TableNotFound):
                lost.insert([{"id": 1, "balance": 1}])
        for db in (self.db, self.open()):
            self.assertEqual(db.tables(), ["a", "found", "made"])
            self.assertEqual(self.balances(db), [100] * 3)
            self.assertEqual(list(db.table("made").scan()), [{"id": "N-1", "v": 1}])

    def test_sequences_do_not_go_back_to_a_savepoint(self):
        table = self.db.create_table("n", NUMBERED, ["id"])
        with self.db.transaction():
            table.insert([{}])
            for _ in range(2):
                with self.assertRaises(Stop), self.db.savepoint():
                    table.insert([{}, {}])
                    raise Stop
            self.assertEqual(table.insert([{}]), [("N-6",)])
            with self.assertRaises(Stop), self.db.savepoint():
                table.insert([{}])
                raise Stop
        self.assertEqual(self.open().table("n").insert([{}]), [("N-8",)])
        self.assertEqual([r["id"] for r in table.scan()], ["N-1", "N-6", "N-8"])

    def test_a_savepoint_when_the_log_is_full(self):
        db = self.open(flush_bytes=1)
        with db.transaction():
            with self.assertRaises(Stop), db.savepoint():
                db.table("a").delete([(0,)])
                raise Stop
            self.assertEqual(self.balances(db), [100] * 3)
            db.table("a").update((2,), {"balance": 5})
        for each in (self.db, self.open()):
            self.assertEqual(self.balances(each), [100, 100, 5])

    def test_scans_are_not_changed_by_a_savepoint(self):
        with self.db.transaction():
            self.accounts.update((0,), {"balance": 1})
            with self.assertRaises(Stop), self.db.savepoint():
                self.accounts.update((1,), {"balance": 2})
                rows = self.accounts.scan()
                raise Stop
            self.assertEqual([r["balance"] for r in rows], [1, 2, 100])

    def test_an_interrupted_savepoint_cannot_continue(self):
        root, away = self.path / "root.json", self.path / "away.json"
        broken = ""

        def probe(step, *_):
            if step == broken:
                raise OSError

        for step in ("load", "put"):
            interrupted = self.assertRaisesRegex(DatabaseError, "interrupted")
            with (
                self.subTest(step),
                settings(probe=probe),
                interrupted,
                self.db.transaction(),
            ):
                self.accounts.update((0,), {"balance": 1})
                with self.assertRaises(OSError), self.db.savepoint():
                    self.accounts.update((1,), {"balance": 2})
                    broken = step
                    if step == "load":
                        root.rename(away)
                    raise Stop
                broken = ""
                if step == "load":
                    away.rename(root)
                with self.assertRaisesRegex(DatabaseError, "interrupted"):
                    self.balances()
            self.assertEqual(self.balances(), [100] * 3)
            self.assertEqual(self.balances(self.open()), [100] * 3)

    def test_schema_changes_before_a_savepoint_are_synced(self):
        db = self.open(sync=False)
        with faked(sync=mock.Mock()) as disk, db.transaction():
            db.create_table("made", ACCOUNT, ["id"])
            with self.assertRaises(Stop), db.savepoint():
                db.table("made").insert([{"id": 1, "balance": 1}])
                raise Stop
            disk.sync.reset_mock()
        disk.sync.assert_called()

    def test_random_savepoints_match_single_calls(self):
        rng = random.Random(11)
        with (
            unsynced(),
            settings(max_segments=2),
            Database.create(self.path.with_name("model")) as model,
        ):
            handles = [self.open(flush_bytes=n) for n in (1500, 1 << 20)]
            for db in (model, self.db):
                self.family(db)

            def nested(db, depth):
                kept = []
                for _ in range(rng.randrange(1, 5)):
                    if depth < 3 and rng.random() < 0.4:
                        try:
                            with db.savepoint():
                                inner = nested(db, depth + 1)
                                if rng.random() < 0.5:
                                    raise Stop
                            kept += inner
                        except Stop:
                            pass
                    else:
                        call = self.call(rng)
                        kept.append((call, self.result(call, db)))
                return kept

            for step in range(250):
                db = rng.choice(handles)
                with db.transaction():
                    kept = nested(db, 0)
                    inside = self.state(db)
                for call, found in kept:
                    self.assertEqual(self.result(call, model), found)
                self.assertEqual(inside, self.state(model))
                if step % 23 == 0:
                    db.flush()
                self.assertEqual(self.state(rng.choice(handles)), inside)
            self.assertEqual(self.state(self.open()), self.state(model))

    def family(self, db):
        db.create_table("p", ACCOUNT, ["id"])
        db.create_table(
            "c",
            [Column("id", "uint32"), Column("p", "uint32", True)],
            ["id"],
            [ForeignKey("p_fkey", ("p",), "p", ("id",), "cascade")],
        )

    def test_random_transactions_match_single_calls(self):
        rng = random.Random(9)
        with (
            unsynced(),
            settings(max_segments=2),
            Database.create(self.path.with_name("model")) as model,
        ):
            handles = [self.open(flush_bytes=n) for n in (1500, 1 << 20)]
            for db in (model, self.db):
                self.family(db)
            for step in range(350):
                calls = [self.call(rng) for _ in range(rng.randrange(1, 7))]
                stop = rng.random() < 0.4
                db, found = rng.choice(handles), []
                try:
                    with db.transaction():
                        for call in calls:
                            found.append(self.result(call, db))
                        if stop:
                            raise Stop
                except Stop:
                    pass
                else:
                    self.assertEqual(found, [self.result(c, model) for c in calls])
                if step % 23 == 0:
                    db.flush()
                self.assertEqual(self.state(rng.choice(handles)), self.state(model))
            self.assertEqual(self.state(self.open()), self.state(model))

    def call(self, rng):
        n, p, v = rng.randrange(30), rng.randrange(30), rng.randrange(5)
        flag = rng.random() < 0.5
        calls = [
            lambda db: db.table("p").upsert([{"id": p, "balance": v}]),
            lambda db: db.table("p").insert([{"id": p, "balance": v}]),
            lambda db: db.table("p").delete([(p,)]),
            lambda db: db.table("p").update((p,), {"id": n}),
            lambda db: db.table("c").insert([{"id": n, "p": p}]),
            lambda db: db.table("c").upsert([{"id": n, "p": None}]),
            lambda db: list(db.table("c").scan(index="p_fkey")),
            lambda db: list(db.table("p").scan()),
        ]
        changes = [
            lambda db: db.create_index("p", "x", ["balance"], unique=flag),
            lambda db: db.drop_index("p", "x"),
            lambda db: db.create_table("extra", ACCOUNT, ["id"]).insert(
                [{"id": n, "balance": v}]
            ),
            lambda db: db.drop_table("extra"),
            lambda db: db.alter_table("p", AddColumn(Column("e", "int8", default=v))),
            lambda db: db.alter_table("p", DropColumn("e")),
        ]
        return rng.choice(changes if rng.random() < 0.15 else calls)

    def result(self, call, db):
        try:
            found = call(db)
        except (DatabaseError, ValueError) as e:
            return type(e), str(e)
        return found

    def state(self, db):
        result = {}
        for name in db.tables():
            if name != "a":
                table = db.table(name)
                rows = list(table.scan())
                for index in table.indexes:
                    found = sorted(table.scan(index=index.name), key=lambda r: r["id"])
                    self.assertEqual(found, rows)
                result[name] = (table.indexes, rows)
        return result


if __name__ == "__main__":
    unittest.main()
