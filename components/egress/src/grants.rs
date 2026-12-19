//! Grants: the hosts a client may reach, by name, as init's graph lists
//! them.
//!
//! These are permission to reach a host at all. Whether a tainted client's
//! data may go there too is the user's grants' business, which the kernel
//! keeps (the taint and grants milestone, `squire:taint/release`): egress
//! asks it after these say yes, and before anything leaves.

use std::net::Ipv4Addr;

/// The hosts a client may reach.
#[derive(Debug, Default)]
pub struct Grants(Vec<Grant>);

/// Permission to reach a host, or a domain's hosts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub pattern: Pattern,
}

/// What a grant names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    /// One host, by name: `example.com`.
    Name(String),
    /// Every host under a domain, not the domain itself: `*.example.com`.
    Subdomains(String),
    /// One host, by IPv4 address.
    Address(Ipv4Addr),
}

/// A host as a client names it, checked and in lower case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    Name(String),
    Address(Ipv4Addr),
}

impl Host {
    /// `host` checked: an IPv4 address, or a DNS name of letters, digits
    /// and hyphens (RFC 1123), in lower case, with no trailing dot.
    pub fn parse(host: &str) -> Result<Host, String> {
        if let Ok(address) = host.parse::<Ipv4Addr>() {
            return Ok(Host::Address(address));
        }
        let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        let label_ok = |label: &str| {
            !label.is_empty()
                && label.len() <= 63
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        };
        if name.len() > 253 || !name.split('.').all(label_ok) {
            return Err(format!("{host:?} is not a host name"));
        }
        // All digits and dots, but not an address: 1.2.3 or 999.1.1.1.
        if name.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Err(format!("{host:?} is not a host name"));
        }
        Ok(Host::Name(name))
    }
}

impl std::fmt::Display for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Host::Name(name) => f.write_str(name),
            Host::Address(address) => write!(f, "{address}"),
        }
    }
}

impl Pattern {
    /// A pattern as the graph writes it: a host, or `*.` and a domain.
    pub fn parse(pattern: &str) -> Result<Pattern, String> {
        if let Some(domain) = pattern.strip_prefix("*.") {
            return match Host::parse(domain)? {
                Host::Name(domain) => Ok(Pattern::Subdomains(domain)),
                Host::Address(_) => Err(format!("{pattern:?}: an address has no subdomains")),
            };
        }
        Ok(match Host::parse(pattern)? {
            Host::Name(name) => Pattern::Name(name),
            Host::Address(address) => Pattern::Address(address),
        })
    }

    fn matches(&self, host: &Host) -> bool {
        match (self, host) {
            (Pattern::Name(pattern), Host::Name(name)) => pattern == name,
            (Pattern::Subdomains(domain), Host::Name(name)) => name
                .strip_suffix(domain.as_str())
                .is_some_and(|rest| rest.len() > 1 && rest.ends_with('.')),
            (Pattern::Address(pattern), Host::Address(address)) => pattern == address,
            _ => false,
        }
    }
}

impl Grants {
    pub fn add(&mut self, pattern: Pattern) {
        self.0.push(Grant { pattern });
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The grant that lets a client reach `host`, if there is one.
    pub fn check(&self, host: &Host) -> Result<&Grant, String> {
        self.0
            .iter()
            .find(|grant| grant.pattern.matches(host))
            .ok_or_else(|| format!("{host} is not granted"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grants(patterns: &[&str]) -> Grants {
        let mut grants = Grants::default();
        for pattern in patterns {
            grants.add(Pattern::parse(pattern).unwrap());
        }
        grants
    }

    fn allowed(grants: &Grants, host: &str) -> bool {
        grants.check(&Host::parse(host).unwrap()).is_ok()
    }

    #[test]
    fn names_match_exactly_whatever_their_case() {
        let grants = grants(&["example.com"]);
        assert!(allowed(&grants, "example.com"));
        assert!(allowed(&grants, "EXAMPLE.com."));
        assert!(!allowed(&grants, "www.example.com"));
        assert!(!allowed(&grants, "example.com.evil.net"));
        assert!(!allowed(&grants, "notexample.com"));
    }

    #[test]
    fn wildcards_match_subdomains_only() {
        let grants = grants(&["*.example.com"]);
        assert!(allowed(&grants, "www.example.com"));
        assert!(allowed(&grants, "a.b.example.com"));
        assert!(!allowed(&grants, "example.com"));
        assert!(!allowed(&grants, "badexample.com"));
        assert!(!allowed(&grants, "example.com.evil.net"));
    }

    #[test]
    fn addresses_match_addresses_only() {
        let grants = grants(&["10.0.2.2"]);
        assert!(allowed(&grants, "10.0.2.2"));
        assert!(!allowed(&grants, "10.0.2.3"));
        assert!(Pattern::parse("*.10.0.2.2").is_err());
    }

    #[test]
    fn bad_names_are_refused() {
        for host in [
            "",
            "a..b",
            "-a.com",
            "a-.com",
            "a_b.com",
            "a b",
            "1.2.3",
            "999.1.1.1",
            "*.com",
        ] {
            assert!(Host::parse(host).is_err(), "{host:?}");
        }
        assert!(Host::parse(&format!("{}.com", "a".repeat(64))).is_err());
    }

    #[test]
    fn no_grants_reach_nothing_and_say_so() {
        let grants = Grants::default();
        let host = Host::parse("example.com").unwrap();
        assert_eq!(grants.check(&host).unwrap_err(), "example.com is not granted");
    }
}
