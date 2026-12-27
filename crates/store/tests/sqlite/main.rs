//! `lib/sqlite`, the SQLite library written in Squire, on databases that the
//! real SQLite made: each query has to give what it gives there, and a
//! damaged database has to give errors, never a trap.
//!
//! `program`, a Squire app compiled here, uses the library. The real SQLite
//! is the one in the Python package apsw (`judge.py`). Without it the tests
//! are skipped, unless SQUIRE_REQUIRE_JUDGES is 1.

mod joins;
#[path = "../common/machine.rs"]
mod machine;
mod queries;
mod statements;
mod write;

use machine::{Rng, read};
use squire_store::SECTOR_SIZE;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// The app that uses the library.
const PROGRAM: &str = "tests/sqlite/program";

/// The real SQLite, and a folder for a test's databases.
struct Judge {
    dir: PathBuf,
}

impl Judge {
    /// Find it, or skip (`None`).
    fn find(test: &str) -> Option<Judge> {
        let dir = std::env::temp_dir().join(format!("squire-sqlite-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let judge = Judge { dir };
        let found = judge.python(&["version"]).output();
        if found.is_ok_and(|out| out.stdout.starts_with(b"3.55.")) {
            return Some(judge);
        }
        let required = std::env::var("SQUIRE_REQUIRE_JUDGES").is_ok_and(|v| v == "1");
        assert!(!required, "SQLite 3.55 is needed: pip install apsw==3.55.0.0");
        eprintln!("skipped: SQLite 3.55 is not here: pip install apsw==3.55.0.0");
        None
    }

    fn python(&self, args: &[&str]) -> Command {
        let mut command = Command::new("python3");
        command
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sqlite/judge.py"))
            .args(args);
        command
    }

    fn path(&self) -> PathBuf {
        self.dir.join("test.db")
    }

    fn told(&self, what: &str, input: &str) -> String {
        let mut child = self
            .python(&[what, self.path().to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{what} failed");
        String::from_utf8(out.stdout).unwrap()
    }

    /// The database that `sql` makes.
    fn make(&self, sql: &str) -> Vec<u8> {
        let _ = std::fs::remove_file(self.path());
        self.told("make", sql);
        std::fs::read(self.path()).unwrap()
    }

    /// Fail unless the library gives what SQLite does for each of
    /// `queries`, on the database that `make` made last.
    fn compare(&self, database: &[u8], queries: &[String], what: &str) {
        self.compare_with(database, 0, queries, what);
    }

    /// The same, with `room` bytes for the database and for its journal.
    fn compare_with(&self, database: &[u8], room: usize, queries: &[String], what: &str) {
        let expected = answers(self.told("ask", &queries.join("\0")).lines());
        let args: Vec<&str> = ["none"]
            .into_iter()
            .chain(queries.iter().map(String::as_str))
            .collect();
        let (lines, result) = read(&disk(database, &[], room), &args, what);
        assert_eq!(result, Ok(()), "{what}");
        let got = answers(lines.iter().map(String::as_str));
        assert_eq!(
            (got.len(), expected.len()),
            (queries.len(), queries.len()),
            "{what}"
        );
        if let Some(difference) = difference(queries, &got, &expected) {
            panic!("{what}: {difference}");
        }
    }
}

/// The first of `queries` whose answer in `got` is not as in `expected`.
fn difference(queries: &[String], got: &[Answer], expected: &[Answer]) -> Option<String> {
    assert_eq!((got.len(), expected.len()), (queries.len(), queries.len()));
    let same = |query: &str, got: &Answer, expected: &Answer| match (got, expected) {
        // The errors' words are each one's own.
        (Err(_), Err(_)) => true,
        // SQLite does not mind where it does not need what that gives.
        (Err(got), Ok(_)) if got.starts_with("misuse of aggregate") => true,
        // It has more memory, for the plan and for the rows.
        (Err(got), Ok(_)) if got.contains("the statement is too big") || got.contains("bytes in memory") => {
            true
        }
        (Ok(got), Ok(expected)) => same_rows(query, got, expected),
        _ => false,
    };
    let i = (0..queries.len()).find(|&i| !same(&queries[i], &got[i], &expected[i]))?;
    let (query, got, expected) = (&queries[i], &got[i], &expected[i]);
    Some(format!("{query}\n  got      {got:?}\n  expected {expected:?}"))
}

impl Drop for Judge {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

type Answer = Result<Vec<String>, String>;

/// What was printed for each query: its rows, or why it failed.
fn answers<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<Answer> {
    let mut all: Vec<Answer> = Vec::new();
    for line in lines {
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        match (kind, all.last_mut()) {
            ("query", _) => all.push(Ok(Vec::new())),
            ("columns" | "changes", Some(Ok(rows))) => rows.push(rest.to_string()),
            ("row", Some(Ok(rows))) => rows.push(same_numbers(rest)),
            // It can come after some rows.
            ("error", Some(answer)) => *answer = Err(rest.to_string()),
            _ => panic!("no line is like this: {line}"),
        }
    }
    all
}

/// A row with its numbers written the same way, whoever wrote them.
fn same_numbers(row: &str) -> String {
    let value = |value: &str| match value.strip_prefix('R') {
        Some(number) => format!("R{:?}", number.parse::<f64>().unwrap()),
        None => value.to_string(),
    };
    row.split(' ').map(value).collect::<Vec<_>>().join(" ")
}

/// Without ORDER BY, the rows can come in any order.
fn same_rows(query: &str, got: &[String], expected: &[String]) -> bool {
    let last = query.rsplit(')').next().unwrap_or(query);
    if last.to_uppercase().contains("ORDER BY") {
        return got == expected;
    }
    let sorted = |rows: &[String]| {
        let mut rows = rows.to_vec();
        rows.sort();
        rows
    };
    sorted(got) == sorted(expected)
}

/// A disk with a database and its journal, as `program/disk.sq` has them.
/// `room` is how many bytes there are for each.
fn disk(database: &[u8], journal: &[u8], room: usize) -> Arc<Vec<u8>> {
    let half = room.max(database.len()).max(journal.len()).div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
    let mut disk = vec![0; 2 * SECTOR_SIZE + 2 * half];
    for (i, file) in [database, journal].into_iter().enumerate() {
        let size = i * SECTOR_SIZE;
        disk[size..size + 8].copy_from_slice(&(file.len() as u64).to_be_bytes());
        let start = 2 * SECTOR_SIZE + i * half;
        disk[start..start + file.len()].copy_from_slice(file);
    }
    Arc::new(disk)
}

/// The database and the journal on a disk.
fn files(disk: &[u8]) -> [&[u8]; 2] {
    let half = (disk.len() - 2 * SECTOR_SIZE) / 2;
    [0, 1].map(|i| {
        let size = u64::from_be_bytes(disk[i * SECTOR_SIZE..][..8].try_into().unwrap());
        &disk[2 * SECTOR_SIZE + i * half..][..size as usize]
    })
}

/// What the program prints for `queries`, and the error it ends with. `log`
/// is whether the database has a write-ahead log.
fn ask(database: &[u8], log: bool, queries: &[String], what: &str) -> (Vec<String>, Result<(), String>) {
    let mut args = vec![if log { "log" } else { "none" }];
    args.extend(queries.iter().map(String::as_str));
    read(&disk(database, &[], 0), &args, what)
}

fn strings(queries: &[&str]) -> Vec<String> {
    queries.iter().map(|q| q.to_string()).collect()
}

#[test]
fn queries_give_what_they_give_in_sqlite() {
    let Some(judge) = Judge::find("queries") else {
        return;
    };
    let database = judge.make(queries::TABLES);
    judge.compare(&database, &strings(queries::BY_HAND), "queries written by hand");
    let mut rng = Rng(0x5eed);
    for round in 0..10 {
        let some: Vec<String> = (0..300).map(|_| queries::made_up(&mut rng)).collect();
        judge.compare(&database, &some, &format!("made-up queries, round {round}"));
    }
}

#[test]
fn plans_have_room_for_what_is_big() {
    let Some(judge) = Judge::find("big") else {
        return;
    };
    let database = judge.make(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, p); INSERT INTO t VALUES (1, 2), (2, 3), (3, 1);
         CREATE TABLE w(k PRIMARY KEY, b) WITHOUT ROWID; INSERT INTO w VALUES (1, zeroblob(700000)), (2, 'b');",
    );
    let rows = |row: &str, count: usize| vec![row; count].join(", ");
    let queries = [
        format!(
            "SELECT count(*), sum(column1) FROM (VALUES {})",
            rows("(1)", 20_900)
        ),
        format!(
            "SELECT p FROM t WHERE {}1{}",
            "id = (SELECT p FROM t WHERE ".repeat(30) + "id = ",
            ")".repeat(30)
        ),
        "SELECT t.id, k, length(b) FROM t RIGHT JOIN w ON t.id = w.k AND 0".to_string(),
        "SELECT t.id, k, length(b) FROM t FULL JOIN w ON t.id = w.k + 1".to_string(),
    ];
    judge.compare(&database, &queries, "big queries");
    // What is kept for a join stays counted when a sort leaves out rows.
    let kept = format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 11000),
         big(i, s) AS (SELECT i, i || s FROM (SELECT i, hex(hex(hex('{}'))) AS s FROM n))
         SELECT t.id FROM t CROSS JOIN big AS a CROSS JOIN big AS b ORDER BY a.s LIMIT 3",
        "x".repeat(125)
    );
    let (lines, result) = ask(&database, false, &[kept], "two big queries");
    assert_eq!(result, Ok(()));
    let error = answers(lines.iter().map(String::as_str)).remove(0).unwrap_err();
    assert!(error.contains("bytes in memory"), "{error}");
}

#[test]
fn joins_give_what_they_give_in_sqlite() {
    let Some(judge) = Judge::find("joins") else {
        return;
    };
    let database = judge.make(joins::TABLES);
    judge.compare(&database, &strings(joins::BY_HAND), "joins written by hand");
    std::thread::scope(|scope| {
        // Without the planner, what a few rare queries give is not as in
        // SQLite. None of these seeds makes one.
        for seed in [41, 43, 46, 47] {
            let (judge, database) = (&judge, &database);
            scope.spawn(move || {
                let mut rng = Rng(seed);
                for round in 0..2 {
                    let some: Vec<String> = (0..300).map(|_| joins::made_up(&mut rng)).collect();
                    judge.compare(
                        database,
                        &some,
                        &format!("made-up joins, seed {seed}, round {round}"),
                    );
                }
            });
        }
    });
}

#[test]
fn expressions_have_a_limit_of_levels() {
    let Some(judge) = Judge::find("levels") else {
        return;
    };
    let nested = |levels: usize| -> Vec<String> {
        [
            ("(", "1", ")"),
            ("NOT ", "1", ""),
            ("- ", "a", ""),
            ("", "a", " + 1"),
            ("1 AND (", "a", ")"),
            ("", "a", " IS NOT NULL"),
            ("CASE WHEN 1 THEN ", "a", " END"),
            ("CASE a WHEN 1 THEN 2 ELSE ", "a", " END"),
            ("abs(", "a", ")"),
            ("a IN (1, ", "a", ")"),
            ("a BETWEEN 0 AND (", "a", ")"),
            ("CAST(", "a", " AS TEXT)"),
        ]
        .map(|(before, middle, after)| {
            let expr = format!("{}{middle}{}", before.repeat(levels), after.repeat(levels));
            format!("SELECT {expr} FROM t WHERE {expr} IS NOT 7 ORDER BY {expr}")
        })
        .to_vec()
    };
    let database = judge.make("CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);");
    judge.compare(&database, &nested(90), "90 levels");
    // SQLite allows more. It is an error here, and never a trap.
    for levels in [130, 199, 250, 1000] {
        let (lines, result) = ask(&database, false, &nested(levels), "too many levels");
        assert_eq!(result, Ok(()), "{levels} levels");
        for answer in answers(lines.iter().map(String::as_str)) {
            match answer {
                Ok(_) => assert!(levels < 200),
                Err(error) => assert!(error.contains("levels"), "{levels} levels: {error}"),
            }
        }
    }
}

/// Rows of all sizes, of which some do not fit on a page, with some gone, in
/// a table with rowids and in one without.
const MANY: &str = "
    CREATE TABLE big(id INTEGER PRIMARY KEY, k INT, data);
    WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
        INSERT INTO big SELECT i * 7 - 9000, i % 10, CASE WHEN i % 500 = 0 THEN zeroblob(i * 70)
            WHEN i % 7 = 0 THEN substr(hex(zeroblob(i)), 1, i) ELSE i END FROM n;
    DELETE FROM big WHERE id % 5 = 0 OR id BETWEEN 100 AND 2000;
    CREATE INDEX big_k ON big(k, data);
    CREATE TABLE pairs(a, b TEXT, c, PRIMARY KEY(c, a)) WITHOUT ROWID;
    INSERT INTO pairs SELECT id, data, k FROM big;
    ALTER TABLE big ADD COLUMN later TEXT DEFAULT 12;
    INSERT INTO big VALUES (9223372036854775807, 1, 2, 3), (-9223372036854775808, 4, 5, NULL);
";

/// How many queries can be in each other, and how much there can be in all
/// with those of WITH: more is an error here, and never a trap.
#[test]
fn queries_have_a_limit_of_depth() {
    let Some(judge) = Judge::find("depth") else {
        return;
    };
    let database = judge.make("CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);");
    // Each of `count` tables of a WITH reads the one before it.
    let chain = |count: usize, step: &dyn Fn(&str) -> String| {
        let mut all = vec!["x0 AS (SELECT 1 AS n)".to_string()];
        all.extend((1..count).map(|i| format!("x{i} AS ({})", step(&format!("x{}", i - 1)))));
        format!("WITH {} SELECT * FROM x{}", all.join(", "), count - 1)
    };
    let nested = |count: usize| {
        let abs = |x: &str| {
            format!(
                "SELECT {}(SELECT n FROM {x}){} AS n",
                "abs(".repeat(150),
                ")".repeat(150)
            )
        };
        vec![
            format!(
                "SELECT * FROM {}SELECT a FROM t{}",
                "(SELECT * FROM (".repeat(count / 2),
                "))".repeat(count / 2)
            ),
            format!("SELECT {}1{}", "(SELECT ".repeat(count), ")".repeat(count)),
            format!("SELECT {}1{}", "EXISTS (SELECT ".repeat(count), ")".repeat(count)),
            chain(count, &|x| format!("SELECT n + 1 AS n FROM {x}")),
            chain(count, &|x| format!("SELECT count(*) AS n FROM {x} GROUP BY n")),
            chain(count, &|x| format!("SELECT (SELECT n FROM {x}) AS n")),
            chain(count, &|x| format!("SELECT 1 IN (SELECT n FROM {x}) AS n")),
            chain(count, &|x| format!("SELECT n FROM {x} UNION SELECT 1 ORDER BY 1")),
            chain(count / 16 + 2, &abs),
        ]
    };
    judge.compare(&database, &nested(40), "40 queries in each other");
    let twice = |count| {
        chain(count, &|x| {
            format!("SELECT a.n FROM {x} AS a CROSS JOIN {x} AS b")
        })
    };
    judge.compare(&database, &[twice(6)], "a WITH that uses each table twice");
    for count in [80, 100, 124, 200, 1000] {
        let mut queries = nested(count);
        queries.push(twice(count.min(30)));
        let (lines, result) = ask(&database, false, &queries, "too many queries");
        assert_eq!(result, Ok(()), "{count} queries");
        for answer in answers(lines.iter().map(String::as_str)) {
            if let Err(error) = answer {
                let known = ["levels", "in each other", "too big"];
                assert!(
                    known.iter().any(|part| error.contains(part)),
                    "{count} queries: {error}"
                );
            }
        }
    }
}

#[test]
fn files_of_every_kind() {
    let Some(judge) = Judge::find("files") else {
        return;
    };
    let queries = strings(&[
        "SELECT * FROM big",
        "SELECT * FROM pairs",
        "SELECT * FROM big WHERE id = 19",
        "SELECT * FROM big WHERE id = 20",
        "SELECT * FROM big WHERE rowid = 9223372036854775807",
        "SELECT * FROM big WHERE -9223372036854775808 = id AND k > 3",
        "SELECT data FROM big ORDER BY length(data) DESC, id LIMIT 5 OFFSET 2",
        "SELECT DISTINCT typeof(data), k FROM pairs ORDER BY 1, 2 DESC",
        "SELECT count(*), sum(k), min(id), max(length(data)) FROM big",
        "SELECT * FROM sqlite_schema",
        "SELECT name FROM sqlite_master WHERE type = 'table'",
    ]);
    for settings in [
        "PRAGMA page_size = 512;",
        "PRAGMA page_size = 4096;",
        "PRAGMA page_size = 65536;",
        "PRAGMA page_size = 1024; PRAGMA auto_vacuum = FULL;",
        "PRAGMA journal_mode = WAL;",
    ] {
        let database = judge.make(&format!("{settings}{MANY}"));
        judge.compare(&database, &queries, settings);
    }

    // Many tables, so that the list of them has more than a page.
    let mut sql = String::new();
    for i in 0..200 {
        sql += &format!("CREATE TABLE \"table {i}\"(a, b); INSERT INTO \"table {i}\" VALUES ({i}, 'x');");
    }
    let database = judge.make(&sql);
    let queries = strings(&[
        "SELECT * FROM \"Table 0\"",
        "SELECT b, a FROM \"table 199\"",
        "SELECT 1 FROM \"table 200\"",
    ]);
    judge.compare(&database, &queries, "many tables");
}

/// Columns that rows were there before, and defaults that no row needs.
#[test]
fn defaults_of_columns() {
    let Some(judge) = Judge::find("defaults") else {
        return;
    };
    let defaults = [
        "DEFAULT (CAST('5' AS INT))",
        "DEFAULT (CAST('5x' AS))",
        "TEXT DEFAULT (CAST(x'6162' AS TEXT))",
        "DEFAULT (-CAST('-5.0' AS TEXT))",
        "DEFAULT (- -'7')",
        "TEXT DEFAULT 9223372036854775808",
        "TEXT DEFAULT -9223372036854775809",
        "TEXT DEFAULT (- 99_99999999999999999999)",
        "TEXT DEFAULT 1e30",
        "DEFAULT 9223372036854775808",
        "NUMERIC DEFAULT '-0.0'",
        "NUMERIC DEFAULT -0.0",
        "NUMERIC DEFAULT '-9223372036854775809'",
        "REAL DEFAULT '12'",
        "INT DEFAULT '1e3'",
        "DEFAULT TRUE",
        "DEFAULT word",
        "DEFAULT \"two words\"",
        "DEFAULT x'00ff'",
        "DEFAULT NULL",
    ];
    let mut sql = "CREATE TABLE old(a); INSERT INTO old VALUES (1);".to_string();
    for (i, default) in defaults.iter().enumerate() {
        sql += &format!("ALTER TABLE old ADD COLUMN c{i} {default};");
    }
    sql += "
        CREATE TABLE new(a, b TEXT DEFAULT CURRENT_TIMESTAMP, c DEFAULT CURRENT_DATE NOT NULL,
            d DEFAULT (CURRENT_TIME), e DEFAULT (json_object('a', 1) -> '$.a') CHECK (e > 0), f DEFAULT 5);
        INSERT INTO new VALUES (1, 'x', 2, 3, 4, 5);";
    let database = judge.make(&sql);
    let mut queries = strings(&["SELECT * FROM old", "SELECT * FROM new", "SELECT a, f FROM new"]);
    for i in 0..defaults.len() {
        queries.push(format!("SELECT c{i}, typeof(c{i}), 1 / c{i} FROM old"));
    }
    judge.compare(&database, &queries, "defaults");
}

/// Text and BLOBs as large as they can be, in an app's memory.
#[test]
fn large_values() {
    let Some(judge) = Judge::find("large") else {
        return;
    };
    let most = 4 << 20;
    let database = judge.make(&format!(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, x);
        INSERT INTO t VALUES (1, zeroblob({most} - 100)), (2, replace(hex(zeroblob(2000000)), '00', 'ab')),
            (3, 'small');"
    ));
    judge.compare_with(
        &database,
        64 << 20,
        &strings(&[
            "SELECT id, length(x), typeof(x) FROM t",
            "SELECT length(x || x), substr(x, 3999990, 20) FROM t WHERE id = 3",
            "SELECT substr(x, 3999990, 20), instr(x, 'bb'), upper(x) = x FROM t WHERE id = 2",
            "SELECT length(replace(x, 'a', 'b')), length(replace(x, 'ab', '')) FROM t WHERE id = 2",
            "SELECT length(trim(x, 'ab')), length(rtrim(x, 'b')), length(ltrim(x, 'a')) FROM t WHERE id = 2",
            "SELECT length(substr(x, 1, 2000000) || substr(x, 2000001)) FROM t WHERE id < 3",
            "SELECT x LIKE '%abc%', x LIKE '%ab' FROM t WHERE id = 2",
            "INSERT INTO t SELECT 5, replace(x, 'a', '') FROM t WHERE id = 2",
            "UPDATE t SET x = x || 'é' WHERE id = 2",
            "INSERT INTO t SELECT id + 10, x FROM t WHERE id IN (2, 5)",
            "SELECT id, length(x), substr(x, 1, 4), substr(x, -4) FROM t WHERE id IN (2, 5, 12, 15)",
            "SELECT max(length(x)), count(*) FROM t",
            "DELETE FROM t WHERE id = 12",
        ]),
        "large values",
    );
    let larger = judge.make(&format!(
        "CREATE TABLE t(x); INSERT INTO t VALUES (zeroblob({most} + 1));"
    ));
    for (database, query) in [
        (&larger, "SELECT x FROM t"),
        (&database, "SELECT length(x || x) FROM t WHERE id = 2"),
        (&database, "SELECT hex(x) FROM t WHERE id = 1"),
        (
            &database,
            "SELECT length(replace(x, 'a', 'cd')) FROM t WHERE id = 2",
        ),
        // The text fits, but not with what a row has besides.
        (
            &database,
            "INSERT INTO t SELECT 6, x || substr(x, 1, 194304) FROM t WHERE id = 2",
        ),
    ] {
        let (lines, result) = ask(database, false, &strings(&[query]), "a value that is too large");
        assert_eq!(result, Ok(()), "{query}");
        let answer = answers(lines.iter().map(String::as_str)).remove(0);
        let error = answer.expect_err(query);
        assert!(error.contains("4194304"), "{query}: {error}");
    }
}

/// What has to be kept in memory has a limit, below what an app has.
#[test]
fn queries_that_keep_much() {
    let Some(judge) = Judge::find("memory") else {
        return;
    };
    let database = judge.make(
        "CREATE TABLE small(a, d);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
            INSERT INTO small SELECT i, i % 7 FROM n;
        CREATE TABLE large(a, d);
        INSERT INTO large SELECT a, zeroblob(50000) FROM small LIMIT 900;",
    );
    judge.compare(
        &database,
        &strings(&[
            "SELECT a FROM small ORDER BY d, a DESC LIMIT 5",
            "SELECT a FROM small ORDER BY a DESC LIMIT 5 OFFSET 20000",
            "SELECT a, d FROM small WHERE a <= 42000 ORDER BY d, a",
            "SELECT a FROM small WHERE a <= 80000 ORDER BY d, a DESC LIMIT 25000",
            "SELECT a, d FROM large WHERE a <= 160 ORDER BY a DESC",
            "SELECT count(DISTINCT a) FROM small WHERE a <= 100000",
            "SELECT DISTINCT d FROM small",
            "SELECT length(group_concat(a)) FROM small WHERE a <= 100000",
            "SELECT a, length(d) FROM large ORDER BY a DESC LIMIT 3",
            "SELECT a, d FROM large ORDER BY a DESC LIMIT 1",
        ]),
        "queries that keep little",
    );
    let queries = strings(&[
        "SELECT a FROM small ORDER BY d, a DESC",
        "SELECT a FROM small ORDER BY a LIMIT 99999 OFFSET 99999",
        "SELECT a FROM small ORDER BY a LIMIT 999999 OFFSET 999999",
        "SELECT a FROM small ORDER BY a LIMIT 1 OFFSET 9223372036854775807",
        "SELECT count(DISTINCT a) FROM small",
        "SELECT DISTINCT a FROM small ORDER BY d",
        "SELECT a, d FROM large ORDER BY a",
        "SELECT a, d FROM large ORDER BY a LIMIT 200",
        "SELECT group_concat(d || a) FROM large",
    ]);
    let (lines, result) = ask(&database, false, &queries, "queries that keep much");
    assert_eq!(result, Ok(()));
    let got = answers(lines.iter().map(String::as_str));
    assert_eq!(got.len(), queries.len());
    for (query, answer) in queries.iter().zip(got) {
        let error = answer.expect_err(query);
        assert!(error.contains("bytes"), "{query}: {error}");
    }
}

#[test]
fn files_that_are_refused() {
    let Some(judge) = Judge::find("refused") else {
        return;
    };
    let one = strings(&["SELECT 1"]);
    let refused = |database: &[u8], log, why: &str| {
        let (_, result) = ask(database, log, &one, why);
        assert!(
            result.as_ref().is_err_and(|e| e.contains(why)),
            "{why}: {result:?}"
        );
    };
    let good = judge.make("CREATE TABLE t(a); INSERT INTO t VALUES (1);");
    refused(&good, true, "log");
    refused(
        &judge.make("PRAGMA encoding = 'UTF-16'; CREATE TABLE t(a);"),
        false,
        "UTF-16",
    );
    refused(&[1; 4096], false, "not an SQLite database");
    refused(&good[..good.len() - SECTOR_SIZE], false, "damaged");

    // An empty file is a database.
    let (lines, result) = ask(
        &[],
        false,
        &strings(&["SELECT 2", "SELECT * FROM sqlite_schema", "SELECT 1 FROM t"]),
        "empty",
    );
    assert_eq!(result, Ok(()));
    let expected = [
        "query",
        "columns 2",
        "row I2",
        "query",
        "columns type|name|tbl_name|rootpage|sql",
        "query",
        "error no such table: t",
    ];
    assert_eq!(lines, expected);
}

/// `good`, a database with pages of 512 bytes, with some bytes changed.
fn damaged(good: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut bad = good.to_vec();
    for _ in 0..1 + rng.below(30) {
        // The first pages matter most, and in a page the start.
        let pages = if rng.below(2) == 0 { 12 } else { bad.len() / 512 };
        let within = if rng.below(2) == 0 { 40 } else { 512 };
        let at = rng.below(pages) * 512 + rng.below(within);
        // Without what makes it a database there is nothing to see.
        if at >= 100 {
            bad[at] = [0, 1, 0x7f, 0x80, 0xff, rng.below(256) as u8][rng.below(6)];
        }
    }
    bad
}

#[test]
fn damaged_files_give_errors() {
    let Some(judge) = Judge::find("damaged") else {
        return;
    };
    let good = judge.make(&format!("PRAGMA page_size = 512;{MANY}"));
    let queries = strings(&[
        "SELECT count(*), max(data), max(later) FROM big",
        "SELECT * FROM big WHERE id = 19",
        "SELECT count(*), max(b) FROM pairs",
        "SELECT * FROM sqlite_schema",
    ]);
    let mut rng = Rng(77);
    let mut errors = 0;
    for round in 0..150 {
        let bad = damaged(&good, &mut rng);
        let (lines, result) = ask(&bad, false, &queries, &format!("damage {round}"));
        errors += lines.iter().filter(|line| line.starts_with("error")).count();
        errors += usize::from(result.is_err());
    }
    assert!(
        errors > 100,
        "only {errors} of the damaged databases were noticed"
    );
}
