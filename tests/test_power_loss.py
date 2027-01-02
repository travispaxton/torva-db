import os
import random
import shutil
import stat
import tempfile
import unittest
from contextlib import suppress
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from hashlib import sha256
from itertools import product
from pathlib import Path
from typing import Any
from unittest import mock

from torva_db import (
    Access,
    AddColumn,
    Column,
    Database,
    DropColumn,
    FieldAccess,
    ForeignKey,
    Index,
    KeyRange,
    RenameColumn,
    SetNullable,
)
from torva_db._rust import words
from torva_db.errors import (
    DatabaseNotFound,
    DuplicateKey,
    OutcomeUnknown,
    TriggerRejected,
)

from .disk import unsynced, use_disk
from .engine import index_tree, settings
from .trigger_tables import AFTER_ITEMS, ITEMS, MARKS, TYPED

SECTOR = 16
FIRST, _, PARTS = os.environ.get("POWER_LOSS_PART", "0/1").partition("/")
PART = slice(int(FIRST), None, int(PARTS))


class Killed(BaseException):
    pass


@dataclass(eq=False)
class File:
    durable: bytes = b""
    pending: list[tuple[int, bytes | None]] = field(default_factory=list)


@dataclass(frozen=True)
class Change:
    path: Path
    target: File | str | None
    removed: Path | None = None


@dataclass(frozen=True)
class Snapshot:
    step: int
    names: dict[Path, File | str]
    changes: tuple[Change, ...]
    files: dict[File, tuple[bytes, tuple[tuple[int, bytes | None], ...]]]
    allowed: tuple

    def crash(self, choose):
        names = dict(self.names)
        for change in self.changes:
            if choose():
                if change.removed is not None:
                    names.pop(change.removed, None)
                if change.target is None:
                    names.pop(change.path, None)
                else:
                    names[change.path] = change.target
        contents: dict[Path, bytes | None] = {}
        for path, target in names.items():
            if isinstance(target, File):
                contents[path] = self._content(target, choose)
            else:
                contents[path] = None
        return contents

    def _content(self, file, choose):
        durable, pending = self.files[file]
        data = bytearray(durable)
        for position, written in pending:
            if written is None:
                if choose():
                    data = data[:position].ljust(position, b"\0")
                continue
            if choose():
                data.extend(bytes(max(0, position + len(written) - len(data))))
            start = position
            while start < position + len(written):
                end = min((start // SECTOR + 1) * SECTOR, position + len(written))
                if choose():
                    data.extend(bytes(max(0, end - len(data))))
                    data[start:end] = written[start - position : end - position]
                start = end
        return bytes(data)


def materialize(contents, root, target):
    for path in sorted(contents):
        copy = target / path.relative_to(root)
        if not copy.parent.is_dir():
            continue
        data = contents[path]
        if data is None:
            copy.mkdir()
        else:
            copy.write_bytes(data)


class Disk:
    def __init__(self, root):
        self.root = Path(root)
        self.names = {}
        self.current = {}
        self.changes = []
        self.files = []
        self.fds = {}
        self.snapshots = []
        self.allowed = ()
        self.steps = 0
        self.kill_at = None
        self.fail_at = range(0)
        self.dead = False

    def __getattr__(self, name):
        return getattr(os, name)

    def _before(self):
        if self.dead or self.steps == self.kill_at:
            self.dead = True
            raise Killed
        self.steps += 1
        if self.steps - 1 in self.fail_at:
            raise OSError("injected")

    def record(self):
        self.snapshots.append(
            Snapshot(
                self.steps,
                dict(self.names),
                tuple(self.changes),
                {f: (f.durable, tuple(f.pending)) for f in self.files},
                tuple(self.allowed),
            )
        )

    def _change(self, path, target, removed=None):
        if removed is not None:
            del self.current[removed]
        if target is None:
            del self.current[path]
        else:
            self.current[path] = target
        self.changes.append(Change(path, target, removed))
        self.record()

    def open(self, path, flags, mode=0o777):
        path = Path(path)
        creates = flags & os.O_CREAT and not path.exists()
        if creates or flags & os.O_TRUNC:
            self._before()
        fd = os.open(path, flags, mode)
        if creates:
            file = File()
            self.files.append(file)
            self._change(path, file)
        target = self.current.get(path)
        self.fds[fd] = target if isinstance(target, File) else path
        if flags & os.O_TRUNC and isinstance(target, File) and not creates:
            target.pending.append((0, None))
            self.record()
        return fd

    def pwrite(self, fd, data, position):
        self._before()
        written = os.pwrite(fd, data, position)
        self.fds[fd].pending.append((position, bytes(data[:written])))
        self.record()
        return written

    def ftruncate(self, fd, size):
        self._before()
        os.ftruncate(fd, size)
        self.fds[fd].pending.append((size, None))
        self.record()

    def replace(self, source, target):
        self._before()
        os.replace(source, target)
        self._change(Path(target), self.current[Path(source)], Path(source))

    def sync(self, fd):
        self._before()
        if stat.S_ISDIR(os.fstat(fd).st_mode):
            directory, remaining = self.fds[fd], []
            for change in self.changes:
                if change.path.parent != directory:
                    remaining.append(change)
                    continue
                if change.removed is not None:
                    self.names.pop(change.removed, None)
                if change.target is None:
                    self.names.pop(change.path, None)
                else:
                    self.names[change.path] = change.target
            self.changes = remaining
        else:
            file = self.fds[fd]
            file.durable = os.pread(fd, os.fstat(fd).st_size, 0)
            file.pending.clear()
        self.record()

    def mkdir(self, path):
        path = Path(path)
        if not path.is_relative_to(self.root):
            return os.mkdir(path)
        self._before()
        os.mkdir(path)
        self._change(path, "directory")

    def unlink(self, path):
        path = Path(path)
        if path not in self.current:
            return os.unlink(path)
        self._before()
        os.unlink(path)
        self._change(path, None)

    def rmdir(self, path):
        path = Path(path)
        if any(path.iterdir()):
            return os.rmdir(path)
        self._before()
        os.rmdir(path)
        self._change(path, None)

    def attached(self):
        return use_disk(self)


PEOPLE = [
    Column("id", "uint32"),
    Column("city", "string", nullable=True),
    Column("code", "int16"),
]


def person(id, city, code):
    return {"id": id, "city": city, "code": code}


def failed_insert(db):
    with suppress(DuplicateKey):
        db.table("numbered").insert([{}, {}, {"id": "N-9"}])


def transfer(db):
    with db.transaction():
        people = db.table("people")
        people.update((1,), {"code": 11})
        people.insert([person(5, "Fargo", 50), person(6, "Gary", 60)])
        people.delete([(5,)])


def rolled_back(db):
    with suppress(KeyError), db.transaction():
        db.table("numbered").insert([{}, {}])
        db.create_table("lost", PEOPLE, ["id"])
        db.table("numbered").delete([("N-9",)])
        raise KeyError


def return_to_savepoints(db):
    with db.transaction():
        db.table("kinds").insert([{"id": 3, "until": FUTURE}])
        with suppress(KeyError), db.savepoint():
            db.drop_table("expiring")
            db.create_table("lost", PEOPLE, ["id"])
            db.table("numbered").insert([{}])
            raise KeyError
        db.table("expiring").insert([{"id": 7, "kind": 3}])
        with suppress(KeyError), db.savepoint():
            db.table("kinds").delete([(3,)])
            raise KeyError


def change_everything(db):
    with db.transaction():
        db.create_table("made", PEOPLE, ["id"]).insert([person(1, "a", 1)])
        db.table("lines").insert([{"to": "N-14"}])
        db.create_index("numbered", "again", ["code"])
        db.drop_table("links")
        db.alter_table("made", DropColumn("city"))
        db.table("numbered").insert([{}])


PAST = datetime(2000, 1, 1, tzinfo=UTC)
FUTURE = datetime(9000, 1, 1, tzinfo=UTC)
KINDS = [Column("id", "uint32"), Column("until", "timestamp")]
WASM = Path(__file__).with_name("trigger").joinpath("trigger.wasm").read_bytes()
AFTER = Path(__file__).with_name("after_trigger").joinpath("trigger.wasm").read_bytes()
INSERT = (
    Path(__file__).with_name("insert_trigger").joinpath("trigger.wasm").read_bytes()
)


def log_after_changes(db):
    with db.transaction():
        names = ("on_table", "event", "sql", "parameters")
        db.create_table(
            "steps",
            [
                Column("id", "uint32", auto=True),
                *(Column(name, "string") for name in names),
                Column("many", "bool", default=True),
                Column("logged", "bool", default=False),
            ],
            ["id"],
        )
        line = Column("line", "string", nullable=True)
        db.create_table("log", [Column("id", "uint32"), line], ["id"])
        for event, sql, given in (
            ("insert", "insert into log values (?, ?)", "new.id new.name"),
            ("delete", "delete from log where id = ?", "old.id"),
        ):
            step = dict(zip(names, ("cleaned", event, sql, given)))
            db.table("steps").insert([step])
        db.create_trigger("cleaned", "log", AFTER, ["insert", "delete"], "after")


def copy_changes(db):
    with db.transaction():
        db.create_schema("other")
        db.create_table("typed", TYPED, ["id"])
        db.create_table("copies", TYPED, ["id"])
        db.create_table("other.marks", MARKS, ["id"])
        events = ["insert", "update"]
        db.create_trigger("typed", "copy", INSERT, events, "after", ["n1", "n2"])


def rejected_after_changes(db):
    with db.transaction():
        db.table("log").insert([{"id": 8}])
        db.table("cleaned").insert([{"id": 6, "name": "f"}])
        with suppress(TriggerRejected):
            db.table("cleaned").insert([{"id": 7, "name": "g"}, {"id": 8}])
        db.table("cleaned").delete([(3,)])


OWNED = [
    Column("id", "uint32"),
    Column("user", "int64", nullable=True),
    Column("cost", "int32", nullable=True),
]
OWNERS = [ForeignKey("owner", ("user",), "catalog.users", ("id",), "set null")]
RULES = Access(
    {"view": "viewer or owner", "create": "true"},
    {"viewer": "owner"},
    {"cost": FieldAccess("owner", "owner")},
    "viewer",
)


def add_people(db):
    with db.transaction():
        for name in ("ada", "bob"):
            db.create_user(name)
            db.create_group(name)
        db.add_member(1, user=1)
        db.add_member(2, group=1)


def share(db):
    with db.transaction():
        db.table("owned").grant((1,), "viewer", user=2)
        db.disable_user(2)
        with suppress(KeyError), db.savepoint():
            db.table("owned").grant((2,), "viewer", user=1)
            raise KeyError


STEPS = [
    (True, lambda db: db.create_table("people", PEOPLE, ["id"])),
    (
        False,
        lambda db: db.table("people").insert(
            [person(1, "Boston", 10), person(2, None, 20), person(3, "Austin", 30)]
        ),
    ),
    (True, lambda db: db.create_index("people", "by_city", ["city", "code"])),
    (True, lambda db: db.create_text_index("people", "words", ["city"])),
    (False, lambda db: db.table("people").update((1,), {"city": "Chicago"})),
    (False, transfer),
    (False, lambda db: db.table("people").delete([(6,)])),
    (True, lambda db: db.flush()),
    (
        False,
        lambda db: db.table("people").update((2,), {"id": 9, "city": "Dallas Austin"}),
    ),
    (False, lambda db: db.table("people").delete([(3,)])),
    (True, lambda db: db.create_index("people", "by_code", ["code"], unique=True)),
    (
        False,
        lambda db: db.table("people").upsert(
            [person(1, "x" * 40, 20), person(9, "y" * 40, 10)]
        ),
    ),
    (True, lambda db: db.flush()),
    (
        True,
        lambda db: db.alter_table(
            "people",
            RenameColumn("city", "town"),
            AddColumn(Column("n", "int8", default=7)),
        ),
    ),
    (
        False,
        lambda db: db.table("people").insert(
            [{"id": 4, "town": "Erie", "code": 40, "n": 1}]
        ),
    ),
    (True, lambda db: db.alter_table("people", SetNullable("town", False))),
    (True, lambda db: db.flush()),
    (True, lambda db: db.alter_table("people", SetNullable("town", True))),
    (True, lambda db: db.drop_index("people", "by_city")),
    (True, lambda db: db.drop_index("people", "words")),
    (True, lambda db: db.alter_table("people", DropColumn("town"))),
    (False, lambda db: db.table("people").delete([(1,), (4,), (9,)])),
    (True, lambda db: db.flush()),
    (True, lambda db: db.create_table("other", PEOPLE, ["code", "id"])),
    (False, lambda db: db.table("other").insert([person(1, "a", 1)])),
    (True, lambda db: db.rename_table("other", "renamed")),
    (True, lambda db: db.drop_table("people")),
    (False, lambda db: db.table("renamed").insert([person(2, "b", 1)])),
    (
        True,
        lambda db: db.create_table(
            "links",
            [Column("id", "uint32"), Column("code", "int16"), Column("to", "uint32")],
            ["id"],
            [
                ForeignKey(
                    "code_to_fkey", ("code", "to"), "renamed", ("code", "id"), "cascade"
                )
            ],
        ),
    ),
    (True, lambda db: db.create_index("links", "by_target", ["code", "to"])),
    (
        False,
        lambda db: db.table("links").insert(
            {"id": id, "code": 1, "to": to} for id, to in enumerate((1, 2, 1))
        ),
    ),
    (False, lambda db: db.table("renamed").delete([(1, 1)])),
    (True, lambda db: db.drop_foreign_key("links", "code_to_fkey")),
    (True, lambda db: db.drop_index("links", "code_to_fkey")),
    (True, lambda db: db.drop_index("links", "by_target")),
    (
        True,
        lambda db: db.add_foreign_key(
            "links",
            ForeignKey(
                "code_to_fkey", ("code", "to"), "renamed", ("code", "id"), "cascade"
            ),
        ),
    ),
    (False, lambda db: db.table("renamed").delete([(1, 2)])),
    (
        True,
        lambda db: db.create_table(
            "numbered",
            [
                Column("id", "string", auto=True, mask="N-#"),
                Column("code", "uint32", auto=True),
            ],
            ["id"],
        ),
    ),
    (
        True,
        lambda db: db.create_table(
            "lines",
            [Column("id", "uint32", auto=True), Column("to", "string")],
            ["id"],
            [ForeignKey("to_fkey", ("to",), "numbered", ("id",), "cascade")],
        ),
    ),
    (False, lambda db: db.table("numbered").insert([{}, {"id": "N-9"}])),
    (False, failed_insert),
    (True, rolled_back),
    (False, lambda db: db.table("numbered").delete([("N-1",)])),
    (True, lambda db: db.flush()),
    (False, lambda db: db.table("numbered").insert([{}])),
    (False, lambda db: db.table("lines").insert([{"to": "N-14"}, {"to": "N-9"}])),
    (True, lambda db: db.create_index("numbered", "by_code", ["code"], unique=True)),
    (False, lambda db: db.table("numbered").delete([("N-9",)])),
    (True, change_everything),
    (True, lambda db: db.create_table("kinds", KINDS, ["id"])),
    (
        True,
        lambda db: db.create_table(
            "expiring",
            [
                Column("id", "uint32"),
                Column("kind", "uint32"),
                Column("until", "timestamp", computed="kind_fkey.until"),
            ],
            ["id"],
            [ForeignKey("kind_fkey", ("kind",), "kinds", ("id",), "cascade")],
            [Index("by_until", ("until", "kind")), Index("by_kind", ("kind",))],
        ),
    ),
    (
        False,
        lambda db: db.table("kinds").insert(
            [{"id": 1, "until": PAST}, {"id": 2, "until": FUTURE}]
        ),
    ),
    (
        False,
        lambda db: db.table("expiring").insert(
            {"id": id, "kind": kind} for id, kind in enumerate((1, 2, 1, 2))
        ),
    ),
    (True, lambda db: db.set_ttl("expiring", "until", timedelta(1))),
    (False, lambda db: db.table("expiring").insert([{"id": 9, "kind": 1}])),
    (True, lambda db: db.flush()),
    (False, lambda db: db.table("kinds").update((2,), {"until": PAST})),
    (True, lambda db: db.drop_ttl("expiring")),
    (False, lambda db: db.table("expiring").insert([{"id": 9, "kind": 1}])),
    (True, return_to_savepoints),
    (
        True,
        lambda db: db.create_table(
            "cleaned",
            {c.name: c for c in (*ITEMS, *AFTER_ITEMS)}.values(),
            ["id"],
        ),
    ),
    (True, lambda db: db.create_trigger("cleaned", "clean", WASM, ["insert"])),
    (False, lambda db: db.table("cleaned").insert([{"id": 1, "name": " A "}])),
    (True, lambda db: db.drop_trigger("cleaned", "clean")),
    (False, lambda db: db.table("cleaned").insert([{"id": 2, "name": " A "}])),
    (True, log_after_changes),
    (False, lambda db: db.table("cleaned").insert([{"id": 3}, {"id": 4}])),
    (False, rejected_after_changes),
    (True, lambda db: db.flush()),
    (False, lambda db: db.table("cleaned").delete([(1,), (4,)])),
    (True, lambda db: db.drop_trigger("cleaned", "log")),
    (True, copy_changes),
    (False, lambda db: db.table("typed").insert([{}, {"type": 1}])),
    (False, lambda db: db.table("typed").update(("T-01",), {"n1": 5, "id": "T-08"})),
    (True, lambda db: db.drop_trigger("typed", "copy")),
    (True, lambda db: db.create_schema("extra")),
    (True, lambda db: db.create_table("extra.links", PEOPLE, ["id"])),
    (False, lambda db: db.table("extra.links").insert([person(1, "a", 1)])),
    (True, lambda db: db.flush()),
    (True, lambda db: db.create_index("extra.links", "by_code", ["code"])),
    (True, lambda db: db.drop_table("extra.links")),
    (True, lambda db: db.drop_schema("extra")),
    (False, add_people),
    (True, lambda db: db.create_table("owned", OWNED, ["id"], OWNERS)),
    (True, lambda db: db.set_access("owned", RULES)),
    (False, lambda db: db.table("owned").insert([{"id": 1, "user": 1}, {"id": 2}])),
    (False, lambda db: db.table("owned").grant((2,), "viewer", group=2)),
    (False, share),
    (True, lambda db: db.flush()),
    (False, lambda db: db.as_user(1).table("owned").insert([{"id": 3, "user": 1}])),
    (False, lambda db: db.table("owned").update((2,), {"id": 4})),
    (False, lambda db: db.table("owned").delete([(3,)])),
    (True, lambda db: db.alter_table("owned", RenameColumn("cost", "paid"))),
    (False, lambda db: db.remove_member(2, group=1)),
    (False, lambda db: db.drop_user(2)),
    (True, lambda db: db.drop_access("owned")),
]


EMPTY = {"catalog": 1}
PEOPLE_TABLES = ("users", "groups", "group_members", "user_grants", "group_grants")


def contents(db):
    assert db._engine.inspect().saved_catalog() == db._engine.inspect().catalog
    assert [*db.path.glob("*.wal")] == [db._engine.inspect().log_path]
    assert {*db.path.rglob("*.vst")} == {
        db._engine.inspect().trees[tree].file(id)
        for tree, ids in db._engine.inspect().root.segments.items()
        for id in ids
    }
    for name in db.tables("catalog"):
        table = db.table(name)
        for index in table.indexes:
            rows = list(table.scan(index=index.name))
            assert len(rows) == len(list(table.scan())), index
            assert all(row in rows for row in table.scan()), index
    result: dict[str, Any] = {}
    names = [n for s in db.schemas() if s != "catalog" for n in db.tables(s)]
    for name in names:
        table = db.table(name)
        rows = list(table.scan())
        for index in table.indexes:
            if index.text:
                stored = index_tree(table, index.name).scan()
                assert {entry[0] for entry in stored} == {
                    (word, row["id"])
                    for row in rows
                    for column in index.columns
                    if row[column] is not None
                    for word in words(row[column])
                }, index
                continue
            indexed = table.scan(index=index.name)
            found = sorted(indexed, key=lambda row: row["id"])
            assert found == sorted(rows, key=lambda row: row["id"]), index
            columns = index.columns
            for row in rows:
                key = KeyRange.prefix(*(row[c] for c in columns))
                assert row in list(table.scan(key, index=index.name)), index
        columns = tuple(f.name for f in table.schema.fields)
        numbers = [
            row
            for row in db.table("catalog.sequences").scan()
            if row["table_id"] == table._id
        ]
        result[name] = (
            columns,
            table.indexes,
            table.foreign_keys,
            table.ttl,
            table.triggers,
            table.access,
            db.table_changes([name])[name],
            rows,
            numbers,
        )
        for foreign_key in table.foreign_keys:
            for row in rows:
                if row[foreign_key.columns[0]] is None:
                    continue
                parent = table.parent(row, foreign_key.name)
                assert parent is not None, foreign_key
                found = db.table(foreign_key.table).children(
                    parent, name, foreign_key.name
                )
                assert row in list(found), foreign_key
    result["catalog"] = db.table_changes()["catalog"]
    for name in PEOPLE_TABLES:
        if rows := list(db.table(f"catalog.{name}").scan()):
            result[name] = rows
    return result


class PowerLossTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name).resolve()
        self.rng = random.Random(0)
        self.count = 0
        self.seen = set()
        self.exact = True
        self.handles = []
        self.enterContext(settings(max_segments=2))

    def disk(self):
        self.count += 1
        root = self.directory / f"run{self.count}"
        root.mkdir()
        return Disk(root)

    def expected_states(self):
        states = []
        with (
            unsynced(),
            Database.create(self.directory / "model", full_access=True) as db,
        ):
            states.append(contents(db))
            for _, step in STEPS:
                step(db)
                states.append(contents(db))
        shutil.rmtree(self.directory / "model")
        return states

    def run_steps(self, disk, states, path, sync=True, handles=1):
        self.handles = []
        disk.allowed = [None, states[0]]
        db = Database.create(path, sync=sync, full_access=True)
        self.handles = [db]
        disk.allowed = [states[0]]
        while len(self.handles) < handles:
            self.handles.append(Database.open(path, sync=sync, full_access=True))
        disk.record()
        confirmed = 0
        for i, (durable, step) in enumerate(STEPS, 1):
            disk.allowed = states[confirmed : i + 1]
            self.active = self.handles[i % handles]
            step(self.active)
            if sync or durable:
                confirmed = i
            disk.allowed = states[confirmed : i + 1]
            disk.record()

    def close(self):
        for db in self.handles:
            db.close()

    def check(self, disk, snapshots, path, samples):
        for snapshot in snapshots:
            choices = [lambda: False, lambda: True]
            for _ in range(samples):
                odds = self.rng.choice((0.1, 0.5, 0.9))
                choices.append(lambda odds=odds: self.rng.random() < odds)
            allowed = repr(snapshot.allowed)
            for choose in choices:
                state = snapshot.crash(choose)
                files = sorted((p.relative_to(disk.root), c) for p, c in state.items())
                # Keep a fixed-size key even when snapshots contain large WASM files.
                key = sha256(repr((files, allowed)).encode()).digest()
                if key not in self.seen:
                    self.seen.add(key)
                    self.check_state(disk, snapshot, state, path)

    def check_state(self, disk, snapshot, state, path):
        target = self.directory / "crashed"
        target.mkdir()
        copy = target / path.relative_to(disk.root)
        try:
            materialize(state, disk.root, target)
            with (
                unsynced(),
            ):
                try:
                    db = Database.open(copy, full_access=True)
                except DatabaseNotFound:
                    self.assertIn(None, snapshot.allowed)
                    Database.create(copy).close()
                    return
                with db:
                    recovered = contents(db)
                    self.check_allowed(snapshot.allowed, recovered)
                    db.create_table("after", PEOPLE, ["id"])
                    db.table("after").insert([person(1, "a", 1)])
                    changed = contents(db)
                    recovered |= {name: changed[name] for name in ("after", "catalog")}
                with Database.open(copy, full_access=True) as db:
                    self.assertEqual(contents(db), recovered)
        finally:
            shutil.rmtree(target)

    def check_allowed(self, allowed, observed):
        if self.exact:
            self.assertIn(observed, allowed)
            return
        number = observed["catalog"]
        known = [s for s in allowed if s and s["catalog"] <= number]
        self.assertIn(observed, [{**state, "catalog": number} for state in known])

    def recover(self, disk, path):
        self.close()
        try:
            db = Database.open(path, full_access=True)
        except DatabaseNotFound:
            self.assertIn(None, disk.allowed)
            disk.allowed = [None, EMPTY]
            db = Database.create(path)
            disk.allowed = [EMPTY]
        with db:
            observed = contents(db)
            self.check_allowed(disk.allowed, observed)
            disk.allowed = [observed]
            disk.record()

    def steps(self, states, handles=1):
        disk = self.disk()
        with disk.attached():
            self.run_steps(disk, states, disk.root / "a" / "b" / "db", handles=handles)
            self.close()
        return range(disk.steps)[PART]

    def test_power_loss_at_every_step(self):
        self.check_every_step(1, 12)

    def test_power_loss_at_every_step_of_two_processes(self):
        self.check_every_step(2, 6)

    def check_every_step(self, handles, samples):
        states = self.expected_states()
        for sync in (True, False):
            with self.subTest(sync=sync):
                disk = self.disk()
                path = disk.root / "parent" / "db"
                with disk.attached():
                    self.run_steps(disk, states, path, sync, handles)
                    self.close()
                self.check(disk, disk.snapshots[PART], path, samples)

    def check_all_names(self, disk, snapshots, path):
        for snapshot in snapshots:
            count = len(snapshot.changes)
            self.assertLessEqual(count, 8)
            for *names, written in product((False, True), repeat=count + 1):
                choices = iter(names)
                state = snapshot.crash(lambda c=choices, w=written: next(c, w))
                self.check_state(disk, snapshot, state, path)

    @mock.patch(f"{__name__}.STEPS", [])
    def test_power_loss_after_a_kill_while_creating(self):
        states = self.expected_states()
        for kill_at in self.steps(states):
            with self.subTest(kill_at=kill_at):
                disk = self.disk()
                path = disk.root / "a" / "b" / "db"
                disk.kill_at = kill_at
                with disk.attached():
                    with self.assertRaises(Killed):
                        self.run_steps(disk, states, path)
                        self.close()
                    disk.dead, disk.kill_at = False, None
                    start = len(disk.snapshots)
                    self.recover(disk, path)
                self.check_all_names(disk, disk.snapshots[start:], path)

    def test_power_loss_after_kill_and_recovery(self):
        states = self.expected_states()
        for kill_at in self.steps(states):
            with self.subTest(kill_at=kill_at):
                disk = self.disk()
                path = disk.root / "a" / "b" / "db"
                disk.kill_at = kill_at
                with disk.attached():
                    with self.assertRaises(Killed):
                        self.run_steps(disk, states, path)
                    disk.dead, disk.kill_at = False, None
                    start = len(disk.snapshots)
                    self.recover(disk, path)
                self.check(disk, disk.snapshots[start:], path, 4)

    def test_power_loss_after_failed_operation(self):
        self.check_failures(1)

    def test_power_loss_after_repeated_failures(self):
        self.check_failures(3)

    def test_power_loss_after_a_failure_in_another_process(self):
        self.check_failures(1, 2)

    def survive(self, disk, failed):
        [db] = [db for db in self.handles if db is not failed]
        failed.close()
        db.tables()
        db.flush()
        observed = contents(db)
        self.check_allowed(disk.allowed, observed)
        disk.allowed = [observed]
        disk.record()
        db.close()

    def check_failures(self, failures, handles=1):
        states = self.expected_states()
        unknown = 0
        self.exact = False
        for fail_at in self.steps(states, handles):
            with self.subTest(fail_at=fail_at):
                disk = self.disk()
                path = disk.root / "a" / "b" / "db"
                disk.fail_at = range(fail_at, fail_at + failures)
                self.active = None
                with disk.attached():
                    try:
                        self.run_steps(disk, states, path, handles=handles)
                    except OSError:
                        disk.allowed = disk.allowed[:1]
                    except OutcomeUnknown:
                        unknown += 1
                    disk.fail_at = range(0)
                    disk.record()
                    start = len(disk.snapshots) - 1
                    if self.active is None or handles == 1:
                        self.recover(disk, path)
                    else:
                        self.survive(disk, self.active)
                self.check(disk, disk.snapshots[start:], path, 4)
        self.assertGreater(unknown, 0)


if __name__ == "__main__":
    unittest.main()
