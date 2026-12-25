//! lib/x509 against the test cases of x509-limbo, the test suite for checking
//! certificates that the C2SP project keeps. They are too large for this
//! repository: get `limbo.json` from github.com/C2SP/x509-limbo, and give its
//! path in `SQUIRE_LIMBO`. Without that, the test is skipped.

use serde_json::Value;
use squire_tls_tests::Checker;

/// What this library does not do: ask whether a certificate was revoked, take a
/// limit for the chain's length, or know this kind of key.
const LEFT_OUT: &[&str] = &["has-crl", "max-chain-depth", "has-mldsa"];

/// Cases whose outcome is another one here, on purpose.
const DIFFERENT: &[&str] = &[
    // Roots are trusted for their name and key, whatever else they say.
    "rfc5280::aki::cross-signed-root-missing-aki",
    "rfc5280::nc::permitted-dns-match-noncritical",
    "rfc5280::ski::root-missing-ski",
    "rfc5280::validity::expired-root",
    "rfc5280::ca-empty-subject",
    "rfc5280::root-missing-basic-constraints",
    "rfc5280::root-non-critical-basic-constraints",
    "webpki::aki::root-with-aki-missing-keyidentifier",
    "webpki::aki::root-with-aki-authoritycertissuer",
    "webpki::aki::root-with-aki-authoritycertserialnumber",
    "webpki::aki::root-with-aki-all-fields",
    "webpki::aki::root-with-aki-ski-mismatch",
    "webpki::eku::root-has-eku",
    "webpki::forbidden-rsa-not-divisible-by-8-in-root",
    // Rules for how to write a certificate, which do not say whom to believe.
    "rfc5280::aki::leaf-missing-aki",
    "rfc5280::aki::intermediate-missing-aki",
    "rfc5280::ski::intermediate-missing-ski",
    "rfc5280::pc::ica-noncritical-pc",
    "rfc5280::san::noncritical-with-empty-subject",
    "rfc5280::serial::too-long",
    "rfc5280::serial::zero",
    "rfc5280::leaf-ku-keycertsign",
    "webpki::eku::ee-anyeku",
    "webpki::eku::ee-critical-eku",
    "webpki::eku::ee-without-eku",
    "webpki::san::public-suffix-multi-label-wildcard-san",
    "webpki::san::san-critical-with-nonempty-subject",
    "webpki::malformed-aia",
    // The common name is not read at all.
    "webpki::cn::ipv4-hex-mismatch",
    "webpki::cn::ipv4-leading-zeros-mismatch",
    "webpki::cn::punycode-not-in-san",
    "webpki::cn::utf8-vs-punycode-mismatch",
    "webpki::cn::not-in-san",
    "webpki::cn::case-mismatch",
    // A constraint may start with a dot, as others allow, and a name that does
    // is for no host.
    "rfc5280::nc::invalid-dnsname-leading-period",
    "rfc5280::nc::nc-permits-invalid-dns-san",
    // Keys that TLS refuses when the server signs with them.
    "webpki::forbidden-p192-leaf",
    "webpki::forbidden-dsa-leaf",
    "webpki::forbidden-weak-rsa-in-leaf",
    "webpki::forbidden-rsa-key-not-divisible-by-8-in-leaf",
    // An authority is no server.
    "pathlen::validation-ignores-pathlen-in-leaf",
    "rfc5280::ca-as-leaf",
    // There is no IPv6.
    "rfc5280::nc::permitted-ipv6-match",
];

/// When a case says no time.
const NOW: i64 = 1_800_000_000;

fn der(pem: &str) -> Vec<u8> {
    let letters = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let body = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect::<String>();
    let mut out = Vec::new();
    for four in body.trim_end_matches('=').as_bytes().chunks(4) {
        let mut bits = 0u32;
        for byte in four {
            bits = bits << 6 | letters.iter().position(|letter| letter == byte).unwrap() as u32;
        }
        bits <<= 6 * (4 - four.len());
        out.extend(&bits.to_be_bytes()[1..four.len()]);
    }
    out
}

/// The certificates in a list of a case.
fn ders(list: &Value) -> Vec<Vec<u8>> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|pem| der(pem.as_str().unwrap()))
        .collect()
}

/// Seconds since 1970 of `2024-01-31T12:00:00Z`, or with an offset of zero.
fn seconds(time: &str) -> i64 {
    let part = |from: usize, to: usize| time[from..to].parse::<i64>().unwrap();
    let (year, month, day) = (part(0, 4), part(5, 7), part(8, 10));
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day - 719_469;
    days * 86400 + part(11, 13) * 3600 + part(14, 16) * 60 + part(17, 19)
}

#[test]
fn the_cases_of_x509_limbo() {
    let Ok(path) = std::env::var("SQUIRE_LIMBO") else {
        eprintln!("skipped: SQUIRE_LIMBO is not set");
        return;
    };
    let limbo: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut checker = Checker::start();
    let (mut count, mut wrong) = (0, Vec::new());
    for case in limbo["testcases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let name = &case["expected_peer_name"];
        let features = case["features"].as_array().unwrap();
        let is_left_out = features
            .iter()
            .any(|one| LEFT_OUT.contains(&one.as_str().unwrap()));
        if case["validation_kind"] != "SERVER" || name.is_null() || is_left_out {
            continue;
        }
        count += 1;
        let now = case["validation_time"].as_str().map_or(NOW, seconds);
        let mut sent = vec![der(case["peer_certificate"].as_str().unwrap())];
        sent.extend(ders(&case["untrusted_intermediates"]));
        let host = name["value"].as_str().unwrap();
        let outcome = checker.check(host, now, &ders(&case["trusted_certs"]), &sent);
        let is_wanted = (outcome == "good") == (case["expected_result"] == "SUCCESS");
        let is_different = DIFFERENT.contains(&id);
        if is_wanted == is_different {
            wrong.push(format!("{id}: {outcome}"));
        }
    }
    assert!(count > 9000, "{count} cases");
    assert!(
        wrong.is_empty(),
        "{} of {count}:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
