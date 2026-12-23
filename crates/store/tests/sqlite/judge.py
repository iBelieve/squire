"""The real SQLite, for the tests in main.rs: the one in the package apsw.

SQLite's answers change from version to version, so it has to be the one that
lib/sqlite follows:

    pip install apsw==3.55.0.0

    judge.py version       prints its version
    judge.py make PATH     makes the database PATH with the SQL on stdin
    judge.py ask PATH      runs the queries on stdin, with NULs between them,
                           and prints what program/main.sq does
"""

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
    try:
        info = apsw.ext.query_info(db, sql, parameters)
        rows = list(db.execute(sql, parameters))
    except apsw.Error as error:
        print(f"error {error}")
        return
    names = "|".join(column[0] for column in info.description)
    print("columns " + names.replace("\n", " "))
    for row in rows:
        print("row " + " ".join(shown(value) for value in row))


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    what = sys.argv[1]
    if what == "version":
        print(apsw.sqlite_lib_version())
        return
    given = sys.stdin.buffer.read().decode()
    db = apsw.Connection(sys.argv[2])
    if what == "make":
        db.execute(given)
        db.close()
        return
    for query in given.split("\0"):
        show(db, query)


main()
