//! `text.rs` against Rust's own formatting and parsing, on many values:
//! both engines print and parse floats with it, so it must agree with
//! Rust's `{}`, `{:e}` and `str::parse` exactly.
//!
//! `SQUIRE_TEXT_CASES=N` runs N random cases per test (default 20,000;
//! a release build checks millions in seconds).

use crate::text;

fn cases() -> usize {
    std::env::var("SQUIRE_TEXT_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(20_000)
}

/// xorshift64*: deterministic random numbers.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// A float of every kind: any bits, whole numbers, short decimals,
    /// powers of two and ten, and the edges.
    fn float(&mut self) -> f64 {
        let x = match self.below(8) {
            0..=2 => f64::from_bits(self.next()),
            3 => self.below(1 << 54) as f64,
            4 => self.below(100_000) as f64 / 10f64.powi(self.below(12) as i32),
            5 => 2f64.powi(self.below(2098) as i32 - 1074),
            6 => format!("1e{}", self.below(630) as i32 - 323).parse().unwrap(),
            _ => {
                let edges = [
                    0.0,
                    f64::MIN_POSITIVE,
                    f64::MAX,
                    f64::EPSILON,
                    5e-324,
                    1e-6,
                    1e16,
                    0.1,
                    0.3,
                    1.0 / 3.0,
                ];
                let x = edges[self.below(edges.len() as u64) as usize];
                // It, or a neighbor.
                f64::from_bits(
                    (x.to_bits() as i64 + self.below(5) as i64 - 2).clamp(0, f64::MAX.to_bits() as i64)
                        as u64,
                )
            }
        };
        if self.below(2) == 0 { -x } else { x }
    }
}

fn written(cap: usize, write: impl FnOnce(&mut text::Out)) -> String {
    let mut buf = vec![0u8; cap];
    let mut out = text::Out::new(&mut buf);
    write(&mut out);
    let len = out.len;
    assert!(len < cap, "the buffer was full");
    buf.truncate(len);
    String::from_utf8(buf).unwrap()
}

/// How Squire showed a float with `core::fmt`, before `text.rs`.
fn float_with_core(x: f64) -> String {
    if !x.is_finite() {
        return format!("{x}");
    }
    let magnitude = x.abs();
    if magnitude != 0.0 && !(1e-6..1e16).contains(&magnitude) {
        format!("{x:e}")
    } else if x.fract() == 0.0 {
        format!("{x:.1}")
    } else {
        format!("{x}")
    }
}

fn same_float(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.to_bits() == b.to_bits()
                || (a.is_nan() && b.is_nan() && a.is_sign_negative() == b.is_sign_negative())
        }
        (None, None) => true,
        _ => false,
    }
}

fn check_parse(s: &str) {
    let ours = text::parse_float(s.as_bytes());
    let rust = s.trim().parse::<f64>().ok();
    assert!(same_float(ours, rust), "{s:?}: {ours:?}, Rust {rust:?}");
}

#[test]
fn floats_print_as_rust_prints_them() {
    let mut rng = Rng(0x5eed);
    for _ in 0..cases() {
        let x = rng.float();
        assert_eq!(
            written(330, |out| text::float_plain(x, out)),
            format!("{x}"),
            "{:#x}",
            x.to_bits()
        );
        assert_eq!(
            written(32, |out| text::float(x, out)),
            float_with_core(x),
            "{:#x}",
            x.to_bits()
        );
        // `{:e}` for every magnitude.
        if x.is_finite() && x != 0.0 {
            let e = format!("{x:e}");
            let scaled = if x.abs() < 1e16 { x * 1e30 } else { x };
            if scaled.is_finite() && scaled.abs() >= 1e16 {
                assert_eq!(
                    written(32, |out| text::float(scaled, out)),
                    format!("{scaled:e}"),
                    "{e}"
                );
            }
        }
    }
    for x in [
        f64::NAN,
        -f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        f64::MAX,
        -f64::MAX,
        5e-324,
    ] {
        assert_eq!(written(330, |out| text::float_plain(x, out)), format!("{x}"));
        assert_eq!(written(32, |out| text::float(x, out)), float_with_core(x));
    }
}

#[test]
fn floats_read_back_as_rust_reads_them() {
    let mut rng = Rng(0xf10a7);
    for _ in 0..cases() {
        let x = rng.float();
        check_parse(&format!("{x}"));
        check_parse(&format!("{x:e}"));
        check_parse(&format!("{x:E}"));
        check_parse(&format!("{x:.*}", rng.below(30) as usize));
        check_parse(&format!("{x:.*e}", rng.below(30) as usize));
        // Random digits, point and exponent.
        let digits: String = (0..1 + rng.below(40))
            .map(|_| char::from(b'0' + rng.below(10) as u8))
            .collect();
        let at = rng.below(digits.len() as u64 + 1) as usize;
        let (whole, frac) = digits.split_at(at);
        let exp = rng.below(700) as i64 - 350;
        check_parse(&format!("{whole}.{frac}e{exp}"));
        check_parse(&format!("{digits}e{exp}"));
        check_parse(&format!(" {whole}.{frac}\n"));
    }
}

/// Exact decimal text of a finite, non-negative float.
fn exact(x: f64) -> String {
    format!("{x:.1100}")
}

/// `a + b`, both exact decimals with the same number of fraction digits.
fn add_decimal(a: &str, b: &str) -> String {
    let (ai, af) = a.split_once('.').unwrap();
    let (bi, bf) = b.split_once('.').unwrap();
    assert_eq!(af.len(), bf.len());
    let width = ai.len().max(bi.len());
    let a: Vec<u8> = format!("{ai:0>width$}{af}").into_bytes();
    let b: Vec<u8> = format!("{bi:0>width$}{bf}").into_bytes();
    let mut out = vec![0u8; a.len()];
    let mut carry = 0;
    for i in (0..a.len()).rev() {
        let d = (a[i] - b'0') + (b[i] - b'0') + carry;
        out[i] = b'0' + d % 10;
        carry = d / 10;
    }
    let mut s = String::from_utf8(out).unwrap();
    s.insert(width, '.');
    if carry > 0 {
        s.insert(0, '1');
    }
    s
}

/// Half of an exact decimal.
fn halve_decimal(a: &str) -> String {
    let mut out = String::new();
    let mut rem = 0;
    for c in format!("{a}0").chars() {
        if c == '.' {
            out.push('.');
            continue;
        }
        let d = rem * 10 + (c as u8 - b'0');
        out.push(char::from(b'0' + d / 2));
        rem = d % 2;
    }
    out
}

#[test]
fn halfway_floats_round_as_rust_rounds_them() {
    let mut rng = Rng(0x4a1f);
    for _ in 0..cases() / 50 {
        let x = rng.float().abs();
        if !x.is_finite() || x == f64::MAX {
            continue;
        }
        let next = f64::from_bits(x.to_bits() + 1);
        let ulp = exact(next - x);
        let mid = add_decimal(&format!("{}0", exact(x)), &halve_decimal(&ulp));
        let mid = mid.trim_end_matches('0');
        check_parse(mid);
        check_parse(&format!("{mid}1"));
        check_parse(&format!(
            "{mid}00000000000000000000000000000000000000000000000000001"
        ));
        // Just below: the last digit one less (it ends in 5).
        let below = format!("{}4999", &mid[..mid.len() - 1]);
        check_parse(&below);
    }
}

#[test]
fn float_text_is_rust_syntax() {
    for s in [
        "",
        " ",
        "+",
        "-",
        ".",
        "e5",
        "1e",
        "1e+",
        "1e-",
        "1.e5",
        ".5",
        "5.",
        "-.5",
        "+.5e-3",
        "1_000",
        "0x10",
        "1.2.3",
        "1e5.5",
        "inf",
        "-inf",
        "+inf",
        "INF",
        "Infinity",
        "-infinity",
        "infinit",
        "nan",
        "NaN",
        "-nan",
        "+NAN",
        "nana",
        "1e400",
        "-1e400",
        "1e-400",
        "1e99999999999999999999999",
        "1e-99999999999999999999",
        "0e99999999999",
        "00000.0000",
        "2.2250738585072011e-308",
        "2.2250738585072012e-308",
        "4.9406564584124654e-324",
        "2.4703282292062327e-324",
        "2.4703282292062328e-324",
        "1.7976931348623157e308",
        "1.7976931348623158e308",
        "1.7976931348623159e308",
        "9007199254740993",
        "\u{a0}1.5\u{3000}",
        "\t-2\n",
        "1 2",
        "١",
        "1e+0005",
    ] {
        check_parse(s);
    }
    let long = format!("0.{}1", "0".repeat(2000));
    check_parse(&long);
    let long = format!("{}e-1000", "9".repeat(1500));
    check_parse(&long);
}

#[test]
fn ints_parse_as_rust_parses_them() {
    for s in [
        "",
        "+",
        "-",
        "0",
        "-0",
        "+7",
        "--1",
        "1 2",
        " 42 ",
        "9223372036854775807",
        "9223372036854775808",
        "-9223372036854775808",
        "-9223372036854775809",
        "00012",
        "1e3",
        "1.0",
        "\u{2003}5\u{2003}",
        "٣",
    ] {
        assert_eq!(
            text::parse_int(s.as_bytes()),
            s.trim().parse::<i64>().ok(),
            "{s:?}"
        );
    }
    let mut rng = Rng(7);
    for _ in 0..cases() {
        let n = rng.next() as i64 >> rng.below(64);
        assert_eq!(written(21, |out| text::int(n, out)), n.to_string());
        assert_eq!(
            written(21, |out| text::uint(n as u64, out)),
            (n as u64).to_string()
        );
        assert_eq!(text::parse_int(n.to_string().as_bytes()), Some(n));
        let digits = rng.below(18) as usize;
        assert_eq!(
            written(20, |out| text::hex(n as u64, digits, out)),
            format!("{:0digits$x}", n as u64)
        );
    }
}

#[test]
fn trim_is_rusts() {
    for s in [
        "",
        " ",
        "a",
        " a ",
        "\u{85}x\u{a0}",
        "\u{2000}\u{200a}é\u{2028}\u{3000}",
        "\u{200b}x",
        "\u{1680}\u{205f}",
        "\u{202f}ö",
        "\t\n\r\x0b\x0c",
        "x\u{feff}",
    ] {
        assert_eq!(text::trim(s.as_bytes()), s.trim().as_bytes(), "{s:?}");
    }
    // Every character, alone and around a letter.
    for c in (0..0x11_0000).filter_map(char::from_u32) {
        let s = format!("{c}a{c}");
        assert_eq!(text::trim(s.as_bytes()), s.trim().as_bytes(), "{c:?}");
    }
}

#[test]
fn strings_quote_as_squire_literals() {
    let quote = |s: &str| written(6 * s.len() + 3, |out| text::quote(s.as_bytes(), out));
    assert_eq!(quote(""), r#""""#);
    assert_eq!(quote("hi 'there'"), r#""hi 'there'""#);
    assert_eq!(quote("a\"b\\c\n\t\r\0"), r#""a\"b\\c\n\t\r\0""#);
    assert_eq!(quote("\x07\x1b[31m\x7f"), r#""\u{7}\u{1b}[31m\u{7f}""#);
    assert_eq!(quote("é ü 日本 🦀 e\u{301}"), "\"é ü 日本 🦀 e\u{301}\"");
    assert_eq!(
        quote("\u{85}\u{200b}\u{202e}\u{2066}\u{feff}"),
        r#""\u{85}\u{200b}\u{202e}\u{2066}\u{feff}""#
    );
    // The most it writes: six bytes for each byte in.
    assert_eq!(quote("\x1e\x1f").len(), 6 * 2 + 2);
}

#[test]
fn chars_quote_as_squire_literals() {
    let quote = |c: char| written(17, |out| text::quote_char(u32::from(c), out));
    assert_eq!(quote('a'), "'a'");
    assert_eq!(quote('\''), r"'\''");
    assert_eq!(quote('"'), "'\"'");
    assert_eq!(quote('\\'), r"'\\'");
    assert_eq!(quote('\n'), r"'\n'");
    assert_eq!(quote('\0'), r"'\0'");
    assert_eq!(quote('\x1b'), r"'\u{1b}'");
    assert_eq!(quote('\u{200b}'), r"'\u{200b}'");
    // Every printable character as itself, in its UTF-8.
    for c in (0..0x11_0000).filter_map(char::from_u32) {
        let shown = quote(c);
        if !matches!(c, '\'' | '\\') && !shown.contains("\\") {
            assert_eq!(shown, format!("'{c}'"));
        }
    }
}
