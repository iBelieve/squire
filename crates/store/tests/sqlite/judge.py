"""The real SQLite, for the tests in main.rs: the one in the package apsw.

SQLite's answers change from version to version, so it has to be the one that
lib/sqlite follows:

    pip install apsw==3.55.0.0

    judge.py version       prints its version
    judge.py make PATH     makes the database PATH with the SQL on stdin
    judge.py ask PATH      runs the statements on stdin, with NULs between
                           them, and prints what program/main.sq does
    judge.py cut PATH      runs the SQL on stdin in a transaction on the database
                           PATH, and copies it and its journal to PATH.cut and
                           PATH.cut-journal before the end: what a crash leaves
    judge.py look          prints a line for each database whose path is on
                           stdin: all that is in it, or what is wrong with it
"""

import hashlib
import shutil
import sys

import apsw
import apsw.ext


def shown(value):
    if value is None:
        return "N"
    if isinstance(value, int):
        return f"I{value}"
    if isinstance(value, float):
        return f"R{value!r}"
    if isinstance(value, bytes):
        return f"B{value.hex()}"
    return f"T{value.encode().hex()}"


def show(db, query):
    print("query")
    sql, *parameters = query.split("|?")
    if sql == "reopen":
        return
    if sql.startswith("run "):
        try:
            db.execute(sql[4:])
        except apsw.Error as error:
            print(f"error {error}")
        return
    try:
        info = apsw.ext.query_info(db, sql, parameters)
        rows = list(db.execute(sql, parameters))
    except apsw.Error as error:
        print(f"error {error}")
        return
    if not sql.startswith(("SELECT", "\ufeffSELECT")):
        changes = db.changes() if sql[:6].upper() in ("INSERT", "UPDATE", "DELETE", "REPLAC") else 0
        print(f"changes {changes} {db.last_insert_rowid()}")
        return
    names = "|".join(column[0] for column in info.description)
    print("columns " + names.replace("\n", " "))
    for row in rows:
        print("row " + " ".join(shown(value) for value in row))


def look(path):
    """All that is in a database, in one line."""
    db = apsw.Connection(path)
    problems = [row[0] for row in db.execute("PRAGMA integrity_check")]
    if problems != ["ok"]:
        return f"wrong {problems[:5]}"
    parts = []
    for kind, name, sql in list(db.execute("SELECT type, name, sql FROM sqlite_schema ORDER BY name, type")):
        parts.append(f"{kind} {name}: {sql}")
        if kind == "table":
            quoted = name.replace('"', '""')
            rows = list(db.execute(f'SELECT * FROM "{quoted}"'))
            lines = sorted(" ".join(shown(value) for value in row) for row in rows)
            digest = hashlib.sha256("\n".join(lines).encode()).hexdigest()[:16]
            parts.append(" | ".join(lines) if len(rows) < 20 else f"{len(rows)} rows {digest}")
    db.close()
    return "ok " + " / ".join(parts).replace("\n", " ")


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    what = sys.argv[1]
    if what == "version":
        print(apsw.sqlite_lib_version())
        return
    given = sys.stdin.buffer.read().decode()
    if what == "look":
        for path in given.splitlines():
            try:
                print(look(path))
            except apsw.Error as error:
                print(f"wrong {error}")
        return
    db = apsw.Connection(sys.argv[2])
    if what == "make":
        db.execute(given)
        db.close()
        return
    if what == "cut":
        # With so little room, it writes to the database early.
        db.execute("PRAGMA cache_size = 5")
        db.execute("BEGIN")
        db.execute(given)
        for end in ("", "-journal"):
            shutil.copyfile(sys.argv[2] + end, sys.argv[2] + ".cut" + end)
        return
    for query in given.split("\0"):
        show(db, query)


main()
