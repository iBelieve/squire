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
    let mut maker = Maker { rng, scopes: Vec::new(), common: Vec::new(), count: 0, aggregates: false };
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
        let filter = if self.below(2) == 0 { format!(" WHERE {}", self.expr(2)) } else { String::new() };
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
            .map(|i| format!("{} AS o{i}", if grouped && i == 0 { self.aggregate() } else { self.expr(2) }))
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
            (format!("({query})"), (0..width).map(|i| format!("o{i}")).collect())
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
        let i = if self.below(4) == 0 { self.below(scopes) } else { scopes - 1 };
        let (name, columns) = {
            let j = self.rng.below(self.scopes[i].len());
            self.scopes[i][j].clone()
        };
        format!("{name}.{}", columns[self.below(columns.len())])
    }

    fn constant(&mut self) -> String {
        pick(self.rng, &["NULL", "0", "1", "2", "2.0", "5", "'x'", "'Y'", "'2'", "2.5", "''"]).to_string()
    }

    fn aggregate(&mut self) -> String {
        self.aggregates = false;
        let of = self.expr(1);
        let name = pick(self.rng, &["count", "sum", "min", "max", "total", "group_concat", "count(DISTINCT"]);
        let filter = if self.below(6) == 0 { format!(" FILTER (WHERE {})", self.expr(1)) } else { String::new() };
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
            return if self.below(4) == 0 { self.constant() } else { self.column() };
        }
        let depth = depth - 1;
        // Queries in queries end somewhere.
        let kinds = if self.scopes.len() > 2 { 11 } else { 16 };
        match self.below(kinds) {
            0..=4 => {
                let op = pick(self.rng, &["=", "=", "<>", "<", ">=", "IS", "IS NOT"]);
                format!("({} {op} {})", self.expr(depth), self.expr(depth))
            }
            5 | 6 => format!("({} {} {})", self.expr(depth), pick(self.rng, &["AND", "OR"]), self.expr(depth)),
            7 => format!("({} {} {})", self.expr(depth), pick(self.rng, &["+", "||", "-"]), self.expr(depth)),
            8 => format!("({} IS NULL)", self.expr(depth)),
            9 => format!("coalesce({}, {})", self.expr(depth), self.expr(depth)),
            10 => format!("CASE WHEN {} THEN {} ELSE {} END", self.expr(depth), self.expr(depth), self.expr(depth)),
            11 => {
                let value = self.expr(depth);
                let not = pick(self.rng, &["", " NOT"]);
                format!("({value}{not} IN ({}))", self.inner(depth, 1))
            }
            12 => format!("EXISTS ({})", self.inner(depth, 2)),
            13 | 14 => format!("({})", self.inner(depth, 1)),
            _ => format!("({} IN ({}, {}))", self.expr(depth), self.expr(depth), self.expr(depth)),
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
