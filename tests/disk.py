import os
from contextlib import contextmanager
from types import SimpleNamespace

from torva_db._rust import set_disk

REAL = {
    "open": os.open,
    "pwrite": os.pwrite,
    "ftruncate": os.ftruncate,
    "replace": os.replace,
    "sync": os.fsync,
    "mkdir": os.mkdir,
    "unlink": os.unlink,
    "rmdir": os.rmdir,
}


def skip(*_):
    pass


current = None


@contextmanager
def use_disk(disk):
    global current
    previous, current = current, disk
    set_disk(disk)
    try:
        yield disk
    finally:
        current = previous
        set_disk(previous)


def faked(**calls):
    before = {name: getattr(current, name, call) for name, call in REAL.items()}
    return use_disk(SimpleNamespace(**(before | calls)))


def unsynced():
    return faked(sync=skip)
