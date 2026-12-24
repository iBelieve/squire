//! The queries that the library and SQLite have to agree on.

use crate::machine::Rng;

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
        (9, 1, 1.0, 'é', '0x10', x'6179', 'É', '%b_', 'a'),
        (10, 3, 0.25, 'aXbX', -3, 'aXbX', -0.0, 'z', 'z');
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
    // Text in double quotes, and numbers with many digits.
    "SELECT \"zz\", \"t\", \"rowid\", \"true\" IS TRUE, \"zz\" COLLATE NOCASE = 'ZZ' FROM m ORDER BY \"zz\", id",
    "SELECT [zz] FROM m",
    "SELECT m.\"zz\" FROM m",
    "SELECT id AS \"q\" FROM m WHERE \"q\" = 3 LIMIT \"5\"",
    "SELECT 1_000, 1_0.5_0, 0x1_F, 1_0e1_0",
    "SELECT 1__0",
    "SELECT 1_",
    "SELECT 1._5",
    "SELECT 0x_1",
    "SELECT substr('abc', 9223372036854775807), abs(-0.0)",
    "SELECT 0.1 || '', 1e0 / 3 || '', 47.49 || '', 7.6065342773023 || '', 9.3e223 || '', 5e-324 || ''",
    "SELECT round(1.4355, 3), round(1.005, 2), round(2.675, 2), round(-0.3) || ''",
    "SELECT quote(1e999), quote(-1e999), quote(0.1), quote(-0.0)",
    "SELECT replace(5, '', NULL), replace(NULL, '', 1), typeof(replace(x'35', '', 1)), replace(5, '5', NULL)",
    // A NUL in text.
    "SELECT length('a' || char(0) || 'b'), quote('a' || char(0) || 'b'), hex('a' || char(0) || 'b')",
    "SELECT 'a' || char(0) || 'b' = 'a', 'a' || char(0) LIKE 'a', 'a' || char(0) || 'b' LIKE 'a%b'",
    "SELECT upper('a' || char(0) || 'b'), substr('a' || char(0) || 'b', 3), instr('a' || char(0) || 'b', 'b')",
    "SELECT trim(char(0) || ' a '), replace('a' || char(0) || 'b', 'b', 'c'), unicode(char(0)), octet_length('a' || char(0))",
    "SELECT 'a' GLOB 'a' || char(0), 'a' || char(0) || 'b' GLOB 'a*b', lower('A' || char(0) || 'B') || 'c'",
    "SELECT substr('ab' || char(0) || 'cd', -1), substr('ab' || char(0) || 'cd', 1), trim('a' || char(0), char(0))",
    "SELECT replace('a' || char(0) || 'b', char(0), 'x'), '%' LIKE 'x%' ESCAPE 'x' || char(0), length(char(0))",
    // Infinity in text, and a NUL after a number.
    "SELECT 'inf' + 0, '-INF' + 0, ' +inf' + 0, 'inf ' + 0, 'infinity' + 0, 'nan' + 0, x'696e66ff' + 0",
    "SELECT CAST('inf' AS INT), CAST('inf' AS REAL), CAST('inf' AS NUMERIC), 'inf' | 0, '-inf' % 7, sign('inf')",
    "SELECT r < 'inf', i > 'inf', r IN ('inf'), i = ('1' || char(0)) FROM m",
    "SELECT ('12' || char(0)) + 0, ('12 ' || char(0)) + 0, ('12x' || char(0)) + 0, ('12' || char(0)) | 0, x'00' + 0",
    "SELECT sum(9e999), total(1e999), avg('inf'), sum(1e999 * i) FROM m",
    "SELECT sum('1' || char(0)), sum(' 1 '), sum('1.0'), sum('1x'), sum(x'31'), sum('+1'), sum('') FROM m",
    // Sums, that lose no digits on the way.
    "SELECT sum(0.1), total(0.1), avg(0.1), sum(id * 0.1), sum(r) FROM m",
    "SELECT sum(id + 9007199254740993 + 0.5), sum(CASE id WHEN 1 THEN 0.5 ELSE 922337203685477581 END) FROM m",
    "SELECT sum(9223372036854775807), 1 FROM m",
    "SELECT total(9223372036854775807), avg(9223372036854775807), total(v) FROM edges",
    "SELECT 7.5178800215810862019e-218, 5.40145156848559969444378e-6",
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
    // What reading SQLite's source brought up.
    "SELECT 18446744073709551600e-10, 18446744073709551605e0, '18446744073709551605e-20' + 0, '18446744073709551615e-22' + 0",
    "SELECT 16772978990977365527e-332, 18338357681791358129e-332, '13840449764319979307e-331' + 0, 1e-330, 1e400, 5e-324, 2e-324",
    "SELECT '^' GLOB '[]-a]', '-' GLOB '[]-a]', 'a' GLOB '[]-a]', ']' GLOB '[]-a]', '_' GLOB '[^]-a]'",
    "SELECT unicode(char(65535)), char(65535) LIKE char(65533), char(65534) GLOB '[' || char(65533) || ']'",
    "SELECT 'a' LIKE replace(replace(replace('%%%%%%%%%%', '%', hex('%%%%%')), '2', '%%%%%%%%%%'), '5', '%%%%%%%%%%')",
    "SELECT 'a' LIKE replace(replace(replace(hex('%%%%%'), '2', '%%%%%%%%%%'), '5', '%%%%%%%%%%'), '%', replace(hex(x'0000000000000000000000000000000000000000000000000000'), '0', '%%%%%%%%%%'))",
    "SELECT NULL LIKE replace(replace(replace(hex('%%%%%'), '2', '%%%%%%%%%%'), '5', '%%%%%%%%%%'), '%', replace(hex(x'0000000000000000000000000000000000000000000000000000'), '0', '%%%%%%%%%%'))",
    "SELECT 1 /* c */, 2 /* d */  -- e\n, id/* f */, 3   FROM m",
    "SELECT 1 /* c */ AS x, 2 /**/;/* d */",
    "SELECT -(-9223372036854775808), - + 9223372036854775808, -0009_223372036854775808, -((9223372036854775808)), -9223372036854775808.0",
    "SELECT -(0x8000000000000000)",
    "SELECT -id AS i FROM m ORDER BY i COLLATE BINARY",
    "SELECT x AS c FROM m ORDER BY c COLLATE NOCASE, id",
    "SELECT sign('-0.0'), sign('-1e-400'), sign(-0.0), sign('0'), sign('-2.5')",
    "SELECT substr('hello', -9223372036854775808), substr('hello', -1e999), substr('hello', -3), substr('hello', 9)",
    "SELECT ('a' || char(0) || 'b') = ('A' || char(0) || 'c') COLLATE NOCASE, ('a' || char(0) || 'b') < ('A' || char(0)) COLLATE NOCASE",
    "SELECT max('a' || char(0) || 'b' COLLATE NOCASE, 'A' || char(0) || 'c', 'a' || char(0)), 'ab' < 'AB' || char(0) COLLATE NOCASE",
    "SELECT count(DISTINCT 'a' || char(0) || id COLLATE NOCASE), count(DISTINCT c || char(0)) FROM m",
    "SELECT DISTINCT 'a' || char(0) || id COLLATE NOCASE FROM m ORDER BY 1",
    "SELECT group_concat(t), group_concat(t, NULL), group_concat(t, id), group_concat(NULL), string_agg(DISTINCT x, ',') FROM m",
    // An error only counts where it is worked out.
    "SELECT 1 OR abs(~9223372036854775807 + id - id), 0 AND abs(~9223372036854775807 + id - id) FROM m",
    "SELECT abs(~9223372036854775807 + id - id) OR (id AND TRUE) OR 5 FROM m",
    "SELECT id OR abs(~9223372036854775807 + id - id) FROM m",
    "SELECT -1 OR abs(~9223372036854775807 + id - id) FROM m",
    "SELECT NOT (id > 0 AND 1 OR abs(~9223372036854775807 + id - id)) FROM m",
    "SELECT id BETWEEN 50 AND abs(~9223372036854775807 + id - id) FROM m",
    "SELECT CASE WHEN id OR abs(~9223372036854775807 + id - id) THEN 7 END FROM m",
    "SELECT CASE id OR abs(~9223372036854775807 + id - id) WHEN 1 THEN 7 END FROM m",
    "SELECT iif(id < 0 AND abs(~9223372036854775807 + id - id), 1, 2) FROM m",
    "SELECT id FROM m WHERE id > 0 OR abs(~9223372036854775807 + id - id)",
    "SELECT id FROM m WHERE NOT (id > 0 OR abs(~9223372036854775807 + id - id))",
    "SELECT id FROM m WHERE (id > 0 OR abs(~9223372036854775807 + id - id)) IS TRUE",
    "SELECT id FROM m WHERE (id > 0 OR abs(~9223372036854775807 + id - id)) = 1",
    "SELECT id FROM m WHERE id + 0 BETWEEN NULL AND abs(~9223372036854775807 + id - id)",
    "SELECT id FROM m WHERE id + 0 NOT BETWEEN 1 AND abs(~9223372036854775807 + id - id)",
    "SELECT id, CASE WHEN i IS TRUE THEN 1 WHEN i IS NOT FALSE THEN 2 WHEN i IS FALSE THEN 3 ELSE 4 END FROM m",
    "SELECT id FROM m WHERE NOT (i AND t) IS NOT TRUE",
    "SELECT id FROM m WHERE NOT (i OR NULL) IS NOT FALSE OR NOT (r > 1 AND n)",
    "SELECT -+0x8000000000000000",
    "SELECT - + + 9223372036854775808, -(+(9223372036854775808)), + - 9223372036854775808",
    "SELECT 1 = +'1', '1' = +id, b = +'X', + + b = 'x' FROM m",
    "SELECT NULL LIKE NULL ESCAPE 'ab'",
    "SELECT 'a' LIKE NULL ESCAPE ''",
    "SELECT NULL LIKE 'a' ESCAPE NULL",
    "SELECT 1_e5",
    "SELECT 1_0e1_0, 0xa_b",
    "SELECT ?1_2",
    "SELECT -0x8000000000000000",
    "SELECT 0x8000000000000000, -9223372036854775808, - 9223372036854775808, -(9223372036854775808), +9223372036854775808",
    "SELECT - -9223372036854775808",
    "SELECT -0xffffffffffffffff, -0x7fffffffffffffff",
    "SELECT CAST('-2251799813685248.0' AS NUMERIC), CAST('2251799813685248.0' AS NUMERIC), CAST('2251799813685247.0' AS NUMERIC)",
    "SELECT CAST('9007199254740993' || char(0) AS NUMERIC), CAST('9223372036854775807' || char(0) || 'x' AS NUMERIC), CAST('5' || char(0) AS NUMERIC)",
    "SELECT CAST('-0.0' AS NUMERIC), typeof(CAST('-0.0' AS NUMERIC)), CAST('-9223372036854775808.0' AS NUMERIC), CAST('-9223372036854775809' AS NUMERIC)",
    "SELECT CAST('5' AS ), typeof(CAST('5' AS )), CAST('5' AS \"\")",
    "SELECT sum('9007199254740993' || char(0)), sum('5' || char(0))",
    "SELECT sum('9007199254740993abc'), sum(CAST('9007199254740993' AS BLOB)), total('9007199254740993')",
    "SELECT sum(9007199254740993 * id + 0.5), total(9007199254740993 * id), avg(9223372036854775807 - id) FROM m",
    "SELECT sum(CASE WHEN id % 2 THEN 9223372036854775807 - id * 12345 ELSE -9.2e18 + id * 1234.5 END) FROM m",
    "SELECT sum(CASE id % 3 WHEN 0 THEN 4503599627370497 WHEN 1 THEN 1e-3 ELSE -9007199254740995 END) FROM m",
    "SELECT\u{b}1",
    "SELECT \u{b}1",
    "\u{feff}SELECT 1",
    "SELECT\u{feff}1\u{feff}+\u{feff}1",
    "SELECT 1 /*",
    "SELECT 1 /* ",
    "SELECT 1 /*/",
    "SELECT 1 AS x ORDER BY -1",
    "SELECT id FROM m ORDER BY +1 DESC",
];

/// A query of expressions that `rng` picks.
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
            let of = expression(rng, 2);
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

const CONSTANTS: [&str; 24] = [
    "NULL", "0", "1", "-7", "12", "2.5", "-0.5", "1.0", "'a'", "'A'", "'abc'", "'1'", "'1.0'", "' 2 '", "''",
    "'é'", "x'61'", "x''", "x'31'", "'12'", "1e999", "'Inf'", "\"zz\"", "\"1\"",
];

pub fn pick<'a>(rng: &mut Rng, from: &[&'a str]) -> &'a str {
    from[rng.below(from.len())]
}

fn expression(rng: &mut Rng, depth: usize) -> String {
    if depth == 0 || rng.below(6) == 0 {
        return match rng.below(7) {
            0 | 1 => pick(rng, &CONSTANTS).to_string(),
            2 => number(rng),
            _ => pick(rng, &COLUMNS).to_string(),
        };
    }
    let mut next = || expression(rng, depth - 1);
    let (a, b, c) = (next(), next(), next());
    match rng.below(22) {
        0..=5 => {
            let op = pick(rng, &["=", "<>", "<", "<=", ">", ">=", "IS", "IS NOT", "=="]);
            format!("({a} {op} {b})")
        }
        6 => format!("({a} {} {b})", pick(rng, &["AND", "OR"])),
        7 => format!("({a} {} {b})", pick(rng, &["+", "-", "*", "/", "&", "|", "%"])),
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
        18 => format!("round({a}, {})", rng.below(20)),
        19 => match rng.below(5) {
            0 => format!("substr({a}, {b}, {c})"),
            1 => format!("replace({a}, {b}, {c})"),
            2 => format!("({a} || '' LIKE {b} || '')"),
            3 => format!("({a} || '' GLOB {b} || '')"),
            _ => format!("concat({a}, {b}, {c})"),
        },
        20 => {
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

/// A number with a point or an exponent, of up to 24 digits, and sometimes
/// as text.
fn number(rng: &mut Rng) -> String {
    let digits: String = (0..1 + rng.below(24))
        .map(|_| char::from(b'0' + rng.below(10) as u8))
        .collect();
    let (whole, rest) = digits.split_at(rng.below(digits.len()));
    let whole = if whole.is_empty() { "0" } else { whole };
    let number = match rng.below(4) {
        0 => format!("{whole}.{rest}e{}", rng.below(640) as i64 - 330),
        1 => format!("{whole}.{rest}e{}", rng.below(30) as i64 - 10),
        _ => format!("{whole}.{rest}"),
    };
    if rng.below(4) == 0 {
        format!("'{number}'")
    } else {
        number
    }
}
