import re
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass
from datetime import date, datetime, time
from decimal import Decimal
from inspect import Parameter, getattr_static, iscoroutinefunction, signature
from keyword import iskeyword
from types import NoneType, UnionType
from typing import Any, Union, get_args, get_origin, get_type_hints

NAME = re.compile(r"[a-z][a-z0-9]*(_[a-z0-9]+)*")
LARGEST = (1 << 63) - 1
MARK = "__after_commit__"
TYPES = {
    bool: "bool",
    int: "s64",
    float: "f64",
    str: "string",
    bytes: "list<u8>",
    Decimal: "decimal",
    date: "date",
    time: "time",
    datetime: "timestamp",
}

type Clock = Callable[[], datetime]
type Function = tuple[str, list[tuple[str, str]], str | None, bool]
type Service = tuple[str, object, list[Function]]
type Limits = tuple[int | None, int | None, int | None, int | None]
type Options = tuple[bool, int, Limits, Clock | None, list[Service]]


@dataclass(frozen=True)
class TriggerLimits:
    memory_bytes: int | None = None
    fuel: int | None = None
    fuel_per_row: int | None = None
    depth: int | None = None

    def __post_init__(self):
        for name, least in (
            ("memory_bytes", 1),
            ("fuel", 1),
            ("fuel_per_row", 0),
            ("depth", 1),
        ):
            value = getattr(self, name)
            if value is None:
                continue
            if not isinstance(value, int) or isinstance(value, bool):
                raise TypeError(f"{name} must be an int, not {value!r}")
            if not least <= value <= LARGEST:
                raise ValueError(f"{name} must be {least} or more: {value}")


@dataclass(frozen=True)
class CalloutResult:
    id: int
    service: str
    function: str
    error: str | None = None

    @property
    def success(self) -> bool:
        return self.error is None


def after_commit[**P](method: Callable[P, None]) -> Callable[P, None]:
    getattr(method, "__func__", method).__dict__[MARK] = True
    return method


def limited(limits: TriggerLimits) -> Limits:
    if not isinstance(limits, TriggerLimits):
        raise TypeError(f"limits must be TriggerLimits, not {limits!r}")
    return limits.memory_bytes, limits.fuel, limits.fuel_per_row, limits.depth


def options(
    sync: bool,
    flush_bytes: int,
    limits: TriggerLimits | None,
    clock: Clock | None,
    services: Mapping[str, object] | None,
) -> Options:
    if clock is not None and not callable(clock):
        raise TypeError(f"The clock must be a function, not {clock!r}")
    given = {} if services is None else services
    if not isinstance(given, Mapping):
        raise TypeError(f"services must be a mapping, not {given!r}")
    return (
        sync,
        flush_bytes,
        limited(TriggerLimits() if limits is None else limits),
        clock,
        [(name, item, list(_functions(name, item))) for name, item in given.items()],
    )


def _functions(name: str, service: object) -> Iterator[Function]:
    if isinstance(service, type):
        raise TypeError(f"The service {name} must be an object, not a class")
    found = False
    for method in dir(type(service)):
        item = getattr_static(service, method)
        if method.startswith("_") or not (
            callable(item) or isinstance(item, classmethod)
        ):
            continue
        found = True
        yield _function(f"{name}.{method}", method, getattr(service, method))
    if not found:
        raise TypeError(f"The service {name} has no public methods")


def _function(shown: str, name: str, method: Callable[..., Any]) -> Function:
    _check_name(shown, name)
    if iscoroutinefunction(method):
        raise TypeError(f"{shown} cannot be async")
    hints = get_type_hints(method)
    parameters = []
    for parameter in signature(method).parameters.values():
        if parameter.kind not in (
            Parameter.POSITIONAL_ONLY,
            Parameter.POSITIONAL_OR_KEYWORD,
        ):
            raise TypeError(f"{shown} can only have positional parameters")
        _check_name(shown, parameter.name)
        if parameter.name not in hints:
            raise TypeError(f"{shown} needs a type for {parameter.name}")
        parameters.append((parameter.name, _type(shown, hints[parameter.name])))
    if "return" not in hints:
        raise TypeError(f"{shown} needs a return type")
    returned = hints["return"]
    result = None if returned is NoneType else _type(shown, returned)
    late = getattr(method, MARK, False)
    if late and result is not None:
        raise TypeError(f"{shown} runs after the commit, so it must return None")
    return name, parameters, result, late


def _check_name(shown: str, name: str) -> None:
    plain = name.removesuffix("_")
    plain = plain if iskeyword(plain) else name
    if NAME.fullmatch(plain) is None or iskeyword(name):
        raise ValueError(f"{shown} needs names in snake case, not {name}")


def _type(shown: str, hint: Any) -> str:
    if get_origin(hint) is list:
        [element] = get_args(hint)
        return f"list<{_optional(shown, element, hint)}>"
    return _optional(shown, hint, hint)


def _optional(shown: str, hint: Any, whole: Any) -> str:
    if get_origin(hint) in (Union, UnionType):
        inner = [part for part in get_args(hint) if part is not NoneType]
        if len(inner) == 1:
            return f"option<{_plain(shown, inner[0], whole)}>"
    return _plain(shown, hint, whole)


def _plain(shown: str, hint: Any, whole: Any) -> str:
    try:
        return TYPES[hint]
    except KeyError, TypeError:
        name = whole.__name__ if isinstance(whole, type) else whole
        raise TypeError(f"{shown} cannot use the type {name}") from None
