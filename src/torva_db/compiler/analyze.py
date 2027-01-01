import ast
import re
from dataclasses import dataclass

from .compile import (
    CHANGE,
    IMPORTS,
    PACKAGE,
    SUPPLIED,
    TABLE,
    TEXT_TYPES,
    Trigger,
    class_world,
    declared,
    find_trigger,
    named,
    protocols,
    resolver,
    target_classes,
    torva,
    used_names,
)
from .errors import CompileError
from .wit import Wit, read

MEMBER = re.compile(r"\.\s*([A-Za-z_]\w*)")
REPAIRS = 200


@dataclass(frozen=True)
class Expression:
    line: int
    column: int
    end_line: int
    end_column: int
    type: str


@dataclass(frozen=True)
class Class:
    name: str
    fields: dict[str, str]
    methods: dict[str, str]
    static_methods: dict[str, str]


@dataclass(frozen=True)
class Analysis:
    expressions: tuple[Expression, ...]
    classes: tuple[Class, ...]


def analyze_source(source: str, wit: str = "") -> Analysis:
    known = read(wit)
    tree, lost = _repaired(source)
    trigger = _found(tree) if known.columns else None
    before = IMPORTS
    if trigger is not None:
        before += _declarations(trigger, known, used_names(tree, known.targets) | lost)
    if not known.columns:
        wit = f"{wit or PACKAGE}\n{class_world(known)}"
        world = None
    else:
        world = f"{'before' if trigger is None else trigger.timing}-trigger"
    found = torva.analyze_component(
        f"{before}\n{source}",
        wit,
        world,
        types=TEXT_TYPES,
        resolve=resolver(known),
    )
    skipped = before.count("\n") + 1
    expressions = (
        Expression(
            e.line - skipped, e.column, e.end_line - skipped, e.end_column, e.type
        )
        for e in found.expressions
        if e.line > skipped
    )
    classes = (
        Class(
            item.name,
            {name: type for name, type in item.fields.items() if name != "_errors"},
            item.methods,
            item.static_methods,
        )
        for item in found.classes
    )
    return Analysis(tuple(expressions), tuple(classes))


def _found(tree: ast.Module) -> Trigger | None:
    try:
        return find_trigger(tree)
    except CompileError:
        return None


def _declarations(trigger: Trigger, known: Wit, used: set[str]) -> str:
    rows = [known.columns, *(target.columns for target in known.targets.values())]
    for column in (column for row in rows for column in row):
        snake = column.wit.replace("-", "_")
        if snake != column.name:
            used = used - {column.name} if snake in used else used
            used = used if column.name in used else used | {snake}
    after = trigger.timing == "after"
    targets = [
        target
        for name, target in known.targets.items()
        if after and name not in SUPPLIED | {trigger.table}
    ]
    return (
        (CHANGE + TABLE)
        .replace("{protocols}", "\n\n".join(protocols()))
        .replace("{columns}", declared(named(known.columns, used)))
        .replace("{table}", trigger.table)
    ) + "\n\n".join(target_classes(targets, used))


def _repaired(source: str) -> tuple[ast.Module, set[str]]:
    lines, lost = source.splitlines(), set()
    for _ in range(REPAIRS):
        try:
            return ast.parse("\n".join(lines)), lost
        except RecursionError, MemoryError:
            break
        except SyntaxError as e:
            at = min(e.lineno or 1, len(lines)) - 1
            missing = re.search(r"expected an indented block after .* (\d+)$", e.msg)
        line = lines[at]
        indent = line[: len(line) - len(line.lstrip())]
        text = line.strip()
        if missing is not None:
            header = int(missing[1]) - 1
            start = lines[header]
            inner = " " * (len(start) - len(start.lstrip()) + 1)
            lines.insert(at + (at == header), f"{inner}pass")
        elif not text:
            break
        else:
            lost.update(MEMBER.findall(line))
            if text == "pass":
                lines[at] = ""
            elif text.endswith(":") and text != "if 1:":
                lines[at] = f"{indent}if 1:"
            else:
                lines[at] = f"{indent}pass"
    return ast.Module([], []), lost
