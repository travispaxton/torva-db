import random
import sqlite3
import tempfile
import unittest
from decimal import Decimal
from pathlib import Path
from typing import Any

from tests.test_text import like
from torva_db import Database
from torva_db._rust import Statement
from torva_db.dbapi import IntegrityError

from .disk import unsynced
from .engine import every_plan


def ilike(pattern, value):
    if pattern is None or value is None:
        return None
    return like(value.lower(), pattern.lower())


def for_sqlite(sql):
    return sql.replace(" ilike ", " glob ")


SCHEMA = (
    "create table city (id integer primary key, name text, size integer)",
    """create table person (id integer primary key, city_id integer constraint city_id_fkey references city(id),
    boss_id integer constraint boss_id_fkey references person(id), name text, age integer, score double)""",
    """create table visit (person_id integer not null constraint person_id_fkey references person(id),
    day integer not null, city_id integer constraint city_id_fkey references city(id), note text,
    cost integer, primary key (person_id, day))""",
)
INDEXES = (
    "create index city_name on city (name, size)",
    "create index person_age on person (age)",
    "create index person_name on person (name, age)",
    "create index person_score on person (score)",
    "create index visit_day on visit (day)",
    "create index visit_note on visit (note, cost)",
)
COLUMNS = {
    "city": {"id": "n", "name": "s", "size": "n"},
    "person": {
        "id": "n",
        "city_id": "n",
        "boss_id": "n",
        "name": "s",
        "age": "n",
        "score": "f",
    },
    "visit": {"person_id": "n", "day": "n", "city_id": "n", "note": "s", "cost": "n"},
}
LINKS = (
    ("person", "city_id", "city", "id"),
    ("person", "boss_id", "person", "id"),
    ("visit", "person_id", "person", "id"),
    ("visit", "city_id", "city", "id"),
)
WORDS = ("a", "ab", "abc", "b", "B", "ba", "", "a%", "a_c")


class Queries:
    def __init__(self, seed):
        self.random = random.Random(seed)

    def pick(self, items):
        return self.random.choice(list(items))

    def literal(self, kind):
        if kind == "n":
            return str(self.random.randint(-3, 12))
        if kind == "f":
            return f"{self.random.randint(-6, 12) / 2}e0"
        return f"'{self.pick(WORDS)}'"

    def tables(self):
        chosen, sql = [("t0", self.pick(COLUMNS))], ""
        for i in range(1, self.pick((1, 1, 2, 3, 4))):
            options = []
            for alias, table in chosen:
                for child, column, parent, key in LINKS:
                    if child == table:
                        options.append((parent, f"{alias}.{column} = t{i}.{key}"))
                    if parent == table:
                        options.append((child, f"t{i}.{column} = {alias}.{key}"))
            table, on = self.pick(options)
            sql += f"{self.pick((' ', ' left '))}join {table} t{i} on {on}"
            chosen.append((f"t{i}", table))
        self.known = {
            f"{alias}.{name}": kind
            for alias, table in chosen
            for name, kind in COLUMNS[table].items()
        }
        return f"{chosen[0][1]} t0{sql}"

    def column(self, kind):
        return self.pick(n for n, k in self.known.items() if k == kind)

    def value(self, kind, depth=0):
        if kind not in self.known.values():
            return self.literal(kind)
        choice = self.random.random()
        if depth > 1 or choice < 0.6:
            return self.column(kind)
        if choice < 0.75:
            return self.literal(kind)
        a, b = self.value(kind, depth + 1), self.value(kind, depth + 1)
        if choice < 0.8:
            return f"coalesce({a}, {b})"
        if choice < 0.85:
            test = self.test(depth + 1)
            return f"case when {test} then {a} else {b} end"
        if kind == "s":
            return self.pick((f"({a} || {b})", f"lower({a})", f"substr({a}, 2, 1)"))
        return f"({a} {self.pick('+-*')} {b})"

    def test(self, depth=0):
        kind = self.pick("nnsf")
        choice = self.random.random()
        if depth < 3 and choice < 0.3:
            word = self.pick(("and", "and", "or"))
            return f"({self.test(depth + 1)} {word} {self.test(depth + 1)})"
        if depth < 3 and choice < 0.35:
            return f"not {self.test(depth + 1)}"
        if kind not in self.known.values():
            kind = "n"
        simple = self.random.random() < 0.7
        left = self.column(kind) if simple else self.value(kind, depth + 1)
        if choice < 0.45:
            return f"{left} is {self.pick(('', 'not '))}null"
        if choice < 0.55:
            items = [self.literal(kind) for _ in range(self.random.randint(1, 4))]
            items += ["null"] if self.random.random() < 0.1 else []
            return f"{left} {self.pick(('', 'not '))}in ({', '.join(items)})"
        if kind == "s" and choice < 0.7:
            pattern = self.pick(("a%", "%b", "ab%", "_b%", "%", "a", "B%"))
            word = self.pick(("like", "ilike"))
            return f"{left} {self.pick(('', 'not '))}{word} '{pattern}'"
        if choice < 0.75:
            low, high = self.literal(kind), self.literal(kind)
            return f"{left} between {low} and {high}"
        right = self.literal(kind) if simple else self.value(kind, depth + 1)
        return f"{left} {self.pick(('=', '=', '<>', '<', '<=', '>', '>='))} {right}"

    def ordered(self, items):
        keys = [f"{i + 1}{self.pick(('', ' desc'))}" for i in range(len(items))]
        self.random.shuffle(keys)
        return f" order by {', '.join(keys)}"

    def query(self):
        tables = self.tables()
        where = f" where {self.test()}" if self.random.random() < 0.8 else ""
        if self.random.random() < 0.3:
            groups = [
                self.value(self.pick("ns")) for _ in range(self.pick((0, 1, 1, 2)))
            ]
            groups = [g for g in groups if "t" in g]
            number = self.value("n")
            aggregates = (
                "count(*)",
                f"count({self.column('n')})",
                f"count(distinct {self.column('n')})",
                f"sum({number})",
                f"min({self.value(self.pick('ns'))})",
                f"max({self.value('n')})",
                f"sum(distinct {self.column('n')})",
            )
            items = [*groups, *self.random.sample(aggregates, 2)]
            sql = f"select {', '.join(items)} from {tables}{where}"
            if groups:
                sql += f" group by {', '.join(groups)}"
                if self.random.random() < 0.4:
                    sql += f" having {self.pick(aggregates[:4])} > {self.literal('n')}"
        else:
            items = [self.value(self.pick("nnsf")) for _ in range(self.pick((1, 2, 3)))]
            distinct = "distinct " if self.random.random() < 0.3 else ""
            sql = f"select {distinct}{', '.join(items)} from {tables}{where}"
        choice = self.random.random()
        if choice < 0.6:
            sql += self.ordered(items)
            if choice < 0.35:
                sql += f" limit {self.random.randint(0, 6)}"
                if choice < 0.15:
                    sql += f" offset {self.random.randint(0, 4)}"
        return sql, choice < 0.6

    def key_query(self):
        table = self.pick(COLUMNS)
        self.known = {f"t0.{n}": k for n, k in COLUMNS[table].items()}
        key = ("t0.person_id", "t0.day") if table == "visit" else ("t0.id",)
        way = self.pick(("", " desc"))
        columns = [self.pick(self.known), *key]
        where = f" where {self.test()}" if self.random.random() < 0.7 else ""
        order = ", ".join(f"{c}{way}" for c in columns)
        limit = f" limit {self.random.randint(1, 5)}"
        return f"select * from {table} t0{where} order by {order}{limit}", True


class RandomTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.enterContext(unsynced())
        self.db = Database.create(Path(directory.name) / "db")
        self.addCleanup(self.db.close)
        self.other = sqlite3.connect(":memory:")
        self.addCleanup(self.other.close)
        self.other.execute("pragma case_sensitive_like = on")
        self.other.execute("pragma foreign_keys = on")
        self.other.create_function("glob", 2, ilike, deterministic=True)

    def run_both(self, sql, parameters=()):
        result = self.db._engine.execute(Statement(sql), parameters)
        found = self.other.execute(for_sqlite(sql), parameters)
        return result, found

    def fill(self, random):
        def maybe(value):
            return None if random.random() < 0.2 else value

        for sql in SCHEMA:
            self.run_both(sql)
        for i in range(1, 7):
            row = (i, maybe(random.choice(WORDS)), maybe(random.randint(-2, 6)))
            self.run_both("insert into city values (?, ?, ?)", row)
        self.db.flush()
        for i in range(1, 16):
            row = (
                i,
                maybe(random.randint(1, 6)),
                maybe(random.randint(1, i)),
                maybe(random.choice(WORDS)),
                maybe(random.randint(-2, 10)),
                maybe(random.randint(-4, 10) / 2),
            )
            self.run_both("insert into person values (?, ?, ?, ?, ?, ?)", row)
        days = {(random.randint(1, 15), random.randint(1, 9)) for _ in range(40)}
        for person, day in sorted(days):
            row = (
                person,
                day,
                maybe(random.randint(1, 6)),
                maybe(random.choice(WORDS)),
                maybe(random.randint(-2, 10)),
            )
            self.run_both("insert into visit values (?, ?, ?, ?, ?)", row)
        for sql in INDEXES:
            if random.random() < 0.7:
                self.run_both(sql)

    def compare(self, sql, ordered):
        expected: list[tuple[Any, ...]] = self.other.execute(for_sqlite(sql)).fetchall()
        if not ordered:
            expected = sorted(expected, key=repr)
        shown = [tuple(map(normal, row)) for row in expected]
        results = every_plan(self.db, Statement(sql))
        self.assertTrue(results)
        for _, found, *_ in results:
            rows = [tuple(map(normal, row)) for row in found]
            if not ordered:
                rows, shown = sorted(rows, key=repr), sorted(shown, key=repr)
            self.assertEqual(rows, shown, sql)

    def check_queries(self, seed):
        self.fill(random.Random(seed))
        queries = Queries(seed)
        for _ in range(120):
            self.compare(*queries.query())
            self.compare(*queries.key_query())

    def check_changes(self, seed):
        self.fill(random.Random(seed))
        queries = Queries(seed)
        for _ in range(60):
            table = queries.pick(COLUMNS)
            queries.known = {n: k for n, k in COLUMNS[table].items() if k != "f"}
            where = queries.test(1).replace("score", "age")
            if queries.random.random() < 0.8:
                name = queries.pick(set(queries.known) - {"id", "day"})
                value = queries.value(queries.known[name], 1)
                sql = f"update {table} set {name} = {value} where {where}"
            else:
                sql = f"delete from {table} where {where}"
            self.change(sql)
        for table in COLUMNS:
            self.compare(f"select * from {table}", False)

    def change(self, sql):
        failed = []
        try:
            count = self.other.execute(for_sqlite(sql)).rowcount
        except sqlite3.IntegrityError:
            failed.append("sqlite")
            count = None
        try:
            _, _, count_found, *_ = self.db._engine.execute(Statement(sql), ())
        except IntegrityError as e:
            self.assertEqual(failed, ["sqlite"], f"{sql}: {e}")
        else:
            self.assertEqual((failed, count_found), ([], count), sql)


def normal(value):
    if isinstance(value, (float, Decimal)):
        return round(float(value), 6) + 0.0
    return value


for seed in range(12):

    def queries(self, seed=seed):
        self.check_queries(seed)

    def changes(self, seed=seed):
        self.check_changes(seed)

    setattr(RandomTests, f"test_queries_{seed:02}", queries)
    setattr(RandomTests, f"test_changes_{seed:02}", changes)


if __name__ == "__main__":
    unittest.main()
