from collections.abc import Mapping
from dataclasses import dataclass, field
from datetime import timedelta
from typing import Any

ON_DELETE = ("restrict", "cascade", "set null")


@dataclass(frozen=True)
class Column:
    name: str
    type: str
    nullable: bool = False
    default: Any = None
    auto: bool = False
    mask: str = ""
    computed: str = ""


@dataclass(frozen=True)
class AddColumn:
    column: Column


@dataclass(frozen=True)
class DropColumn:
    name: str


@dataclass(frozen=True)
class RenameColumn:
    old: str
    new: str


@dataclass(frozen=True)
class ForeignKey:
    name: str
    columns: tuple[str, ...]
    table: str
    references: tuple[str, ...]
    on_delete: str = "restrict"

    def __post_init__(self):
        for part in ("columns", "references"):
            if isinstance(getattr(self, part), str):
                raise TypeError(f"{part} must be a collection of names, not a string")
            object.__setattr__(self, part, tuple(getattr(self, part)))
        if self.on_delete not in ON_DELETE:
            raise ValueError(f"on_delete must be one of: {', '.join(ON_DELETE)}")


@dataclass(frozen=True)
class SetNullable:
    name: str
    nullable: bool

    def __post_init__(self):
        if not isinstance(self.nullable, bool):
            raise TypeError(f"nullable must be a bool, not {self.nullable!r}")


Change = AddColumn | DropColumn | RenameColumn | SetNullable


@dataclass(frozen=True)
class Index:
    name: str
    columns: tuple[str, ...]
    unique: bool = False
    text: bool = False

    def __post_init__(self):
        if isinstance(self.columns, str):
            raise TypeError("columns must be a collection of names, not a string")
        object.__setattr__(self, "columns", tuple(self.columns))
        if self.unique and self.text:
            raise ValueError(f"A text index cannot be unique: {self.name}")


@dataclass(frozen=True)
class TTL:
    column: str
    after: timedelta


@dataclass(frozen=True)
class Trigger:
    name: str
    events: tuple[str, ...]
    timing: str = "before"
    update_of: tuple[str, ...] = ()
    inserts: tuple[str, ...] = ()
    classes: tuple[str, ...] = ()


@dataclass(frozen=True)
class User:
    id: int
    name: str
    disabled: bool = False


@dataclass(frozen=True)
class Group:
    id: int
    name: str


@dataclass(frozen=True)
class Grant:
    relation: str
    user: int | None = None
    group: int | None = None


@dataclass(frozen=True)
class FieldAccess:
    view: str = ""
    edit: str = ""


@dataclass(frozen=True)
class Access:
    permissions: Mapping[str, str]
    relations: Mapping[str, str] = field(default_factory=dict)
    fields: Mapping[str, FieldAccess] = field(default_factory=dict)
    creator: str = ""

    def __post_init__(self):
        for part in ("permissions", "relations", "fields"):
            given = getattr(self, part)
            if not isinstance(given, Mapping):
                raise TypeError(f"{part} must be a mapping, not {given!r}")
            object.__setattr__(self, part, dict(given))
