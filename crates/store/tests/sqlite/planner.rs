//! Made-up queries on tables with many rows and indexes, where the planner
//! has a choice.

use crate::machine::Rng;
use crate::queries::pick;

pub const TABLES: &str = "
    CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c REAL, d, e TEXT COLLATE NOCASE);
    CREATE INDEX t_a ON t(a);
    CREATE INDEX t_ab ON t(a DESC, b, d);
    CREATE INDEX t_b ON t(b COLLATE NOCASE, c DESC);
    CREATE INDEX t_c ON t(c);
    CREATE INDEX t_d ON t(d DESC);
    CREATE INDEX t_e ON t(e, id DESC);
    CREATE INDEX t_part ON t(d) WHERE a > 5;
    CREATE INDEX t_sum ON t(a + c);
    CREATE TABLE u(k TEXT, n INT, x, y REAL UNIQUE, PRIMARY KEY(k COLLATE NOCASE, n DESC)) WITHOUT ROWID;
    CREATE INDEX u_n ON u(n);
    CREATE INDEX u_xk ON u(x, k);
    CREATE TABLE v(a, b, c UNIQUE, UNIQUE(a, b));
    CREATE TABLE w(a, b TEXT, f);
    WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
        INSERT INTO t SELECT i * 3 % 1201, i * 7 % 23, CASE WHEN i % 5 = 0 THEN NULL ELSE char(65 + i % 7 + i % 2 * 32) END,
            CASE WHEN i % 11 = 0 THEN NULL ELSE i % 31 / 2.0 END,
            CASE i % 6 WHEN 0 THEN NULL WHEN 1 THEN i % 13 WHEN 2 THEN i % 13 + 0.5 WHEN 3 THEN '' || i % 13
                WHEN 4 THEN char(97 + i % 9) ELSE CAST(char(97 + i % 9) AS BLOB) END,
            char(65 + i % 9 + i % 2 * 32) || i % 3 FROM n;
    INSERT OR IGNORE INTO u SELECT b, a, d, id / 4.0 FROM t WHERE b IS NOT NULL;
    INSERT OR IGNORE INTO v SELECT a, b, d FROM t;
    INSERT INTO w SELECT d, a, c FROM t WHERE id % 4 = 0;
";

/// The tables, each with its columns and with what makes a row one of a kind.
const ALL: [(&str, &[&str], &str); 4] = [
    ("t", &["id", "a", "b", "c", "d", "e", "rowid"], "#.id"),
    ("u", &["k", "n", "x", "y"], "#.k, #.n"),
    ("v", &["a", "b", "c", "rowid"], "#.rowid"),
    ("w", &["a", "b", "f"], "#.rowid"),
];

const VALUES: [&str; 22] = [
    "NULL", "0", "1", "3", "5", "7", "12", "20", "300", "2.5", "4.0", "7.5", "-1", "'5'", "'7.5'", "'a'",
    "'B'", "'c'", "'b1'", "'C2'", "x'61'", "'12'",
];

fn column(rng: &mut Rng, tables: &[usize]) -> String {
    let i = rng.below(tables.len());
    format!("x{i}.{}", pick(rng, ALL[tables[i]].1))
}

fn value(rng: &mut Rng) -> &'static str {
    pick(rng, &VALUES)
}

/// Something about a column of the last of `tables`. What it compares with
/// is often of another.
fn test(rng: &mut Rng, tables: &[usize]) -> String {
    let last = tables.len() - 1;
    let one = format!("x{last}.{}", pick(rng, ALL[tables[last]].1));
    let other = |rng: &mut Rng| match rng.below(5) {
        0 | 1 if last > 0 => column(rng, &tables[..last]),
        2 if rng.below(6) == 0 => format!("(SELECT max(a) FROM v WHERE c > {})", value(rng)),
        _ => value(rng).to_string(),
    };
    let collate = pick(
        rng,
        &["", "", "", "", "", "", " COLLATE NOCASE", " COLLATE BINARY"],
    );
    match rng.below(15) {
        0..=3 => format!("{one} = {}{collate}", other(rng)),
        4 => format!(
            "{one} {} {}{collate}",
            pick(rng, &["<", "<=", ">", ">="]),
            other(rng)
        ),
        5 => format!(
            "{} {} {one}",
            other(rng),
            pick(rng, &["<", "<=", ">", ">=", "=", "IS"])
        ),
        6 => format!("{one} BETWEEN {} AND {}", other(rng), other(rng)),
        7 => format!("{one} IS {}", other(rng)),
        8 => format!(
            "{one} IN ({}, {}, {}, {})",
            value(rng),
            other(rng),
            value(rng),
            value(rng)
        ),
        9 => format!(
            "({one} = {} OR {one} = {}{collate} OR {one} IN ({}))",
            value(rng),
            other(rng),
            value(rng)
        ),
        11 => {
            let (name, columns, _) = ALL[rng.below(4)];
            format!(
                "{one} IN (SELECT {} FROM {name} WHERE {} > {})",
                pick(rng, columns),
                pick(rng, columns),
                value(rng)
            )
        }
        10 => format!("{one} {} {}", pick(rng, &["<>", "IS NOT"]), value(rng)),
        12 | 13 => {
            let (name, columns, _) = ALL[rng.below(4)];
            let what = ["EXISTS (SELECT 1", "NOT EXISTS (SELECT 1", "3 < (SELECT count(*)"][rng.below(3)];
            let (y, z) = (pick(rng, columns), pick(rng, columns));
            format!(
                "{what} FROM {name} AS y WHERE y.{y} = {one} AND y.{z} IS NOT {})",
                value(rng)
            )
        }
        // This build of SQLite never finds that a BLOB is LIKE something.
        _ => format!(
            "quote({one}) {} '%{}%'",
            pick(rng, &["LIKE", "NOT LIKE"]),
            pick(rng, &["a", "B", "5", "1", "."])
        ),
    }
}

fn tests(rng: &mut Rng, tables: &[usize], most: usize) -> String {
    let count = 1 + rng.below(most);
    (0..count)
        .map(|_| test(rng, tables))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// A SELECT whose rows, and their order if it says one, are not left open.
pub fn made_up(rng: &mut Rng) -> String {
    let count = [1, 1, 1, 2, 2, 3][rng.below(6)];
    let mut tables = vec![];
    let mut from = String::new();
    for i in 0..count {
        tables.push(rng.below(4));
        let name = ALL[tables[i]].0;
        let source = match rng.below(8) {
            0 => format!("(SELECT * FROM {name} WHERE rowid IS NOT 7) AS x{i}"),
            _ => format!("{name} AS x{i}"),
        }
        .replace("FROM u WHERE rowid", "FROM u WHERE n")
        .replace("SELECT * FROM t", "SELECT *, rowid FROM t")
        .replace("SELECT * FROM v", "SELECT *, rowid FROM v")
        .replace("SELECT * FROM w", "SELECT *, rowid FROM w");
        if i == 0 {
            from = source;
            continue;
        }
        let how = pick(
            rng,
            &[
                "JOIN",
                "JOIN",
                "JOIN",
                ",",
                "LEFT JOIN",
                "LEFT JOIN",
                "CROSS JOIN",
                "RIGHT JOIN",
                "FULL JOIN",
            ],
        );
        // All of them with each other are too many.
        let on = format!("{} AND {}", equal(rng, &tables), tests(rng, &tables, 1));
        from += &if how == "," {
            format!(" JOIN {source} ON {on}")
        } else {
            format!(" {how} {source} ON {on}")
        };
    }
    let filter = if rng.below(8) == 0 {
        String::new()
    } else {
        format!(" WHERE {}", tests(rng, &tables, 3))
    };
    let some = |rng: &mut Rng| {
        (0..1 + rng.below(3))
            .map(|_| column(rng, &tables))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match rng.below(10) {
        0 => {
            let what = pick(rng, &["max", "min", "count", "count", "max", "min"]);
            format!("SELECT {what}({}) FROM {from}{filter}", column(rng, &tables))
        }
        1 => format!(
            "SELECT count(*), max({}) FROM {from}{filter}",
            column(rng, &tables)
        ),
        2 => {
            let by = some(rng);
            format!("SELECT count(*), {by} FROM {from}{filter} GROUP BY {by}")
        }
        3 => format!("SELECT DISTINCT {} FROM {from}{filter}", some(rng)),
        4 | 5 => format!("SELECT {} FROM {from}{filter}", some(rng)),
        _ => {
            let mut order = vec![];
            for _ in 0..rng.below(3) {
                order.push(
                    column(rng, &tables)
                        + pick(rng, &["", "", " DESC", " DESC", " COLLATE NOCASE", " NULLS LAST"]),
                );
            }
            // With these, no two rows are alike.
            let way = pick(rng, &["", " DESC"]);
            for (i, table) in tables.iter().enumerate() {
                order.extend(
                    ALL[*table]
                        .2
                        .replace('#', &format!("x{i}"))
                        .split(", ")
                        .map(|c| format!("{c}{way}")),
                );
            }
            let limit = match rng.below(3) {
                0 => String::new(),
                1 => format!(" LIMIT {}", rng.below(12)),
                _ => format!(" LIMIT {} OFFSET {}", rng.below(12), rng.below(5)),
            };
            format!(
                "SELECT {} FROM {from}{filter} ORDER BY {}{limit}",
                some(rng),
                order.join(", ")
            )
        }
    }
}

/// That a column of the last table is the same as one before it.
fn equal(rng: &mut Rng, tables: &[usize]) -> String {
    let last = tables.len() - 1;
    let one = format!("x{last}.{}", pick(rng, ALL[tables[last]].1));
    format!("{one} = {}", column(rng, &tables[..last]))
}

/// An UPDATE or a DELETE with a WHERE, or a query of what is left.
pub fn made_up_change(rng: &mut Rng) -> String {
    let i = rng.below(4);
    let filter = tests(rng, &[i], 3).replace("x0.", "");
    match (i, rng.below(4)) {
        (_, 0) => format!(
            "DELETE FROM {} WHERE {filter} AND {}",
            ALL[i].0,
            tests(rng, &[i], 1).replace("x0.", "")
        ),
        (0, _) => format!("UPDATE t SET a = a + 1, d = {} WHERE {filter}", value(rng)),
        (1, _) => format!("UPDATE u SET x = {} WHERE {filter}", value(rng)),
        (2, _) => format!("UPDATE OR IGNORE v SET rowid = rowid + 5000 WHERE {filter}"),
        _ => format!("UPDATE w SET a = b, f = {} WHERE {filter}", value(rng)),
    }
}
