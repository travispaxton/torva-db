import os
import threading
import time
from collections.abc import (
    Callable,
    Generator,
    Iterable,
    Iterator,
    Mapping,
    Sequence,
)
from contextlib import contextmanager, nullcontext
from dataclasses import dataclass
from datetime import UTC
from datetime import date as Date
from datetime import datetime as Timestamp
from datetime import time as Time
from functools import lru_cache
from typing import Any, Self

from . import errors as low
from ._rust import FLUSH_BYTES, Mark, Statement
from .database import Database, Key, _status
from .errors import RowError
from .hosting import CalloutResult, Clock, TriggerLimits

__all__ = [
    "BINARY",
    "DATETIME",
    "NUMBER",
    "STRING",
    "Binary",
    "Connection",
    "Cursor",
    "DataError",
    "DatabaseError",
    "Date",
    "DateFromTicks",
    "Error",
    "IntegrityError",
    "InterfaceError",
    "InternalError",
    "NotSupportedError",
    "OperationalError",
    "ProgrammingError",
    "StatementResult",
    "Time",
    "TimeFromTicks",
    "Timestamp",
    "TimestampFromTicks",
    "Warning",
    "apilevel",
    "connect",
    "paramstyle",
    "threadsafety",
]

apilevel = "2.0"
threadsafety = 1
paramstyle = "qmark"

Binary = bytes
Description = tuple[str, "TypeObject", None, None, None, None, bool]


class Warning(Exception):
    pass


class Error(Exception):
    pass


class InterfaceError(Error):
    pass


class DatabaseError(Error):
    pass


class DataError(DatabaseError):
    pass


class OperationalError(DatabaseError):
    pass


class IntegrityError(DatabaseError):
    pass


class InternalError(DatabaseError):
    pass


class ProgrammingError(DatabaseError):
    pass


class NotSupportedError(DatabaseError):
    pass


@dataclass(frozen=True)
class StatementResult:
    keys: tuple[Key, ...]
    errors: tuple[RowError, ...] = ()

    @property
    def success(self) -> bool:
        return not self.errors


@dataclass(frozen=True)
class _Result:
    outputs: list[tuple[str, str, bool]] | None = None
    rows: list[tuple[Any, ...]] | tuple[()] = ()
    count: int = -1
    keys: tuple[Key, ...] = ()
    errors: tuple[RowError, ...] = ()
    changes: dict[str, int | None] | None = None


_statement = lru_cache(maxsize=256)(Statement)


@contextmanager
def _translated() -> Generator[None]:
    try:
        yield
    except (low.DatabaseError, OSError) as e:
        raise OperationalError(str(e)) from e
    except (ValueError, TypeError, OverflowError) as e:
        raise DataError(str(e)) from e


class TypeObject(frozenset[str]):
    def __eq__(self, other: object) -> bool:
        if isinstance(other, TypeObject):
            return not self.isdisjoint(other)
        return NotImplemented

    __hash__ = frozenset.__hash__


STRING = TypeObject({"string"})
BINARY = TypeObject({"bytes"})
NUMBER = TypeObject({"bool", "integer", "decimal", "float"})
DATETIME = TypeObject({"date", "time", "timestamp"})


def DateFromTicks(ticks: float) -> Date:
    return Date(*time.localtime(ticks)[:3])


def TimeFromTicks(ticks: float) -> Time:
    return Time(*time.localtime(ticks)[3:6])


def TimestampFromTicks(ticks: float) -> Timestamp:
    return Timestamp.fromtimestamp(ticks, UTC)


def connect(
    path: str | os.PathLike[str],
    autocommit: bool = False,
    *,
    sync: bool = True,
    flush_bytes: int = FLUSH_BYTES,
    limits: TriggerLimits | None = None,
    clock: Clock | None = None,
    services: Mapping[str, object] | None = None,
    user: int | None = None,
    full_access: bool = False,
) -> Connection:
    if user is not None and full_access:
        raise ProgrammingError("Name a user or ask for full access, not both")

    def attempt(action: Callable[..., Database]) -> Database:
        return action(
            path,
            sync=sync,
            flush_bytes=flush_bytes,
            limits=limits,
            clock=clock,
            services=services,
        )

    try:
        with _translated():
            try:
                database = attempt(Database.open)
            except low.DatabaseNotFound:
                try:
                    database = attempt(Database.create)
                except low.DatabaseExists:
                    database = attempt(Database.open)
    except DataError as e:
        raise OperationalError(str(e)) from e
    if user is None and not full_access:
        return Connection(database, autocommit)
    try:
        with _translated():
            engine = database._engine
            acting = engine.full_access() if user is None else engine.as_user(user)
    except BaseException:
        database.close()
        raise
    return Connection(Database(database.path, acting), autocommit)


class Connection:
    Warning = Warning
    Error = Error
    InterfaceError = InterfaceError
    DatabaseError = DatabaseError
    DataError = DataError
    OperationalError = OperationalError
    IntegrityError = IntegrityError
    InternalError = InternalError
    ProgrammingError = ProgrammingError
    NotSupportedError = NotSupportedError

    def __init__(self, database: Database, autocommit: bool = False):
        self._database = database
        self._autocommit = autocommit
        self._transaction = False
        self._savepoints: list[tuple[str, Mark]] = []
        self._thread = threading.get_ident()
        self._closed = False

    @property
    def autocommit(self) -> bool:
        return self._autocommit

    @property
    def in_transaction(self) -> bool:
        return self._transaction

    def _check(self) -> None:
        if threading.get_ident() != self._thread:
            raise ProgrammingError("A connection can only be used by its own thread")
        if self._closed:
            raise ProgrammingError("The connection is closed")

    def _begin(self) -> None:
        with _translated():
            self._database._engine.begin()
        self._transaction = True

    def _end(self, status: str = "done") -> None:
        open, self._transaction = self._transaction, False
        self._savepoints = []
        if open:
            with _translated():
                self._database._engine.end(status)

    def _save(self, name: str) -> None:
        if not self._transaction:
            if self._autocommit:
                raise ProgrammingError("A savepoint needs a transaction; use BEGIN")
            self._begin()
        with _translated():
            self._savepoints.append((name, self._database._engine.mark()))

    def _saved(self, name: str) -> int:
        for at in reversed(range(len(self._savepoints))):
            if self._savepoints[at][0] == name:
                return at
        raise ProgrammingError(f"No such savepoint: {name}")

    def _execute(
        self,
        sql: str,
        given: Iterable[Any],
        limits: TriggerLimits | None,
        many: bool,
        all_or_none: bool = True,
    ) -> list[_Result]:
        self._check()
        statement, rows = _statement(sql), list(given)
        for row in rows:
            statement.check(row)
        match statement.kind, statement.savepoint:
            case "begin", _:
                if self._transaction:
                    raise ProgrammingError("A transaction is already open")
                self._begin()
            case "commit", _:
                self.commit()
            case "rollback", _:
                self.rollback()
            case "savepoint", str(name):
                self._save(name)
            case "rollback to", str(name):
                at = self._saved(name)
                with _translated():
                    self._database._engine.return_to(self._savepoints[at][1])
                del self._savepoints[at + 1 :]
            case "release", str(name):
                del self._savepoints[self._saved(name) :]
            case _:
                if limits is None:
                    return self._run(statement, rows, many, all_or_none)
                with self._database.trigger_limits(limits):
                    return self._run(statement, rows, many, all_or_none)
        return [_Result()]

    def _run(
        self, statement: Statement, rows: list[Any], many: bool, all_or_none: bool
    ) -> list[_Result]:
        writes = statement.kind in ("change", "definition")
        engine = self._database._engine
        joins = self._autocommit and engine.in_transaction()
        own = not self._transaction and not joins
        if own:
            self._begin()
        undo = self._database.savepoint() if many and not own else nullcontext()
        try:
            with _translated(), undo:
                if many:
                    found = engine.execute_many(statement, rows, all_or_none)
                else:
                    found = [engine.execute(statement, rows[0])]
        except BaseException as e:
            if own:
                self._end(_status(e))
            raise
        if own and (self._autocommit or not writes):
            self._end()
        return [_Result(*result) for result in found]

    def cursor(self) -> Cursor:
        self._check()
        return Cursor(self)

    def execute(
        self,
        sql: str,
        parameters: Sequence[Any] = (),
        *,
        limits: TriggerLimits | None = None,
    ) -> Cursor:
        return self.cursor().execute(sql, parameters, limits=limits)

    def executemany(
        self,
        sql: str,
        parameters: Iterable[Sequence[Any]],
        *,
        all_or_none: bool = True,
        limits: TriggerLimits | None = None,
    ) -> Cursor:
        return self.cursor().executemany(
            sql, parameters, all_or_none=all_or_none, limits=limits
        )

    def run_callouts(self) -> list[CalloutResult]:
        self._check()
        with _translated():
            return self._database.run_callouts()

    def commit(self) -> None:
        self._check()
        self._end()

    def rollback(self) -> None:
        self._check()
        self._end("failed")

    def close(self) -> None:
        if self._closed:
            return
        self._check()
        try:
            self._end("failed")
        finally:
            self._closed = True
            self._database.close()

    def __enter__(self) -> Self:
        self._check()
        return self

    def __exit__(self, kind: object, *_: object) -> None:
        if self._closed:
            return
        try:
            if kind is None:
                self.commit()
        finally:
            self.close()


class Cursor:
    def __init__(self, connection: Connection):
        self.connection = connection
        self.arraysize = 1
        self._closed = False
        self._reset()

    def _reset(self) -> None:
        self._rows: Iterator[tuple[Any, ...]] | None = None
        self.description: tuple[Description, ...] | None = None
        self.rowcount = -1
        self.results: tuple[StatementResult, ...] | None = None
        self.changes: dict[str, int | None] | None = None

    def _check(self) -> None:
        if self._closed:
            raise ProgrammingError("The cursor is closed")
        self.connection._check()

    def execute(
        self,
        sql: str,
        parameters: Sequence[Any] = (),
        *,
        limits: TriggerLimits | None = None,
    ) -> Self:
        self._check()
        self._reset()
        [result] = self.connection._execute(sql, [parameters], limits, False)
        self.rowcount = result.count
        self.changes = result.changes
        if result.outputs is not None:
            self._rows = iter(result.rows)
            self.description = tuple(
                (name, TypeObject({kind}), None, None, None, None, nullable)
                for name, kind, nullable in result.outputs
            )
        return self

    def executemany(
        self,
        sql: str,
        parameters: Iterable[Sequence[Any]],
        *,
        all_or_none: bool = True,
        limits: TriggerLimits | None = None,
    ) -> Self:
        self._check()
        self._reset()
        results = self.connection._execute(sql, parameters, limits, True, all_or_none)
        self.rowcount = sum(result.count for result in results)
        if not all_or_none:
            self.results = tuple(StatementResult(r.keys, r.errors) for r in results)
        return self

    def _found(self) -> Iterator[tuple[Any, ...]]:
        self._check()
        if self._rows is None:
            raise ProgrammingError("The last statement returned no rows")
        return self._rows

    def fetchone(self) -> tuple[Any, ...] | None:
        return next(self._found(), None)

    def fetchmany(self, size: int | None = None) -> list[tuple[Any, ...]]:
        rows = self._found()
        size = self.arraysize if size is None else size
        return [row for _, row in zip(range(size), rows)]

    def fetchall(self) -> list[tuple[Any, ...]]:
        return list(self._found())

    def __iter__(self) -> Self:
        return self

    def __next__(self) -> tuple[Any, ...]:
        return next(self._found())

    def setinputsizes(self, sizes: Any) -> None:
        pass

    def setoutputsize(self, size: int, column: int | None = None) -> None:
        pass

    def close(self) -> None:
        self._closed = True
        self._rows = None

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()
