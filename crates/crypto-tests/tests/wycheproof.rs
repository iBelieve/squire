//! lib/crypto on the test vectors of Wycheproof (github.com/C2SP/wycheproof,
//! under the Apache License 2.0), which try what ciphers and curves often get
//! wrong. `../vectors` has those for the sizes of keys, nonces and tags that
//! the library takes, a line each: its number there, whether it is `valid`, and
//! its fields.

use squire_crypto_tests::Program;

/// Run all cases in `text`. `is_right` says whether the program may print
/// `answer` for one with this verdict and these fields.
fn check(name: &str, text: &str, is_right: impl Fn(&str, &[&str], &str) -> bool) {
    let cases: Vec<Vec<&str>> = text.lines().map(|line| line.splitn(3, ' ').collect()).collect();
    assert!(cases.len() > 50);
    let args: Vec<&str> = [name]
        .into_iter()
        .chain(cases.iter().map(|case| case[2]))
        .collect();
    let answers = Program::start().run(&args);
    assert_eq!(answers.len(), cases.len());
    let is_wrong = |(case, answer): &(&Vec<&str>, &String)| {
        let fields: Vec<&str> = case[2].split(' ').collect();
        !is_right(case[1], &fields, answer)
    };
    let wrong: Vec<String> = (cases.iter().zip(&answers))
        .filter(is_wrong)
        .map(|(case, answer)| format!("{}: {answer}", case.join(" ")))
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {}:\n{}",
        wrong.len(),
        cases.len(),
        wrong.join("\n")
    );
}

/// The fields are the key, the nonce, the extra data, the data and the sealed
/// message. An invalid one does not say what sealing the data gives.
fn cipher(verdict: &str, fields: &[&str], answer: &str) -> bool {
    match verdict {
        "valid" => answer == format!("{} {}", fields[4], fields[3]),
        _ => answer.ends_with(" none"),
    }
}

#[test]
fn chacha20_poly1305() {
    let vectors = include_str!("../vectors/chacha20-poly1305.txt");
    check("chacha20-poly1305", vectors, cipher);
}

#[test]
fn aes_gcm() {
    check("aes-gcm", include_str!("../vectors/aes-gcm.txt"), cipher);
}

/// The fields are the private key, the public one, and what they share. The
/// `acceptable` ones have strange public keys: those that share zeros with
/// everybody are refused, as TLS wants.
#[test]
fn x25519() {
    let vectors = include_str!("../vectors/x25519.txt");
    check("x25519", vectors, |_, fields, answer| {
        let is_zero = fields[2].bytes().all(|digit| digit == b'0');
        answer == if is_zero { "none" } else { fields[2] }
    });
}

/// The only `acceptable` one has a compressed public key.
#[test]
fn p256() {
    let vectors = include_str!("../vectors/p256.txt");
    check("p256", vectors, |verdict, fields, answer| {
        answer == if verdict == "valid" { fields[2] } else { "none" }
    });
}

/// The fields are the public key, the message and the signature. The
/// `acceptable` ones have keys that nobody makes who follows the standard, which
/// says nothing of them.
#[test]
fn ed25519() {
    let vectors = include_str!("../vectors/ed25519.txt");
    check("ed25519", vectors, |verdict, _, answer| {
        verdict == "acceptable" || answer == (verdict == "valid").to_string()
    });
}

/// The fields are the random bytes, the public key, the encrypted secret and the
/// secret. The file has a fifth of the valid ones: each is 5 KB.
#[test]
fn mlkem768() {
    let vectors = include_str!("../vectors/mlkem768.txt");
    check("mlkem768", vectors, |verdict, fields, answer| match verdict {
        "valid" => answer == format!("{} {}", fields[2], fields[3]),
        _ => answer == "none",
    });
}

/// The fields are the key, the data and the start of the hash.
#[test]
fn hmac() {
    let is_right =
        |verdict: &str, fields: &[&str], answer: &str| answer.starts_with(fields[2]) == (verdict == "valid");
    check(
        "hmac-sha256",
        include_str!("../vectors/hmac-sha256.txt"),
        is_right,
    );
    check(
        "hmac-sha384",
        include_str!("../vectors/hmac-sha384.txt"),
        is_right,
    );
}

/// The fields are the secret, the salt, what it is for, and what is made.
#[test]
fn hkdf() {
    let is_right = |_: &str, fields: &[&str], answer: &str| answer == fields[3];
    check(
        "hkdf-sha256",
        include_str!("../vectors/hkdf-sha256.txt"),
        is_right,
    );
    check(
        "hkdf-sha384",
        include_str!("../vectors/hkdf-sha384.txt"),
        is_right,
    );
}

/// `cargo test --release -p squire-crypto-tests -- --ignored --nocapture`
#[test]
#[ignore = "prints how long they take"]
fn speed() {
    for (name, what) in [
        ("chacha20-poly1305", "ms for 1 MiB in 64 messages"),
        ("aes-gcm", "ms for 1 MiB in 64 messages"),
        ("x25519", "ms for 64 public keys and shared secrets"),
        ("p256", "ms for 64 public keys and shared secrets"),
        ("mlkem768", "ms for 64 shared secrets"),
        ("ed25519", "ms for 64 public keys, signatures and checks"),
    ] {
        let mut program = Program::start();
        let mut time = || {
            let start = std::time::Instant::now();
            program.run(&["speed", name, "64"]);
            start.elapsed().as_secs_f64() * 1e3
        };
        let best = (0..10).map(|_| time()).fold(f64::INFINITY, f64::min);
        println!("{name}: {best:.2} {what}");
    }
}
