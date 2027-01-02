import argparse
import sys
from pathlib import Path

from . import CompileError, WitError, compile_source


def main() -> None:
    parser = argparse.ArgumentParser(
        prog="tvc", description="Compile a trigger or a shared class"
    )
    parser.add_argument("source", type=Path)
    parser.add_argument("--wit", type=Path)
    parser.add_argument("-o", "--output", type=Path, required=True)
    given = parser.parse_args()
    try:
        source = given.source.read_text()
        wit = "" if given.wit is None else given.wit.read_text()
        compiled = compile_source(source, wit)
        given.output.write_bytes(compiled.wasm)
    except CompileError as e:
        line, column = e.position
        sys.exit(f"{given.source}:{line}:{column}: {e}")
    except WitError as e:
        missing = "A trigger needs the WIT of its table: use --wit"
        sys.exit(missing if given.wit is None else f"{given.wit}: {e}")
    except (OSError, UnicodeDecodeError) as e:
        sys.exit(str(e))
    events = " or ".join(compiled.events)
    print(f"{given.output}: {f'{compiled.timing} {events}' if events else 'class'}")


if __name__ == "__main__":
    main()
