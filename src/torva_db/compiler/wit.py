import re
from collections.abc import Iterable
from dataclasses import dataclass
from keyword import iskeyword

from .._rust import read_wit

NEW_WORD = re.compile(r"(?<=[a-z0-9])(?=[A-Z])|(?<=[A-Z])(?=[A-Z][a-z])")
NAME = re.compile(r"[a-z][a-z0-9]*(-[a-z0-9]+)*")
TABLE = "table-"
CLASS = "class-"
SERVICE = "service-"
RANGES = {
    **{f"s{bits}": range(-(1 << (bits - 1)), 1 << (bits - 1)) for bits in (8, 16, 32)},
    **{f"u{bits}": range(1 << bits) for bits in (8, 16, 32, 64)},
}
TYPES = {
    "bool": "bool",
    **dict.fromkeys((*RANGES, "s64"), "int"),
    **dict.fromkeys(("f32", "f64"), "float"),
    "string": "str",
    "decimal": "Decimal",
    "date": "date",
    "time": "str",
    "timestamp": "datetime",
    "list<u8>": "bytes",
}


class WitError(Exception):
    pass


@dataclass(frozen=True)
class Column:
    name: str
    wit: str
    type: str
    nullable: bool
    source_name: str


@dataclass(frozen=True)
class Target:
    name: str
    columns: tuple[Column, ...]
    interface: str


@dataclass(frozen=True)
class Wit:
    columns: tuple[Column, ...]
    targets: dict[str, Target]
    classes: tuple[str, ...]
    services: tuple[str, ...]


def kebab(name: str) -> str:
    return NEW_WORD.sub("_", name).strip("_").replace("_", "-").lower()


def read(text: str) -> Wit:
    try:
        interfaces = read_wit(text) if text.strip() else []
    except ValueError as e:
        raise WitError(f"The WIT is wrong: {e}") from e
    rows = {name: _columns(row) for name, row in interfaces if row is not None}
    targets = {}
    for interface, columns in rows.items():
        if "/" not in interface and not interface.startswith(TABLE):
            continue
        name = _joined(re.split("[-:/]", interface.removeprefix(TABLE)))
        if name in targets:
            raise WitError(f"Two tables of the WIT are both called {name}")
        targets[name] = Target(name, columns, interface)
    classes, services = (
        tuple(name for name, _ in interfaces if name.startswith(kind))
        for kind in (CLASS, SERVICE)
    )
    return Wit(rows.get("types", ()), targets, classes, services)


def _joined(words: Iterable[str]) -> str:
    return "".join(word[0].upper() + word[1:] for word in words)


def _source_name(wit: str, docs: str) -> str:
    for comment in docs.splitlines():
        parts = [kebab(part) for part in comment.split("__")]
        shown = "-".join(parts)
        if len(parts) == 2 and wit in (shown, f"c{shown}"):
            return (wit.removesuffix(shown) + "__".join(parts)).replace("-", "_")
    name = wit.replace("-", "_")
    return f"{name}_" if iskeyword(name) else name


def _columns(fields: Iterable[tuple[str, str, str]]) -> tuple[Column, ...]:
    found = []
    for wit, type, docs in fields:
        first, *others = wit.split("-")
        name = first + _joined(others)
        inner = type.removeprefix("option<")
        nullable = inner != type
        if nullable:
            inner = inner.removesuffix(">")
        if inner not in TYPES:
            raise WitError(f"{wit} has a type that Torva can't use: {type}")
        found.append(Column(name, wit, inner, nullable, _source_name(wit, docs)))
    return tuple(found)
