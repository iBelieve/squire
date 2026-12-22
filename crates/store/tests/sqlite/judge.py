"""The real SQLite, for the tests in main.rs: the one Python comes with.

    judge.py version       prints its version
    judge.py make PATH     makes the database PATH with the SQL on stdin
    judge.py ask PATH      runs the queries on stdin, with NULs between them,
                           and prints what program/main.sq does
"""

import sqlite3
import sys


def shown(value):
    if value is None:
        return "N"
    if isinstance(value, int):
        return f"I{value}"
    if isinstance(value, float):
        return f"R{value!r}"
    if isinstance(value, bytes):
        return f"B{value.hex()}"
    return f"T{value.data.hex()}"


class Text:
    """Text as its bytes, to tell it from a BLOB."""

    def __init__(self, data):
        self.data = data


def show(db, query):
    print("query")
    sql, *parameters = query.split("|?")
    try:
        cursor = db.execute(sql, parameters)
        rows = cursor.fetchall()
    except sqlite3.Error as error:
        print(f"error {error}")
        return
    names = "|".join(column[0] for column in cursor.description)
    print("columns " + names.replace("\n", " "))
    for row in rows:
        print("row " + " ".join(shown(value) for value in row))


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    what = sys.argv[1]
    if what == "version":
        print(sqlite3.sqlite_version)
        return
    given = sys.stdin.buffer.read().decode()
    db = sqlite3.connect(sys.argv[2], isolation_level=None)
    if what == "make":
        db.executescript(given)
        db.close()
        return
    db.text_factory = Text
    for query in given.split("\0"):
        show(db, query)


main()
