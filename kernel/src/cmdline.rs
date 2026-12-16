//! Kernel command line parsing.
//!
//! QEMU passes `-append "..."` to the kernel through the device tree's
//! `/chosen/bootargs`. Kernel options are whitespace separated `key=value`
//! pairs or bare `flag`s. As on Linux, a lone `--` ends them: the words after
//! it are arguments for the programs the kernel starts.

/// The kernel's own options: the words before a lone `--`.
fn options(cmdline: &str) -> impl Iterator<Item = &str> {
    cmdline.split_ascii_whitespace().take_while(|&word| word != "--")
}

/// The arguments for programs: the words after the first lone `--`.
pub fn program_args(cmdline: &str) -> impl Iterator<Item = &str> {
    cmdline
        .split_ascii_whitespace()
        .skip_while(|&word| word != "--")
        .skip(1)
}

/// Look up `key` in the kernel options of `cmdline`. Returns `Some("")` for
/// a bare flag and `Some(value)` for `key=value`. The last occurrence wins.
pub fn get<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    options(cmdline)
        .filter_map(|arg| match arg.split_once('=') {
            Some((k, v)) if k == key => Some(v),
            None if arg == key => Some(""),
            _ => None,
        })
        .last()
}

#[cfg(test)]
mod tests {
    use super::{get, program_args};
    use std::vec::Vec;

    fn args(cmdline: &str) -> Vec<&str> {
        program_args(cmdline).collect()
    }

    #[test]
    fn finds_key_value_pairs() {
        assert_eq!(get("a=1 b=2", "a"), Some("1"));
        assert_eq!(get("a=1 b=2", "b"), Some("2"));
    }

    #[test]
    fn finds_bare_flags() {
        assert_eq!(get("quiet a=1", "quiet"), Some(""));
    }

    #[test]
    fn missing_keys_are_none() {
        assert_eq!(get("", "a"), None);
        assert_eq!(get("ab=1 a_b=2", "a"), None);
    }

    #[test]
    fn last_occurrence_wins() {
        assert_eq!(get("a=1 a=2", "a"), Some("2"));
    }

    #[test]
    fn tolerates_extra_whitespace() {
        assert_eq!(get("  a=1\t\nb=2  ", "b"), Some("2"));
    }

    #[test]
    fn values_may_contain_equals() {
        assert_eq!(get("k=a=b", "k"), Some("a=b"));
    }

    #[test]
    fn options_end_at_a_lone_double_dash() {
        assert_eq!(get("a=1 -- a=2", "a"), Some("1"));
        assert_eq!(get("-- quiet", "quiet"), None);
        assert_eq!(get("--quiet", "--quiet"), Some(""));
    }

    #[test]
    fn program_args_follow_the_first_double_dash() {
        assert_eq!(args("a=1 -- Squire"), ["Squire"]);
        assert_eq!(args("--  one\ttwo  -- three"), ["one", "two", "--", "three"]);
        assert_eq!(args("a=1 --"), [] as [&str; 0]);
    }

    #[test]
    fn no_double_dash_means_no_program_args() {
        assert_eq!(args(""), [] as [&str; 0]);
        assert_eq!(args("a=1 --b"), [] as [&str; 0]);
    }
}
