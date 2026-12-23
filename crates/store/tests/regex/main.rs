//! `lib/regex`, the regular expressions written in Squire, next to Rust's
//! `regex` crate: each pattern has to find the same places, with the same
//! groups.
//!
//! `program`, a Squire app compiled here, uses the library.

#[path = "../common/machine.rs"]
mod machine;

use machine::{Rng, read};
use std::sync::Arc;

/// The app that uses the library.
const PROGRAM: &str = "tests/regex/program";

/// How the crate writes what `pattern` means: ours has only ASCII's digits,
/// spaces and words, where the crate's own are all of Unicode's.
fn for_crate(pattern: &str) -> String {
    let mut out = String::new();
    let mut in_class = false;
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            in_class = c == '[' || in_class && c != ']';
            out.push(c);
            continue;
        }
        let Some(kind) = chars.next() else {
            out.push(c);
            break;
        };
        let name = match kind {
            'd' => "[:digit:]",
            'D' => "[:^digit:]",
            's' => "[:space:]",
            'S' => "[:^space:]",
            'w' => "[:word:]",
            'W' => "[:^word:]",
            'b' | 'B' => {
                out.push_str(&format!("(?-u:\\{kind})"));
                continue;
            }
            _ => {
                out.extend([c, kind]);
                continue;
            }
        };
        out.push_str(&if in_class {
            name.to_string()
        } else {
            format!("[{name}]")
        });
    }
    out
}

/// What the crate finds, written as the program does, or `None` if it does
/// not take the pattern.
fn expected(pattern: &str, text: &str) -> Option<Vec<String>> {
    let regex = regex::Regex::new(&for_crate(pattern)).ok()?;
    let line = |found: regex::Captures| {
        let place =
            |group: Option<regex::Match>| group.map_or("-".into(), |g| format!("{}..{}", g.start(), g.end()));
        format!("found {}", found.iter().map(place).collect::<Vec<_>>().join(" "))
    };
    Some(regex.captures_iter(text).map(line).collect())
}

/// Compare what is found for each pattern and text. The library may refuse
/// some patterns that the crate takes, if `may_refuse`. Gives how many it
/// did not.
fn compare(cases: &[(String, String)], may_refuse: bool) -> usize {
    let args: Vec<&str> = cases.iter().flat_map(|(p, t)| [p.as_str(), t.as_str()]).collect();
    let (lines, result) = read(&Arc::default(), &args, "the patterns");
    assert_eq!(result, Ok(()));
    let mut answers = lines.split(|line| line == "pattern").skip(1);
    let mut taken = 0;
    for (pattern, text) in cases {
        let got = answers.next().expect("an answer for each");
        if may_refuse && got.first().is_some_and(|line| line.starts_with("error")) {
            continue;
        }
        taken += 1;
        // The crate does not count a last group that `{0}` leaves out.
        let trimmed = |line: &String| line.trim_end_matches(" -").to_string();
        let got: Vec<_> = got.iter().map(trimmed).collect();
        let expected = expected(pattern, text).map(|lines| lines.iter().map(trimmed).collect());
        assert_eq!(Some(got), expected, "{pattern:?} in {text:?}");
    }
    assert!(answers.next().is_none(), "an answer too many");
    taken
}

fn pick<'a>(rng: &mut Rng, from: &[&'a str]) -> &'a str {
    from[rng.below(from.len())]
}

fn text(rng: &mut Rng) -> String {
    let parts = [
        "a", "a", "b", "b", "ab", "A", "B", "1", "_", "-", " ", "\n", "é", "日", "😀",
    ];
    // Some are long, with parts that are all alike: those are skipped 16 bytes
    // at a time.
    let mut text = String::new();
    for _ in 0..rng.below(16) {
        let times = if rng.below(8) == 0 { rng.below(40) } else { 1 };
        text.push_str(&pick(rng, &parts).repeat(times));
    }
    text
}

/// A pattern with up to `depth` levels.
fn pattern(rng: &mut Rng, depth: usize) -> String {
    if depth == 0 {
        // The empty one is first.
        let parts = r" a a b b ab é 日 . [ab] [^a] [a-c1é] [^b日] \d \w \W \s \S [\d_-] [^\w\n] [[:upper:]] [[:^lower:]]";
        let others = r" ^ $ \b \B \A \z (?i)a (?m) (?s). [^\x00-\u{ff}]";
        let all: Vec<_> = parts.split(' ').chain(others.split(' ')).collect();
        return pick(rng, &all).to_string();
    }
    match rng.below(8) {
        0 | 1 => pattern(rng, 0),
        2 | 3 => (0..2 + rng.below(3)).map(|_| pattern(rng, depth - 1)).collect(),
        4 => {
            let ways: Vec<_> = (0..2 + rng.below(2)).map(|_| pattern(rng, depth - 1)).collect();
            format!("(?:{})", ways.join("|"))
        }
        5 => format!(
            "{}{})",
            pick(rng, &["(", "(", "(?i:", "(?m:", "(?-i:", "(?s-m:"]),
            pattern(rng, depth - 1)
        ),
        _ => {
            let open = pick(rng, &["(", "(?:"]);
            let times = pick(
                rng,
                &[
                    "*", "+", "?", "*", "+", "?", "{2}", "{0,2}", "{1,}", "{1,3}", "{0}",
                ],
            );
            format!(
                "{open}{}){times}{}",
                pattern(rng, depth - 1),
                pick(rng, &["", "", "?"])
            )
        }
    }
}

/// Run `make`'s cases on several threads.
fn in_parallel(make: impl Fn(&mut Rng) -> (String, String) + Sync, may_refuse: bool) -> usize {
    let make = &make;
    std::thread::scope(|scope| {
        let threads: Vec<_> = (1..=4)
            .map(|seed| {
                scope.spawn(move || {
                    let mut rng = Rng(seed * 0x9e37_79b9);
                    let mut round = || {
                        let cases: Vec<_> = (0..500).map(|_| make(&mut rng)).collect();
                        compare(&cases, may_refuse)
                    };
                    (0..ROUNDS).map(|_| round()).sum::<usize>()
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    })
}

/// How many times each thread runs the program, with 500 patterns. For a
/// longer test, raise it.
const ROUNDS: usize = 8;

#[test]
fn random_patterns_find_what_they_do_in_rust() {
    in_parallel(|rng| (pattern(rng, 3), text(rng)), false);
}

/// Patterns that are mostly wrong: they give an error, or are what the crate
/// takes them for.
#[test]
fn whatever_is_taken_means_the_same_in_rust() {
    let parts = r"a b ( ) ( ) [ ] | * + ? { } {2} , 1 - ^ $ . \ : (? i (?<a> < = & ~ [: [:digit:] é / # ! [+- x41 d w b z";
    let parts: Vec<_> = parts.split(' ').chain([" "]).collect();
    let taken = in_parallel(
        |rng| {
            let pattern = (0..1 + rng.below(8)).map(|_| pick(rng, &parts)).collect();
            (pattern, text(rng))
        },
        true,
    );
    assert!(taken > 1000, "only {taken} were patterns");
}

#[test]
fn patterns_by_hand() {
    let long = "aaaaaaaaab".repeat(200);
    let log =
        "2026-12-23 17:01:18 WARN disk-0: retry 3 of 5\n2026-12-23 17:01:19 INFO net: up, 10.0.2.15/24\n"
            .repeat(20);
    let mut cases = Vec::new();
    for (patterns, text) in [
        (
            &[
                r"(?m)^(?<date>\S+) (\d\d):(\d\d):(\d\d) (WARN|INFO) ([\w-]+): (.*)$",
                r"\b\d{1,3}(?:\.\d{1,3}){3}(?:/(\d+))?\b",
                r"(?i)warn|info",
                r"(\w+)-(\w+)-(\w+)",
                r"[^\n]*retry[^\n]*",
                r"(?s)WARN.*INFO",
                r"(?s)WARN.*?INFO",
                r"(?:(\d+)|([a-z]+))[ .]",
            ][..],
            &log,
        ),
        (
            &[
                "(a*)*b",
                "(a|aa)+?b",
                "(?:a?){9}a{9}",
                "((a{0,5}){0,5})*",
                "b(a*)$",
            ][..],
            &long,
        ),
        // Empty texts, over and over.
        (
            &[
                "",
                "(|a)*",
                "(|a)+",
                "(a|)*?b",
                "(?:(a)|b)*",
                "(a??)*",
                "(()|.)+",
                "(^|b)*",
                "x*",
                r"(\b|a)+",
            ][..],
            &"abba\né a".into(),
        ),
    ] {
        cases.extend(patterns.iter().map(|p| (p.to_string(), text.clone())));
    }
    compare(&cases, false);
}

/// Almost every byte leads to a new state here, each with a thousand steps or
/// more, and the program has only as much memory as an app.
#[test]
fn many_large_states_fit_in_memory() {
    let mut rng = Rng(1);
    let mut text: String = (0..8000).map(|_| pick(&mut rng, &["a", "b"])).collect();
    text.push('c');
    compare(&[("[ab]*a[ab]{3000}c".into(), text)], false);
}
