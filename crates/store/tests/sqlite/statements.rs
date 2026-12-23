//! Statements that change a database, for the library and SQLite to agree on.

use crate::machine::Rng;

/// Each group begins with an empty database.
pub const BY_HAND: &[&[&str]] = &[
    // Queries in statements that change a table.
    &[
        "CREATE TABLE t(a, b)",
        "CREATE TABLE u(a INTEGER PRIMARY KEY, c)",
        "INSERT INTO u VALUES (1, 'one'), (2, 'two'), (3, 'three')",
        "INSERT INTO t SELECT u.a, x.c FROM u CROSS JOIN u AS x ON u.a < x.a",
        "INSERT INTO t VALUES ((SELECT count(*) FROM t), 0), ((SELECT count(*) FROM t), 0)",
        "INSERT INTO t VALUES ((SELECT count(*) FROM t), 0)",
        "INSERT INTO t(a) VALUES ((SELECT 1, 2))",
        "SELECT * FROM t",
        "WITH x(n) AS (SELECT 5 UNION ALL SELECT 6) INSERT INTO t SELECT n, n FROM x",
        "WITH x(n) AS (SELECT 5 UNION ALL SELECT 6) INSERT INTO t VALUES ((SELECT max(n) FROM x), 'max')",
        "WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM x WHERE n < 5) INSERT INTO t SELECT n, 'x' FROM x",
        "WITH t AS (SELECT 9 AS a, 9 AS b) INSERT INTO t SELECT * FROM t",
        "INSERT INTO t WITH x AS (SELECT 7) SELECT *, 'inner' FROM x",
        "INSERT INTO t SELECT 1, 2 UNION SELECT 3, 4 ORDER BY 1 DESC",
        "INSERT INTO t VALUES (8, 8) UNION ALL VALUES (9, 9)",
        "SELECT * FROM t",
        "UPDATE t SET b = (SELECT c FROM u WHERE u.a = t.a) WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a)",
        "UPDATE t SET a = (SELECT max(a) FROM t) WHERE a = 0",
        "UPDATE t SET a = a + 1 WHERE a IN (SELECT a FROM t WHERE a > 5)",
        "UPDATE t SET b = nope.b",
        "UPDATE t SET b = (SELECT nope)",
        "WITH x(n) AS (SELECT 5) UPDATE t SET b = (SELECT n FROM x) WHERE a IN x",
        "SELECT * FROM t",
        "WITH x(n) AS (SELECT 1) DELETE FROM t WHERE a IN x",
        "DELETE FROM t WHERE a > (SELECT avg(a) FROM t)",
        "DELETE FROM t AS z WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.a = z.a)",
        "SELECT * FROM t",
        "INSERT INTO u VALUES (1, 'again') ON CONFLICT DO UPDATE SET c = c || (SELECT count(*) FROM u) || excluded.c WHERE a IN (SELECT a FROM u)",
        "INSERT INTO u SELECT a, 'more' FROM u WHERE 1 ON CONFLICT(a) DO UPDATE SET c = excluded.c || (SELECT excluded.a + u.a)",
        "INSERT INTO u SELECT a, 'more' FROM u ON CONFLICT DO NOTHING",
        "SELECT * FROM u",
        "CREATE TABLE c(a CHECK (a IN (SELECT 1)))",
        "CREATE INDEX i ON t(a) WHERE a IN (SELECT 1)",
        "CREATE INDEX i ON t((SELECT 1))",
        "CREATE TABLE d(a DEFAULT (SELECT 1))",
        "INSERT INTO d DEFAULT VALUES",
    ],
    // An upsert after a join, and after VALUES in a query.
    &[
        "CREATE TABLE t(a UNIQUE, b)",
        "CREATE TABLE u(a, b)",
        "INSERT INTO u VALUES (1, 2), (3, 4)",
        "INSERT INTO t SELECT u.a, u.b FROM u JOIN u AS x ON u.a = x.a ON CONFLICT DO NOTHING",
        "INSERT INTO t SELECT u.a, u.b FROM u JOIN u AS x USING (a) ON CONFLICT DO UPDATE SET b = b + 1",
        "INSERT INTO t VALUES (1, 2) UNION ALL VALUES (5, 6) ON CONFLICT DO NOTHING",
        "INSERT INTO t SELECT * FROM u ON CONFLICT DO NOTHING",
        "INSERT INTO t SELECT u.a, u.b FROM u CROSS JOIN u AS x ON CONFLICT DO NOTHING",
        "SELECT * FROM t",
        "UPDATE t SET b = (WITH x AS (SELECT t.a AS n) SELECT (SELECT n FROM x) + 1)",
        "DELETE FROM t WHERE (WITH x AS (SELECT t.a AS n) SELECT (SELECT n FROM x)) = 3",
        "SELECT * FROM t",
    ],
    // A table that is called as the row that could not be added.
    &[
        "CREATE TABLE excluded(a INTEGER PRIMARY KEY, c)",
        "INSERT INTO excluded VALUES (1, 'old')",
        "INSERT INTO excluded VALUES (1, 'new') ON CONFLICT DO UPDATE SET c = excluded.c || '!'",
        "INSERT INTO excluded AS e VALUES (1, 'new') ON CONFLICT DO UPDATE SET c = excluded.c || e.c",
        "SELECT * FROM excluded",
    ],
    // Views.
    &[
        "CREATE TABLE t(a, b COLLATE NOCASE)",
        "INSERT INTO t VALUES (1, 'x'), (2, 'Y'), (3, 'y')",
        "CREATE VIEW v(n, m) AS SELECT a + 1, b FROM t",
        "CREATE VIEW v AS SELECT 1",
        "CREATE VIEW IF NOT EXISTS v AS SELECT 1",
        "CREATE VIEW t AS SELECT 1",
        "CREATE TABLE v(a)",
        "CREATE TABLE IF NOT EXISTS v(a)",
        "CREATE INDEX i ON v(n)",
        "SELECT n, m FROM v WHERE n > 2",
        "SELECT * FROM v WHERE m = 'Y'",
        "SELECT v.*, t.* FROM v CROSS JOIN t ON v.n = t.a",
        "SELECT rowid FROM v",
        "SELECT sql FROM sqlite_schema WHERE name = 'v'",
        "INSERT INTO v VALUES (1, 2)",
        "UPDATE v SET n = 1",
        "DELETE FROM v",
        "CREATE VIEW w AS WITH x AS (SELECT * FROM v) SELECT x.n AS k, count(*) FROM x GROUP BY m",
        "SELECT * FROM w",
        "SELECT * FROM (SELECT * FROM w) AS w ORDER BY 1 DESC",
        "CREATE VIEW few(a, b, c) AS SELECT 1, 2",
        "SELECT * FROM few",
        "CREATE VIEW lost AS SELECT * FROM nope",
        "SELECT * FROM lost",
        "CREATE VIEW ask AS SELECT ?",
        "CREATE VIEW x1 AS SELECT * FROM x2",
        "CREATE VIEW x2 AS SELECT * FROM x1",
        "SELECT * FROM x1",
        "DROP TABLE v",
        "DROP VIEW t",
        "DROP VIEW v",
        "DROP VIEW v",
        "DROP VIEW IF EXISTS v",
        "SELECT * FROM w",
        "CREATE VIEW v(n, m) AS SELECT 10, 'z'",
        "SELECT * FROM w",
        "DROP TABLE t",
        "SELECT name FROM sqlite_schema",
    ],
    // Rows, and the values of columns.
    &[
        "CREATE TABLE t(a, b INT, c TEXT, d REAL, e NUMERIC, f BLOB)",
        "INSERT INTO t VALUES (1, 2, 3, 4, 5, 6), ('x', NULL, 1.5, '2', '3.0', x'00ff')",
        "INSERT INTO t(b, a) VALUES ('7', '7'), (7.0, 7.0), ('7.5', -0.0)",
        "INSERT INTO t(a, a, b, rowid) VALUES (1, 2, 3, 40)",
        "INSERT INTO t(oid, a) VALUES (NULL, 'new')",
        "INSERT INTO main.t DEFAULT VALUES",
        "INSERT INTO t SELECT * FROM t",
        "INSERT INTO t(a) SELECT b FROM t WHERE b > 2 ORDER BY b DESC LIMIT 3",
        "INSERT INTO t(d) VALUES (-0.0), (1e15), (1e300), (9007199254740993), (-140737488355328), (140737488355328.0)",
        "SELECT rowid, * FROM t",
        "INSERT INTO t VALUES (?, ?2, ?1, ?, 1, 2)|?a|?b|?c",
        "INSERT INTO t VALUES (1)",
        "INSERT INTO t(a) VALUES (1, 2)",
        "INSERT INTO t(a, b) VALUES (1, 2), (3)",
        "INSERT INTO t(a) SELECT a, b FROM t",
        "INSERT INTO t(z) VALUES (1)",
        "INSERT INTO t(a) VALUES (z)",
        "INSERT INTO t(a) VALUES (\"z\")",
        "INSERT INTO t() VALUES ()",
        "INSERT INTO t(rowid) VALUES ('x')",
        "INSERT INTO t(rowid) VALUES (1.5)",
        "INSERT INTO t(rowid) VALUES ('77')",
        "INSERT INTO t(rowid) VALUES (78.0)",
        "INSERT INTO t(rowid) VALUES (1)",
        "INSERT INTO nothing VALUES (1)",
        "UPDATE t SET a = a + 1 WHERE b = 7",
        "UPDATE t SET a = b, b = a WHERE rowid < 3",
        "UPDATE t SET a = 1, a = 2 WHERE rowid = 1",
        "UPDATE t AS u SET c = u.a || t.b",
        "UPDATE t AS u SET c = u.a || u.b WHERE u.rowid > 4",
        "UPDATE t SET rowid = rowid + 100 WHERE rowid > 5",
        "UPDATE t SET rowid = NULL WHERE rowid = 1",
        "UPDATE t SET z = 1",
        "UPDATE t SET a = z",
        "UPDATE t SET d = 'x', e = '1e3' WHERE rowid = 2",
        "SELECT rowid, * FROM t",
        "DELETE FROM t WHERE rowid % 2 = 0",
        "DELETE FROM t WHERE z",
        "DELETE FROM t AS u WHERE u.a IS NULL",
        "SELECT rowid, * FROM t",
        "DELETE FROM t",
        "DELETE FROM t",
        "INSERT INTO t(a) VALUES (1)",
        "SELECT rowid, * FROM t",
    ],
    // The rowid, by its own name and as a column.
    &[
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v)",
        "INSERT INTO t VALUES (NULL, 1), (10, 2), (NULL, 3), ('20', 4), (21.0, 5)",
        "INSERT INTO t(v) VALUES (6)",
        "INSERT INTO t VALUES (10, 7)",
        "INSERT INTO t VALUES ('x', 7)",
        "INSERT OR IGNORE INTO t VALUES ('x', 7)",
        "INSERT INTO t VALUES (-5, 7), (0, 8)",
        "INSERT INTO t(rowid, id, v) VALUES (100, 101, 1)",
        "INSERT INTO t(id, rowid, v) VALUES (102, 103, 1)",
        "INSERT INTO t(rowid, rowid) VALUES (104, 105)",
        "INSERT INTO t VALUES (-0.0, 1)",
        "UPDATE t SET id = id + 1",
        "UPDATE t SET id = id - 1000",
        "UPDATE t SET id = 5 WHERE v = 3",
        "UPDATE t SET id = 'x' WHERE v = 3",
        "UPDATE OR REPLACE t SET id = 5",
        "SELECT * FROM t",
        "INSERT INTO t VALUES (9223372036854775807, 'last')",
        "INSERT OR REPLACE INTO t VALUES (9223372036854775807, 'last again')",
        "SELECT * FROM t",
    ],
    &[
        "CREATE TABLE neg(v)",
        "INSERT INTO neg(rowid, v) VALUES (-10, 1)",
        "INSERT INTO neg(v) VALUES (2)",
        "SELECT rowid, v FROM neg",
        "CREATE TABLE named(rowid TEXT, v)",
        "INSERT INTO named VALUES ('a', 1)",
        "INSERT INTO named(rowid, oid) VALUES ('b', 7)",
        "UPDATE named SET rowid = 'c', _rowid_ = 9 WHERE v = 1",
        "SELECT oid, * FROM named",
    ],
    // Rowids that are counted.
    &[
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v UNIQUE)",
        "SELECT * FROM sqlite_sequence",
        "INSERT INTO t(v) VALUES ('a'), ('b')",
        "DELETE FROM t",
        "INSERT INTO t(v) VALUES ('c')",
        "SELECT * FROM t",
        "INSERT INTO t VALUES (100, 'd')",
        "INSERT INTO t VALUES (50, 'e')",
        "INSERT OR IGNORE INTO t VALUES (200, 'e')",
        "INSERT INTO t VALUES (300, 'e')",
        "INSERT INTO t(v) VALUES ('f')",
        "UPDATE t SET id = 1000 WHERE v = 'f'",
        "INSERT INTO t(v) VALUES ('g')",
        "SELECT * FROM t",
        "SELECT * FROM sqlite_sequence",
        "UPDATE sqlite_sequence SET seq = 5000",
        "INSERT INTO t(v) VALUES ('h')",
        "CREATE TABLE u(id INTEGER PRIMARY KEY AUTOINCREMENT)",
        "INSERT INTO u DEFAULT VALUES",
        "INSERT INTO u VALUES (-7)",
        "DELETE FROM sqlite_sequence WHERE name = 't'",
        "INSERT INTO t(v) VALUES ('i')",
        "INSERT INTO t VALUES (9223372036854775807, 'j')",
        "INSERT INTO t(v) VALUES ('k')",
        "SELECT * FROM sqlite_sequence",
        "DROP TABLE t",
        "SELECT * FROM sqlite_sequence",
        "DROP TABLE sqlite_sequence",
        "CREATE INDEX s ON sqlite_sequence(name)",
        "CREATE TABLE w(id INTEGER PRIMARY KEY AUTOINCREMENT, v CHECK (v > 0))",
        "INSERT INTO w VALUES (-5, 1)",
        "SELECT * FROM sqlite_sequence",
        "INSERT OR IGNORE INTO w VALUES (5, 0)",
        "INSERT INTO w(v) VALUES (1)",
        "SELECT * FROM sqlite_sequence",
        "UPDATE w SET v = 2",
        "INSERT INTO w(v) SELECT v FROM w WHERE 0",
        "SELECT * FROM w",
    ],
    // Constraints, and what each does about a conflict.
    &[
        "CREATE TABLE u(a INTEGER PRIMARY KEY, b UNIQUE ON CONFLICT REPLACE, c NOT NULL ON CONFLICT IGNORE DEFAULT 5, \
         d NOT NULL ON CONFLICT REPLACE DEFAULT 6, CHECK (c < 100), CONSTRAINT big CHECK (d < 100))",
        "INSERT INTO u VALUES (1, 2, 3, 4), (2, 3, 4, 5)",
        "INSERT INTO u VALUES (5, 2, 3, 4)",
        "INSERT INTO u VALUES (6, 3, NULL, 4)",
        "INSERT INTO u VALUES (6, 3, 4, NULL)",
        "INSERT OR REPLACE INTO u VALUES (6, 3, NULL, 4)",
        "INSERT OR ABORT INTO u VALUES (7, 3, 4, 5)",
        "INSERT OR ABORT INTO u VALUES (7, 7, NULL, 5)",
        "INSERT OR ABORT INTO u VALUES (7, 7, 1, NULL)",
        "INSERT OR IGNORE INTO u VALUES (7, 7, 100, 5), (8, 8, 8, 8)",
        "INSERT OR REPLACE INTO u VALUES (7, 7, 100, 5)",
        "INSERT OR FAIL INTO u VALUES (9, 9, 9, 9), (10, 9, 9, 9), (11, 11, 11, 11)",
        "INSERT OR FAIL INTO u VALUES (12, 12, 9, 9), (12, 12, 9, 9), (13, 13, 11, 11)",
        "SELECT * FROM u",
        "UPDATE u SET b = 9",
        "SELECT * FROM u",
        "INSERT INTO u VALUES (20, 20, 1, 1), (21, 21, 1, 1), (22, 22, 1, 1)",
        "UPDATE OR IGNORE u SET b = 21",
        "UPDATE OR IGNORE u SET a = 21",
        "UPDATE OR FAIL u SET c = a * 5",
        "SELECT * FROM u",
        "UPDATE u SET a = a + 1",
        "UPDATE u SET c = NULL",
        "UPDATE u SET d = NULL",
        "SELECT * FROM u",
        "INSERT OR ROLLBACK INTO u VALUES (21, 1, 1, 1)",
        "SELECT * FROM u",
    ],
    // One row can take the place of several.
    &[
        "CREATE TABLE t(a UNIQUE, b UNIQUE, c INTEGER PRIMARY KEY, d)",
        "CREATE UNIQUE INDEX t_d ON t(d DESC, a) WHERE d > 5",
        "CREATE INDEX t_all ON t(d, c, b, a)",
        "INSERT INTO t VALUES (1, 10, 100, 7), (2, 20, 200, 7), (3, 30, 300, 7), (4, 40, 400, 7), (NULL, NULL, 500, 1)",
        "INSERT INTO t VALUES (NULL, NULL, 600, 1), (NULL, NULL, 700, 6), (NULL, NULL, 800, 6)",
        "REPLACE INTO t VALUES (1, 20, 300, 7)",
        "SELECT * FROM t",
        "UPDATE OR REPLACE t SET a = 4, b = 20 WHERE c = 500",
        "SELECT * FROM t",
        "UPDATE t SET d = d + 5",
        "UPDATE OR REPLACE t SET c = 700 WHERE c <> 700",
        "SELECT * FROM t",
    ],
    &[
        "CREATE TABLE m(a UNIQUE ON CONFLICT IGNORE, b UNIQUE ON CONFLICT REPLACE, c UNIQUE ON CONFLICT FAIL, \
         d INTEGER PRIMARY KEY ON CONFLICT REPLACE, e)",
        "INSERT INTO m VALUES (1, 1, 1, 1, 1), (2, 2, 2, 2, 2), (3, 3, 3, 3, 3), (4, 4, 4, 4, 4)",
        "INSERT INTO m VALUES (1, 2, 5, 3, 5)",
        "SELECT * FROM m",
        "INSERT INTO m VALUES (5, 2, 5, 3, 6)",
        "SELECT * FROM m",
        "INSERT INTO m VALUES (6, 5, 4, 1, 7)",
        "INSERT INTO m VALUES (7, 7, 7, 7, 7), (8, 8, 7, 1, 8), (9, 9, 9, 9, 9)",
        "SELECT * FROM m",
        "UPDATE m SET a = 7, b = 1",
        "UPDATE m SET b = 1",
        "SELECT * FROM m",
    ],
    // Without rowids.
    &[
        "CREATE TABLE w(a TEXT COLLATE NOCASE, b INT, c, d UNIQUE, PRIMARY KEY(b DESC, a)) WITHOUT ROWID",
        "CREATE INDEX w_c ON w(c, a)",
        "CREATE INDEX w_a ON w(a COLLATE BINARY)",
        "INSERT INTO w VALUES ('a', 1, 2, 3), ('A', 2, 3, 4), ('b', 1, 2, 5)",
        "INSERT INTO w VALUES ('A', 1, 2, 9)",
        "INSERT INTO w VALUES (NULL, 1, 2, 9)",
        "INSERT INTO w VALUES ('A', 1.5, 2, 9), ('A', '1.0', 9, 9)",
        "INSERT INTO w(rowid) VALUES (1)",
        "INSERT OR REPLACE INTO w VALUES ('A', 1, 'new', 5)",
        "INSERT OR REPLACE INTO w VALUES (NULL, 1, 'new', 5)",
        "INSERT OR IGNORE INTO w VALUES (NULL, 1, 'new', 6), ('q', 7, 7, 7)",
        "SELECT * FROM w ORDER BY b, a",
        "UPDATE w SET a = 'Q' WHERE a = 'q'",
        "UPDATE w SET a = 'z', b = b + 1",
        "UPDATE w SET b = b + 1",
        "SELECT * FROM w ORDER BY b, a",
        "UPDATE w SET rowid = 5",
        "UPDATE w SET b = NULL",
        "DELETE FROM w WHERE b = 3",
        "DELETE FROM w WHERE c IS NOT NULL",
        "SELECT * FROM w",
    ],
    // Indexes on expressions and on some of the rows.
    &[
        "CREATE TABLE t(a INT, b TEXT, c)",
        "INSERT INTO t VALUES (1, 'One', 5), (2, 'two', NULL), (3, 'ONE', 7), (4, NULL, 7)",
        "CREATE UNIQUE INDEX t_low ON t(lower(b))",
        "CREATE UNIQUE INDEX t_low ON t(lower(b)) WHERE a <> 3",
        "CREATE UNIQUE INDEX t_low ON t(b)",
        "CREATE UNIQUE INDEX IF NOT EXISTS t_low ON t(b)",
        "CREATE UNIQUE INDEX IF NOT EXISTS t_low ON nothing(b)",
        "CREATE INDEX t_sum ON t(a + c, c COLLATE NOCASE DESC, 'text', 1)",
        "CREATE INDEX t_quoted ON t(\"b\", 'c')",
        "CREATE INDEX t_z ON t(z)",
        "CREATE INDEX t_z ON t(\"z\")",
        "CREATE INDEX t_z ON t(a || \"z\")",
        "CREATE INDEX t_p ON t(a) WHERE b = ?",
        "CREATE INDEX t_n ON t(a) WHERE current_time > b",
        "CREATE INDEX t_n ON t(count(a))",
        "CREATE INDEX t_n ON t(a NULLS FIRST)",
        "CREATE INDEX t_rowid ON t(rowid)",
        "CREATE INDEX t_oid ON t(a) WHERE oid > 1",
        "CREATE INDEX t_twice ON t(a, a)",
        "CREATE INDEX t_now ON t(a, current_date)",
        "CREATE INDEX t_next ON t(rowid + 1)",
        "CREATE INDEX t_text ON t(\"rowid\")",
        "INSERT INTO t VALUES (5, 'TWO', 1)",
        "INSERT OR REPLACE INTO t VALUES (5, 'TWO', 1)",
        "INSERT INTO t VALUES (3, 'two', 1)",
        "UPDATE t SET a = 9 WHERE a = 3",
        "SELECT * FROM t",
        "DROP INDEX t_low",
        "UPDATE t SET a = 9 WHERE a = 3",
        "DROP INDEX t_low",
        "DROP INDEX IF EXISTS t_low",
        "DROP INDEX main.t_sum",
        "SELECT name, sql FROM sqlite_schema",
    ],
    // Which statements can make what.
    &[
        "CREATE  TABLE if not exists  main . t1 ( a INTEGER , b ) -- hi\n ; ",
        "CREATE table 'q''r'(x)",
        "CREATE table [a b](x) /* c */",
        "CREATE unique index if not exists main.i1 on t1(a, b DESC) where a > 1 ;  ",
        "CREATE  index  i2 on t1 ( a+1 )   ",
        "CREATE index i3 on t1(b) -- c\n",
        "CREATE index i4 on t1(b) /* c */ ;",
        "CREATE TABLE au(id INTEGER PRIMARY KEY AUTOINCREMENT, b UNIQUE, c, UNIQUE(b), UNIQUE(c,b), UNIQUE(b,c), UNIQUE(c,b))",
        "CREATE TABLE wr(a,b,c,d UNIQUE, PRIMARY KEY(c,a), UNIQUE(a,c), UNIQUE(c,a), UNIQUE(b COLLATE nocase), UNIQUE(b)) WITHOUT ROWID",
        "CREATE TABLE p(a INT PRIMARY KEY, b, UNIQUE(a), UNIQUE(a COLLATE NOCASE), UNIQUE(b DESC), UNIQUE(b))",
        "CREATE TABLE p2(a INTEGER PRIMARY KEY, UNIQUE(a), UNIQUE(a))",
        "CREATE TABLE p3(a, UNIQUE(a), PRIMARY KEY(a)) WITHOUT ROWID",
        "CREATE TABLE p4(a UNIQUE ON CONFLICT REPLACE, b, UNIQUE(a), UNIQUE(b), UNIQUE(b) ON CONFLICT IGNORE)",
        "INSERT INTO p4 VALUES (1, 1), (2, 1), (1, 3)",
        "SELECT * FROM p4",
        "CREATE TABLE p5(a UNIQUE ON CONFLICT REPLACE, UNIQUE(a) ON CONFLICT IGNORE)",
        "INSERT INTO wr VALUES (1, 2, 3, 4), (2, 3, 4, 5)",
        "INSERT INTO p2 VALUES (5), (NULL)",
        "INSERT INTO p3 VALUES (5), ('x')",
        "SELECT type, name, tbl_name, sql FROM sqlite_schema",
        "CREATE TABLE T1(z)",
        "CREATE TABLE IF NOT EXISTS T1(z)",
        "CREATE TABLE i1(z)",
        "CREATE TABLE IF NOT EXISTS i1(z)",
        "CREATE INDEX t1 ON t1(a)",
        "CREATE INDEX IF NOT EXISTS t1 ON t1(a)",
        "CREATE TABLE sqlite_x(a)",
        "CREATE INDEX sqlite_x ON t1(a)",
        "DROP TABLE i1",
        "DROP INDEX t1",
        "DROP TABLE nothing",
        "DROP TABLE IF EXISTS nothing",
        "DROP TABLE sqlite_schema",
        "DROP TABLE sqlite_master",
        "DROP INDEX sqlite_autoindex_p_1",
        "DROP TABLE T1",
        "SELECT name FROM sqlite_schema",
        "INSERT INTO sqlite_schema VALUES (1, 2, 3, 4, 5)",
        "UPDATE sqlite_master SET sql = 1",
        "DELETE FROM sqlite_schema",
        "CREATE INDEX s ON sqlite_schema(sql)",
        "DROP TABLE wr;",
        "DROP TABLE au",
    ],
    &[
        "CREATE TABLE d(a, A)",
        "CREATE TABLE d(a PRIMARY KEY, b PRIMARY KEY)",
        "CREATE TABLE d(a PRIMARY KEY, PRIMARY KEY(b), b)",
        "CREATE TABLE d(a AUTOINCREMENT)",
        "CREATE TABLE d(a INT PRIMARY KEY AUTOINCREMENT)",
        "CREATE TABLE d(a) WITHOUT ROWID",
        "CREATE TABLE d(a PRIMARY KEY) foo",
        "CREATE TABLE d(a PRIMARY KEY) WITHOUT foo",
        "CREATE TABLE d(a, UNIQUE(zz))",
        "CREATE TABLE d(a, UNIQUE(a + 1))",
        "CREATE TABLE d(a, CHECK(zz))",
        "CREATE TABLE d(a, CHECK(a > ?))",
        "CREATE TABLE d(a, CHECK(count(*)))",
        "CREATE TABLE d(a, CHECK(current_date))",
        "CREATE TABLE d(a DEFAULT (b))",
        "CREATE TABLE d(a DEFAULT (\"b\"))",
        "CREATE TABLE d(a DEFAULT (?))",
        "CREATE TABLE d(a DEFAULT -b)",
        "CREATE TABLE d(a b c d e(1, 2) f)",
        "CREATE TABLE d(a) STRICT",
        "CREATE TABLE d(a STRICT) STRICT",
        "CREATE TABLE d(a INTEGER(5)) STRICT",
        "CREATE TABLE d(a ANY, b INTEGER PRIMARY KEY AUTOINCREMENT) STRICT, WITHOUT ROWID",
        "CREATE TABLE d(a,)",
        "CREATE TABLE d(a,, b)",
        "CREATE TABLE d()",
        "CREATE TABLE d",
        "CREATE TABLE d(a UNIQUE UNIQUE NOT NULL NULL CONSTRAINT x CONSTRAINT y DEFAULT 1 DEFAULT 2 CHECK (a) CHECK (a < 5))",
        "INSERT INTO d DEFAULT VALUES",
        "SELECT * FROM d",
        "DROP TABLE d",
        "CREATE TABLE d(a CHECK (\"zz\"), b CONSTRAINT ccc)",
        "DROP TABLE d",
        "CREATE TABLE d(a CONSTRAINT x, CONSTRAINT y, CONSTRAINT z UNIQUE(a) CHECK (a > 1) UNIQUE (a))",
        "DROP TABLE d",
        "CREATE TABLE d(a, b REFERENCES q(z) ON DELETE CASCADE ON UPDATE NO ACTION MATCH full NOT DEFERRABLE INITIALLY DEFERRED, \
         FOREIGN KEY (a, b) REFERENCES q ON DELETE SET NULL DEFERRABLE)",
        "INSERT INTO d VALUES (1, 2)",
        "CREATE TABLE e(a DEFAULT word, b DEFAULT 'x' NOT NULL, c DEFAULT (1 + 2), d DEFAULT (abs(-5)), e DEFAULT TRUE, \
         f TEXT DEFAULT 9223372036854775808, g DEFAULT -5, h INT DEFAULT '7', i DEFAULT CURRENT_TIMESTAMP, j DEFAULT NULL)",
        "INSERT INTO e(i) VALUES (1)",
        "SELECT * FROM e",
        "CREATE TABLE f(a DEFAULT (count(*)))",
        "INSERT INTO f DEFAULT VALUES",
        "CREATE TABLE g(a INTEGER PRIMARY KEY DEFAULT 7, b)",
        "INSERT INTO g(b) VALUES (1)",
        "INSERT INTO g DEFAULT VALUES",
        "SELECT * FROM g",
        "CREATE TABLE a;",
        "CREATE TABLE a.b(c)",
        "CREATE VIRTUAL TABLE v USING nothing",
    ],
    // Columns that only take their type.
    &[
        "CREATE TABLE s(i INT, n INTEGER, r REAL, t TEXT, b BLOB, a ANY, k INT PRIMARY KEY) STRICT",
        "INSERT INTO s VALUES (1, '2', 3, 4, x'05', '6', 7)",
        "INSERT INTO s VALUES (NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
        "INSERT INTO s VALUES (1.0, 2, '3', 4.5, x'', 1.0, '8')",
        "INSERT INTO s(k, i) VALUES (9, 'x')",
        "INSERT INTO s(k, i) VALUES (9, 1.5)",
        "INSERT INTO s(k, r) VALUES (9, 'x')",
        "INSERT INTO s(k, t) VALUES (9, x'00')",
        "INSERT INTO s(k, b) VALUES (9, 'x')",
        "INSERT OR IGNORE INTO s(k, b) VALUES (9, 'x')",
        "INSERT OR REPLACE INTO s(k, i) VALUES (7, 5)",
        "UPDATE s SET i = 'x'",
        "UPDATE s SET a = x'00', r = i",
        "SELECT * FROM s",
        "SELECT typeof(i), typeof(r), typeof(a) FROM s",
    ],
    // Transactions.
    &[
        "BEGIN",
        "CREATE TABLE t(a UNIQUE)",
        "INSERT INTO t VALUES (1)",
        "BEGIN",
        "INSERT INTO t VALUES (2), (1)",
        "INSERT INTO t VALUES (3)",
        "COMMIT",
        "COMMIT",
        "ROLLBACK",
        "SELECT * FROM t",
        "BEGIN IMMEDIATE TRANSACTION",
        "INSERT INTO t VALUES (4)",
        "CREATE TABLE u(x)",
        "ROLLBACK TRANSACTION",
        "SELECT * FROM u",
        "SELECT * FROM t",
        "BEGIN",
        "INSERT INTO t VALUES (5)",
        "INSERT OR ROLLBACK INTO t VALUES (6), (5)",
        "COMMIT",
        "SELECT * FROM t",
        "BEGIN",
        "INSERT INTO t VALUES (7)",
        "INSERT OR FAIL INTO t VALUES (8), (7), (9)",
        "INSERT INTO t VALUES (10)",
        "END TRANSACTION",
        "SELECT * FROM t",
        "reopen",
        "SELECT * FROM t",
    ],
    &[
        "CREATE TABLE t(a)",
        "SAVEPOINT one",
        "INSERT INTO t VALUES (1)",
        "SAVEPOINT two",
        "INSERT INTO t VALUES (2)",
        "SAVEPOINT ONE",
        "INSERT INTO t VALUES (3)",
        "ROLLBACK TO one",
        "INSERT INTO t VALUES (4)",
        "ROLLBACK TRANSACTION TO SAVEPOINT two",
        "INSERT INTO t VALUES (5)",
        "BEGIN",
        "RELEASE nothing",
        "ROLLBACK TO nothing",
        "SELECT * FROM t",
        "RELEASE SAVEPOINT two",
        "RELEASE one",
        "RELEASE one",
        "SELECT * FROM t",
        "BEGIN",
        "SAVEPOINT a",
        "CREATE TABLE u(x)",
        "INSERT INTO u VALUES (1)",
        "ROLLBACK TO a",
        "SELECT * FROM u",
        "CREATE TABLE u(x, y)",
        "RELEASE a",
        "INSERT INTO u VALUES (1, 2)",
        "COMMIT",
        "SELECT * FROM u",
        "SAVEPOINT a",
        "DELETE FROM t",
        "ROLLBACK",
        "SAVEPOINT a",
        "DELETE FROM t WHERE a = 1",
        "COMMIT",
        "SELECT * FROM t",
    ],
    // What an INSERT does instead of failing.
    &[
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b UNIQUE, c, d DEFAULT 0)",
        "INSERT INTO t VALUES (1, 'x', 5, 0), (2, 'y', 6, 0)",
        "INSERT INTO t VALUES (1, 'z', 7, 0) ON CONFLICT DO NOTHING",
        "INSERT INTO t VALUES (1, 'z', 7, 0) ON CONFLICT(a) DO NOTHING",
        "INSERT INTO t VALUES (1, 'z', 7, 0) ON CONFLICT(b) DO NOTHING",
        "INSERT INTO t VALUES (1, 'z', 7, 0) ON CONFLICT(a) DO UPDATE SET c = excluded.c, d = d + 1",
        "INSERT INTO t VALUES (3, 'x', 8, 0) ON CONFLICT(b) DO UPDATE SET c = excluded.c + t.c, d = d + 1 WHERE t.c < 10",
        "INSERT INTO t VALUES (3, 'x', 8, 0) ON CONFLICT(b) DO UPDATE SET c = excluded.c + t.c, d = d + 1 WHERE t.c < 10",
        "INSERT INTO t VALUES (3, 'x', 8, 0) ON CONFLICT(b) DO UPDATE SET b = 'y'",
        "INSERT INTO t VALUES (1, 'y', 8, 0) ON CONFLICT(b) DO UPDATE SET c = 'by b' ON CONFLICT(a) DO UPDATE SET c = 'by a'",
        "INSERT INTO t VALUES (1, 'y', 8, 0) ON CONFLICT(a) DO UPDATE SET c = 'by a' ON CONFLICT(b) DO UPDATE SET c = 'by b'",
        "INSERT INTO t VALUES (1, 'y', 8, 0) ON CONFLICT(b) DO UPDATE SET c = 'only b'",
        "INSERT INTO t VALUES (1, 'y', 8, 0) ON CONFLICT(a) DO UPDATE SET c = 'only a'",
        "SELECT * FROM t",
        "INSERT INTO t VALUES (9, 'x', 8, 0) ON CONFLICT(a) DO NOTHING ON CONFLICT DO UPDATE SET d = 'any'",
        "INSERT INTO t VALUES (9, 'x', 8, 0) ON CONFLICT DO NOTHING ON CONFLICT(a) DO NOTHING",
        "INSERT INTO t VALUES (9, 'x', 8, 0) ON CONFLICT(c) DO NOTHING",
        "INSERT INTO t VALUES (9, 'x', 8, 0) ON CONFLICT(a, b) DO NOTHING",
        "INSERT INTO t AS u VALUES (9, 'x', 8, 0) ON CONFLICT(b) DO UPDATE SET c = u.c || '!'",
        "INSERT INTO t AS u VALUES (9, 'x', 8, 0) ON CONFLICT(b) DO UPDATE SET c = t.c || '!'",
        "INSERT INTO t(b) SELECT b FROM t WHERE true ON CONFLICT(b) DO UPDATE SET d = excluded.a",
        "INSERT INTO t(b) SELECT b FROM t ON CONFLICT(b) DO UPDATE SET d = excluded.a",
        "INSERT INTO t DEFAULT VALUES ON CONFLICT DO NOTHING",
        "SELECT * FROM t",
        "INSERT INTO t VALUES (1, 'q', 8, 0) ON CONFLICT(rowid) DO UPDATE SET d = 'rowid'",
        "INSERT INTO t VALUES (1, 'q', 8, 0) ON CONFLICT(a) DO UPDATE SET a = 50, b = excluded.rowid",
        "INSERT OR IGNORE INTO t VALUES (50, 'q', 8, 0) ON CONFLICT(a) DO UPDATE SET b = 'y'",
        "INSERT OR REPLACE INTO t VALUES (50, 'y', 8, 0) ON CONFLICT(b) DO UPDATE SET d = 'both'",
        "INSERT OR REPLACE INTO t VALUES (50, 'new', 8, 0) ON CONFLICT(b) DO UPDATE SET d = 'both'",
        "SELECT * FROM t",
        "CREATE UNIQUE INDEX t_c ON t(c COLLATE NOCASE) WHERE d = 'c'",
        "INSERT INTO t VALUES (60, 60, 'q', 'c'), (61, 61, 'Q', 'c')",
        "INSERT INTO t VALUES (60, 60, 'q', 'c')",
        "INSERT INTO t VALUES (61, 61, 'Q', 'c') ON CONFLICT(c) DO NOTHING",
        "INSERT INTO t VALUES (61, 61, 'Q', 'c') ON CONFLICT(c) WHERE d = 'c' DO NOTHING",
        "INSERT INTO t VALUES (61, 61, 'Q', 'c') ON CONFLICT(c COLLATE NOCASE) WHERE d = 'c' DO NOTHING",
        "INSERT INTO t VALUES (61, 61, 'Q', 'c') ON CONFLICT(c COLLATE BINARY) WHERE d = 'c' DO NOTHING",
        "SELECT * FROM t",
    ],
    &[
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b UNIQUE, c UNIQUE ON CONFLICT REPLACE, d UNIQUE)",
        "INSERT INTO t VALUES (1, 1, 1, 1), (2, 2, 2, 2), (3, 3, 3, 3), (4, 4, 4, 4)",
        "INSERT INTO t VALUES (9, 1, 2, 3) ON CONFLICT(d) DO UPDATE SET d = 'd' ON CONFLICT(c) DO UPDATE SET d = 'c'",
        "INSERT INTO t VALUES (9, 1, 2, 4) ON CONFLICT(c) DO UPDATE SET d = 'c' ON CONFLICT(d) DO UPDATE SET d = 'd'",
        "INSERT INTO t VALUES (1, 9, 2, 9) ON CONFLICT(b) DO UPDATE SET d = 'b'",
        "INSERT INTO t VALUES (1, 2, 3, 9) ON CONFLICT(d) DO NOTHING ON CONFLICT DO UPDATE SET d = 'any'",
        "INSERT INTO t VALUES (9, 9, 2, 1) ON CONFLICT(d) DO NOTHING",
        "INSERT INTO t VALUES (9, 9, 2, 1) ON CONFLICT(b) DO NOTHING",
        "SELECT * FROM t",
        "INSERT OR IGNORE INTO t VALUES (9, 9, 2, 1) ON CONFLICT DO UPDATE SET c = 'd'",
        "INSERT OR REPLACE INTO t VALUES (1, 9, 2, 1) ON CONFLICT(b) DO NOTHING",
        "SELECT * FROM t",
    ],
    // Which key ON CONFLICT is about.
    &[
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT COLLATE NOCASE, c, d)",
        "CREATE UNIQUE INDEX i1 ON t(b)",
        "CREATE UNIQUE INDEX i2 ON t(c COLLATE NOCASE)",
        "CREATE UNIQUE INDEX i3 ON t(c || d)",
        "CREATE UNIQUE INDEX i4 ON t(d DESC, b COLLATE BINARY) WHERE a > 1 AND b < 5",
        "CREATE UNIQUE INDEX i5 ON t(b, c, b)",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b COLLATE NOCASE) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b COLLATE BINARY) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(c COLLATE BINARY) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(c || t.d) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT((C||D)) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT((c||d) COLLATE NOCASE) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(d, b) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b, d) WHERE a > 1 AND b < 5 DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b, d) WHERE b < 5 AND a > 1 DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b, d) WHERE a > 1 DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b DESC) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b, c) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b, b, c) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(b) WHERE a > 7 DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(a) WHERE z DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(+a) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(a, a) DO NOTHING",
        "INSERT INTO t VALUES (1, 2, 3, 4) ON CONFLICT(a COLLATE BINARY) DO NOTHING",
    ],
    // A UNIQUE that is the primary key too, without rowids.
    &[
        "CREATE TABLE x(a, b, UNIQUE(a), PRIMARY KEY(a DESC)) WITHOUT ROWID",
        "INSERT INTO x VALUES (1, 2), (2, 3)",
        "SELECT * FROM x",
        "CREATE TABLE y(a, b, UNIQUE(b), UNIQUE(a DESC), PRIMARY KEY(a) ON CONFLICT IGNORE, UNIQUE(a, b)) WITHOUT ROWID",
        "INSERT INTO y VALUES (1, 2), (2, 3), (1, 5)",
        "SELECT * FROM y",
        "CREATE TABLE z(a, b, UNIQUE(a), PRIMARY KEY(a, a)) WITHOUT ROWID",
        "INSERT INTO z VALUES (1, 2), (2, 3)",
        "CREATE TABLE q(a, b, PRIMARY KEY(a) ON CONFLICT IGNORE, UNIQUE(a) ON CONFLICT REPLACE) WITHOUT ROWID",
        "SELECT type, name FROM sqlite_schema",
    ],
    // More than one statement at once, and none.
    &[
        "run CREATE TABLE t(a); INSERT INTO t VALUES (1);; INSERT INTO t VALUES (2)",
        "run INSERT INTO t VALUES (3); INSERT INTO nothing VALUES (1); INSERT INTO t VALUES (4)",
        "run ",
        "run ;; -- nothing\n",
        "SELECT * FROM t",
    ],
];

/// Makes up statements that change a database.
pub struct Maker {
    pub rng: Rng,
    /// The tables there can be, and their columns.
    tables: Vec<(String, Vec<&'static str>)>,
    /// How many tables and indexes there were.
    made: usize,
}

const NAMES: &[&str] = &["a", "b", "c", "d", "e"];
const VALUES: &[&str] = &[
    "NULL", "0", "1", "2", "3", "4", "5", "6", "7", "1.0", "2.5", "-3", "'1'", "'x'", "'X'", "'x '", "''",
    "x'31'", "'3.0'",
];

impl Maker {
    pub fn new(seed: u64) -> Maker {
        Maker {
            rng: Rng(seed),
            tables: Vec::new(),
            made: 0,
        }
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.rng.below(from.len())]
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.rng.below(n) == 0
    }

    /// Statements that make some tables, and `count` more.
    pub fn statements(&mut self, count: usize) -> Vec<String> {
        let mut all: Vec<String> = (0..1 + self.rng.below(3)).map(|_| self.table()).collect();
        while all.len() < count {
            let (table, columns) = self.some_table();
            let next = match self.rng.below(40) {
                0..18 => self.insert(&table, &columns),
                18..26 => self.update(&table, &columns),
                26..30 => self.delete(&table, &columns),
                30 | 31 => format!("SELECT * FROM {table} NOT INDEXED"),
                32 | 33 => self.index(&table, &columns),
                34 if self.one_in(3) => self.table(),
                34 if self.one_in(3) => format!("DROP TABLE {table}"),
                34 => format!("DROP INDEX i{}", self.rng.below(self.made + 1)),
                35 => self
                    .pick(&["BEGIN", "BEGIN IMMEDIATE", "SAVEPOINT s", "SAVEPOINT u"])
                    .to_string(),
                36 | 37 => self
                    .pick(&["COMMIT", "END", "RELEASE s", "RELEASE u"])
                    .to_string(),
                38 => self
                    .pick(&["ROLLBACK", "ROLLBACK TO s", "ROLLBACK TO u"])
                    .to_string(),
                _ if self.one_in(20) => format!("DELETE FROM {table}"),
                _ => format!("SELECT count(*), max(rowid) FROM {table}"),
            };
            all.push(next);
        }
        all.push("COMMIT".to_string());
        all
    }

    fn some_table(&mut self) -> (String, Vec<&'static str>) {
        let i = self.rng.below(self.tables.len());
        self.tables[i].clone()
    }

    fn table(&mut self) -> String {
        self.made += 1;
        let name = format!("t{}", self.made);
        let columns = NAMES[..2 + self.rng.below(4)].to_vec();
        let strict = self.one_in(6);
        let without_rowid = self.one_in(3);
        let single_key = self.rng.below(columns.len() * 2);
        let mut parts = Vec::new();
        for (i, column) in columns.iter().enumerate() {
            let is_id = i == single_key && !without_rowid && !self.one_in(3);
            let kind = match strict {
                _ if is_id => "INTEGER",
                true => self.pick(&["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"]),
                false => self.pick(&["", "INT", "REAL", "TEXT", "NUMERIC", "BLOB"]),
            };
            let mut part = format!("{column} {kind}");
            if i == single_key {
                part += " PRIMARY KEY";
                part += self.pick(&["", "", "", " DESC"]);
                part += &self.conflict();
                if is_id && self.one_in(3) {
                    part += " AUTOINCREMENT";
                }
            }
            if self.one_in(6) {
                part += " UNIQUE";
                part += &self.conflict();
            }
            if self.one_in(6) {
                part += " NOT NULL";
                part += &self.conflict();
            }
            if self.one_in(5) {
                part += &format!(" DEFAULT {}", self.pick(VALUES));
            }
            if self.one_in(5) {
                part += self.pick(&[" COLLATE NOCASE", " COLLATE RTRIM"]);
            }
            if self.one_in(8) {
                part += &format!(" CHECK ({})", self.condition(&columns));
            }
            parts.push(part);
        }
        if single_key >= columns.len() && (without_rowid || self.one_in(3)) {
            parts.push(format!("PRIMARY KEY ({}){}", self.key(&columns), self.conflict()));
        }
        if self.one_in(3) {
            parts.push(format!("UNIQUE ({}){}", self.key(&columns), self.conflict()));
        }
        let options = match (without_rowid, strict) {
            (true, true) => " WITHOUT ROWID, STRICT",
            (true, false) => " WITHOUT ROWID",
            (false, true) => " STRICT",
            (false, false) => "",
        };
        self.tables.push((name.clone(), columns));
        format!("CREATE TABLE {name}({}){options}", parts.join(", "))
    }

    fn conflict(&mut self) -> String {
        if !self.one_in(3) {
            return String::new();
        }
        format!(
            " ON CONFLICT {}",
            self.pick(&["ROLLBACK", "ABORT", "FAIL", "IGNORE", "REPLACE"])
        )
    }

    /// Some of `columns`, for a key.
    fn key(&mut self, columns: &[&str]) -> String {
        let some: Vec<String> = (0..1 + self.rng.below(3))
            .map(|_| {
                let column = self.pick(columns);
                let collation = self.pick(&["", "", "", " COLLATE NOCASE", " COLLATE BINARY"]);
                format!("{column}{collation}{}", self.pick(&["", "", " DESC"]))
            })
            .collect();
        some.join(", ")
    }

    fn index(&mut self, table: &str, columns: &[&str]) -> String {
        self.made += 1;
        let unique = self.pick(&["", "", "UNIQUE "]);
        let parts = if self.one_in(4) {
            format!("{}, {}", self.value(columns), self.key(columns))
        } else {
            self.key(columns)
        };
        let filter = match self.one_in(4) {
            true => format!(" WHERE {}", self.condition(columns)),
            false => String::new(),
        };
        format!("CREATE {unique}INDEX i{} ON {table}({parts}){filter}", self.made)
    }

    /// Something that says which rows, so that no index helps to find them:
    /// what order they come in matters when they are in conflict.
    fn condition(&mut self, columns: &[&str]) -> String {
        let column = self.pick(columns);
        let value = self.pick(VALUES);
        let how = self.pick(&["=", "<", ">", "<>", "IS NOT", ">="]);
        format!("(+{column} {how} {value}) + 0")
    }

    /// A value made of `columns`.
    fn value(&mut self, columns: &[&str]) -> String {
        let column = self.pick(columns);
        match self.rng.below(5) {
            0 => format!("{column} + 1"),
            1 => format!("{column} || 'y'"),
            2 => format!("-{column}"),
            3 => format!("coalesce({column}, {})", self.pick(VALUES)),
            _ => format!("{column} % 4"),
        }
    }

    /// A value that is not made of any columns. Now and then it is one that
    /// needs pages of its own.
    fn constant(&mut self) -> String {
        match self.rng.below(12) {
            0 => {
                let long = if self.one_in(4) { 9000 } else { 300 };
                let len = self.rng.below(long);
                format!("'{}'", self.pick(&["k", "Lm", "n o"]).repeat(len / 3))
            }
            1 | 2 => format!("{}", self.rng.below(100)),
            _ => self.pick(VALUES).to_string(),
        }
    }

    fn insert(&mut self, table: &str, columns: &[&'static str]) -> String {
        let verb = match self.rng.below(3) {
            0 => self.pick(&[
                "INSERT OR ROLLBACK",
                "INSERT OR ABORT",
                "INSERT OR FAIL",
                "INSERT OR IGNORE",
                "REPLACE",
            ]),
            _ => "INSERT",
        };
        if self.one_in(20) {
            return format!("{verb} INTO {table} DEFAULT VALUES");
        }
        let mut some: Vec<&str> = columns.iter().copied().filter(|_| !self.one_in(5)).collect();
        if some.is_empty() || self.one_in(12) {
            some.push("rowid");
        }
        let rows = if self.one_in(6) {
            let (other, there) = self.some_table();
            let values: Vec<String> = some.iter().map(|_| self.value(&there)).collect();
            format!(
                "SELECT {} FROM {other} NOT INDEXED WHERE {} LIMIT 30",
                values.join(", "),
                self.condition(&there)
            )
        } else {
            let count = if self.one_in(5) { 40 } else { 1 + self.rng.below(4) };
            let rows: Vec<String> = (0..count)
                .map(|_| {
                    let values: Vec<String> = some.iter().map(|_| self.constant()).collect();
                    format!("({})", values.join(", "))
                })
                .collect();
            format!("VALUES {}", rows.join(", "))
        };
        let mut rescues = String::new();
        while self.one_in(4) {
            let target = match self.one_in(4) {
                true => String::new(),
                false => format!("({})", self.key(columns)),
            };
            let action = match self.one_in(3) {
                true => "NOTHING".to_string(),
                false => format!("UPDATE SET {}", self.changes(columns, "excluded.")),
            };
            rescues += &format!(" ON CONFLICT{target} DO {action}");
        }
        format!("{verb} INTO {table}({}) {rows}{rescues}", some.join(", "))
    }

    fn changes(&mut self, columns: &[&str], from: &str) -> String {
        let changes: Vec<String> = (0..1 + self.rng.below(2))
            .map(|_| {
                let column = if self.one_in(12) {
                    "rowid"
                } else {
                    self.pick(columns)
                };
                let value = match self.rng.below(4) {
                    0 => self.constant(),
                    1 => format!("{from}{}", self.pick(columns)),
                    _ => self.value(columns),
                };
                format!("{column} = {value}")
            })
            .collect();
        changes.join(", ")
    }

    fn update(&mut self, table: &str, columns: &[&str]) -> String {
        let over = match self.rng.below(3) {
            0 => self.pick(&[
                " OR ROLLBACK",
                " OR ABORT",
                " OR FAIL",
                " OR IGNORE",
                " OR REPLACE",
            ]),
            _ => "",
        };
        let filter = match self.one_in(5) {
            true => String::new(),
            false => format!(" WHERE {}", self.condition(columns)),
        };
        // In the order of the table: a row can be in conflict with one that
        // changes later.
        format!(
            "UPDATE{over} {table} NOT INDEXED SET {}{filter}",
            self.changes(columns, "")
        )
    }

    fn delete(&mut self, table: &str, columns: &[&str]) -> String {
        format!(
            "DELETE FROM {table} WHERE {} AND {}",
            self.condition(columns),
            self.condition(columns)
        )
    }
}
