#!/usr/bin/env python3
"""Check on a real SQLite that a seat storage upgrade keeps existing rows.

    check-storage-upgrade.py <head lite-sqlite.json> [<base lite-sqlite.json>]

Runs the head's statements on an empty database, then on one made by the base
with rows in every table, and then the base's again (a gateway rollback). The
base's tables, views and triggers and all their rows must come through as they
were. Without a base only the empty database is checked.
"""
import json
import sqlite3
import sys


def statements(path):
    with open(path) as f:
        return json.load(f)["statements"]


def init(db, stmts):
    for s in stmts:
        db.execute(s)


def tables(db):
    return [r[0] for r in db.execute("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")]


def fill(db):
    for t in tables(db):
        cols = db.execute(f'PRAGMA table_info("{t}")').fetchall()
        for i in range(3):
            row = [f"{c[1]}-{i}" if c[2] == "TEXT" else float(i + 1) for c in cols]
            marks = ", ".join("?" * len(row))
            db.execute(f'INSERT INTO "{t}" VALUES ({marks})', row)


def dump(db, names, objects):
    rows = {t: db.execute(f'SELECT * FROM "{t}" ORDER BY 1, 2').fetchall() for t in names}
    schema = dict(db.execute("SELECT name, sql FROM sqlite_master"))
    return rows, {o: schema.get(o) for o in objects}


def main():
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__)
    head = statements(sys.argv[1])
    fresh = sqlite3.connect(":memory:")
    init(fresh, head)
    init(fresh, head)
    print(f"ok: a new database has {len(tables(fresh))} tables")
    if len(sys.argv) == 2:
        return
    base = statements(sys.argv[2])
    db = sqlite3.connect(":memory:")
    init(db, base)
    fill(db)
    init(db, base)
    names = tables(db)
    objects = [r[0] for r in db.execute("SELECT name FROM sqlite_master")]
    before = dump(db, names, objects)
    for step, stmts in [("upgrade", head), ("second start", head), ("rollback", base)]:
        init(db, stmts)
        if dump(db, names, objects) != before:
            sys.exit(f"error: the {step} changed existing rows or definitions")
    print(f"ok: upgrade and rollback keep the rows of all {len(names)} tables")


main()
