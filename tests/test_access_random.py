import random
import tempfile
import unittest
from pathlib import Path

from torva_db import Access, Column, Database, FieldAccess, ForeignKey, Index
from torva_db._rust import Statement
from torva_db.errors import AccessDenied, DuplicateKey, ForeignKeyViolation

from .engine import every_plan

STEPS = 250
FOLDERS = range(1, 9)
DOCS = range(1, 41)
SECRET = "Secret"


class Model:
    def __init__(self):
        self.folders = {}
        self.docs = {}
        self.grants = set()
        self.members = set()
        self.disabled = set()

    def groups(self, user):
        found = {group for group, kind, id in self.members if (kind, id) == ("u", user)}
        while True:
            more = {
                group for group, kind, id in self.members if kind == "g" and id in found
            }
            if more <= found:
                return found
            found |= more

    def has(self, user, table, id, relation):
        subjects = {("u", user), *(("g", group) for group in self.groups(user))}
        return any(
            (table, key, relation, *subject) in self.grants
            for key in (id, None)
            for subject in subjects
        )

    def folder(self, user, id):
        if user in self.disabled:
            return set()
        chain = []
        while id is not None and id not in chain:
            chain.append(id)
            id = self.folders[id]
        editor = any(self.has(user, "Folders", key, "editor") for key in chain)
        viewer = any(self.has(user, "Folders", key, "viewer") for key in chain)
        return ({"edit"} if editor else set()) | (
            {"view"} if editor or viewer else set()
        )

    def doc(self, user, id, row=None):
        if user in self.disabled:
            return set()
        row = row or self.docs[id]
        folder = self.folder(user, row["FolderId"])
        blocked = self.has(user, "Docs", id, "blocked")
        owner = row["OwnerId"] == user
        editor = self.has(user, "Docs", id, "editor")
        can = set()
        if (editor or owner or "edit" in folder) and not blocked:
            can.add("edit")
        team = row["TeamId"] in self.groups(user)
        viewer = self.has(user, "Docs", id, "viewer")
        if (viewer or team or "edit" in can or "view" in folder) and not blocked:
            can.add("view")
        if owner or "edit" in folder:
            can |= {"create", "delete"}
        if owner or editor:
            can.add("see secret")
        if owner:
            can.add("set secret")
        return can

    def seen(self, user):
        found = []
        for id, row in sorted(self.docs.items()):
            can = self.doc(user, id)
            if "view" in can:
                secret = row[SECRET] if "see secret" in can else None
                double = None if secret is None else 2 * secret
                found.append({"Id": id, **row, SECRET: secret, "Double": double})
        return found

    def drop(self, table, id):
        self.grants = {g for g in self.grants if g[:2] != (table, id)}


class RandomTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name)

    def create(self, seed):
        db = Database.create(self.path / str(seed), sync=False, full_access=True)
        self.users = [db.create_user(f"u{i}") for i in range(4)]
        self.groups = [db.create_group(f"g{i}") for i in range(4)]
        db.create_table(
            "Folders",
            [Column("Id", "int16"), Column("ParentId", "int16", True)],
            ["Id"],
            [ForeignKey("parent", ("ParentId",), "Folders", ("Id",))],
        )
        owned = [
            ForeignKey("folder", ("FolderId",), "Folders", ("Id",)),
            ForeignKey("owner", ("OwnerId",), "catalog.users", ("id",)),
            ForeignKey("team", ("TeamId",), "catalog.groups", ("id",)),
        ]
        db.create_table(
            "Docs",
            [
                Column("Id", "int16"),
                Column("FolderId", "int16"),
                Column("OwnerId", "int64", True),
                Column("TeamId", "int64", True),
                Column("Size", "int64"),
                Column(SECRET, "int64", True),
                Column("Double", "int64", True, computed=f"{SECRET} * 2"),
            ],
            ["Id"],
            owned,
            [
                Index("by_secret", (SECRET,)),
                Index("by_size", ("Size",)),
                Index("by_team", ("TeamId", SECRET)),
            ],
        )
        db.set_access(
            "Folders",
            Access(
                {
                    "view": "viewer or edit or parent.view",
                    "edit": "editor or parent.edit",
                },
                {"viewer": "", "editor": ""},
            ),
        )
        db.set_access(
            "Docs",
            Access(
                {
                    "view": "(viewer or team or edit or folder.view) and not blocked",
                    "edit": "(editor or owner or folder.edit) and not blocked",
                    "create": "owner or folder.edit",
                    "delete": "owner or folder.edit",
                },
                {"viewer": "", "editor": "", "blocked": ""},
                {SECRET: FieldAccess("owner or editor", "owner")},
            ),
        )
        return db

    def row(self, rng):
        return {
            "FolderId": rng.choice(FOLDERS),
            "OwnerId": rng.choice([None, *self.users]),
            "TeamId": rng.choice([None, None, *self.groups]),
            "Size": rng.randrange(20),
            SECRET: rng.choice([None, *range(10)]),
        }

    def manage(self, rng, db, model):
        subject = rng.choice(
            [("u", rng.choice(self.users)), ("g", rng.choice(self.groups))]
        )
        given = {"user" if subject[0] == "u" else "group": subject[1]}
        match rng.randrange(5):
            case 0 | 1:
                table = rng.choice(["Folders", "Docs"])
                ids = [*(model.folders if table == "Folders" else model.docs)]
                relations = ["viewer", "editor"] + ["blocked"] * (table == "Docs")
                id = rng.choice([*ids, None]) if rng.random() < 0.1 else rng.choice(ids)
                relation = rng.choice(relations)
                grant = (table, id, relation, *subject)
                key = None if id is None else (id,)
                if rng.random() < 0.5 or id is None:
                    changed = db.table(table).revoke(key, relation, **given)
                    self.assertEqual(changed, grant in model.grants)
                    model.grants.discard(grant)
                else:
                    changed = db.table(table).grant(key, relation, **given)
                    self.assertEqual(changed, grant not in model.grants)
                    model.grants.add(grant)
            case 2:
                group = rng.choice(self.groups)
                if rng.random() < 0.6:
                    db.remove_member(group, **given)
                    model.members.discard((group, *subject))
                elif subject[0] == "u" or subject[1] > group:
                    db.add_member(group, **given)
                    model.members.add((group, *subject))
            case 3:
                id, parent = rng.choice(FOLDERS), rng.choice([None, *FOLDERS])
                db.table("Folders").update((id,), {"ParentId": parent})
                model.folders[id] = parent
            case 4:
                user = rng.choice(self.users)
                if user in model.disabled:
                    db.enable_user(user)
                    model.disabled.discard(user)
                elif rng.random() < 0.2:
                    db.disable_user(user)
                    model.disabled.add(user)

    def write(self, rng, db, model, user):
        docs, id, row = db.as_user(user).table("Docs"), rng.choice(DOCS), self.row(rng)
        for name in (SECRET, "OwnerId", "TeamId"):
            if rng.random() < 0.5:
                del row[name]
        error, made = None, None
        known = model.docs.get(id)
        can = model.doc(user, id) if known else set()
        match rng.choice(["insert", "update", "delete", "upsert"]):
            case "insert":
                action = lambda: docs.insert([{"Id": id, **row}])
                made = {"OwnerId": None, "TeamId": None, SECRET: None, **row}
                error = (
                    DuplicateKey if known else self.refused(model, user, id, row, made)
                )
            case "upsert":
                action = lambda: docs.upsert([{"Id": id, **row}])
                made = {"OwnerId": None, "TeamId": None, SECRET: None, **row}
                if known and "view" not in can:
                    error = DuplicateKey
                elif known and not {"edit", "set secret"} <= can:
                    error = AccessDenied
                else:
                    whole = made if known else row
                    error = self.refused(model, user, id, whole, made)
            case "update":
                row = {name: row[name] for name in row if rng.random() < 0.5}
                action = lambda: docs.update((id,), row)
                if "view" not in can:
                    self.assertFalse(action())
                    return
                made = {**known, **row}
                if "edit" not in can or SECRET in row and "set secret" not in can:
                    error = AccessDenied
                else:
                    error = self.refused(model, user, id, row, made)
            case _:
                action = lambda: docs.delete([(id,)])
                if "view" not in can:
                    self.assertEqual(action(), 0)
                    return
                error = None if "delete" in can else AccessDenied
        if error is not None:
            with self.assertRaises(error):
                action()
            return
        action()
        if made is None:
            del model.docs[id]
            model.drop("Docs", id)
        else:
            model.docs[id] = made

    def refused(self, model, user, id, given, made):
        if "FolderId" in given and "view" not in model.folder(user, made["FolderId"]):
            return ForeignKeyViolation
        can = model.doc(user, id, made)
        if ("edit" if id in model.docs else "create") not in can:
            return AccessDenied
        if SECRET in given and "set secret" not in can:
            return AccessDenied
        return None

    def compare(self, rng, db, model, user):
        handle, seen = db.as_user(user), model.seen(user)
        docs = handle.table("Docs")
        self.assertEqual(list(docs.scan()), seen)
        self.assertEqual(
            sorted(row["Id"] for row in docs.scan(index="by_size")),
            [row["Id"] for row in seen],
        )
        id = rng.choice(DOCS)
        found = [row for row in seen if row["Id"] == id]
        self.assertEqual(docs.get((id,)), found[0] if found else None)
        for permission in ("view", "edit", "delete"):
            expected = {
                other
                for other in self.users
                if id in model.docs and permission in model.doc(other, id)
            }
            allowed = db.table("Docs").allowed_users((id,), permission)
            self.assertEqual(set(allowed), expected)
            shown = bool(found) and user in expected
            self.assertEqual(docs.allows((id,), permission), shown)
        value = rng.randrange(10)
        folders = {f for f in model.folders if "view" in model.folder(user, f)}
        tests = (
            (f"{SECRET} = {value}", lambda r: r[SECRET] == value),
            (f"{SECRET} is null", lambda r: r[SECRET] is None),
            (f"Double > {value}", lambda r: r[SECRET] and r["Double"] > value),
            (f"Size < {value}", lambda r: r["Size"] < value),
            (f"TeamId = {self.groups[0]}", lambda r: r["TeamId"] == self.groups[0]),
        )
        for where, holds in tests:
            chosen = [row for row in seen if holds(row)]
            sql = f"select Id, {SECRET} from Docs where {where} order by {SECRET}, Id"
            expected = sorted(
                ((row["Id"], row[SECRET]) for row in chosen),
                key=lambda row: (row[1] is not None, row[1] or 0, row[0]),
            )
            results = every_plan(handle, Statement(sql))
            self.assertGreater(len(results), 1)
            for result in results:
                self.assertEqual(result[1], expected, where)
            joined = (
                "select d.Id, f.Id from Docs d left join Folders f "
                f"on d.FolderId = f.Id where {where.replace('TeamId', 'd.TeamId')}"
            )
            expected = {
                (row["Id"], row["FolderId"] if row["FolderId"] in folders else None)
                for row in chosen
            }
            for sql, wanted in (
                (joined, expected),
                (joined.replace("left ", ""), {r for r in expected if r[1]}),
            ):
                for result in every_plan(handle, Statement(sql)):
                    self.assertEqual(len(result[1]), len(wanted))
                    self.assertEqual(set(result[1]), wanted)
        found = [
            row["Id"]
            for folder in FOLDERS
            for row in handle.table("Folders").children(
                {"Id": folder}, "Docs", "folder"
            )
        ]
        self.assertEqual(sorted(found), [row["Id"] for row in seen])

    def matches_a_model(self, seed):
        rng = random.Random(seed)
        db, model = self.create(seed), Model()
        self.addCleanup(db.close)
        model.folders = dict.fromkeys(FOLDERS)
        db.table("Folders").insert({"Id": id} for id in FOLDERS)
        model.docs = {id: self.row(rng) for id in DOCS if id % 2}
        db.table("Docs").insert({"Id": i, **row} for i, row in model.docs.items())
        for step in range(STEPS):
            with self.subTest(seed=seed, step=step):
                user = rng.choice(self.users)
                self.manage(rng, db, model)
                self.write(rng, db, model, user)
                if step % 5 == 0:
                    self.compare(rng, db, model, user)
            if step % 60 == 59:
                db.flush()
        stored = {row["Id"]: row for row in db.table("Docs").scan()}
        self.assertEqual(stored.keys(), model.docs.keys())

    def test_seed_0(self):
        self.matches_a_model(0)

    def test_seed_1(self):
        self.matches_a_model(1)

    def test_seed_2(self):
        self.matches_a_model(2)

    def test_seed_3(self):
        self.matches_a_model(3)
