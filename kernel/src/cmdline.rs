//! Kernel command line parsing.
//!
//! QEMU passes `-append "..."` to the kernel through the device tree's
//! `/chosen/bootargs`. Options are whitespace separated `key=value` pairs or
//! bare `flag`s.

/// Look up `key` in `cmdline`. Returns `Some("")` for a bare flag and
/// `Some(value)` for `key=value`. The last occurrence wins.
pub fn get<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline
        .split_ascii_whitespace()
        .filter_map(|arg| match arg.split_once('=') {
            Some((k, v)) if k == key => Some(v),
            None if arg == key => Some(""),
            _ => None,
        })
        .next_back()
}

#[cfg(test)]
mod tests {
    use super::get;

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
}
