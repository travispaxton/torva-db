# Torva DB

An embedded database for Python. It runs inside your program and keeps its data in a folder, with no server to set up.

- **Two ways in:** SQL through the standard Python database interface (DB-API 2.0), or direct table methods without SQL.
- **Typed tables:** 14 fixed types plus `string`, `bytes` and `decimal(p,s)`, with foreign keys, unique constraints and computed columns.
- **Safe with many writers:** transactions and savepoints that work across threads and processes. Committed data survives a crash or a power loss.
- **Fast lookups:** secondary indexes and full-text search.
- **Users and permissions:** groups, sharing, and rules that decide who sees and changes each row and field.
- **Built-in upkeep:** rows that expire, and automatic IDs such as `ORD-00042`.
- **Triggers in any language:** they run as sandboxed WebAssembly, and can be written in a typed subset of Python, in Rust, or in any other language that compiles to a WebAssembly component.

> **Early version.** The file format can still change. A 0.x release may not open a database made by an earlier one.

## Install

torva_db needs Python 3.15 or later, on macOS or Linux. Windows isn't supported yet.

It isn't on PyPI yet. Download the wheel for your system from the [releases page](https://github.com/travispaxton/torva-db/releases) and install that file:

```sh
pip install ./torva_db-*.whl
```

To write triggers in Python, also install the compiler:

```sh
pip install torva
```

## Use SQL

```python
from decimal import Decimal

import torva_db

with torva_db.connect("shop.db") as connection:
    connection.execute("""
        create table Users (
            id int auto primary key,
            name text not null,
            email text not null constraint by_email unique
        )
    """)
    connection.execute("""
        create table Orders (
            id text auto mask 'ORD-#####' primary key,
            userId int not null constraint user references Users on delete cascade,
            product text not null,
            price decimal(12,2) not null,
            tax decimal(12,2) as (round(price * 0.2, 2)),
            index by_user (userId)
        )
    """)
    connection.execute(
        "insert into Users (name, email) values (?, ?)", ("Ada", "ada@example.com")
    )
    connection.execute(
        "insert into Orders (userId, product, price) values (?, ?, ?)",
        (1, "desk", Decimal("120.00")),
    )
    connection.commit()

    cursor = connection.execute("""
        select o.id, u.name, o.price, o.tax
        from Orders o join Users u on o.userId = u.id
        where u.name ilike 'a%'
    """)
    print(cursor.fetchall())
```

```text
[('ORD-00001', 'Ada', Decimal('120.00'), Decimal('24.00'))]
```

`connect` creates the database if there isn't one. As DB-API requires, changes are kept only after `commit()`, unless you pass `autocommit=True`. A connection with that joins a transaction that its thread has already opened on the same `Database`, also as another user.

SQL here differs from other databases in a few ways:

- A join must follow a foreign key.
- Constraints and indexes always need a name.
- Names are case sensitive, but two names can't differ only by case.
- The name of a schema has only the characters `a-z` and `0-9`, and starts with a letter.
- `__` is only allowed once, in the name of a table or a column. Use it to mark one that belongs to a package or plugin, such as the table `crm__Account` or the column `sales__Region`.
- Subqueries and `union` aren't supported.

Put `explain` before a `select`, `update` or `delete` to see how it will run.

## Use tables directly

```python
from torva_db import Column, Database, Index, KeyRange

with Database.create("places.db") as db:
    places = db.create_table(
        "Places",
        [
            Column("id", "uint32", auto=True),
            Column("country", "string"),
            Column("city", "string"),
            Column("note", "string", nullable=True),
        ],
        primary_key=["id"],
        indexes=[
            Index("by_place", ("country", "city")),
            Index("by_words", ("city", "note"), text=True),
        ],
    )
    with db.transaction():
        places.insert(
            [
                {"country": "CA", "city": "Toronto", "note": "by the lake"},
                {"country": "CA", "city": "Ottawa"},
                {"country": "US", "city": "Reno"},
            ]
        )

    print(places.get((1,)))
    print(list(places.scan(KeyRange.prefix("CA"), ["city"], index="by_place")))
    print(list(places.scan(columns=["city"], ilike={"city": "%O"})))
    print(list(places.search("by_words", "lake", ["city"])))
```

```text
{'id': 1, 'country': 'CA', 'city': 'Toronto', 'note': 'by the lake'}
[{'city': 'Ottawa'}, {'city': 'Toronto'}]
[{'city': 'Toronto'}, {'city': 'Reno'}]
[{'city': 'Toronto'}]
```

`Database.create` makes a new database and `Database.open` opens an existing one. A column needs a value unless it is `nullable`, has a `default`, or is `auto` or computed.

To change an existing column, use `db.alter_table("Places", SetNullable("note", False))`, or in SQL `alter table Places alter column note set not null`. It is refused if a row has no value there.

By default, one bad row undoes the whole call. With `all_or_none=False`, the good rows are saved and you get one result per row, with its errors.

## Users and permissions

torva_db can decide who may see and change each row, down to single fields. You sign people in yourself and tell the database who is asking. It has no passwords.

Every table can have rules, which build on three things:

- **Relations** you grant on a row, such as `viewer`, to a user or a group. A group can hold other groups.
- **Foreign keys** to `catalog.users` or `catalog.groups`, which mean "is this user" or "is in this group".
- **Permissions on a parent row**, such as `folder.view`.

```python
from torva_db import Access, Column, Database, FieldAccess, ForeignKey

with Database.create("files.db", full_access=True) as db:
    ada, bob = db.create_user("Ada"), db.create_user("Bob")
    staff = db.create_group("Staff")
    db.add_member(staff, user=bob)

    folders = db.create_table(
        "Folders",
        [Column("id", "int32"), Column("ownerId", "int64")],
        ["id"],
        [ForeignKey("owner", ("ownerId",), "catalog.users", ("id",))],
    )
    db.set_access(
        "Folders",
        Access(
            relations={"viewer": "owner"},
            permissions={"view": "viewer or owner", "edit": "owner"},
        ),
    )

    files = db.create_table(
        "Files",
        [
            Column("id", "int32"),
            Column("folderId", "int32"),
            Column("name", "string"),
            Column("cost", "int32", nullable=True),
        ],
        ["id"],
        [ForeignKey("folder", ("folderId",), "Folders", ("id",))],
    )
    db.set_access(
        "Files",
        Access(
            permissions={
                "view": "folder.view",
                "create": "folder.edit",
                "edit": "folder.edit",
                "delete": "folder.edit",
            },
            fields={"cost": FieldAccess(view="folder.edit", edit="folder.edit")},
        ),
    )

    folders.insert([{"id": 1, "ownerId": ada}, {"id": 2, "ownerId": ada}])
    files.insert(
        [
            {"id": 1, "folderId": 1, "name": "plan", "cost": 50},
            {"id": 2, "folderId": 2, "name": "diary", "cost": 5},
        ]
    )

    db.as_user(ada).table("Folders").grant((1,), "viewer", group=staff)

    print(list(db.as_user(bob).table("Files").scan()))
    print(files.allows((1,), "edit", user=bob))
    print(files.allowed_users((1,), "view"))
```

```text
[{'id': 1, 'folderId': 1, 'name': 'plan', 'cost': None}]
False
[1, 2]
```

`db.as_user(id)` gives a database that only does what that user may do. For SQL, use `torva_db.connect("files.db", user=bob)`.

A rule is made of names, `and`, `or`, `not`, parentheses, `true` and `false`. The permissions `view`, `create`, `edit` and `delete` control what happens to rows. You can add others with any name, to use in rules or to check with `allows`. Inside a rule, write `"create"` and `"delete"` in double quotes, because they are SQL words.

The text after a relation, `owner` in `{"viewer": "owner"}`, says who may grant it. Leave it empty to allow only full access. `creator="viewer"` grants that relation to whoever adds a row.

What to expect:

- **Someone must be named.** Once any table has rules, using the database needs a user or `full_access=True`.
- **Tables are closed by default.** A user can't touch a table with no rules, the `catalog` schema or any definition, and can't use `explain`.
- **Hidden rows act as if they don't exist**, except when a new row needs the same unique value or a delete is refused because of them. Those errors show that something is there, but not what.
- **Hidden fields read as null**, also inside `where` and `order by`. A computed column is hidden along with the fields it uses, unless it has a rule of its own.
- **Triggers and cascading deletes run with full access.**
- **Users, groups, grants and rules have no SQL statements.** Use the methods of `Database` and `Table`.

To know when a cached result is out of date, compare change numbers. `cursor.changes` has one for every table that a query depended on, and `db.table_changes()` gives the current ones. If a number differs, the table may have changed; if it is the same, it hasn't. The one exception is rows that expire: they disappear from results first, and the number changes only once they are deleted.

## Types

| Kind | Types | Also accepted in SQL |
| --- | --- | --- |
| Boolean | `bool` | `boolean` |
| Whole numbers | `int8` `int16` `int32` `int64`, `uint8` `uint16` `uint32` `uint64` | `smallint` `int` `integer` `bigint` |
| Exact decimals | `decimal(p,s)`, up to 38 digits | `numeric(p,s)` |
| Floating point | `float32` `float64` | `real` `double precision` |
| Text and data | `string` `bytes` | `text` `varchar` `blob` `bytea` |
| Dates and times | `date` `time` `timestamp` | |

A `timestamp` must have a time zone. It is stored in UTC.

## Triggers

A trigger is a WebAssembly component that gets changed rows in batches. A `before` trigger can change or refuse rows, and an `after` trigger can add rows to other tables. The database only takes the compiled file, and checks it against the table before saving it.

This one refuses prices below zero. Save it as `check_price.py`:

```python
class CheckPrice(BeforeInsert[Item]):
    def before_insert(self, new: list[Item]) -> None:
        for item in new:
            if item.price < 0:
                item.add_error("the price is below zero")
```

`BeforeInsert` and the row class, here `Item` for the table `Items`, need no import. Write column names in snake case: `placedOn` is `placed_on`, and `sales__Region` is `sales__region`. Export a description of the table, compile the trigger against it, then add it:

```python
from pathlib import Path

from torva_db import Column, Database

with Database.create("items.db") as db:
    items = db.create_table(
        "Items", [Column("id", "int32"), Column("price", "int32")], ["id"]
    )
    Path("items.wit").write_text(items.trigger_wit())
```

```sh
tvc check_price.py --wit items.wit -o check_price.wasm
```

```python
from pathlib import Path

from torva_db import Database

with Database.open("items.db") as db:
    wasm = Path("check_price.wasm").read_bytes()
    db.create_trigger("Items", "check_price", wasm, ["insert"])
```

As in the database, names are case sensitive, but can't differ only by case: the fields and methods of one class, or the classes of a file, together with the row classes and shared classes it uses. A field can still have the name of a class, as in `account: Account`. `torva_db.compiler.find_clash(body, names)` checks other Python for the same.

A class that triggers share, saved with `create_class`, has static methods. It can be based on `Protocol` classes in its file, and is then checked to have their methods.

Leave out columns that the trigger shouldn't know about with `items.trigger_wit(hidden=["price"])`. The trigger keeps their values as they are.

For an editor, `torva_db.compiler.analyze_source(source, wit)` takes the same source and description as `compile_source`, and gives the type of each expression and what each class has. The code can be unfinished.

### Limits

Triggers can only use so much memory and computing. All the triggers that one call starts share one allowance, including triggers started by other triggers. Every call gets a new allowance, also inside a transaction.

| `TriggerLimits` | Default | Meaning |
| --- | --- | --- |
| `memory_bytes` | 256 MiB | the most memory in use at once |
| `fuel` | 100,000,000 | computing steps for the call |
| `fuel_per_row` | 100,000 | more steps for each row the call itself gives to a trigger |
| `depth` | 16 | how many `after` triggers can start each other |

Set them for the whole database when you open it, for a block of calls, or for one SQL statement. Anything you leave out keeps its value. A block only affects its own thread, and its limits can also be higher than those of the database.

```python
from torva_db import Database, TriggerLimits

with Database.open("items.db", limits=TriggerLimits(fuel=50_000_000)) as db:
    with db.trigger_limits(TriggerLimits(fuel=5_000_000, depth=2)):
        db.table("Items").insert([{"id": 1, "price": 5}])
```

In SQL, it is `cursor.execute(sql, values, limits=TriggerLimits(depth=2))`.

### Time

`clock` is a function that returns the current time. It is used by SQL `now()`, by expiring rows and by triggers, so a test can set the time:

```python
db = Database.open("items.db", clock=lambda: datetime(2030, 1, 1, tzinfo=UTC))
```

A trigger reads it with `Clock.now()`, after `from torva_db.services import Clock`. The time stays the same during one run of a trigger.

### Services

A trigger can't reach the network, files or your program. To let it call something, write a class and pass an object of it as a service. The type hints decide how triggers see it:

```python
from torva_db import Column, Database, after_commit


class Shop:
    def discount(self, name: str) -> int:
        return 10 if name == "desk" else 0

    @after_commit
    def announce(self, name: str, price: int) -> None:
        print("new:", name, price)


with Database.create("shop.db", services={"Shop": Shop()}) as db:
    items = db.create_table(
        "Items",
        [Column("id", "int32"), Column("name", "string"), Column("price", "int32")],
        ["id"],
    )
    wit = items.trigger_wit(services=["Shop"])
```

A trigger compiled with that description can import the service. This one, in `announce.py`, is added as an `after` trigger for `insert`:

```python
from torva_db.services import Shop


class Announce(AfterInsert[Item]):
    def after_insert(self, new: list[Item]) -> None:
        for item in new:
            Shop.announce(item.name, item.price - Shop.discount(item.name))
```

- **Types:** `bool`, `int`, `float`, `str`, `bytes`, `Decimal`, `date`, `time` and `datetime`, each also with `| None`, and lists of those. In Torva, a `time` is a `str`.
- **Every public method can be called by triggers**, and needs type hints and snake case names.
- **Errors:** an exception in a service is a `RuntimeError` in the trigger. If the trigger doesn't catch it, the change is refused.
- **Tests** can pass an object of another class with the same methods.
- **The database needs the same services each time you open it.** Without one, the triggers that use it fail.
- **A service can't use the database that called it**, and the database stays locked while it runs. Keep these methods quick.

### Callouts

Anything slow, or that can't be undone, such as sending an email, belongs in a method marked with `@after_commit`. Only `after` triggers can call it. The call is saved with the transaction, so a rollback removes it, and nothing runs until you ask:

```python
for result in db.run_callouts():
    print(result.service, result.function, result.error)
```

Run this after your commits, or from a separate worker. **If you never call it, nothing is sent.** Only one thread or process runs callouts at a time, in the order they were saved. The database isn't locked meanwhile, and a callout can use it.

A callout that fails stays saved and is tried again by the next `run_callouts()`. If the program stops at the wrong moment, a callout can run twice, so give the other side a way to notice, such as the ID of the row. `catalog.callouts` lists the ones that are waiting, and `db.drop_callout(id)` removes one.

### Other languages

The [examples](https://github.com/travispaxton/torva-db/tree/main/examples) folder has the same triggers written in Torva and in Rust. [Torva](https://github.com/travispaxton/torva) is the compiler for the typed subset of Python.

## Files on disk

A database is a folder:

```text
shop.db/
├── root.json               which files are in use
├── root.lock               lets one process at a time read or write
├── callouts.lock           lets one process at a time run callouts
├── 00000021.wal            changes since the last flush
├── catalog/                torva_db's own tables
│   ├── 1-00000002.vst
│   └── ...
└── public/                 one folder per schema
    ├── 100-00000013.vst    table 100, file 13
    ├── 101-00000014.vst    index 101, file 14
    └── ...
```

Each table and each index has its own ID and its own `.vst` files. IDs from 100 up are yours, and lower ones belong to the `catalog` schema. To see which ID is which, read `catalog.tables` and `catalog.indexes`. The second number is unique within the database and only goes up.

A commit is added to the `.wal` file. When that file reaches 8 MiB, or when you call `flush()`, the changes move to new `.vst` files and a new `.wal` starts. A `.vst` file never changes once written. When a table or index has 8 of them, the next flush merges them into one. A small database may have only a `.wal` file and no `.vst` files yet.

[The file format](https://github.com/travispaxton/torva-db/blob/main/docs/file-format.md) describes what is inside each file, byte by byte.

## Development

The database is written in Rust, with a thin Python layer on top. You need [uv](https://docs.astral.sh/uv/) and Rust.

```sh
uv sync
uv run python -m unittest
```

The power loss tests can take hours, so run a single module with, for example, `uv run python -m unittest tests.test_sql`. To run one part in four of the power loss tests, set `POWER_LOSS_PART=0/4`.

### Source files

```text
src/torva_db/
├── dbapi.py        connections and cursors
├── database.py     databases, tables and transactions, as Python objects
├── catalog.py      columns, indexes, keys and changes, as Python objects
├── hosting.py      trigger limits and services
├── errors.py       errors
└── compiler/       the tvc command
rust/
├── storage/        root.json, .wal and .vst files
├── engine/         transactions, locking, rows, indexes, foreign keys and access checks
├── sql/            SQL parser, planner and executor
├── trigger/        checks and runs WebAssembly triggers
├── python/         what Python calls
├── catalog.rs      definitions of tables, columns, indexes and keys
├── access.rs       access rules
├── system.rs       the tables of the catalog schema
├── computed.rs     computed columns
├── codec.rs        how rows and keys are packed into bytes
├── value.rs        types and values
├── number.rs       decimals
├── moment.rs       dates and times
└── text.rs         LIKE patterns and full-text search
tests/              tests, with the source of their triggers
examples/           triggers in each language
spec/               a TLA+ model of how data is saved
```

## License

[MIT](https://github.com/travispaxton/torva-db/blob/main/LICENSE)
