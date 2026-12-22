//! The queries that the library and SQLite have to agree on.

use crate::common::rng::Rng;

/// Columns of every affinity and collation, with values of every kind.
pub const TABLES: &str = "
    CREATE TABLE m(id INTEGER PRIMARY KEY, i INT, r REAL, t TEXT, n NUMERIC, b BLOB, x,
        c TEXT COLLATE NOCASE, s TEXT COLLATE RTRIM);
    INSERT INTO m VALUES
        (1, 1, 1, 'a', 1, x'61', 1, 'a', 'a'),
        (2, -7, 2.5, 'A', '2.50', '1', '1', 'A', 'a  '),
        (3, 0, 0, '', '', '', '', '', '  '),
        (4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
        (5, 1000, -0.5, '1', '1e2', 1, 1.0, 'Abc', 'b '),
        (6, '12', '12', 12, 12.0, 12, '12', 12, 12),
        (7, 'x', 'x', '1.0', 'x', x'', x'31', 'ab', 'ab'),
        (8, 2.5, 1e300, ' 2 ', x'3132', 2.5, 'abc', 'ABC', 'B'),
        (9, 1, 1.0, 'é', '0x10', x'c3a9', 'É', '%b_', 'a'),
        (10, 3, 0.25, 'aXbX', -3, 'aXbX', -2.0, 'z', 'z');
    CREATE TABLE edges(v);
    INSERT INTO edges VALUES (9223372036854775807), (-9223372036854775808), (9007199254740993),
        (9007199254740992.0), (9223372036854775808.0), (0), (-1), (1.5);
    CREATE TABLE strict(a INT, b ANY, c TEXT DEFAULT 'q') STRICT;
    INSERT INTO strict VALUES ('5', '5', 5), (NULL, 5, NULL);
    CREATE TABLE \"odd names\"(\"a b\", [select] INT, `c``d` DEFAULT (3), 'e' text);
    INSERT INTO \"odd names\" VALUES (1, 2, 3, 4);
    CREATE VIEW seen AS SELECT 1;
";

pub const BY_HAND: &[&str] = &[
    // What it is on.
    "SELECT 1, 'a', x'00ff', NULL, 1.5, 0x10, .5, 1e3, 9223372036854775807, -9223372036854775808, 9223372036854775808",
    "SELECT 1 WHERE 0",
    "SELECT * FROM m",
    "SELECT m.*, i FROM m WHERE id < 3",
    "SELECT u.id FROM m AS u WHERE u.i = 1",
    "SELECT m.id FROM m u",
    "SELECT main.m.id, rowid, oid, _rowid_ FROM main.m ORDER BY id",
    "SELECT \"a b\", \"select\", [c`d], e FROM \"odd names\"",
    "SELECT * FROM strict",
    "SELECT a = '5', b = '5', b = 5 FROM strict",
    "SELECT * FROM nothing",
    "SELECT nothing FROM m",
    "SELECT",
    "SELECT 1 +",
    "SELECT 1,",
    "SELECT (1",
    "SELECT 'a",
    "SELECT 1 2",
    "SELECT 1 FROM m WHERE",
    "SELECT * ",
    "SELECT 1; SELECT 2",
    "SELECT 1; -- done",
    "SELECT /* a */ 1 -- b\n + 1",
    // Parameters.
    "SELECT ?, ?2, ?1|?a|?b",
    "SELECT id FROM m WHERE i = ?|?1",
    "SELECT ?",
    // Order, and how much.
    "SELECT id, i FROM m ORDER BY i, id DESC",
    "SELECT id, c FROM m ORDER BY c DESC, id",
    "SELECT id, s FROM m ORDER BY s, id",
    "SELECT id FROM m ORDER BY x, id LIMIT 4",
    "SELECT id FROM m ORDER BY t COLLATE NOCASE, id LIMIT 3, 4",
    "SELECT id FROM m ORDER BY r NULLS LAST, id LIMIT -1 OFFSET 2",
    "SELECT id FROM m ORDER BY r DESC NULLS FIRST, id LIMIT 100 OFFSET -2",
    "SELECT id a, i FROM m ORDER BY 2, a DESC",
    "SELECT id FROM m ORDER BY 2",
    "SELECT c, id FROM m ORDER BY 1 COLLATE BINARY DESC, 2",
    "SELECT id FROM m ORDER BY -1",
    "SELECT c, id FROM m ORDER BY +1, - -2",
    "SELECT -r, -(r * 0), -0.0, - - 0.0, - - - 0.0, -(0.0) FROM m",
    "SELECT min(0, 0.0), min(0.0, 0), min(5, 0, 0.0), max(0, 0.0), max(0.0, 0, 0)",
    "SELECT -id AS i FROM m ORDER BY i",
    "SELECT i + 0 AS z FROM m WHERE z > 0 ORDER BY z + 1, id",
    "SELECT id FROM m ORDER BY id LIMIT 2 + 1",
    "SELECT id FROM m ORDER BY id LIMIT '2'",
    "SELECT id FROM m ORDER BY id LIMIT 1.5",
    "SELECT id FROM m ORDER BY id LIMIT NULL",
    "SELECT id FROM m ORDER BY id LIMIT id",
    "SELECT id FROM m LIMIT 0",
    "SELECT DISTINCT c FROM m ORDER BY c",
    "SELECT DISTINCT s FROM m ORDER BY id LIMIT 2 OFFSET 1",
    "SELECT DISTINCT i = 1 FROM m",
    "SELECT ALL i FROM m",
    "SELECT v FROM edges ORDER BY v",
    // One row, by its rowid.
    "SELECT id FROM m WHERE id = 5",
    "SELECT id FROM m WHERE id = '5'",
    "SELECT id FROM m WHERE 5.0 = rowid",
    "SELECT id FROM m WHERE id = 5.5",
    "SELECT id FROM m WHERE id = 'x'",
    "SELECT id FROM m WHERE id = NULL",
    "SELECT id FROM m WHERE id = 5 AND i = 1",
    "SELECT id FROM m WHERE id = 5 OR id = 6",
    "SELECT id FROM m WHERE id = 5 AND id = 6",
    "SELECT count(*) FROM m WHERE id = 5",
    // Operators.
    "SELECT -2 || 3, 1 || 2 + 3, NOT 1 = 2, 1 < 2 = 1, 1 = 2 < 3, 2 * -3, 1 - - 1, ~ -1, 5 & 3 | 8, 1 + 2 << 1",
    "SELECT 1 IN (1) = 1, 1 BETWEEN 0 AND 2 = 1, 1 IS NULL IS NULL, NOT NULL IS NULL, 1 = 1 IS 1, 1 = NOT 0 = 0",
    "SELECT 1 NOT NULL, 1 ISNULL, NULL NOTNULL, 5 NOT BETWEEN 1 AND 3 OR 0, 1 NOT IN (), NULL IN (), 1 NOT LIKE 2",
    "SELECT 1 IN (NULL), 1 IN (1, NULL), 1 NOT IN (2, NULL), NULL IN (1)",
    "SELECT NULL AND 0, NULL AND 1, NULL OR 1, NULL OR 0, NOT NULL, NOT 'a', NOT '1a', NOT 0.5",
    "SELECT 2 IS TRUE, 0 IS NOT TRUE, 'a' IS FALSE, NULL IS TRUE, NULL IS NOT FALSE, true + 1, 1 IS (true)",
    "SELECT 5 / 0, 5 % 0, 5.0 / 0, 5.5 % 2, 7 / -2, -7 % 3, 7 % -3, 1.0 % 0.5, 5 / 2.0, 0.0 * -1",
    "SELECT 9223372036854775807 + 1, -9223372036854775808 - 1, 9223372036854775807 * 2, 4611686018427387904 * -2",
    "SELECT 3037000500 * 3037000500, -9223372036854775808 / -1, -9223372036854775808 % -1, -(-9223372036854775808)",
    "SELECT -9223372036854775808 * -1, -1 * -9223372036854775808, 9223372036854775807 - -1, -9223372036854775807 - 1",
    "SELECT 1 << 64, 1 << 63, 1 << -1, -1 >> 1, -1 >> 70, 5 >> -2, 1 << -64, ~1.7, 1.9 | 0, '3x' | 0",
    "SELECT 'abc' + 1, '12abc' * 2, '1e2' + 0, ' 5 ' + 0, x'3132' + 0, '0x10' + 0, '.5' + 0, '5.' + 0, '+5' + 0",
    "SELECT -'abc', -'5', +'abc', -'1.5x', -x'35', '- 5' + 0, '1' + '2', '7' % '4'",
    "SELECT 8 % '1e999', 8 % 1e999, 7 % '5.5', 'abc' % 3, '1e30' | 0, 1e30 | 0, '9e18' | 0, ~'1e3', 1 << '1e1'",
    "SELECT v, v + 1, v - 1, v * 2, -v, v / 3, v % 10, v = 9007199254740992, v < 9223372036854775807 FROM edges",
    "SELECT 1e308 * 10, -1e308 * 10, 1e308 * 10 - 1e308 * 10",
    "SELECT 'a' || x'41', 1.0 || 2, NULL || 'a', x'41' = 'A', x'41' > 'zzz', x'41' < x'4100'",
    "SELECT CASE 1 WHEN 1.0 THEN 'a' END, CASE WHEN 0 THEN 1 END, CASE NULL WHEN NULL THEN 1 ELSE 2 END",
    "SELECT CASE 'x' WHEN 'X' COLLATE NOCASE THEN 1 ELSE 2 END, CASE i WHEN '1' THEN 'one' ELSE i END FROM m",
    "SELECT CAST('12abc' AS INT), CAST(1.9 AS INT), CAST('1.5e1' AS NUMERIC), CAST(4.0 AS NUMERIC), CAST(1e30 AS INT)",
    "SELECT CAST(x'3132' AS INT), CAST(5 AS TEXT), CAST('a' AS BLOB), CAST('abc' AS REAL), CAST(1.5 AS VARCHAR(5))",
    "SELECT CAST('123e+5' AS INT), CAST('-.5' AS INT), CAST('-9999999999999999999' AS INT), CAST(' 7' AS INT)",
    "SELECT x'ff00', hex(x'ff00'), length(x'ff00'), x'ff' < x'ff00', CAST(x'312cff' AS INT)",
    // Collations.
    "SELECT upper('a' COLLATE NOCASE) = 'a', ('a' COLLATE NOCASE) || '' = 'A', 'A' = 'a' COLLATE NOCASE",
    "SELECT id FROM m WHERE c = 'ABC'",
    "SELECT id FROM m WHERE 'ABC' = c",
    "SELECT id FROM m WHERE c || '' = 'ABC'",
    "SELECT id FROM m WHERE c = 'ABC' COLLATE BINARY",
    "SELECT id FROM m WHERE +c = 'ABC'",
    "SELECT id FROM m WHERE CAST(c AS TEXT) = 'ABC'",
    "SELECT id FROM m WHERE c IN ('ABC', 'Z')",
    "SELECT id FROM m WHERE s = 'a'",
    "SELECT 1 = 1 COLLATE nothing",
    // LIKE and GLOB.
    "SELECT 'a' LIKE 'A', 'æ' LIKE 'Æ', 'a_c' LIKE 'a\\_c' ESCAPE '\\', 'abc' LIKE 'a\\_c' ESCAPE '\\', 12 LIKE '1%'",
    "SELECT 'a' LIKE 'a' ESCAPE 'ab'",
    "SELECT 'a' LIKE 'a' ESCAPE NULL, NULL LIKE 'a', 'abc' GLOB 'a[^b]c', 'a]c' GLOB 'a[]]c', 'a-c' GLOB 'a[b-]c'",
    "SELECT id FROM m WHERE t LIKE '%x%' OR c GLOB 'A*'",
    // Functions.
    "SELECT typeof(i), typeof(r), typeof(t), typeof(n), typeof(b), typeof(x) FROM m ORDER BY id",
    "SELECT length(i), length(t), length(b), length(x), hex(b), hex(x), quote(t), quote(b), quote(i) FROM m ORDER BY id",
    "SELECT abs(i), abs(t), abs(n), sign(i), sign(t), sign(x), upper(t), lower(c), unicode(t) FROM m ORDER BY id",
    "SELECT abs(-9223372036854775808)",
    "SELECT round(2.5), round(-2.5), round(1.005, 2), round(5), round('x'), round(123.456, 1), round(1.0, NULL)",
    "SELECT substr('hello', 2, 3), substr('hello', -3), substr('hello', 0, 3), substr('hello', 2, -1), substr(12345, 2)",
    "SELECT substr('héllo', -10, 7), substr(x'010203', 2), substr('abc', 1, NULL)",
    "SELECT coalesce(NULL, 2), ifnull(NULL, 3), nullif(1, 1.0), nullif(1, 2), iif(0, 1, 2), nullif('a', 'A' COLLATE NOCASE)",
    "SELECT coalesce(1, abs(-9223372036854775808)), iif(1, 2, abs(-9223372036854775808))",
    "SELECT max(1, 'a', 2.5), min(1, NULL), min('b', 'A' COLLATE NOCASE, 'C'), min(2, 1.5, '0'), max(x'00', 'z')",
    "SELECT instr('hello', 'll'), instr('æb', 'b'), instr(x'c3a6', x'a6'), instr('a', ''), instr(123, 2)",
    "SELECT replace('aXbX', 'X', 'yy'), replace('aaa', 'aa', 'b'), replace('abc', '', 'x'), replace(12, 1, 3)",
    "SELECT trim('  a '), ltrim('xxa', 'x'), rtrim('a  '), trim('abcba', 'ab'), trim('é a é', 'é'), trim(5)",
    "SELECT char(65, 233, 128512), char(), concat('a', NULL, 1), concat_ws(',', 'a', NULL, 1), octet_length('æ')",
    "SELECT abs(1, 2)",
    "SELECT nothing(1)",
    // Aggregates.
    "SELECT count(*), count(i), count(DISTINCT i), sum(i), total(i), avg(i), min(i), max(i) FROM m",
    "SELECT sum(n), sum(t), sum(b), sum(x), avg(x), min(x), max(x), max(c), min(s) FROM m WHERE id <> 8",
    "SELECT group_concat(t), group_concat(id, '-'), group_concat(DISTINCT c), count(DISTINCT c) FROM m",
    "SELECT count(*), sum(i), total(i), avg(i), max(i), group_concat(i), id, i + 1 FROM m WHERE 0",
    "SELECT max(i), id, t FROM m",
    "SELECT min(id), t FROM m",
    "SELECT sum(v) FROM edges WHERE v > 1.5 AND typeof(v) = 'integer'",
    "SELECT count(*) + 1, sum(id) * 2 FROM m WHERE id > 3 ORDER BY 1 LIMIT 5",
    "SELECT count(*) FROM m LIMIT 0",
    "SELECT count(*) FROM m LIMIT 1 OFFSET 1",
    "SELECT id FROM m WHERE count(*) > 1",
    "SELECT sum(count(*)) FROM m",
    "SELECT sum(*) FROM m",
    "SELECT count(1, 2) FROM m",
];

/// A query of expressions that `rng` picks. It never makes text of a number
/// that takes more than 15 digits: SQLite's last digits depend on its
/// version, and the library's are Squire's.
pub fn made_up(rng: &mut Rng) -> String {
    let filter = if rng.below(2) == 0 {
        format!(" WHERE {}", expression(rng, 3))
    } else {
        String::new()
    };
    match rng.below(5) {
        0 => {
            let call = pick(
                rng,
                &["count", "sum", "min", "max", "total", "avg", "count(DISTINCT"],
            );
            // Adding up in another order would give another sum.
            let of = pick(rng, &COLUMNS);
            let end = if call.contains('(') { "))" } else { ")" };
            let open = if call.contains('(') { " (" } else { "(" };
            format!("SELECT {call}{open}{of}{end}, count(*) FROM m{filter}")
        }
        1 => format!("SELECT DISTINCT {} FROM m{filter}", expression(rng, 2)),
        2 => {
            let by = expression(rng, 2);
            let how = pick(rng, &["", " DESC", " NULLS LAST", " COLLATE NOCASE"]);
            format!("SELECT id FROM m{filter} ORDER BY {by}{how}, id")
        }
        _ => format!("SELECT id, {} FROM m{filter}", expression(rng, 4)),
    }
}

const COLUMNS: [&str; 9] = ["id", "i", "r", "t", "n", "b", "x", "c", "s"];

const CONSTANTS: [&str; 20] = [
    "NULL", "0", "1", "-7", "12", "2.5", "-0.5", "1.0", "'a'", "'A'", "'abc'", "'1'", "'1.0'", "' 2 '", "''",
    "'é'", "x'61'", "x''", "x'31'", "'12'",
];

fn pick<'a>(rng: &mut Rng, from: &[&'a str]) -> &'a str {
    from[rng.below(from.len())]
}

fn expression(rng: &mut Rng, depth: usize) -> String {
    if depth == 0 || rng.below(6) == 0 {
        return if rng.below(3) == 0 {
            pick(rng, &CONSTANTS).to_string()
        } else {
            pick(rng, &COLUMNS).to_string()
        };
    }
    let mut next = || expression(rng, depth - 1);
    let (a, b, c) = (next(), next(), next());
    match rng.below(20) {
        0..=5 => {
            let op = pick(rng, &["=", "<>", "<", "<=", ">", ">=", "IS", "IS NOT", "=="]);
            format!("({a} {op} {b})")
        }
        6 => format!("({a} {} {b})", pick(rng, &["AND", "OR"])),
        7 => format!("({a} {} {b})", pick(rng, &["+", "-", "&", "|", "%"])),
        8 => format!(
            "({a} {})",
            pick(
                rng,
                &["* 2", "* -3", "/ 2", "<< 1", ">> 1", "IS NULL", "NOT NULL"]
            )
        ),
        9 => format!("{} {a}", pick(rng, &["-", "+", "~", "NOT"])),
        10 => format!("({a}{} BETWEEN {b} AND {c})", pick(rng, &["", " NOT"])),
        11 | 12 => format!("({a}{} IN ({b}, {c}))", pick(rng, &["", " NOT"])),
        13 => format!("CASE {a} WHEN {b} THEN {c} ELSE 'none' END"),
        14 => format!("CASE WHEN {a} THEN {b} ELSE {c} END"),
        15 => format!(
            "CAST({a} AS {})",
            pick(rng, &["INT", "TEXT", "NUMERIC", "BLOB", "REAL"])
        ),
        16 => format!("({a} COLLATE {})", pick(rng, &["NOCASE", "BINARY", "RTRIM"])),
        17 => format!("({a} || {b})"),
        18 => {
            let name = pick(rng, &["max", "min", "coalesce", "nullif", "instr", "ifnull"]);
            format!("{name}({a}, {b})")
        }
        _ => {
            let name = pick(
                rng,
                &[
                    "typeof", "length", "hex", "abs", "upper", "lower", "quote", "trim", "sign",
                ],
            );
            format!("{name}({a})")
        }
    }
}
