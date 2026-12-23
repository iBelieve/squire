//! Made-up queries of more than one table: joins, queries in queries,
//! groups, WITH and compounds.
//!
//! The planner of SQLite is free to go through the tables in another order,
//! which shows in what a query gives where SQL leaves it open. It can't with
//! CROSS JOIN, so all but the queries of `free` have that and no comma.

use crate::machine::Rng;
use crate::queries::pick;

pub const TABLES: &str = "
    CREATE TABLE t(a, b);
    INSERT INTO t VALUES (1, 'x'), (2, 'Y'), (3, NULL), (NULL, 'z'), (2, 'y'), (2.5, 'x'), ('2', 'q');
    CREATE TABLE u(a INT, c TEXT COLLATE NOCASE);
    INSERT INTO u VALUES (1, 'X'), (2, 'Q'), (5, 'y'), (NULL, NULL), (2, 'q');
    CREATE TABLE v(id INTEGER PRIMARY KEY, a REAL, d);
    INSERT INTO v VALUES (1, 1, 'one'), (2, 2.5, 'X'), (5, 5, NULL), (7, 2, 2);
    CREATE TABLE w(k TEXT, n INT, PRIMARY KEY(k, n)) WITHOUT ROWID;
    INSERT INTO w VALUES ('a', 1), ('b', 1), ('b', 2), ('x', 5);
    CREATE TABLE empty(e, a);
    CREATE VIEW va AS SELECT a, b || '!' AS bang, a + 1 FROM t WHERE a IS NOT NULL;
    CREATE VIEW vb(p, a) AS SELECT count(*), u.a FROM u CROSS JOIN t ON u.a = t.a GROUP BY u.a;
    CREATE VIEW vc AS SELECT * FROM va LEFT JOIN vb ON p = va.a;
";

/// Queries that show what is odd in SQLite, or was once wrong here.
pub const BY_HAND: &[&str] = &[
    // A WITH about the query around it, read further in.
    "SELECT a, (WITH x AS (SELECT t.a AS n) SELECT (SELECT n FROM x)) FROM t",
    "SELECT a, (WITH x AS (SELECT t.a AS n) SELECT (SELECT (SELECT n + 1 FROM x) FROM x)) FROM t",
    "SELECT a, (WITH x AS (SELECT t.a AS n) SELECT sum((SELECT n FROM x)) FROM u) FROM t",
    "SELECT a, (WITH x AS (SELECT t.a AS n) SELECT max(u.a + (SELECT n FROM x)) FROM u) FROM t",
    "SELECT a, (WITH x AS (SELECT t.a AS n), y AS (SELECT (SELECT n FROM x) AS m) SELECT (SELECT m FROM y)) FROM t",
    "SELECT a, (WITH x AS (SELECT t.a AS n) SELECT count(*) FROM u WHERE EXISTS (SELECT 1 FROM x WHERE n = u.a)) FROM t",
    "SELECT a, (WITH RECURSIVE x(n) AS (SELECT t.a UNION ALL SELECT n + 1 FROM x WHERE n < t.a + 3) SELECT (SELECT max(n) FROM x)) FROM t",
    "SELECT a FROM t WHERE (WITH x AS (SELECT t.a AS n) SELECT 1 IN (SELECT n FROM x))",
    // Aggregates of the query around.
    "SELECT a, (SELECT count(*) FROM u WHERE u.a = max(t.a)) FROM t GROUP BY a",
    "SELECT a, (SELECT sum(u.a) FROM u WHERE u.a <= count(t.b)) FROM t GROUP BY a",
    "SELECT (SELECT count(*) FROM u WHERE max(u.a) > 1) FROM t",
    "SELECT a FROM t WHERE max(a) > 1",
    "SELECT max(max(a)) FROM t",
    "SELECT count(*) FROM t UNION SELECT 1 ORDER BY count(*)",
    "SELECT max(a) FROM t UNION SELECT 1 ORDER BY max(a) DESC",
    "SELECT max(a), max(a), min(a) + max(a) FROM t HAVING max(a) > 0 ORDER BY max(a)",
    // Many rows of VALUES.
    "VALUES (1), ('a'), (a)",
    "VALUES (1, 2), (3, count(*)), (4, 5)",
    "VALUES (count(*)), (max(1)), (3)",
    "VALUES (count(*)), (4), (max(1))",
    "VALUES (count(*)), (4), (5), (6)",
    "SELECT * FROM (VALUES (count(*)), (4), (5))",
    "SELECT * FROM (VALUES (count(*)), (4), (5)) JOIN t",
    "VALUES (count(*)), (a)",
    "VALUES (count(*)), (abs(2)), (5)",
    "VALUES (1+count(*)), (2)",
    "SELECT 1 UNION ALL VALUES (count(*)), (2), (3)",
    "SELECT 1 UNION ALL VALUES (count(*)), (2)",
    "VALUES (count(*)), (2) UNION ALL SELECT 1",
    "VALUES (count(*)), (2) UNION SELECT 1",
    "SELECT 5 IN (VALUES (count(*)), (2))",
    "VALUES (1), (abs(-2)), ((SELECT max(a) FROM t)), (NULL)",
    "SELECT * FROM (VALUES (1), (2) UNION SELECT 7 ORDER BY 1)",
    "SELECT column1 FROM (VALUES (1), (CAST(2 AS TEXT)), (3)) WHERE column1 = 2",
    "SELECT a, (SELECT group_concat(column1) FROM (VALUES (1), (t.a), (3))) FROM t",
    "VALUES (1), (column1)",
    // The same for a rowid from both sides.
    "SELECT * FROM v WHERE a = (SELECT 1)",
    // Joins, and the names in them.
    "SELECT * FROM t JOIN u USING (a)",
    "SELECT * FROM t LEFT JOIN u USING (a)",
    "SELECT * FROM t NATURAL JOIN u",
    "SELECT * FROM u FULL JOIN v USING (a) ORDER BY 1, 2, 3",
    "SELECT * FROM v FULL JOIN u USING (a) ORDER BY 1, 2, 3",
    "SELECT a = '1' FROM u FULL JOIN v USING (a) ORDER BY a",
    "SELECT u.a, v.a, a FROM u RIGHT JOIN v USING (a) ORDER BY v.id",
    "SELECT a FROM t JOIN u",
    "SELECT * FROM t JOIN u ON v.a = 1 JOIN v",
    "SELECT * FROM (t CROSS JOIN u) AS x JOIN v ON x.a = v.a",
    "SELECT * FROM t CROSS JOIN (u CROSS JOIN v USING (a)) USING (a)",
    "SELECT 1 FROM t AS x CROSS JOIN v AS y ON NULL FULL JOIN t AS z",
    "SELECT * FROM t AS x JOIN v AS y ON 0 RIGHT JOIN u ON 1 LEFT JOIN v AS z ON 0",
    "SELECT * FROM t LEFT JOIN empty LEFT JOIN u ON t.a = u.a",
    // Joins in parentheses, with a name and without.
    "SELECT * FROM (t CROSS JOIN u)",
    "SELECT * FROM (t CROSS JOIN u) AS x",
    "SELECT * FROM (t CROSS JOIN w)",
    "SELECT * FROM (t CROSS JOIN w) AS x",
    "SELECT a FROM (t CROSS JOIN w) AS x",
    "SELECT x.a FROM (t CROSS JOIN w) AS x",
    "SELECT x.a, t.a FROM (t CROSS JOIN u) AS x",
    "SELECT x.* FROM (t CROSS JOIN w) AS x",
    "SELECT t.* FROM (t CROSS JOIN w) AS x",
    "SELECT * FROM (t CROSS JOIN w) AS x CROSS JOIN v",
    "SELECT x.*, 1 FROM (t CROSS JOIN w) AS x CROSS JOIN v",
    "SELECT t.*, 1 FROM (t CROSS JOIN w) AS x CROSS JOIN v",
    "SELECT t.*, 1 FROM (t CROSS JOIN u) AS x CROSS JOIN v",
    "SELECT * FROM (t CROSS JOIN u) CROSS JOIN v",
    "SELECT * FROM (t JOIN u USING (a)) AS x",
    "SELECT a FROM (t JOIN u USING (a)) AS x",
    "SELECT u.a FROM (t JOIN u USING (a)) AS x",
    "SELECT x.a FROM (t JOIN u USING (a)) AS x",
    "SELECT * FROM (t JOIN u USING (a)) AS x JOIN v USING (a)",
    "SELECT * FROM ((t CROSS JOIN w) AS x CROSS JOIN u)",
    "SELECT * FROM ((t CROSS JOIN w) AS x CROSS JOIN u) AS y",
    "SELECT x.a FROM ((t CROSS JOIN w) AS x CROSS JOIN u) AS y",
    "SELECT t.b FROM ((t CROSS JOIN w) AS x CROSS JOIN u) AS y",
    "SELECT y.b FROM ((t CROSS JOIN w) AS x CROSS JOIN u) AS y",
    "SELECT x.b FROM ((t CROSS JOIN w) AS x CROSS JOIN u) AS y",
    "SELECT b, _rowid_ FROM (t CROSS JOIN w) AS x",
    "SELECT rowid FROM (t CROSS JOIN w) AS x",
    "SELECT rowid FROM (t CROSS JOIN w)",
    "SELECT oid FROM (t CROSS JOIN w)",
    "SELECT x.oid FROM (t CROSS JOIN w) AS x",
    "SELECT x.nope FROM (t CROSS JOIN w) AS x",
    "SELECT * FROM (t)",
    "SELECT * FROM (t) AS x",
    "SELECT * FROM (t AS y) AS x",
    "SELECT x.a, rowid FROM (t AS y) AS x",
    "SELECT y.a FROM (t AS y) AS x",
    "SELECT y.a FROM u CROSS JOIN (t AS y)",
    "SELECT t.a FROM u CROSS JOIN (t AS y)",
    "SELECT * FROM u CROSS JOIN (SELECT 1 AS n) CROSS JOIN ((SELECT 2 AS m) AS y)",
    "SELECT x.\"a:1\", X.b FROM (t CROSS JOIN u) AS x",
    "SELECT x.* FROM (t CROSS JOIN u) AS x CROSS JOIN v",
    "SELECT * FROM (t CROSS JOIN u) AS x CROSS JOIN v",
    "SELECT u.a FROM (t CROSS JOIN u) AS x CROSS JOIN v",
    // GROUP BY, and the row that other columns are of.
    "SELECT a, count(*) FROM t GROUP BY a",
    "SELECT a, b, count(*) FROM t GROUP BY 1 HAVING count(*) > 1",
    "SELECT a, max(b), min(b) FROM (SELECT column1 AS a, column2 AS b FROM (VALUES ('p', 1), ('q', 2), ('r', 2)))",
    "SELECT a, min(b), max(b) FROM (SELECT column1 AS a, column2 AS b FROM (VALUES ('p', 1), ('q', 2), ('r', 2)))",
    "SELECT a, max(DISTINCT b) FROM (SELECT column1 AS a, column2 AS b FROM (VALUES ('p', 1), ('q', 2), ('r', 2)))",
    "SELECT a, max(b), min(b) FILTER (WHERE a = 'q') FROM (SELECT column1 AS a, column2 AS b FROM (VALUES ('p', 1), ('q', 2), ('r', 2)))",
    "SELECT a, max(b), min(b) FILTER (WHERE a = 'q') FROM (SELECT column1 AS a, column2 AS b FROM (VALUES ('p', 1), ('q', 2), ('r', 2))) GROUP BY 'x'",
    "SELECT id, max(b) FROM (SELECT id, NULL AS b FROM v) GROUP BY id > 2",
    "SELECT x.column1, min(y.b), y.id FROM (VALUES (1)) AS x LEFT JOIN (SELECT id, NULL AS b FROM v) AS y ON y.id > x.column1",
    "SELECT 1 FROM t HAVING 1",
    "SELECT a FROM t GROUP BY 2",
    // What is known before a name is looked up.
    "SELECT nope IN (), nope NOT IN (), 1 AND nope AND 0, (0 AND nope) OR 1",
    "SELECT abs(nope) IN ()",
    "SELECT 0 AND abs(nope)",
    "SELECT count(*) IN () FROM t",
    "SELECT a FROM t ORDER BY nope IN ()",
    "SELECT a FROM t GROUP BY nope AND 0",
    "SELECT nope OR 1",
    "SELECT nope AND 5 IS NULL IS NULL",
    "SELECT * FROM t WHERE -1 IS NULL AND nope",
    "SELECT * FROM t WHERE NULL IS NULL AND nope",
    // Queries in expressions.
    "SELECT 1 IN ((SELECT 1 UNION SELECT 2)), 2 IN ((SELECT 1 UNION SELECT 2)), 2 IN (((SELECT a FROM t)))",
    "SELECT 1 IN ((SELECT 1, 2))",
    "SELECT (SELECT 1, 2)",
    "SELECT a, (SELECT c FROM u WHERE u.a = t.a) FROM t",
    "SELECT a, EXISTS (SELECT 1 FROM u WHERE u.a = t.a), a IN (SELECT a FROM u), a NOT IN u FROM t",
    "SELECT EXISTS (SELECT nope)",
    "SELECT (SELECT count(t.a) FROM u) FROM t",
    "SELECT (SELECT sum(t.a + u.a) FROM u) FROM t",
    "SELECT 1 IN (SELECT 1 EXCEPT SELECT c FROM u), '1' IN (SELECT 1 UNION SELECT c FROM u)",
    "SELECT 1 IN (SELECT '1' EXCEPT SELECT a FROM u) FROM t",
    "SELECT CASE 1 WHEN CAST(1.0 AS TEXT) THEN 'y' WHEN CAST(1 AS TEXT) THEN 'z' ELSE 'n' END",
    // Compounds, and what their columns are.
    "SELECT 1 UNION SELECT 1.0",
    "SELECT 1 INTERSECT SELECT 1.0",
    "SELECT a FROM t UNION SELECT a FROM v",
    "SELECT a, b FROM t EXCEPT SELECT a, c FROM u",
    "SELECT 1 UNION SELECT 1, 2",
    "SELECT 1 UNION ALL SELECT 2 ORDER BY 3",
    "SELECT a FROM t UNION SELECT c FROM u ORDER BY c",
    "SELECT * FROM (SELECT 1 FROM t INTERSECT SELECT a FROM v)",
    "SELECT * FROM (SELECT (SELECT 1) FROM t INTERSECT SELECT a FROM v)",
    "SELECT * FROM (SELECT 1 UNION SELECT a FROM v UNION SELECT 'x')",
    "SELECT * FROM (SELECT 1 UNION SELECT a FROM v UNION SELECT NULL)",
    "SELECT * FROM (SELECT 3 UNION SELECT a FROM v UNION SELECT CASE WHEN 1 THEN 4 ELSE a END FROM u)",
    "SELECT * FROM (SELECT CAST(3 AS REAL) UNION SELECT 4)",
    "SELECT 'Y', 1, 1 EXCEPT SELECT 1, a, 'Y' FROM v ORDER BY 2 COLLATE NOCASE",
    "SELECT a AS n, b AS n FROM t UNION SELECT 1, 2 ORDER BY 1 COLLATE BINARY",
    "SELECT 'a' UNION SELECT 'A' ORDER BY 1 COLLATE NOCASE",
    "WITH x(f) AS (VALUES ('x'), ('x')) SELECT * FROM x CROSS JOIN u ON x.f = u.c",
    // The limit of a query in FROM, which SQLite moves outwards.
    "SELECT * FROM (SELECT b FROM t LIMIT 2) ORDER BY b",
    "SELECT * FROM (SELECT b FROM t LIMIT 2) WHERE 1 ORDER BY b",
    "SELECT * FROM (SELECT b FROM t LIMIT 2 OFFSET 1) ORDER BY b",
    "SELECT * FROM (SELECT DISTINCT b FROM t LIMIT 2) ORDER BY b",
    "SELECT (SELECT b FROM (SELECT b FROM t LIMIT 2) ORDER BY 1)",
    "SELECT * FROM (SELECT 2.5, x FROM (SELECT 1 AS x FROM v) UNION ALL SELECT 1, 1 FROM v LIMIT 4) ORDER BY 1",
    "SELECT * FROM (SELECT 2.5, 1 FROM v UNION ALL SELECT 1, 1 FROM v LIMIT 4) ORDER BY 1",
    // WITH, and views.
    "WITH x AS (SELECT 1 AS n), y AS (SELECT n + 1 AS n FROM x) SELECT * FROM x CROSS JOIN y",
    "WITH x(n, m) AS (SELECT 1) SELECT * FROM x",
    "WITH x AS (SELECT 1), x AS (SELECT 2) SELECT * FROM x",
    "WITH t AS (SELECT 5 AS a) SELECT * FROM t CROSS JOIN main.t AS other",
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 5) SELECT i FROM n",
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION SELECT i % 3 + 1 FROM n) SELECT i FROM n",
    "WITH RECURSIVE n(i, d) AS (SELECT 1, 0 UNION ALL SELECT i * 2 + x.column1, d + 1 FROM n CROSS JOIN (VALUES (0), (1)) AS x WHERE d < 2 ORDER BY 2 DESC) SELECT * FROM n",
    "WITH n(i) AS (SELECT 1 UNION ALL SELECT count(*) FROM n) SELECT * FROM n",
    "WITH n(i) AS (SELECT 1 UNION ALL SELECT 1 FROM n, n) SELECT * FROM n",
    "SELECT * FROM va",
    "SELECT * FROM vb",
    "SELECT * FROM vc",
    "SELECT * FROM main.va CROSS JOIN temp.va",
    // What * finds, if two tables have the same name.
    "SELECT * FROM t JOIN u USING (a) JOIN (v NATURAL JOIN u) USING (a)",
    "SELECT * FROM t JOIN u USING (a) JOIN (v NATURAL JOIN u AS q) USING (a)",
    "SELECT * FROM t JOIN u AS q USING (a) JOIN (v NATURAL JOIN u AS q) USING (a)",
    "SELECT * FROM t JOIN u AS q USING (a) JOIN (v NATURAL JOIN u AS q) AS z USING (a)",
    "SELECT * FROM t JOIN u USING (a) JOIN (v NATURAL JOIN u) AS z USING (a)",
    "SELECT * FROM t CROSS JOIN u CROSS JOIN u",
    "SELECT * FROM t CROSS JOIN u CROSS JOIN (v CROSS JOIN u)",
    "SELECT * FROM t CROSS JOIN u CROSS JOIN (v CROSS JOIN u) WHERE v.id = 1",
    "SELECT * FROM t CROSS JOIN (SELECT 1 AS n) AS u CROSS JOIN (v CROSS JOIN (SELECT 1 AS n) AS u)",
    "SELECT * FROM t CROSS JOIN (SELECT 1 AS n) CROSS JOIN (v CROSS JOIN (SELECT 1 AS n))",
    "SELECT * FROM t CROSS JOIN (SELECT 1 AS n) CROSS JOIN (v CROSS JOIN (SELECT 1 AS n UNION SELECT 2))",
    "SELECT * FROM t CROSS JOIN (v CROSS JOIN (u CROSS JOIN u)) WHERE v.id = 1",
    "SELECT * FROM t CROSS JOIN (v CROSS JOIN u CROSS JOIN u) WHERE v.id = 1",
    "SELECT u.* FROM t CROSS JOIN u CROSS JOIN (v CROSS JOIN u) WHERE v.id = 1",
    "SELECT v.* FROM t CROSS JOIN u CROSS JOIN (v CROSS JOIN u) WHERE v.id = 1",
    "SELECT * FROM u CROSS JOIN (va CROSS JOIN va)",
    "SELECT * FROM va CROSS JOIN (va CROSS JOIN u)",
    "WITH x AS (SELECT 1 AS n) SELECT * FROM x CROSS JOIN (x CROSS JOIN u)",
    "SELECT * FROM u CROSS JOIN u",
    "SELECT 1 FROM u CROSS JOIN u",
    "SELECT * FROM u JOIN u USING (a)",
    "SELECT * FROM u JOIN u USING (a, c)",
    "SELECT * FROM u NATURAL JOIN u",
    "SELECT u.* FROM u NATURAL JOIN u",
    "SELECT * FROM u AS x CROSS JOIN u AS x",
    "SELECT * FROM u AS t CROSS JOIN t",
    "SELECT * FROM u AS b CROSS JOIN t AS b",
    "SELECT * FROM w AS b CROSS JOIN t AS b",
    "SELECT * FROM (SELECT 1 AS n) CROSS JOIN (SELECT 1 AS n)",
    "SELECT * FROM u NATURAL FULL JOIN u",
    // The rest of the ways through the code.
    "WITH x SELECT 1",
    "WITH x AS SELECT 1",
    "WITH x AS (SELECT",
    "WITH x AS MATERIALIZED (SELECT a FROM t) SELECT count(*) FROM x",
    "WITH x AS NOT MATERIALIZED (SELECT a FROM t) SELECT count(*) FROM x",
    "WITH x AS NOT (SELECT a FROM t) SELECT count(*) FROM x",
    "WITH x(a, AS (SELECT 1) SELECT 1",
    "SELECT * FROM t LEFT u",
    "SELECT * FROM t LEFT INNER JOIN u",
    "SELECT * FROM t OUTER JOIN u",
    "SELECT * FROM t NATURAL LEFT OUTER JOIN u",
    "SELECT * FROM t NATURAL JOIN u USING (a)",
    "SELECT * FROM t JOIN u USING a",
    "SELECT * FROM t JOIN u USING (a",
    "SELECT * FROM t JOIN u USING (b)",
    "SELECT * FROM t JOIN u ON",
    "SELECT * FROM t ON 1",
    "SELECT * FROM t INNER JOIN u ON t.a = u.a",
    "SELECT * FROM t AS",
    "SELECT * FROM generate_series(1, 2)",
    "SELECT * FROM (SELECT 1",
    "SELECT count(*) FROM t WHERE a = 1 GROUP BY b LIMIT 1 OFFSET 0",
    "SELECT sum(DISTINCT a), sum(ALL a) FROM t",
    "SELECT sum(a) FILTER (WHERE a > 1), count(*) FILTER (WHERE 0) FROM t",
    "SELECT sum(a) FILTER (a > 1) FROM t",
    "SELECT sum(a) FILTER (WHERE a FROM t",
    "SELECT abs(a) FILTER (WHERE a) FROM t",
    "SELECT sum(a FROM t",
    "SELECT count(* FROM t",
    "SELECT count(*) FILTER (WHERE nope) FROM t",
    "SELECT count(*) FILTER (WHERE abs(-9223372036854775808)) FROM t",
    "SELECT group_concat(a, abs(-9223372036854775808)) FROM t",
    "SELECT max(abs(-9223372036854775808)) FROM t",
    "SELECT total(a), avg(a), group_concat(a, b), min(a), max(b) FROM t",
    "SELECT a + 1 AS n FROM t UNION SELECT 1 ORDER BY a + 1",
    "SELECT a FROM t UNION SELECT a FROM u ORDER BY nope",
    "SELECT a FROM t UNION SELECT a FROM u ORDER BY a + 5",
    "SELECT a FROM t UNION SELECT a FROM u ORDER BY 1 COLLATE nope",
    "SELECT a FROM t UNION ALL SELECT a FROM u ORDER BY 1 LIMIT 3",
    "SELECT a FROM t UNION ALL SELECT a FROM u LIMIT 2 OFFSET 6",
    "SELECT (SELECT a FROM u UNION SELECT a FROM t), (SELECT a FROM u UNION ALL SELECT a FROM t)",
    "SELECT (SELECT a FROM u EXCEPT SELECT a FROM t)",
    "SELECT (SELECT 5 UNION ALL SELECT a FROM u UNION SELECT a FROM t)",
    "SELECT a AS n FROM t ORDER BY n + 1, a, 1 LIMIT 3",
    "SELECT a, count(*) FROM t GROUP BY nope",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY a DESC",
    "SELECT a FROM t GROUP BY a HAVING nope",
    "SELECT a FROM t WHERE nope",
    "SELECT * FROM t AS x JOIN t AS y ON x.a = y.a AND x.b < y.b",
    "SELECT * FROM t JOIN u ON nope",
    "SELECT * FROM t JOIN u ON t.rowid = u.a",
    "SELECT * FROM t JOIN nope",
    "SELECT rowid FROM t JOIN u",
    "SELECT t.*, u.* FROM t JOIN u ON t.a = u.a",
    "SELECT nope.* FROM t JOIN u",
    "SELECT * FROM t LEFT JOIN u ON v.a = 1 JOIN v",
    "SELECT x'31' IN (SELECT c FROM u), 0.5 IN (SELECT a FROM v)",
    "SELECT * FROM (SELECT 'a' UNION ALL SELECT b FROM t UNION ALL SELECT c FROM u) ORDER BY 1",
    "SELECT * FROM (SELECT b FROM t UNION SELECT 5)",
    "SELECT * FROM (SELECT b FROM t UNION SELECT x'35')",
    "SELECT * FROM (SELECT c FROM u UNION SELECT 5 WHERE 0)",
    "SELECT * FROM (SELECT a FROM v UNION SELECT c || c FROM u)",
    "SELECT * FROM (SELECT a FROM v UNION SELECT +5 COLLATE NOCASE)",
    "SELECT * FROM (SELECT a FROM v UNION SELECT CASE WHEN 1 THEN 5 END)",
    "SELECT * FROM (SELECT a FROM v UNION SELECT CASE WHEN 1 THEN 'x' END)",
    "SELECT * FROM (SELECT a FROM v UNION SELECT x'01')",
    "SELECT * FROM (SELECT a FROM v UNION SELECT 1 = 1)",
    "SELECT * FROM (SELECT * FROM (SELECT b FROM t LIMIT 2)) ORDER BY b",
    "SELECT * FROM (SELECT * FROM (SELECT DISTINCT b FROM t) LIMIT 2) ORDER BY b",
    "SELECT * FROM (SELECT b FROM t ORDER BY a LIMIT 2) ORDER BY b",
    "SELECT * FROM (SELECT b FROM t WHERE a ORDER BY a) AS x JOIN u ON x.b = u.c",
    "SELECT group_concat(b) FROM (SELECT b FROM t ORDER BY b)",
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 3 OFFSET 2) SELECT i FROM n",
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + nope FROM n) SELECT i FROM n",
    "WITH RECURSIVE n(i) AS (SELECT abs(-9223372036854775808) UNION ALL SELECT i FROM n) SELECT i FROM n",
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT abs(-9223372036854775808 + i - 1) FROM n) SELECT i FROM n",
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT 1, 2 FROM n) SELECT i FROM n",
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT 2 FROM (SELECT * FROM n)) SELECT i FROM n",
    "SELECT * FROM (t JOIN u USING (a)) JOIN (v NATURAL JOIN u) USING (a)",
    "SELECT * FROM (u CROSS JOIN (t RIGHT JOIN v USING (a)))",
    "SELECT u.a, t.a, a FROM t FULL JOIN u USING (a) FULL JOIN v USING (a) ORDER BY v.id, 1, 2",
    "SELECT * FROM t RIGHT JOIN v ON t.a = v.a WHERE v.id > 1 ORDER BY v.id",
    "SELECT * FROM w FULL JOIN w AS x ON w.n = x.n AND w.k = 'b'",
    "SELECT a IN (1, abs(1)) IN (), CASE a WHEN abs(a) THEN 1 END IN (), (a BETWEEN abs(1) AND 2) IN (), (a = 1 AND abs(1)) IN () FROM t LIMIT 1",
    "SELECT nope IN (1, 2) IN (), CASE nope WHEN 1 THEN 2 ELSE 3 END IN (), (nope BETWEEN 1 AND 2) IN (), CAST(nope AS INT) IN (), nope IN (SELECT 1) IN (), current_date IN ()",
    "SELECT 1 AND CASE nope WHEN 1 THEN abs(2) END AND 0",
    "SELECT 5 IS NOT",
    "SELECT 1 LIKE",
    "SELECT 1 LIKE 2 ESCAPE",
    "SELECT 1 IS NOT DISTINCT 2",
    "SELECT 5 IS DISTINCT FROM 6, 5 IS NOT DISTINCT FROM 6, NULL IS NOT 5",
];

/// A table that names can be of: its name and its columns.
type Named = (String, Vec<String>);

pub struct Maker<'a> {
    rng: &'a mut Rng,
    /// The tables of each query around this place.
    scopes: Vec<Vec<Named>>,
    /// The tables of WITHs.
    common: Vec<Named>,
    count: usize,
    /// Whether there can be aggregates here.
    aggregates: bool,
}

/// A query that `rng` picks.
pub fn made_up(rng: &mut Rng) -> String {
    let mut maker = Maker {
        rng,
        scopes: Vec::new(),
        common: Vec::new(),
        count: 0,
        aggregates: false,
    };
    if maker.rng.below(5) == 0 {
        return maker.free();
    }
    let width = 1 + maker.rng.below(3);
    let query = maker.query(2, width);
    if maker.rng.below(3) == 0 {
        // Then all of it is in order.
        let all: Vec<String> = (1..=width).map(|i| i.to_string()).collect();
        return format!("SELECT * FROM ({query}) ORDER BY {}", all.join(", "));
    }
    query
}

impl Maker<'_> {
    fn below(&mut self, n: usize) -> usize {
        self.rng.below(n)
    }

    /// Tables joined as SQLite likes.
    fn free(&mut self) -> String {
        self.scopes.push(Vec::new());
        let tables: Vec<String> = (0..2 + self.below(3)).map(|_| self.table(0)).collect();
        let (a, b, c) = (self.column(), self.column(), self.expr(1));
        let filter = self.expr(1);
        self.scopes.pop();
        let on = tables.join(", ");
        format!("SELECT {a}, {c} FROM {on} WHERE {a} = {b} AND {filter}")
    }

    fn name(&mut self) -> String {
        self.count += 1;
        format!("n{}", self.count)
    }

    /// A query that gives `width` columns.
    fn query(&mut self, depth: usize, width: usize) -> String {
        let commons = self.common.len();
        let mut with = String::new();
        if depth > 0 && self.below(6) == 0 {
            with = self.with(depth - 1);
        }
        let mut sql = self.core(depth, width);
        let mut parts = 1;
        while self.below(5) == 0 {
            let how = pick(self.rng, &["UNION", "UNION ALL", "EXCEPT", "INTERSECT"]);
            sql = format!("{sql} {how} {}", self.core(depth, width));
            parts += 1;
        }
        // These can't come after VALUES.
        let last = sql.rsplit("VALUES (").next().unwrap_or("");
        if sql.contains("VALUES (") && !last.contains("SELECT") {
            self.common.truncate(commons);
            return format!("{with}{sql}");
        }
        if parts > 1 && self.below(2) == 0 {
            let how = pick(self.rng, &["", " DESC", " COLLATE NOCASE", " NULLS LAST"]);
            sql += &format!(" ORDER BY {}{how}", 1 + self.below(width));
        }
        if self.below(6) == 0 {
            sql += &format!(" LIMIT {}", self.below(5));
            if self.below(2) == 0 {
                sql += &format!(" OFFSET {}", self.below(3));
            }
        }
        self.common.truncate(commons);
        format!("{with}{sql}")
    }

    fn with(&mut self, depth: usize) -> String {
        let name = self.name();
        if self.below(3) == 0 {
            let how = pick(self.rng, &["UNION", "UNION ALL"]);
            let step = pick(self.rng, &["x + 1, y", "x + 1, x % 3", "x + 1, y || 'a'"]);
            let end = pick(self.rng, &["", " ORDER BY 2, 1 DESC", " LIMIT 4"]);
            self.common.push((name.clone(), vec!["x".into(), "y".into()]));
            return format!(
                "WITH RECURSIVE {name}(x, y) AS (SELECT 1, 'b' {how} SELECT {step} FROM {name} WHERE x < 5{end}) "
            );
        }
        let width = 1 + self.below(2);
        let scopes = std::mem::take(&mut self.scopes);
        let query = self.query(depth, width);
        self.scopes = scopes;
        let columns: Vec<String> = (0..width).map(|i| ["f", "a"][i].to_string()).collect();
        let sql = format!("WITH {name}({}) AS ({query}) ", columns.join(", "));
        self.common.push((name, columns));
        sql
    }

    fn core(&mut self, depth: usize, width: usize) -> String {
        if self.below(15) == 0 {
            let values: Vec<String> = (0..width).map(|_| self.constant()).collect();
            return format!("VALUES ({0}), ({0})", values.join(", "));
        }
        let before = self.aggregates;
        self.aggregates = false;
        self.scopes.push(Vec::new());
        let from = self.from(depth);
        let filter = if self.below(2) == 0 {
            format!(" WHERE {}", self.expr(2))
        } else {
            String::new()
        };
        let grouped = self.below(4) == 0;
        let mut end = String::new();
        if grouped && self.below(4) > 0 {
            let by: Vec<String> = (0..1 + self.below(2)).map(|_| self.expr(1)).collect();
            end = format!(" GROUP BY {}", by.join(", "));
            if self.below(3) == 0 {
                self.aggregates = true;
                end += &format!(" HAVING {} OR count(*) > 1", self.expr(1));
            }
        }
        self.aggregates = grouped;
        let distinct = pick(self.rng, &["", "", "", "DISTINCT "]);
        let outputs: Vec<String> = (0..width)
            .map(|i| {
                format!(
                    "{} AS o{i}",
                    if grouped && i == 0 {
                        self.aggregate()
                    } else {
                        self.expr(2)
                    }
                )
            })
            .collect();
        self.aggregates = before;
        self.scopes.pop();
        format!("SELECT {distinct}{} FROM {from}{filter}{end}", outputs.join(", "))
    }

    /// A table for the last scope.
    fn table(&mut self, depth: usize) -> String {
        let tables = [
            ("t", vec!["a", "b"]),
            ("u", vec!["a", "c"]),
            ("v", vec!["id", "a", "d"]),
            ("w", vec!["k", "n"]),
            ("empty", vec!["e", "a"]),
            ("va", vec!["a", "bang"]),
            ("vc", vec!["bang", "p"]),
        ];
        let alias = self.name();
        let (sql, columns) = if !self.common.is_empty() && self.below(2) == 0 {
            let i = self.below(self.common.len());
            self.common[i].clone()
        } else if depth > 0 && self.below(4) == 0 {
            let width = 1 + self.below(2);
            let scopes = std::mem::take(&mut self.scopes);
            let query = self.query(depth - 1, width);
            self.scopes = scopes;
            (
                format!("({query})"),
                (0..width).map(|i| format!("o{i}")).collect(),
            )
        } else {
            let i = [0, 0, 0, 1, 1, 1, 2, 2, 3, 4, 5, 6][self.below(12)];
            let (name, columns) = &tables[i];
            (name.to_string(), columns.iter().map(|c| c.to_string()).collect())
        };
        // What VALUES gives has other names.
        let columns = if sql.starts_with("(VALUES") || sql.contains("(WITH") && sql.contains(") VALUES") {
            (1..=columns.len()).map(|i| format!("column{i}")).collect()
        } else {
            columns
        };
        self.scopes.last_mut().unwrap().push((alias.clone(), columns));
        format!("{sql} AS {alias}")
    }

    fn from(&mut self, depth: usize) -> String {
        let mut sql = self.table(depth);
        for _ in 0..[0, 0, 1, 1, 2][self.below(5)] {
            let how = pick(self.rng, &["CROSS", "CROSS", "LEFT", "LEFT", "RIGHT", "FULL"]);
            let before = self.scopes.last().unwrap().clone();
            let table = self.table(depth);
            let new = self.scopes.last().unwrap().last().unwrap().clone();
            let both = new.1.iter().find(|c| before.iter().all(|b| b.1.contains(c)));
            let on = match both {
                Some(column) if self.below(3) == 0 => format!(" USING ({column})"),
                _ if self.below(4) == 0 => format!(" ON {}", self.expr(2)),
                _ => {
                    let (name, columns) = before[self.below(before.len())].clone();
                    let left = format!("{name}.{}", columns[self.below(columns.len())]);
                    let right = format!("{}.{}", new.0, new.1[self.below(new.1.len())]);
                    format!(" ON {left} = {right}")
                }
            };
            sql += &format!(" {how} JOIN {table}{on}");
        }
        sql
    }

    fn column(&mut self) -> String {
        // Mostly of the query itself.
        let scopes = self.scopes.len();
        let i = if self.below(4) == 0 {
            self.below(scopes)
        } else {
            scopes - 1
        };
        let (name, columns) = {
            let j = self.rng.below(self.scopes[i].len());
            self.scopes[i][j].clone()
        };
        format!("{name}.{}", columns[self.below(columns.len())])
    }

    fn constant(&mut self) -> String {
        pick(
            self.rng,
            &[
                "NULL", "0", "1", "2", "2.0", "5", "'x'", "'Y'", "'2'", "2.5", "''",
            ],
        )
        .to_string()
    }

    fn aggregate(&mut self) -> String {
        self.aggregates = false;
        let of = self.expr(1);
        let name = pick(
            self.rng,
            &[
                "count",
                "sum",
                "min",
                "max",
                "total",
                "group_concat",
                "count(DISTINCT",
            ],
        );
        let filter = if self.below(6) == 0 {
            format!(" FILTER (WHERE {})", self.expr(1))
        } else {
            String::new()
        };
        self.aggregates = true;
        match name.split_once('(') {
            Some((name, distinct)) => format!("{name}({distinct} {of}){filter}"),
            None => format!("{name}({of}){filter}"),
        }
    }

    fn expr(&mut self, depth: usize) -> String {
        if self.aggregates && self.below(4) == 0 {
            return self.aggregate();
        }
        let deep = self.scopes.len() > 2 && self.below(3) > 0;
        if depth == 0 || deep || self.below(4) == 0 {
            return if self.below(4) == 0 {
                self.constant()
            } else {
                self.column()
            };
        }
        let depth = depth - 1;
        // Queries in queries end somewhere.
        let kinds = if self.scopes.len() > 2 { 11 } else { 16 };
        match self.below(kinds) {
            0..=4 => {
                let op = pick(self.rng, &["=", "=", "<>", "<", ">=", "IS", "IS NOT"]);
                format!("({} {op} {})", self.expr(depth), self.expr(depth))
            }
            5 | 6 => format!(
                "({} {} {})",
                self.expr(depth),
                pick(self.rng, &["AND", "OR"]),
                self.expr(depth)
            ),
            7 => format!(
                "({} {} {})",
                self.expr(depth),
                pick(self.rng, &["+", "||", "-"]),
                self.expr(depth)
            ),
            8 => format!("({} IS NULL)", self.expr(depth)),
            9 => format!("coalesce({}, {})", self.expr(depth), self.expr(depth)),
            10 => format!(
                "CASE WHEN {} THEN {} ELSE {} END",
                self.expr(depth),
                self.expr(depth),
                self.expr(depth)
            ),
            11 => {
                let value = self.expr(depth);
                let not = pick(self.rng, &["", " NOT"]);
                format!("({value}{not} IN ({}))", self.inner(depth, 1))
            }
            12 => format!("EXISTS ({})", self.inner(depth, 2)),
            13 | 14 => format!("({})", self.inner(depth, 1)),
            _ => format!(
                "({} IN ({}, {}))",
                self.expr(depth),
                self.expr(depth),
                self.expr(depth)
            ),
        }
    }

    fn inner(&mut self, depth: usize, width: usize) -> String {
        let before = self.aggregates;
        self.aggregates = false;
        let query = self.query(depth, width);
        self.aggregates = before;
        query
    }
}
