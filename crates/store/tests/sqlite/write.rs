//! What the library writes: SQLite has to find nothing wrong with it, and
//! the same in it as after it ran the same statements itself. A crash at any
//! moment has to leave all of a transaction, or none.

use crate::machine::{Machine, Op, Rng, crashes, run};
use crate::statements::Maker;
use crate::{Judge, MANY, answers, damaged, difference, disk, files, strings};
use std::sync::Arc;

/// How many bytes a database can have here, and its journal.
const ROOM: usize = 14 << 20;

impl Judge {
    /// All there is in each of `databases`, with its journal.
    pub fn look(&self, databases: &[[&[u8]; 2]]) -> Vec<String> {
        let mut paths = String::new();
        for (i, [database, journal]) in databases.iter().enumerate() {
            let path = self.dir.join(format!("{i}.db"));
            std::fs::write(&path, database).unwrap();
            let beside = self.dir.join(format!("{i}.db-journal"));
            if journal.is_empty() {
                let _ = std::fs::remove_file(beside);
            } else {
                std::fs::write(beside, journal).unwrap();
            }
            paths += &format!("{}\n", path.display());
        }
        let seen: Vec<String> = self.told("look", &paths).lines().map(str::to_string).collect();
        assert_eq!(seen.len(), databases.len());
        seen
    }

    /// Run `statements` here and in SQLite, on `database`. Gives the first
    /// that did not do the same, or what is not the same in the end.
    fn change_difference(&self, database: &[u8], statements: &[String]) -> Option<String> {
        if statements.is_empty() {
            return None;
        }
        std::fs::write(self.path(), database).unwrap();
        let expected = answers(self.told("ask", &statements.join("\0")).lines());
        let mut machine = Machine::on(&disk(database, &[], ROOM));
        let mut args = vec!["none"];
        args.extend(statements.iter().map(String::as_str));
        let ran = std::panic::AssertUnwindSafe(|| run(&mut machine, &args, "statements"));
        match std::panic::catch_unwind(ran) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Some(error),
            Err(_) => return Some("it trapped".to_string()),
        }
        let got = answers(machine.printed().iter().map(String::as_str));
        if let Some(difference) = difference(statements, &got, &expected) {
            return Some(difference);
        }
        let theirs = std::fs::read(self.path()).unwrap();
        let seen = self.look(&[files(&machine.data), [&theirs, &[]]]);
        (seen[0] != seen[1]).then(|| format!("in the end:\n  got      {}\n  expected {}", seen[0], seen[1]))
    }

    /// Fail with as few of `statements` as there can be if they do not do
    /// the same here and in SQLite.
    fn same_changes(&self, database: &[u8], statements: &[String], what: &str) {
        let Some(mut difference) = self.change_difference(database, statements) else {
            return;
        };
        eprintln!("{what}: {difference}");
        let mut left = statements.to_vec();
        let mut step = left.len().div_ceil(2);
        while step > 0 {
            let mut at = 0;
            while at < left.len() {
                let mut fewer = left.clone();
                fewer.drain(at..(at + step).min(left.len()));
                match self.change_difference(database, &fewer) {
                    Some(found) => (left, difference) = (fewer, found),
                    None => at += step,
                }
            }
            step /= 2;
        }
        panic!("{what}:\n{};\n{difference}", left.join(";\n"));
    }
}

/// Run each of `groups` in its own thread, as many at once as there are
/// processors; fail when all are done if one did.
fn each<T: Sync>(groups: &[T], work: impl Fn(usize, &T) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some((i, group)) = {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    groups.get(i).map(|group| (i, group))
                } {
                    work(i, group);
                }
            });
        }
    });
}

#[test]
fn statements_do_what_they_do_in_sqlite() {
    if Judge::find("statements").is_none() {
        return;
    }
    each(crate::statements::BY_HAND, |i, group| {
        let judge = Judge::find(&format!("statements-{i}")).unwrap();
        judge.same_changes(&[], &strings(group), &format!("group {i}"));
    });
}

/// Rare cases, most of them from reading SQLite's source.
#[test]
fn odd_statements_do_what_they_do_in_sqlite() {
    if Judge::find("odd").is_none() {
        return;
    }
    let groups: Vec<&str> = include_str!("odd.txt").split("\n\n").collect();
    each(&groups, |i, group| {
        let judge = Judge::find(&format!("odd-{i}")).unwrap();
        let mut lines = group.lines().map(str::to_string);
        let title = lines.next().unwrap();
        judge.same_changes(&[], &lines.collect::<Vec<_>>(), &title);
    });
}

/// The same for the planner's choices, with all indexes in order after them.
#[test]
fn planned_changes_do_what_they_do_in_sqlite() {
    let Some(judge) = Judge::find("planner-changes") else {
        return;
    };
    let database = judge.make(crate::planner::TABLES);
    let seeds: Vec<u64> = (0..setting("SEEDS", 8)).map(|i| setting("SEED", 1) + i).collect();
    each(&seeds, |_, seed| {
        let judge = Judge::find(&format!("planner-changes-{seed}")).unwrap();
        let mut rng = Rng(*seed);
        let some: Vec<String> = (0..60)
            .map(|_| crate::planner::made_up_change(&mut rng))
            .collect();
        judge.same_changes(&database, &some, &format!("seed {seed}"));
    });
}

/// A number from the environment, for longer runs by hand.
pub fn setting(name: &str, usual: u64) -> u64 {
    std::env::var(name).map_or(usual, |v| v.parse().unwrap())
}

#[test]
fn made_up_statements_do_what_they_do_in_sqlite() {
    let Some(judge) = Judge::find("changes") else {
        return;
    };
    let empty = [512, 1024, 4096, 65536].map(|size| {
        judge.make(&format!(
            "PRAGMA page_size = {size}; CREATE TABLE gone(a); DROP TABLE gone;"
        ))
    });
    let first = setting("SQLITE_SEED", 1);
    let seeds: Vec<u64> = (first..first + setting("SQLITE_ROUNDS", 30)).collect();
    each(&seeds, |_, &seed| {
        let judge = Judge::find(&format!("changes-{seed}")).unwrap();
        let statements = Maker::new(seed * 7919).statements(setting("SQLITE_STATEMENTS", 120) as usize);
        judge.same_changes(&empty[seed as usize % 4], &statements, &format!("seed {seed}"));
    });
}

/// How far the log was when each of the statements was done.
fn ends(machine: &Machine) -> Vec<usize> {
    let starts = machine.lines.iter().filter(|(line, _)| line == "query");
    starts
        .skip(1)
        .map(|line| line.1)
        .chain([machine.log.len()])
        .collect()
}

/// What is in a database before the first of the statements that `machine`
/// ran on `disk`, and after each of them.
fn states(judge: &Judge, disk: &Arc<Vec<u8>>, machine: &Machine) -> Vec<String> {
    let mut now = disk.clone();
    let mut start = 0;
    let mut disks = vec![disk.clone()];
    for end in ends(machine) {
        machine.log[start..end].iter().for_each(|op| op.apply(&mut now));
        start = end;
        disks.push(now.clone());
    }
    let seen = judge.look(&disks.iter().map(|disk| files(disk)).collect::<Vec<_>>());
    for state in &seen {
        assert!(state.starts_with("ok"), "{state}");
    }
    seen
}

/// Run `statements` on `database` with a crash at every moment: SQLite and
/// the library both have to find what there was before the statement, or
/// after it.
fn survives(judge: &Judge, database: &[u8], statements: &[String], room: usize, rng: &mut Rng, what: &str) {
    let before = disk(database, &[], room);
    let mut machine = Machine::on(&before);
    let mut args = vec!["none"];
    args.extend(statements.iter().map(String::as_str));
    assert_eq!(run(&mut machine, &args, what), Ok(()));
    let states = states(judge, &before, &machine);
    let ends = ends(&machine);
    let commits = !statements.iter().any(|statement| statement.starts_with("BEGIN"));
    for (statement, &end) in statements.iter().zip(&ends) {
        // One in a transaction can write a part of it.
        let durable = end == 0 || !commits || matches!(machine.log[end - 1], Op::Flush);
        assert!(durable, "{what}: {statement} is done before all of it is durable");
    }
    for some in crashes(&before, &machine.log, rng).chunks((100 << 20) / before.len()) {
        let theirs = judge.look(&some.iter().map(|(disk, _)| files(disk)).collect::<Vec<_>>());
        let recovered: Vec<Arc<Vec<u8>>> = some
            .iter()
            .map(|(disk, _)| {
                let mut machine = Machine::on(disk);
                assert_eq!(run(&mut machine, &["none"], what), Ok(()), "{what}");
                machine.data
            })
            .collect();
        let ours = judge.look(&recovered.iter().map(|disk| files(disk)).collect::<Vec<_>>());
        for (i, (_, at)) in some.iter().enumerate() {
            let done = ends.iter().filter(|&end| end <= at).count();
            let allowed = &states[done..states.len().min(done + 2)];
            let what = format!(
                "{what}: a crash after {at} writes and flushes, in {:?}",
                statements.get(done)
            );
            assert!(
                allowed.contains(&theirs[i]),
                "{what}, for SQLite:\n{}\nis none of {allowed:#?}",
                theirs[i]
            );
            assert_eq!(ours[i], theirs[i], "{what}, for the library");
        }
    }
}

#[test]
fn a_crash_leaves_all_of_a_statement_or_none() {
    let Some(judge) = Judge::find("crash") else {
        return;
    };
    let empty = [512, 1024, 4096].map(|size| {
        judge.make(&format!(
            "PRAGMA page_size = {size}; CREATE TABLE gone(a); DROP TABLE gone;"
        ))
    });
    let first = setting("SQLITE_SEED", 1);
    let seeds: Vec<u64> = (first..first + setting("SQLITE_ROUNDS", 6)).collect();
    each(&seeds, |_, &seed| {
        let judge = Judge::find(&format!("crash-{seed}")).unwrap();
        let statements = Maker::new(seed * 104729).statements(40);
        let database: &[u8] = empty.get(seed as usize % 4).map_or(&[], |database| database);
        survives(
            &judge,
            database,
            &statements,
            1 << 20,
            &mut Rng(seed),
            &format!("seed {seed}"),
        );
    });
}

/// A transaction that is too big to keep until its end writes to the
/// database before.
#[test]
fn a_crash_in_a_big_transaction() {
    let Some(judge) = Judge::find("big") else {
        return;
    };
    let kinds = [(1024, true), (4096, false), (8192, true)];
    let made = kinds
        .iter()
        .map(|&(size, _)| judge.make(&format!("PRAGMA page_size = {size};{MANY}")));
    let made: Vec<Vec<u8>> = made.collect();
    each(&kinds, |i, &(size, commits)| {
        let judge = Judge::find(&format!("big-{i}")).unwrap();
        let statements = strings(&[
            "BEGIN",
            // After the greatest rowid, new ones are random.
            "DELETE FROM big WHERE id = 9223372036854775807",
            "UPDATE big SET data = data || ' and more of it to make it longer', k = k + 1",
            "INSERT INTO big(k, data) SELECT k + 7, data || data || data FROM big NOT INDEXED",
            "INSERT INTO big(k, data) SELECT k + 7, data || data FROM big NOT INDEXED WHERE k > 14",
            "INSERT INTO pairs SELECT id + 100000, k, data FROM big NOT INDEXED WHERE length(data) < 3000",
            "DELETE FROM big WHERE k % 3 = 0",
            if commits { "COMMIT" } else { "ROLLBACK" },
            "DROP TABLE big",
        ]);
        let what = format!("pages of {size}, {}", statements[7]);
        judge.same_changes(&made[i], &statements, &what);
        survives(&judge, &made[i], &statements, ROOM, &mut Rng(i as u64 + 1), &what);
    });
}

/// What a crash leaves of SQLite's own transactions.
#[test]
fn journals_of_sqlite_are_finished() {
    let Some(judge) = Judge::find("journals") else {
        return;
    };
    let mut rng = Rng(9);
    for size in [512, 4096, 65536] {
        let before = judge.make(&format!("PRAGMA page_size = {size};{MANY}"));
        for change in [
            "UPDATE big SET data = data || 'x', k = k + 1",
            "DELETE FROM big WHERE k > 2; DROP TABLE pairs",
            "INSERT INTO big(data) SELECT data || data FROM big; INSERT INTO big(data) SELECT data || data FROM big",
        ] {
            let what = format!("pages of {size}, {change}");
            std::fs::write(judge.path(), &before).unwrap();
            judge.told("cut", change);
            let cut = judge.path().display().to_string() + ".cut";
            let database = std::fs::read(&cut).unwrap();
            let journal = std::fs::read(cut + "-journal").unwrap();
            assert!(
                database != before && !journal.is_empty(),
                "{what}: nothing was written"
            );

            let mut machine = Machine::on(&disk(&database, &journal, 0));
            assert_eq!(run(&mut machine, &["none"], &what), Ok(()), "{what}");
            let [ours, left] = files(&machine.data);
            assert!(
                ours == before && left.is_empty(),
                "{what}: the database is not as it was"
            );

            // One beside an empty database is of another that was there.
            let mut machine = Machine::on(&disk(&[], &journal, 0));
            assert_eq!(run(&mut machine, &["none"], &what), Ok(()), "{what}");
            assert!(
                files(&machine.data).iter().all(|f| f.is_empty()),
                "{what}: it was used"
            );

            // SQLite before 3.5.8 did not write the size of the pages.
            let mut old = journal.clone();
            old[24..28].fill(0);
            let mut machine = Machine::on(&disk(&database, &old, 0));
            assert!(
                run(&mut machine, &["none"], &what).is_err(),
                "{what}: which size?"
            );
            let [ours, left] = files(&machine.data);
            assert!(ours == database && left == old, "{what}: the journal was lost");

            // A damaged one gives errors at most.
            for _ in 0..6 {
                let mut journal = journal.clone();
                for _ in 0..1 + rng.below(4) {
                    let most = [40, journal.len()][rng.below(2)];
                    let at = rng.below(most);
                    journal[at] = [0, 1, 0x7f, 0xff][rng.below(4)];
                }
                let _ = run(&mut Machine::on(&disk(&database, &journal, 0)), &["none"], &what);
            }
        }
    }
}

/// When the disk fails, the statement under way fails, and what is there is
/// what was there before it, or after it.
#[test]
fn a_failing_disk_loses_one_statement_at_most() {
    if Judge::find("failing").is_none() {
        return;
    }
    let first = setting("SQLITE_SEED", 1);
    let seeds: Vec<u64> = (first..first + setting("SQLITE_ROUNDS", 6)).collect();
    each(&seeds, |_, &seed| {
        let judge = Judge::find(&format!("failing-{seed}")).unwrap();
        let statements = Maker::new(seed * 15485863).statements(30);
        let mut args = vec!["none"];
        args.extend(statements.iter().map(String::as_str));
        let before = disk(&[], &[], 1 << 20);
        let mut machine = Machine::on(&before);
        assert_eq!(run(&mut machine, &args, "all of it"), Ok(()));
        let states = states(&judge, &before, &machine);
        let ends = ends(&machine);
        let mut rng = Rng(seed);
        let fails: Vec<usize> = (0..40).map(|_| rng.below(machine.log.len())).collect();
        let disks: Vec<Arc<Vec<u8>>> = fails
            .iter()
            .map(|&n| {
                let mut machine = Machine::on(&before);
                machine.fail_after = Some(n);
                let _ = run(&mut machine, &args, "a failing disk");
                let failed = machine
                    .printed()
                    .iter()
                    .any(|line| line.contains("the disk failed"));
                assert!(
                    failed || n < ends[0],
                    "seed {seed}: nothing says that the disk failed after {n}"
                );
                machine.data
            })
            .collect();
        let seen = judge.look(&disks.iter().map(|disk| files(disk)).collect::<Vec<_>>());
        for (n, seen) in fails.iter().zip(seen) {
            let done = ends.iter().filter(|end| *end <= n).count();
            let allowed = &states[done..states.len().min(done + 2)];
            assert!(
                allowed.contains(&seen),
                "seed {seed}, failing after {n}:\n{seen}\nis none of {allowed:#?}"
            );
        }
    });
}

/// Changes to a damaged database are errors or not, but never a trap.
#[test]
fn changes_to_damaged_files() {
    let Some(judge) = Judge::find("damaged-changes") else {
        return;
    };
    let good = judge.make(&format!(
        "PRAGMA page_size = 512;{MANY} CREATE TABLE gone AS SELECT * FROM big; DROP TABLE gone;"
    ));
    let statements = strings(&[
        "INSERT INTO big(k, data) VALUES (1, 'a'), (2, 3), (3, 'cccccccccccccccc')",
        "UPDATE big SET k = k + 1 WHERE id % 7 = 3",
        "DELETE FROM big WHERE id % 3 = 0",
        "INSERT INTO pairs VALUES (1, 2, 3), (4, 5, 6), (7, 8, 9)",
        "UPDATE pairs SET a = a + 1",
        "CREATE INDEX pairs_b ON pairs(b)",
        "DROP TABLE big",
        "CREATE TABLE new(a UNIQUE, b)",
        "INSERT INTO new SELECT a, b FROM pairs",
        "DELETE FROM pairs",
    ]);
    let rounds: Vec<u64> = (1..=setting("SQLITE_ROUNDS", 40)).collect();
    let errors = std::sync::atomic::AtomicUsize::new(0);
    each(&rounds, |_, &round| {
        let bad = damaged(&good, &mut Rng(round * 31));
        let mut args = vec!["none"];
        args.extend(statements.iter().map(String::as_str));
        let mut machine = Machine::on(&disk(&bad, &[], 2 << 20));
        let result = run(&mut machine, &args, &format!("damage {round}"));
        let failed = result.is_err() || machine.printed().iter().any(|line| line.starts_with("error"));
        errors.fetch_add(usize::from(failed), std::sync::atomic::Ordering::Relaxed);
    });
    let errors = errors.into_inner();
    assert!(
        errors > rounds.len() / 2,
        "only {errors} of the damaged databases were noticed"
    );
}

/// Only SQLite can make a trigger, but it goes with its table or view.
#[test]
fn triggers_go_with_what_they_are_of() {
    let Some(judge) = Judge::find("triggers") else {
        return;
    };
    let database = judge.make(
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM t;
         CREATE TRIGGER on_view INSTEAD OF INSERT ON v BEGIN SELECT 1; END;
         CREATE TRIGGER on_table AFTER INSERT ON t BEGIN SELECT 1; END;",
    );
    let names = "SELECT name FROM sqlite_schema";
    judge.same_changes(
        &database,
        &strings(&["DROP VIEW v", names, "DROP TABLE t", names]),
        "triggers",
    );
}
