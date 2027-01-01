import multiprocessing
import os
import random
import shutil
import signal
import tempfile
import threading
import time
import unittest
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest import mock

from torva_db import (
    AddColumn,
    Column,
    Database,
    DropColumn,
    ForeignKey,
    KeyRange,
    RenameColumn,
)
from torva_db.errors import (
    CorruptionError,
    DatabaseClosed,
    DatabaseError,
    DatabaseExists,
    DatabaseNotFound,
    DuplicateKey,
    ForeignKeyViolation,
    TableNotFound,
)

from .disk import faked, unsynced
from .engine import failing, settings

SPAWN = multiprocessing.get_context("spawn")
ROWS = [Column("id", "string", auto=True, mask="N-###"), Column("w", "uint32")]


def insert_rows(path, worker, count, results):
    with Database.open(path, sync=False, flush_bytes=3000) as db:
        table = db.table("t")
        results.put([table.insert([{"w": worker}])[0][0] for _ in range(count)])


def insert_until_killed(path, worker, pipe):
    with Database.open(path, flush_bytes=2000) as db:
        table = db.table("t")
        while True:
            pipe.send(table.insert([{"w": worker}, {"w": worker}]))


def create_database(path, ready, results):
    ready.wait()
    try:
        Database.create(path).close()
        results.put("created")
    except DatabaseExists:
        results.put("exists")


def actions(n, w):
    key = f"N-{n:03}"
    return [
        lambda db: db.table("a").insert([{"w": w}, {"w": w}]),
        lambda db: db.table("a").upsert([{"id": key, "w": w}]),
        lambda db: db.table("a").update((key,), {"w": w}),
        lambda db: db.table("a").delete([(key,)]),
        lambda db: db.table("b").insert([{"a": key}, {"a": None}]),
        lambda db: db.table("b").delete([(n,)]),
        lambda db: list(db.table("a").scan(KeyRange((key,)))),
        lambda db: list(db.table("b").scan(index="a_fkey")),
    ]


class ConcurrencyTestCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "db"
        self.db = Database.create(self.path)
        self.addCleanup(self.db.close)

    def open(self, **options):
        db = Database.open(self.path, **options)
        self.addCleanup(db.close)
        return db

    def check_rows(self, db, keys):
        rows = [row["id"] for row in db.table("t").scan()]
        self.assertEqual(rows, [f"N-{i:03}" for i in range(1, len(rows) + 1)])
        self.assertEqual(sorted(rows), sorted(keys))
        found = [row["id"] for row in db.table("t").scan(index="by_w")]
        self.assertEqual(sorted(found), sorted(keys))


class HandleTests(ConcurrencyTestCase):
    def test_changes_are_seen_by_other_handles(self):
        a, b = self.db, self.open()
        a.create_table("t", ROWS, ["id"])
        table = b.table("t")
        self.assertEqual(table.insert([{"w": 1}]), [("N-001",)])
        self.assertEqual(a.table("t").insert([{"w": 2}]), [("N-002",)])
        self.assertEqual(len(list(table.scan())), 2)
        a.create_index("t", "by_w", ["w"])
        self.assertEqual([r["w"] for r in table.scan(index="by_w")], [1, 2])
        a.flush()
        self.assertEqual(table.insert([{"w": 3}]), [("N-003",)])
        b.alter_table("t", RenameColumn("w", "x"), AddColumn(Column("y", "int8", True)))
        self.assertEqual(
            a.table("t").get(("N-003",)), {"id": "N-003", "x": 3, "y": None}
        )
        a.create_schema("sales")
        self.assertEqual(b.schemas(), ["catalog", "public", "sales"])
        b.rename_table("t", "u")
        self.assertEqual(a.tables(), ["u"])
        a.drop_table("u")
        with self.assertRaises(TableNotFound):
            table.insert([{"x": 1}])
        b.create_table("t", ROWS, ["id"])
        with self.assertRaises(TableNotFound):
            table.scan()
        self.assertEqual(a.table("t").insert([{"w": 1}]), [("N-001",)])

    def test_scans_are_snapshots(self):
        a, b = self.db, self.open()
        table = a.create_table("t", [*ROWS, Column("s", "string")], ["id"])
        a.create_index("t", "by_w", ["w"])
        a.create_text_index("t", "words", ["s"])
        for flushed in (False, True):
            with self.subTest(flushed=flushed):
                table.insert({"w": i, "s": f"word {i}"} for i in range(50))
                if flushed:
                    a.flush()
                expected = list(table.scan())
                scans = [
                    table.scan(),
                    table.scan(index="by_w"),
                    table.search("words", "word"),
                ]
                started = [[next(scan)] for scan in scans]
                other = b.table("t")
                keys = [(row["id"],) for row in expected]
                other.upsert({**row, "s": "changed"} for row in expected[::2])
                a.tables()
                other.delete(keys)
                a.tables()
                b.flush()
                a.tables()
                b.flush()
                for rows, scan in zip(started, scans):
                    rows += scan
                    self.assertEqual(sorted(rows, key=lambda r: r["id"]), expected)
                self.assertEqual(list(table.scan()), [])
        table.insert([{"w": 1, "s": "a"}])
        scan = table.scan()
        b.drop_table("t")
        b.flush()
        a.close()
        self.assertEqual(len(list(scan)), 1)

    def test_an_unfinished_write_of_a_dead_process_is_removed(self):
        a, b = self.db, self.open()
        a.create_table("t", ROWS, ["id"]).insert([{"w": 1}])
        log = a._engine.inspect().log_path
        size = log.stat().st_size
        a.table("t").insert([{"w": 2}])
        frame = log.read_bytes()[size:]
        self.assertEqual(len(list(b.table("t").scan())), 2)
        for length in range(1, len(frame)):
            with log.open("ab") as f:
                f.write(frame[:length])
            for db in (b, a):
                count = len(list(db.table("t").scan()))
                db.table("t").insert([{"w": length}])
                self.assertEqual(len(list(db.table("t").scan())), count + 1)
        os.truncate(log, size)
        with self.assertRaises(CorruptionError):
            b.table("t").insert([{"w": 1}])

    def test_adopted_writes_are_synced(self):
        a = self.open(sync=False)
        a.create_table("t", ROWS, ["id"])
        b = self.open()
        a.table("t").insert([{"w": 1}])
        with faked(sync=mock.Mock()) as disk:
            list(b.table("t").scan())
            self.assertEqual(disk.sync.call_count, 1)
            list(b.table("t").scan())
            self.assertEqual(disk.sync.call_count, 1)

    def test_a_failed_handle_does_not_stop_the_others(self):
        a, b = self.db, self.open()
        a.create_table("t", ROWS, ["id"]).insert([{"w": 1}])
        with (
            faked(pwrite=mock.Mock(side_effect=OSError)),
            self.assertRaises(OSError),
        ):
            a.table("t").insert([{"w": 2}])
        self.assertEqual(b.table("t").insert([{"w": 3}]), [("N-002",)])
        self.assertEqual([r["w"] for r in a.table("t").scan()], [1, 3])
        with self.assertRaises(DatabaseError):
            a.table("t").insert([{"w": 4}])

    def test_an_interrupted_operation_reloads(self):
        table = self.db.create_table("t", ROWS, ["id"])
        with (
            failing("put", KeyboardInterrupt()),
            self.assertRaises(KeyboardInterrupt),
        ):
            table.insert([{"w": 1}])
        self.assertEqual(list(table.scan()), [])
        self.assertEqual(table.insert([{"w": 2}]), [("N-001",)])
        self.assertEqual(list(self.open().table("t").scan()), [{"id": "N-001", "w": 2}])

    def test_a_replaced_database_is_noticed(self):
        a = self.db
        a.create_table("t", ROWS, ["id"])
        table = a.table("t")
        shutil.rmtree(self.path)
        with self.assertRaises(DatabaseNotFound):
            table.insert([{"w": 1}])
        with Database.create(self.path) as b:
            b.create_table("t", ROWS, ["id"])
            for use in (table.scan, a.tables, lambda: table.insert([{"w": 1}])):
                with self.assertRaises(DatabaseNotFound):
                    use()
            self.assertEqual(list(b.table("t").scan()), [])

    def test_handles_match_a_single_database(self):
        rng = random.Random(3)
        with (
            unsynced(),
            settings(max_segments=2),
            Database.create(self.path.with_name("model")) as model,
        ):
            handles = [self.open(flush_bytes=n) for n in (2000, 9000, 1 << 20)]
            for db in (model, handles[0]):
                db.create_table("a", ROWS, ["id"])
                db.create_table(
                    "b",
                    [Column("id", "uint32", auto=True), Column("a", "string", True)],
                    ["id"],
                    [ForeignKey("a_fkey", ("a",), "a", ("id",), "cascade")],
                )
            for step in range(1200):
                n, w = rng.randrange(1, 60), rng.randrange(9)
                action = rng.choice(actions(n, w))
                if step % 40 == 39:
                    odd = step % 80 == 39
                    action = rng.choice(
                        [
                            lambda db: db.flush(),
                            (lambda db: db.create_index("a", "x", ["w"]))
                            if odd
                            else (lambda db: db.drop_index("a", "x")),
                            (
                                lambda db: db.alter_table(
                                    "b", AddColumn(Column("c", "int8", default=1))
                                )
                            )
                            if odd
                            else (lambda db: db.alter_table("b", DropColumn("c"))),
                        ]
                    )
                results = []
                for db in (model, rng.choice(handles)):
                    try:
                        results.append(action(db))
                    except (DatabaseError, ValueError) as e:
                        results.append((type(e), str(e)))
                self.assertEqual(*results)
            for db in handles:
                self.assertEqual(
                    db._engine.inspect().saved_catalog(), db._engine.inspect().catalog
                )
                self.assertEqual(
                    db._engine.inspect().catalog, model._engine.inspect().catalog
                )
                for name in ("a", "b"):
                    self.assertEqual(
                        list(db.table(name).scan()), list(model.table(name).scan())
                    )


class ThreadTests(ConcurrencyTestCase):
    def run_threads(self, work, count=6):
        with (
            unsynced(),
            ThreadPoolExecutor(count) as pool,
        ):
            return list(pool.map(work, range(count)))

    def test_inserts(self):
        for shared in (True, False):
            with self.subTest(shared=shared):
                self.db.create_table("t", ROWS, ["id"])
                self.db.create_index("t", "by_w", ["w"])
                handles = [
                    self.db if shared else self.open(flush_bytes=3000) for _ in range(6)
                ]

                def work(worker, handles=handles):
                    table = handles[worker].table("t")
                    return [table.insert([{"w": worker}])[0][0] for _ in range(60)]

                keys = [key for found in self.run_threads(work) for key in found]
                self.assertEqual(len(keys), 360)
                self.check_rows(self.open(), keys)
                self.db.drop_table("t")

    def test_constraints_hold(self):
        self.db.create_table("p", [Column("id", "uint8")], ["id"])
        self.db.create_table(
            "c",
            [Column("id", "uint32", auto=True), Column("p", "uint8")],
            ["id"],
            [ForeignKey("p_fkey", ("p",), "p", ("id",))],
        )
        self.db.create_table("u", ROWS, ["id"])
        self.db.create_index("u", "one", ["w"], unique=True)
        outcomes = Counter()

        def work(worker):
            rng = random.Random(worker)
            db = self.open(flush_bytes=4000) if worker % 2 else self.db
            for _ in range(80):
                p = rng.randrange(4)
                try:
                    match rng.randrange(5):
                        case 0:
                            db.table("p").upsert([{"id": p}])
                        case 1:
                            db.table("p").delete([(p,)])
                        case 2:
                            db.table("c").insert([{"p": p}])
                        case 3:
                            children = db.table("c").scan()
                            db.table("c").delete([(r["id"],) for r in children][:2])
                        case 4:
                            db.table("u").insert([{"w": rng.randrange(100)}])
                    outcomes["done"] += 1
                except (ForeignKeyViolation, DuplicateKey) as e:
                    outcomes[type(e).__name__] += 1

        self.run_threads(work)
        self.assertEqual(len(outcomes), 3)
        with self.open() as db:
            parents = {row["id"] for row in db.table("p").scan()}
            self.assertLessEqual({r["p"] for r in db.table("c").scan()}, parents)
            values = [row["w"] for row in db.table("u").scan()]
            self.assertEqual(len(values), len(set(values)))

    def test_batches_are_all_or_nothing_for_readers(self):
        self.db.create_table("t", ROWS, ["id"])
        done, start = threading.Event(), threading.Barrier(3)

        def work(worker):
            db = self.open(flush_bytes=3000)
            start.wait(30)
            if worker == 0:
                try:
                    for i in range(60):
                        db.table("t").insert({"w": i} for _ in range(5))
                finally:
                    done.set()
                return 0
            reads = 0
            while not done.is_set():
                counts = Counter(row["w"] for row in db.table("t").scan())
                self.assertLessEqual(set(counts.values()), {5})
                reads += 1
            return reads

        self.assertGreater(min(self.run_threads(work, 3)[1:]), 0)

    def test_rows_may_wait_for_another_thread(self):
        table = self.db.create_table("t", ROWS, ["id"])

        def rows():
            thread = threading.Thread(target=table.insert, args=([{"w": 1}],))
            thread.start()
            thread.join(20)
            self.assertFalse(thread.is_alive())
            yield {"w": 2}

        self.assertEqual(table.insert(rows()), [("N-002",)])

    def test_closing_while_in_use(self):
        self.db.create_table("t", ROWS, ["id"])

        def work(worker):
            if worker == 0:
                time.sleep(0.1)
                self.db.close()
                return True
            try:
                while True:
                    self.db.table("t").insert([{"w": worker}])
            except DatabaseClosed:
                return True

        self.assertTrue(all(self.run_threads(work)))
        self.assertGreater(len(list(self.open().table("t").scan())), 0)


class ProcessTests(ConcurrencyTestCase):
    def test_inserts(self):
        self.db.create_table("t", ROWS, ["id"])
        self.db.create_index("t", "by_w", ["w"])
        results = SPAWN.Queue()
        workers = [
            SPAWN.Process(target=insert_rows, args=(self.path, i, 60, results))
            for i in range(4)
        ]
        for worker in workers:
            worker.start()
        keys = [key for _ in workers for key in results.get(timeout=60)]
        for worker in workers:
            worker.join(60)
            self.assertEqual(worker.exitcode, 0)
        self.assertEqual(len(keys), 240)
        self.check_rows(self.db, keys)

    def test_killed_processes_lose_nothing_they_confirmed(self):
        self.db.create_table("t", ROWS, ["id"])
        self.db.create_index("t", "by_w", ["w"])
        rng = random.Random(5)
        confirmed = set()
        for round in range(6):
            workers = []
            for i in range(3):
                receive, send = SPAWN.Pipe(False)
                worker = SPAWN.Process(
                    target=insert_until_killed, args=(self.path, i, send)
                )
                worker.start()
                send.close()
                workers.append((worker, receive))
            for _, receive in workers:
                self.assertTrue(receive.poll(60))
            time.sleep(rng.random() / 5)
            for worker, _ in workers:
                assert worker.pid is not None
                os.kill(worker.pid, signal.SIGKILL)
            for worker, receive in workers:
                worker.join(60)
                try:
                    while True:
                        confirmed.update(key for (key,) in receive.recv())
                except EOFError, OSError:
                    pass
            rows = [row["id"] for row in self.db.table("t").scan()]
            self.assertLessEqual(confirmed, set(rows))
            self.assertLessEqual(len(rows), len(confirmed) + 6 * (round + 1))
            self.check_rows(self.db, rows)
        self.assertGreater(len(confirmed), 30)

    def test_only_one_process_creates_the_database(self):
        path = self.path.with_name("new")
        ready, results = SPAWN.Event(), SPAWN.Queue()
        workers = [
            SPAWN.Process(target=create_database, args=(path, ready, results))
            for _ in range(4)
        ]
        for worker in workers:
            worker.start()
        ready.set()
        found = Counter(results.get(timeout=60) for _ in workers)
        for worker in workers:
            worker.join(60)
        self.assertEqual(found, {"created": 1, "exists": 3})
        Database.open(path).close()

    def test_a_forked_child_must_reopen(self):
        table = self.db.create_table("t", ROWS, ["id"])
        child = os.fork()
        if child == 0:
            code = 1
            try:
                try:
                    table.insert([{"w": 1}])
                except DatabaseError:
                    self.db.close()
                    with Database.open(self.path) as db:
                        db.table("t").insert([{"w": 2}])
                    code = 0
            finally:
                os._exit(code)
        self.assertEqual(os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]), 0)
        self.assertEqual([r["w"] for r in table.scan()], [2])
        self.assertEqual(table.insert([{"w": 3}]), [("N-002",)])


if __name__ == "__main__":
    unittest.main()
