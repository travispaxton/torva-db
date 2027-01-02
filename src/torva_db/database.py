import os
from collections.abc import (
    Callable,
    Generator,
    Iterable,
    Iterator,
    Mapping,
)
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import timedelta
from pathlib import Path
from typing import Any, Literal, Self, cast, overload

from . import _rust
from ._rust import FLUSH_BYTES, Schema, prefix_end
from .catalog import (
    TTL,
    Access,
    AddColumn,
    Change,
    Column,
    DropColumn,
    FieldAccess,
    ForeignKey,
    Grant,
    Group,
    Index,
    RenameColumn,
    SetNullable,
    Trigger,
    User,
)
from .errors import RowError
from .hosting import CalloutResult, Clock, TriggerLimits, limited, options

Row = dict[str, Any]
Key = tuple[Any, ...]

MICROSECOND = timedelta(microseconds=1)


@dataclass(frozen=True)
class KeyRange:
    lower: Key | None = None
    upper: Key | None = None
    lower_inclusive: bool = True
    upper_inclusive: bool = True
    text_prefix: bool = field(default=False, repr=False, compare=False)

    @classmethod
    def prefix(cls, *values: Any) -> KeyRange:
        return cls(values, values)

    @classmethod
    def starts_with(cls, *values: Any) -> KeyRange:
        if not values or not isinstance(values[-1], str):
            raise TypeError("The last value must be a string")
        *exact, prefix = values
        end = prefix_end(prefix)
        if end is None:
            return cls(values, tuple(exact) or None, text_prefix=True)
        return cls(values, (*exact, end), upper_inclusive=False, text_prefix=True)


@dataclass(frozen=True)
class SaveResult:
    key: Key | None
    errors: tuple[RowError, ...] = ()

    @property
    def success(self) -> bool:
        return not self.errors


def _saved(found: list[tuple[Key | None, tuple[RowError, ...]]]) -> list[SaveResult]:
    return [SaveResult(key, errors) for key, errors in found]


def _ttl(column: str, after: timedelta) -> tuple[str, int]:
    if not isinstance(after, timedelta):
        raise TypeError(f"A TTL requires a timedelta, not {after!r}")
    return column, after // MICROSECOND


def _change(change: Change) -> tuple[str, Any]:
    match change:
        case AddColumn(column):
            return "add", column
        case DropColumn(name):
            return "drop", name
        case RenameColumn(old, new):
            return "rename", (old, new)
        case SetNullable(name, nullable):
            return "nullable", (name, nullable)
    raise TypeError(f"Unknown change: {change!r}")


def _status(error: BaseException | None) -> str:
    if error is None:
        return "done"
    return "failed" if isinstance(error, Exception) else "interrupted"


def _member(user: int | None, group: int | None) -> tuple[int | None, int | None]:
    if (user is None) == (group is None):
        raise TypeError("Name either a user or a group")
    return user, group


class Table:
    def __init__(self, database: Database, id: int):
        self._database = database
        self._engine = database._engine
        self._id = id

    @property
    def name(self) -> str:
        return self._engine.name(self._id)

    @property
    def schema(self) -> Schema:
        return self._engine.schema(self._id)

    @property
    def indexes(self) -> tuple[Index, ...]:
        return tuple(
            Index(name, tuple(columns), unique, text)
            for name, columns, unique, text in self._engine.indexes(self._id)
        )

    @property
    def foreign_keys(self) -> tuple[ForeignKey, ...]:
        return tuple(
            ForeignKey(name, tuple(columns), table, tuple(references), on_delete)
            for name, columns, table, references, on_delete in (
                self._engine.foreign_keys(self._id)
            )
        )

    @property
    def defaults(self) -> Row:
        return self._engine.defaults(self._id)

    @property
    def triggers(self) -> tuple[Trigger, ...]:
        return tuple(
            Trigger(
                name,
                tuple(events),
                timing,
                tuple(update_of),
                tuple(inserts),
                tuple(classes),
            )
            for name, events, timing, update_of, inserts, classes in (
                self._engine.triggers(self._id)
            )
        )

    @property
    def ttl(self) -> TTL | None:
        found = self._engine.ttl(self._id)
        if found is None:
            return None
        column, microseconds = found
        return TTL(column, timedelta(microseconds=microseconds))

    @property
    def wit(self) -> str:
        return self.trigger_wit()

    def trigger_wit(
        self,
        inserts: Iterable[str] = (),
        classes: Iterable[str] = (),
        services: Iterable[str] = (),
        hidden: Iterable[str] = (),
    ) -> str:
        return self._engine.trigger_wit(self._id, inserts, classes, services, hidden)

    @property
    def auto_columns(self) -> tuple[str, ...]:
        return tuple(self._engine.auto_columns(self._id))

    @property
    def access(self) -> Access | None:
        found = self._engine.access(self._id)
        if found is None:
            return None
        relations, permissions, fields, creator = found
        return Access(
            dict(permissions),
            dict(relations),
            {name: FieldAccess(view, edit) for name, view, edit in fields},
            creator,
        )

    def grant(
        self,
        key: Key | None,
        relation: str,
        *,
        user: int | None = None,
        group: int | None = None,
    ) -> bool:
        member = _member(user, group)
        return self._engine.grant(self._id, key, relation, member, True)

    def revoke(
        self,
        key: Key | None,
        relation: str,
        *,
        user: int | None = None,
        group: int | None = None,
    ) -> bool:
        member = _member(user, group)
        return self._engine.grant(self._id, key, relation, member, False)

    def grants(self, key: Key | None) -> list[Grant]:
        return [
            Grant(relation, user, group)
            for relation, (user, group) in self._engine.grants(self._id, key)
        ]

    def allows(
        self,
        key: Key,
        permission: str,
        *,
        field: str | None = None,
        user: int | None = None,
    ) -> bool:
        return self._engine.allows(self._id, key, permission, field, user)

    def allowed_users(
        self, key: Key, permission: str, *, field: str | None = None
    ) -> list[int]:
        return self._engine.allowed_users(self._id, key, permission, field)

    def estimated_rows(self) -> int:
        return self._engine.estimated_rows(self._id)

    def get(self, key: Key, columns: Iterable[str] | None = None) -> Row | None:
        return self._engine.get(self._id, key, columns)

    def scan(
        self,
        key_range: KeyRange | None = None,
        columns: Iterable[str] | None = None,
        reverse: bool = False,
        index: str | None = None,
        like: Mapping[str, str] | None = None,
        ilike: Mapping[str, str] | None = None,
    ) -> Iterator[Row]:
        return self._engine.scan(
            self._id, key_range, columns, reverse, index, like, ilike
        )

    def search(
        self, index: str, text: str, columns: Iterable[str] | None = None
    ) -> Iterator[Row]:
        return self._engine.search(self._id, index, text, columns)

    def parent(
        self,
        row: Mapping[str, Any],
        foreign_key: str,
        columns: Iterable[str] | None = None,
    ) -> Row | None:
        return self._engine.parent(self._id, row, foreign_key, columns)

    def children(
        self,
        row: Mapping[str, Any],
        table: str,
        foreign_key: str,
        columns: Iterable[str] | None = None,
        reverse: bool = False,
        index: str | None = None,
    ) -> Iterator[Row]:
        return self._engine.children(
            self._id, row, table, foreign_key, columns, reverse, index
        )

    def _put(
        self, rows: Iterable[Mapping[str, Any]], replace: bool, all_or_none: bool
    ) -> list[Key] | list[SaveResult]:
        if all_or_none:
            return self._engine.put(self._id, rows, replace)
        return _saved(self._engine.put_each(self._id, rows, replace))

    @overload
    def insert(
        self,
        rows: Iterable[Mapping[str, Any]],
        *,
        all_or_none: Literal[True] = True,
    ) -> list[Key]: ...

    @overload
    def insert(
        self, rows: Iterable[Mapping[str, Any]], *, all_or_none: Literal[False]
    ) -> list[SaveResult]: ...

    def insert(
        self, rows: Iterable[Mapping[str, Any]], *, all_or_none: bool = True
    ) -> list[Key] | list[SaveResult]:
        return self._put(rows, False, all_or_none)

    def insert_and_read[R](
        self, rows: Iterable[Mapping[str, Any]], read: Callable[[list[Key]], R]
    ) -> R:
        return self._engine.put(self._id, rows, False, read)

    @overload
    def upsert(
        self,
        rows: Iterable[Mapping[str, Any]],
        *,
        all_or_none: Literal[True] = True,
    ) -> list[Key]: ...

    @overload
    def upsert(
        self, rows: Iterable[Mapping[str, Any]], *, all_or_none: Literal[False]
    ) -> list[SaveResult]: ...

    def upsert(
        self, rows: Iterable[Mapping[str, Any]], *, all_or_none: bool = True
    ) -> list[Key] | list[SaveResult]:
        return self._put(rows, True, all_or_none)

    def update(self, key: Key, changes: Mapping[str, Any]) -> bool:
        return len(self._engine.update(self._id, [key], [changes])) == 1

    @overload
    def update_many(
        self,
        changes: Iterable[tuple[Key, Mapping[str, Any]]],
        *,
        all_or_none: Literal[True] = True,
    ) -> int: ...

    @overload
    def update_many(
        self,
        changes: Iterable[tuple[Key, Mapping[str, Any]]],
        *,
        all_or_none: Literal[False],
    ) -> list[SaveResult]: ...

    def update_many(
        self,
        changes: Iterable[tuple[Key, Mapping[str, Any]]],
        *,
        all_or_none: bool = True,
    ) -> int | list[SaveResult]:
        pairs = [(key, changed) for key, changed in changes]
        keys, rows = [key for key, _ in pairs], [changed for _, changed in pairs]
        if all_or_none:
            return len(self._engine.update(self._id, keys, rows))
        return _saved(self._engine.update_each(self._id, keys, rows))

    @overload
    def delete(
        self, keys: Iterable[Key], *, all_or_none: Literal[True] = True
    ) -> int: ...

    @overload
    def delete(
        self, keys: Iterable[Key], *, all_or_none: Literal[False]
    ) -> list[SaveResult]: ...

    def delete(
        self, keys: Iterable[Key], *, all_or_none: bool = True
    ) -> int | list[SaveResult]:
        if all_or_none:
            return self._engine.delete(self._id, keys)
        return _saved(self._engine.delete_each(self._id, keys))


class Database:
    def __init__(self, path: Path, engine: _rust.Database, *, owner: bool = True):
        self.path = path
        self._engine = engine
        self._owner = owner

    @classmethod
    def create(
        cls,
        path: str | os.PathLike[str],
        *,
        sync: bool = True,
        flush_bytes: int = FLUSH_BYTES,
        limits: TriggerLimits | None = None,
        clock: Clock | None = None,
        services: Mapping[str, object] | None = None,
        full_access: bool = False,
    ) -> Database:
        path = Path(path)
        given = options(sync, flush_bytes, limits, clock, services)
        engine = _rust.Database.create(path, given)
        return cls(path, engine.full_access() if full_access else engine)

    @classmethod
    def open(
        cls,
        path: str | os.PathLike[str],
        *,
        sync: bool = True,
        flush_bytes: int = FLUSH_BYTES,
        limits: TriggerLimits | None = None,
        clock: Clock | None = None,
        services: Mapping[str, object] | None = None,
        full_access: bool = False,
    ) -> Database:
        path = Path(path)
        given = options(sync, flush_bytes, limits, clock, services)
        engine = _rust.Database.open(path, given)
        return cls(path, engine.full_access() if full_access else engine)

    def close(self) -> None:
        if self._owner:
            self._engine.close()

    def as_user(self, id: int) -> Database:
        return Database(self.path, self._engine.as_user(id), owner=False)

    def with_full_access(self) -> Database:
        return Database(self.path, self._engine.full_access(), owner=False)

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    @contextmanager
    def transaction(self) -> Generator[None]:
        self._engine.begin()
        try:
            yield
        except BaseException as e:
            self._engine.end(_status(e))
            raise
        self._engine.end("done")

    @contextmanager
    def savepoint(self) -> Generator[None]:
        mark = self._engine.mark()
        try:
            yield
        except BaseException:
            self._engine.undo(mark)
            raise

    @contextmanager
    def trigger_limits(self, limits: TriggerLimits) -> Generator[None]:
        self._engine.push_limits(limited(limits))
        try:
            yield
        finally:
            self._engine.pop_limits()

    def run_callouts(self) -> list[CalloutResult]:
        return [CalloutResult(*done) for done in self._engine.run_callouts()]

    def drop_callout(self, id: int) -> None:
        self._engine.drop_callout(id)

    def create_user(self, name: str, *, disabled: bool = False) -> int:
        return self._engine.create_user(name, disabled)

    def user(self, id: int) -> User:
        return User(*self._engine.user(id))

    def find_user(self, name: str) -> User | None:
        found = self._engine.find_user(name)
        return None if found is None else User(*found)

    def rename_user(self, id: int, name: str) -> None:
        self._engine.rename_user(id, name)

    def disable_user(self, id: int) -> None:
        self._engine.set_disabled(id, True)

    def enable_user(self, id: int) -> None:
        self._engine.set_disabled(id, False)

    def drop_user(self, id: int) -> None:
        self._engine.drop_user(id)

    def create_group(self, name: str) -> int:
        return self._engine.create_group(name)

    def group(self, id: int) -> Group:
        return Group(*self._engine.group(id))

    def find_group(self, name: str) -> Group | None:
        found = self._engine.find_group(name)
        return None if found is None else Group(*found)

    def rename_group(self, id: int, name: str) -> None:
        self._engine.rename_group(id, name)

    def drop_group(self, id: int) -> None:
        self._engine.drop_group(id)

    def add_member(
        self, group_id: int, *, user: int | None = None, group: int | None = None
    ) -> bool:
        return self._engine.add_member(group_id, _member(user, group))

    def remove_member(
        self, group_id: int, *, user: int | None = None, group: int | None = None
    ) -> bool:
        return self._engine.remove_member(group_id, _member(user, group))

    def members(self, group_id: int) -> tuple[list[int], list[int]]:
        found = self._engine.members(group_id)
        users = [user for user, _ in found if user is not None]
        return users, [group for _, group in found if group is not None]

    def groups_of(
        self, *, user: int | None = None, group: int | None = None
    ) -> list[int]:
        return self._engine.groups_of(_member(user, group))

    def set_access(self, table: str, access: Access) -> None:
        self._engine.set_access(
            table,
            list(access.relations.items()),
            list(access.permissions.items()),
            [(name, rule.view, rule.edit) for name, rule in access.fields.items()],
            access.creator,
        )

    def drop_access(self, table: str) -> None:
        self._engine.drop_access(table)

    def table_changes(
        self, names: Iterable[str] | None = None
    ) -> dict[str, int | None]:
        given = None if names is None else list(names)
        return self._engine.table_changes(given)

    def schemas(self) -> list[str]:
        return self._engine.schemas()

    def create_schema(self, name: str) -> None:
        self._engine.create_schema(name)

    def drop_schema(self, name: str) -> None:
        self._engine.drop_schema(name)

    def classes(self) -> list[str]:
        return self._engine.classes()

    def create_class(self, name: str, wasm: bytes, *, replace: bool = False) -> None:
        self._engine.create_class(name, wasm, replace)

    def drop_class(self, name: str) -> None:
        self._engine.drop_class(name)

    def class_wit(self, *names: str) -> str:
        return self._engine.class_wit(names)

    def tables(self, schema: str = "public") -> list[str]:
        return self._engine.tables(schema)

    def table(self, name: str) -> Table:
        return Table(self, self._engine.table_id(name))

    def create_table(
        self,
        name: str,
        columns: Iterable[Column],
        primary_key: Iterable[str],
        foreign_keys: Iterable[ForeignKey] = (),
        indexes: Iterable[Index] = (),
        ttl: TTL | None = None,
    ) -> Table:
        id = self._engine.create_table(
            name,
            list(columns),
            primary_key,
            list(foreign_keys),
            list(indexes),
            None if ttl is None else _ttl(ttl.column, ttl.after),
        )
        return Table(self, id)

    def drop_table(self, name: str) -> None:
        self._engine.drop_table(name)

    def rename_table(self, old: str, new: str) -> None:
        self._engine.rename_table(old, new)

    def alter_table(self, name: str, *changes: Change) -> None:
        self._engine.alter_table(name, [_change(change) for change in changes])

    def add_foreign_key(self, table: str, foreign_key: ForeignKey) -> None:
        self._engine.add_foreign_key(table, foreign_key)

    def drop_foreign_key(self, table: str, name: str) -> None:
        self._engine.drop_foreign_key(table, name)

    def create_index(
        self, table: str, name: str, columns: Iterable[str], unique: bool = False
    ) -> None:
        self._engine.create_index(table, Index(name, cast(Any, columns), unique))

    def create_text_index(self, table: str, name: str, columns: Iterable[str]) -> None:
        self._engine.create_index(table, Index(name, cast(Any, columns), text=True))

    def drop_index(self, table: str, name: str) -> None:
        self._engine.drop_index(table, name)

    def create_trigger(
        self,
        table: str,
        name: str,
        wasm: bytes,
        events: Iterable[str],
        timing: str = "before",
        update_of: Iterable[str] = (),
    ) -> None:
        self._engine.create_trigger(
            table,
            name,
            wasm,
            events,
            timing,
            update_of,
        )

    def drop_trigger(self, table: str, name: str) -> None:
        self._engine.drop_trigger(table, name)

    def set_ttl(self, table: str, column: str, after: timedelta) -> None:
        self._engine.set_ttl(table, *_ttl(column, after))

    def drop_ttl(self, table: str) -> None:
        self._engine.drop_ttl(table)

    def flush(self) -> None:
        self._engine.flush()
