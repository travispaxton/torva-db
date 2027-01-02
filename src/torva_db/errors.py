from dataclasses import dataclass
from typing import Any

SHOWN_ERRORS = 10


class DatabaseError(Exception):
    pass


class DatabaseExists(DatabaseError):
    pass


class DatabaseNotFound(DatabaseError):
    pass


class DatabaseClosed(DatabaseError):
    pass


class SchemaExists(DatabaseError):
    pass


class SchemaNotFound(DatabaseError):
    pass


class SchemaNotEmpty(DatabaseError):
    pass


class TableExists(DatabaseError):
    pass


class TableNotFound(DatabaseError):
    pass


class ReadOnlyTable(DatabaseError):
    pass


class IndexExists(DatabaseError):
    pass


class IndexNotFound(DatabaseError):
    pass


class IndexOutdated(DatabaseError):
    pass


class ForeignKeyExists(DatabaseError):
    pass


class ForeignKeyNotFound(DatabaseError):
    pass


class ForeignKeyViolation(DatabaseError):
    pass


class ClassExists(DatabaseError):
    pass


class ClassNotFound(DatabaseError):
    pass


class TriggerExists(DatabaseError):
    pass


class TriggerNotFound(DatabaseError):
    pass


class CalloutNotFound(DatabaseError):
    pass


class UserExists(DatabaseError):
    pass


class UserNotFound(DatabaseError):
    pass


class GroupExists(DatabaseError):
    pass


class GroupNotFound(DatabaseError):
    pass


class RowNotFound(DatabaseError):
    pass


class AccessDenied(DatabaseError):
    pass


class AccessRequired(DatabaseError):
    pass


class AccessTooDeep(DatabaseError):
    pass


@dataclass(frozen=True)
class RowError:
    message: str
    key: tuple[Any, ...] | None = None

    def __str__(self) -> str:
        return self.message if self.key is None else f"{self.message}: {self.key}"


class TriggerRejected(DatabaseError):
    def __init__(
        self,
        trigger: str,
        errors: tuple[RowError, ...],
        changes: tuple[int | None, ...] = (),
    ):
        super().__init__(trigger, errors)
        self.trigger = trigger
        self.errors = errors
        self.changes = changes

    def __str__(self) -> str:
        shown = "; ".join(map(str, self.errors[:SHOWN_ERRORS]))
        hidden = len(self.errors) - SHOWN_ERRORS
        more = f"; and {hidden} more" if hidden > 0 else ""
        return f"{self.trigger}: {shown}{more}"


class TooManyRetries(DatabaseError):
    pass


class TriggerFailed(DatabaseError):
    pass


class TriggerTooDeep(TriggerFailed):
    pass


class SequenceExhausted(DatabaseError):
    pass


class DuplicateKey(DatabaseError):
    pass


class OutcomeUnknown(DatabaseError):
    pass


class CorruptionError(DatabaseError):
    pass
