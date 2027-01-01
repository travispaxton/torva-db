import ast
import re
from collections.abc import Callable, Iterable, Iterator
from dataclasses import dataclass
from datetime import date, datetime
from decimal import Decimal
from keyword import iskeyword

try:
    import torva
except ModuleNotFoundError as e:
    if e.name != "torva":
        raise
    raise ModuleNotFoundError(
        "The trigger compiler needs Torva: pip install torva",
        name=e.name,
    ) from e

from .errors import CompileError
from .names import CLASSES, SERVICES, find_clash, imported
from .wit import (
    CLASS,
    NAME,
    RANGES,
    SERVICE,
    TYPES,
    Column,
    Target,
    Wit,
    WitError,
    kebab,
    read,
)

TIMINGS = ("before", "after")
EVENTS = ("insert", "update", "delete")
PROTOCOLS = {
    f"{timing.capitalize()}{event.capitalize()}": (timing, event)
    for timing in TIMINGS
    for event in EVENTS
}
PARAMETERS = {"insert": "new", "update": "changes", "delete": "old"}
HIDDEN = ("Row", "Change", "Batch", "RowError", "Result", "loaded", "saved")
HIDDEN += ("check", "call", "fire", "unchanged")
IMPORTED = ("dataclass", "field", "date", "datetime", "Decimal", "Protocol")
SUPPLIED = {"Change", "Database", "run", *IMPORTED, *PROTOCOLS}
SUPPLIED.update(f"_{name}" for name in HIDDEN)
TEXT_TYPES = {"decimal": Decimal, "date": date, "time": str, "timestamp": datetime}
CLASS_TYPES = {
    "bool": "bool",
    "int": "s64",
    "float": "f64",
    "str": "string",
    "Decimal": "decimal",
    "date": "date",
    "datetime": "timestamp",
    "bytes": "list<u8>",
}
MISSING = re.compile(r"`?(\w+)`? has no (?:field|argument) `(\w+)`")
CLASS_WORLD = "shared-class"
PACKAGE = "package torva-db:trigger@1.0.0;\n"

IMPORTS = """
from dataclasses import dataclass, field
from datetime import date, datetime
from decimal import Decimal
from typing import Protocol
"""

CHANGE = """

@dataclass
class Change[T]:
    old: T
    new: T


{protocols}


"""

ROW = """@dataclass
class _Row:
{columns}


"""

TABLE = """@dataclass
class {table}:
{columns}
    _errors: list[str] = field(default_factory=list)

    def add_error(self, message: str) -> None:
        self._errors.append(message)


"""

FIRING = """@dataclass
class _Change:
    old: _Row | None
    new: _Row | None


@dataclass
class _Batch:
    table: str
    event: str
    changes: list[_Change]


@dataclass
class _RowError:
    change: int | None
    message: str


def _loaded(row: _Row) -> {table}:
    return {table}({row})


def _saved(row: {table}) -> _Row:
    return _Row({row})


def _call(
    trigger: {trigger},
    event: str,
    new: list[{table}],
    changes: list[Change[{table}]],
    old: list[{table}],
) -> str | None:
    try:
{calls}
        else:
            return "{trigger} does not handle this event"
    except Exception as e:
        message = str(e)
        if message == "":
            message = "the trigger failed"
        return message
    return None


def _fire(
    batch: _Batch,
    new: list[{table}],
    old: list[{table}],
    errors: list[_RowError],
) -> None:
    changes: list[Change[{table}]] = []
    given_new: list[{table}] = []
    given_old: list[{table}] = []
    given_changes: list[Change[{table}]] = []
    for change in batch.changes:
        before = change.old
        after = change.new
        if before is not None and after is not None:
            both = Change[{table}](_loaded(before), _loaded(after))
            changes.append(both)
            given_changes.append(both)
        elif after is not None:
            row = _loaded(after)
            new.append(row)
            given_new.append(row)
        elif before is not None:
            row = _loaded(before)
            old.append(row)
            given_old.append(row)
    failed = _call({trigger}(), batch.event, given_new, given_changes, given_old)
    same = len(new) == len(given_new) and len(old) == len(given_old)
    same = same and len(changes) == len(given_changes)
    if same:
        for i in range(len(new)):
            same = same and new[i] is given_new[i]
        for i in range(len(old)):
            same = same and old[i] is given_old[i]
        for i in range(len(changes)):
            same = same and changes[i] is given_changes[i]
    for both in changes:
        new.append(both.new)
        old.append(both.old)
    for i in range(len(new)):
        for message in new[i]._errors:
            errors.append(_RowError(i, message))
    for i in range(len(old)):
        for message in old[i]._errors:
            errors.append(_RowError(i, message))
    if failed is None and not same:
        failed = "a trigger can't add, remove or replace rows"
    if failed is not None:
        errors.append(_RowError(None, failed))


def _unchanged(
    rows: list[{table}],
    given: list[_Row],
    message: str,
    errors: list[_RowError],
) -> None:
    for i in range(len(rows)):
        if repr(_saved(rows[i])) != repr(given[i]):
            errors.append(_RowError(i, message))


"""

SHARED = CHANGE + ROW + TABLE + FIRING

BEFORE = """
@dataclass
class _Result:
    ok: list[_Row] | None
    err: list[_RowError] | None


def _check(i: int, row: {table}, errors: list[_RowError]) -> None:
{ranges}


def run(batch: _Batch) -> _Result:
    new: list[{table}] = []
    old: list[{table}] = []
    errors: list[_RowError] = []
    _fire(batch, new, old, errors)
    given: list[_Row] = []
    for change in batch.changes:
        row = change.old
        if row is not None:
            given.append(row)
    for i in range(len(new)):
        _check(i, new[i], errors)
    _unchanged(old, given, "old rows can't be changed", errors)
    if len(errors) > 0:
        return _Result(None, errors)
    rows: list[_Row] = []
    for saved in new:
        rows.append(_saved(saved))
    return _Result(rows, None)
"""

AFTER = """
{targets}


def run(batch: _Batch) -> list[_RowError] | None:
    new: list[{table}] = []
    old: list[{table}] = []
    errors: list[_RowError] = []
    _fire(batch, new, old, errors)
    given_new: list[_Row] = []
    given_old: list[_Row] = []
    for change in batch.changes:
        before = change.old
        after = change.new
        if before is not None:
            given_old.append(before)
        if after is not None:
            given_new.append(after)
    _unchanged(new, given_new, "saved rows can't be changed", errors)
    _unchanged(old, given_old, "old rows can't be changed", errors)
    if len(errors) > 0:
        return errors
    return None
"""

DATABASE = """
class Database(Protocol):
    @staticmethod
    def insert(rows: {rows}) -> None: ...
"""


@dataclass(frozen=True)
class Trigger:
    name: str
    table: str
    timing: str
    events: tuple[str, ...]


@dataclass(frozen=True)
class Compiled:
    wasm: bytes
    timing: str = ""
    events: tuple[str, ...] = ()


def compile_source(source: str, wit: str = "") -> Compiled:
    try:
        tree = ast.parse(source)
    except SyntaxError as e:
        raise CompileError(e.msg, (e.lineno or 1, e.offset or 1)) from e
    trigger, known = find_trigger(tree), read(wit)
    if trigger is None:
        _check_case(tree)
        return _compile_class(source, tree, wit, known)
    if not known.columns:
        raise WitError("A trigger needs the WIT of its table")
    _check_names(tree, trigger.table, known.targets)
    _check_case(tree, trigger.table, *known.targets)
    used = used_names(tree, known.targets)
    targets = _targets(tree, trigger, known.targets)
    columns = named(known.columns, used)
    shared = (
        (IMPORTS + SHARED + (BEFORE if trigger.timing == "before" else AFTER))
        .replace("{protocols}", "\n\n".join(protocols()))
        .replace("{targets}", "\n\n".join(target_classes(targets, used)))
        .replace("{columns}", declared(columns))
        .replace("{row}", ", ".join(f"row.{name}" for name, _ in columns))
        .replace("{ranges}", _lines(4, _ranges(columns)))
        .replace("{calls}", _lines(8, _calls(trigger)))
        .replace("{table}", trigger.table)
        .replace("{trigger}", trigger.name)
    )
    imports = {
        f"Database.insert(list[{row.name}])": f"{row.interface}.insert"
        for row in targets
    }
    world = f"{trigger.timing}-trigger"
    try:
        wasm = _component(source, shared, wit, known, world, imports=imports)
    except CompileError as e:
        rows = {row.name: row.columns for row in targets}
        hint = _hint(str(e), {**rows, trigger.table: known.columns})
        if not hint:
            raise
        raise CompileError(f"{e}{hint}", e.position) from e
    return Compiled(wasm, trigger.timing, trigger.events)


def _hint(message: str, rows: dict[str, tuple[Column, ...]]) -> str:
    if (missing := MISSING.search(message)) is None:
        return ""
    row, name = missing.groups()
    for column in rows.get(row, ()):
        if column.wit == kebab(name).replace("--", "-"):
            return f": use `{column.source_name}`"
    return ""


def resolver(known: Wit) -> Callable[[str, str], str | None]:
    def resolve(module: str, name: str) -> str | None:
        if module == CLASSES:
            kind, prefix, interfaces = "class", CLASS, known.classes
        elif module == SERVICES:
            kind, prefix, interfaces = "service", SERVICE, known.services
        else:
            return None
        interface = f"{prefix}{kebab(name)}"
        if interface not in interfaces:
            raise ImportError(f"The WIT has no {kind} {name}")
        return interface

    return resolve


def _component(
    source: str, shared: str, wit: str, known: Wit, world: str, **names: dict[str, str]
) -> bytes:
    try:
        return torva.component(
            f"{source}\n{shared}",
            wit,
            world,
            types=TEXT_TYPES,
            resolve=resolver(known),
            **names,
        )
    except torva.CompileError as e:
        line, column = e.line or 1, e.column or 1
        if line > len(source.splitlines()):
            line, column = 1, 1
        raise CompileError(e.message, (line, column)) from e
    except ValueError as e:
        raise WitError(str(e)) from e


def _compile_class(source: str, tree: ast.Module, wit: str, known: Wit) -> Compiled:
    if services := imported(tree.body, SERVICES):
        message = "Only a trigger can use a service"
        raise CompileError(message, _position(services[0]))
    shared = _shared_class(tree)
    if NAME.fullmatch(kebab(shared.name)) is None:
        raise CompileError(f"{shared.name} can't be shared", _position(shared))
    interface = f"{CLASS}{kebab(shared.name)}"
    if interface in known.classes:
        raise WitError(f"The WIT already has {shared.name}")
    functions, used = [], set()
    for item in shared.body:
        if isinstance(item, ast.FunctionDef) and not item.name.startswith("_"):
            functions.append(f"  {_shared_function(item, used)}")
    if not functions:
        message = f"{shared.name} has no functions to share"
        raise CompileError(message, _position(shared))
    records = (f"  record {kind} {{ {kind}: string }}" for kind in sorted(used))
    lines = (f"interface {interface} {{", *records, *functions, "}")
    text = "\n".join((wit or PACKAGE, *lines, class_world(known, interface)))
    exports = {shared.name: interface}
    wasm = _component(source, IMPORTS, text, known, CLASS_WORLD, exports=exports)
    return Compiled(wasm)


def class_world(known: Wit, exported: str = "") -> str:
    lines = [f"  import {name};" for name in known.classes]
    if exported:
        lines.append(f"  export {exported};")
    return "\n".join((f"world {CLASS_WORLD} {{", *lines, "}\n"))


def _shared_class(tree: ast.Module) -> ast.ClassDef:
    classes = [item for item in tree.body if isinstance(item, ast.ClassDef)]
    protocols = {
        item.name
        for item in classes
        if any(
            isinstance(base, ast.Name) and base.id == "Protocol" for base in item.bases
        )
    }
    found = [
        item
        for item in classes
        if not item.decorator_list
        and item.name not in protocols
        and all(
            isinstance(base, ast.Name) and base.id in protocols for base in item.bases
        )
    ]
    if not found:
        message = (
            "A trigger is a class such as TidyOrder(BeforeInsert[Order]), "
            "and a shared class has static methods"
        )
        raise CompileError(message, (1, 1))
    if len(found) > 1:
        message = "A file can only have one shared class"
        raise CompileError(message, _position(found[1]))
    return found[0]


def _shared_function(function: ast.FunctionDef, used: set[str]) -> str:
    name = _shared_name(function.name, function)
    match function.decorator_list:
        case [ast.Name(id="staticmethod")]:
            pass
        case _:
            message = f"{function.name} needs @staticmethod to be shared"
            raise CompileError(message, _position(function))
    if function.args.defaults:
        message = "A shared function can't have default values"
        raise CompileError(message, _position(function.args.defaults[0]))
    parameters = {}
    for parameter in function.args.args:
        shown = _shared_name(parameter.arg, parameter)
        if parameter.annotation is None:
            message = f"{parameter.arg} needs a type"
            raise CompileError(message, _position(parameter))
        parameters[shown] = _shared_type(parameter.annotation, used)
    given = ", ".join(f"%{name}: {type}" for name, type in parameters.items())
    match function.returns:
        case None:
            message = f"{function.name} needs a return type"
            raise CompileError(message, _position(function))
        case ast.Constant(value=None):
            return f"%{name}: func({given});"
        case returned:
            return f"%{name}: func({given}) -> {_shared_type(returned, used)};"


def _shared_name(name: str, node: ast.FunctionDef | ast.arg) -> str:
    shown = kebab(name)
    if NAME.fullmatch(shown) is None:
        raise CompileError(f"{name} can't be shared", _position(node))
    expected = shown.replace("-", "_")
    if iskeyword(expected):
        expected += "_"
    if name != expected:
        raise CompileError(f"{name} should be called {expected}", _position(node))
    return shown


def _shared_type(
    node: ast.expr, used: set[str], lists: bool = True, options: bool = True
) -> str:
    match node:
        case ast.Name(id=name) if name in CLASS_TYPES:
            type = CLASS_TYPES[name]
            if type in TEXT_TYPES:
                used.add(type)
            return type
        case ast.Subscript(value=ast.Name(id="list"), slice=element) if lists:
            return f"list<{_shared_type(element, used, False)}>"
        case ast.BinOp(left=inner, op=ast.BitOr(), right=ast.Constant(value=None)) if (
            options
        ):
            return f"option<{_shared_type(inner, used, False, False)}>"
    message = f"A shared function can't have the type {ast.unparse(node)}"
    raise CompileError(message, _position(node))


def protocols() -> Iterator[str]:
    types = {"insert": "list[T]", "update": "list[Change[T]]", "delete": "list[T]"}
    for name, (timing, event) in PROTOCOLS.items():
        given = f"{PARAMETERS[event]}: {types[event]}"
        yield (
            f"class {name}[T](Protocol):\n"
            f"    def {timing}_{event}(self, {given}) -> None: ...\n"
        )


def _calls(trigger: Trigger) -> Iterator[str]:
    for i, event in enumerate(trigger.events):
        yield f'{"elif" if i else "if"} event == "{event}":'
        yield f"    trigger.{trigger.timing}_{event}({PARAMETERS[event]})"


def find_trigger(tree: ast.Module) -> Trigger | None:
    found = None
    for item in tree.body:
        if not isinstance(item, ast.ClassDef):
            continue
        tables, timings, events = set(), set(), set()
        for base in item.bases:
            match base:
                case ast.Subscript(
                    value=ast.Name(id=name), slice=ast.Name(id=table)
                ) if name in PROTOCOLS:
                    timing, event = PROTOCOLS[name]
                    tables.add(table)
                    timings.add(timing)
                    for wrong, message in (
                        (len(tables) > 1, "A trigger can only be for one table"),
                        (len(timings) > 1, "A trigger is either before or after"),
                        (event in events, f"{name} is there twice"),
                    ):
                        if wrong:
                            raise CompileError(message, _position(base))
                    events.add(event)
        if not events:
            continue
        if found is not None:
            raise CompileError("A file can only have one trigger", _position(item))
        ordered = tuple(event for event in EVENTS if event in events)
        found = Trigger(item.name, tables.pop(), timings.pop(), ordered)
    return found


def _check_names(tree: ast.Module, table: str, targets: Iterable[str]) -> None:
    if table in SUPPLIED:
        raise CompileError(f"{table} can't be the name of the table's class", (1, 1))
    if table in targets:
        message = (
            f"{table} is also a table this trigger can insert into: "
            "use another name for the rows it receives"
        )
        raise CompileError(message, (1, 1))
    named = [
        (item.name, _position(item))
        for item in tree.body
        if isinstance(item, (ast.ClassDef, ast.FunctionDef))
    ]
    named += [
        (alias.name, _position(alias))
        for alias in imported(tree.body, CLASSES, SERVICES)
    ]
    for name, position in named:
        if name in SUPPLIED | {table, *targets}:
            message = f"{name} is a name that triggers already have"
            raise CompileError(message, position)


def _check_case(tree: ast.Module, *names: str) -> None:
    if (clash := find_clash(tree.body, names)) is not None:
        node, message = clash
        raise CompileError(message, (1, 1) if node is None else _position(node))


def _targets(
    tree: ast.Module, trigger: Trigger, known: dict[str, Target]
) -> list[Target]:
    names = {node.id for node in ast.walk(tree) if isinstance(node, ast.Name)}
    targets = [
        row for name, row in known.items() if name in names and name not in SUPPLIED
    ]
    if trigger.timing == "before":
        targets = []
    for node in ast.walk(tree):
        match node:
            case ast.Name(id="Database") if trigger.timing == "before":
                message = "Only an after trigger can insert rows"
                raise CompileError(message, _position(node))
            case ast.Name(id="Database") if not targets:
                shown = " or ".join(f"list[{name}]" for name in known)
                message = f"Database.insert needs {shown or 'a table in the WIT'}"
                raise CompileError(message, _position(node))
            case ast.Call(func=ast.Name(id=name), args=[first, *_]) if any(
                name == row.name for row in targets
            ):
                message = f"{name} takes its columns by name"
                raise CompileError(message, _position(first))
    return targets


def target_classes(targets: Iterable[Target], used: set[str]) -> Iterator[str]:
    names = []
    for row in targets:
        columns = named(row.columns, used)
        columns.sort(key=lambda named: named[1].nullable)
        fields = (
            f"{field} = None" if field.endswith(" | None") else field
            for field in _fields(columns)
        )
        yield f"@dataclass\nclass {row.name}:\n{_lines(4, fields)}\n"
        names.append(f"list[{row.name}]")
    if names:
        yield DATABASE.replace("{rows}", " | ".join(names))


def _position(node: ast.stmt | ast.expr | ast.arg | ast.alias) -> tuple[int, int]:
    return node.lineno, node.col_offset + 1


def used_names(tree: ast.Module, targets: Iterable[str]) -> set[str]:
    targets, used = set(targets), set()
    classes = {alias.name for alias in imported(tree.body, CLASSES, SERVICES)}
    for node in ast.walk(tree):
        match node:
            case ast.Attribute(value=ast.Name(id=owner)) if owner in classes:
                pass
            case ast.Attribute(attr=name):
                used.add(name)
            case ast.Call(func=ast.Name(id=name), keywords=given) if name in targets:
                used.update(keyword.arg for keyword in given if keyword.arg)
    return used - {"add_error"}


def named(columns: Iterable[Column], used: set[str]) -> list[tuple[str, Column]]:
    found = []
    for column in columns:
        if "__" in column.source_name:
            found.append((column.source_name, column))
            continue
        snake = column.wit.replace("-", "_")
        if snake != column.name and {snake, column.name} <= used:
            message = f"{snake} and {column.name} are one column: use one of them"
            raise CompileError(message, (1, 1))
        name = snake if snake in used else column.name
        found.append((f"{name}_" if iskeyword(name) else name, column))
    return found


def _lines(indent: int, lines: Iterable[str]) -> str:
    return "\n".join(" " * indent + line for line in lines)


def declared(columns: Iterable[tuple[str, Column]]) -> str:
    return _lines(4, _fields(columns))


def _fields(columns: Iterable[tuple[str, Column]]) -> Iterator[str]:
    for name, column in columns:
        yield f"{name}: {TYPES[column.type]}{' | None' if column.nullable else ''}"


def _ranges(columns: Iterable[tuple[str, Column]]) -> Iterator[str]:
    for i, (name, column) in enumerate(columns):
        if column.type not in RANGES:
            continue
        allowed, value = RANGES[column.type], f"value{i}"
        test = f"{value} < {allowed.start}"
        if allowed.stop <= 1 << 63:
            test += f" or {value} >= {allowed.stop}"
        yield f"{value} = row.{name}"
        yield f"if {f'{value} is not None and ' if column.nullable else ''}({test}):"
        yield f'    errors.append(_RowError(i, f"{name} is out of range: {{{value}}}"))'
    yield "pass"
