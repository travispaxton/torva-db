import ast
from collections.abc import Iterable, Iterator

CLASSES = "torva_db.classes"
SERVICES = "torva_db.services"

type Named = tuple[str, ast.stmt | ast.expr | ast.alias | None]


def find_clash(
    body: Iterable[ast.stmt], names: Iterable[str] = ()
) -> tuple[ast.stmt | ast.expr | ast.alias | None, str] | None:
    body = list(body)
    classes = [item for item in body if isinstance(item, ast.ClassDef)]
    own: list[Named] = [
        (name.asname or name.name, name) for name in imported(body, CLASSES, SERVICES)
    ]
    own += [(item.name, item) for item in classes]
    defined = {name for name, _ in own}
    given: list[Named] = [(name, None) for name in names if name not in defined]
    groups = [("classes", [*given, *own])]
    groups += [(f"names in {item.name}", list(_members(item))) for item in classes]
    for kind, found in groups:
        seen: dict[str, str] = {}
        for name, node in found:
            other = seen.setdefault(name.lower(), name)
            if other != name:
                return (
                    node,
                    f"Two {kind} cannot differ only in case: {other} and {name}",
                )
    return None


def imported(body: Iterable[ast.stmt], *modules: str) -> list[ast.alias]:
    return [
        alias
        for item in body
        if isinstance(item, ast.ImportFrom) and item.module in modules
        for alias in item.names
    ]


def _members(item: ast.ClassDef) -> Iterator[Named]:
    for member in item.body:
        match member:
            case ast.FunctionDef(name=name):
                yield name, member
            case ast.AnnAssign(target=ast.Name(id=name) as target):
                yield name, target
            case ast.Assign(targets=targets):
                for target in targets:
                    if isinstance(target, ast.Name):
                        yield target.id, target
