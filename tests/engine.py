from contextlib import contextmanager

from torva_db._rust import Catalog, set_settings

SYSTEM = Catalog.system()
FIRST_ID = 100
FIRST_COLUMN_ID = 1000
current = {}


@contextmanager
def settings(**given):
    global current
    previous, current = current, current | given
    set_settings(**current)
    try:
        yield
    finally:
        current = previous
        set_settings(**previous)


def failing(step, error, table=None):
    def probe(reached, on, *_):
        if reached == step and table in (None, on):
            raise error

    return settings(probe=probe)


@contextmanager
def watched(step="run"):
    found = []

    def probe(reached, *given):
        if reached == step:
            found.append(given)

    with settings(probe=probe):
        yield found


def every_plan(database, statement):
    results = []
    while True:
        try:
            result = database._engine.execute(statement, (), len(results))
        except IndexError:
            return results
        results.append(result)


def numbers(database):
    rows = database.table("catalog.sequences").scan()
    return [row for row in rows if row["table_id"] >= FIRST_ID]


def table_tree(table):
    return table._engine.inspect().trees[table._id]


def index_tree(table, name):
    return table._engine.inspect().index_trees(table._id)[name]


def check_indexes(table):
    table._engine.inspect().check_indexes(table._id)
