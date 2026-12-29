import os
import sqlite3
import sys
from contextlib import closing
from pathlib import Path


def compact(source, destination):
    os.umask(0o077)
    with closing(sqlite3.connect(source.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        with destination.open("xb"):
            pass
        db.execute("VACUUM INTO ?", (str(destination),))
    with closing(sqlite3.connect(destination, uri=True)) as db:
        db.execute("PRAGMA auto_vacuum=FULL")
        db.execute("VACUUM")
        if db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
            raise ValueError("integrity check failed")
        if db.execute("PRAGMA auto_vacuum").fetchone() != (1,):
            raise ValueError("page reclamation disabled")
        db.execute("ATTACH DATABASE ? AS original", (source.resolve().as_uri() + "?mode=ro",))
        for (name,) in db.execute("SELECT name FROM original.sqlite_schema WHERE type='table'"):
            table = '"' + name.replace('"', '""') + '"'
            for a, b in (("main", "original"), ("original", "main")):
                if db.execute(
                    f"SELECT * FROM {a}.{table} EXCEPT SELECT * FROM {b}.{table} LIMIT 1"
                ).fetchone():
                    raise ValueError(f"{name} changed during copy")


if __name__ == "__main__":
    compact(Path(sys.argv[1]), Path(sys.argv[2]))
