//! Egress against the TLS server in OpenSSL's command line tool, with real
//! ciphers, keys and certificates. Without `openssl` these are skipped, unless
//! `SQUIRE_REQUIRE_JUDGES=1` (as in CI).

use squire_tls_tests::Machine;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn has_openssl() -> bool {
    let found = Command::new("openssl")
        .arg("version")
        .output()
        .is_ok_and(|out| out.status.success());
    let required = std::env::var("SQUIRE_REQUIRE_JUDGES").as_deref() == Ok("1");
    assert!(found || !required, "openssl is missing");
    if !found {
        eprintln!("skipped: there is no openssl");
    }
    found
}

/// Run `openssl` in `folder`.
fn openssl(folder: &Path, args: &[&str]) {
    let out = Command::new("openssl")
        .current_dir(folder)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A folder with a root certificate, one between, and one for `squire.test`
/// signed by that. All have keys made with `key`.
struct Identity(PathBuf);

impl Identity {
    fn new(name: &str, key: &[&str]) -> Identity {
        let folder = std::env::temp_dir().join(format!("squire-tls-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let make = |who: &str, by: Option<&str>, extensions: &[&str]| {
            let subject = format!("/CN={name} {who}");
            let (own_key, own) = (format!("{who}.key"), format!("{who}.pem"));
            let mut args = vec!["req", "-x509", "-nodes", "-days", "2", "-subj", &subject];
            args.extend(["-keyout", &own_key, "-out", &own]);
            args.extend(key);
            let signer = by.map(|by| (format!("{by}.pem"), format!("{by}.key")));
            if let Some((certificate, key)) = &signer {
                args.extend(["-CA", certificate, "-CAkey", key]);
            }
            for extension in extensions {
                args.extend(["-addext", extension]);
            }
            openssl(&folder, &args);
        };
        let authority = ["keyUsage=critical,keyCertSign"];
        make("root", None, &authority);
        make("between", Some("root"), &authority);
        let server = [
            "basicConstraints=critical,CA:FALSE",
            "keyUsage=critical,digitalSignature",
            "extendedKeyUsage=serverAuth",
            "subjectAltName=DNS:squire.test,DNS:*.squire.test,IP:127.0.0.1",
        ];
        make("server", Some("between"), &server);
        Identity(folder)
    }

    fn p256(name: &str) -> Identity {
        Identity::new(name, &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256"])
    }

    /// The root certificate, as egress's configuration has it.
    fn root(&self) -> String {
        let pem = std::fs::read_to_string(self.0.join("root.pem")).unwrap();
        pem.lines().filter(|line| !line.starts_with("-----")).collect()
    }

    /// Start a server with this identity and `options`.
    fn serve(&self, options: &[&str]) -> Server {
        // A port that nobody has now.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut child = Command::new("openssl")
            .current_dir(&self.0)
            .args(["s_server", "-cert", "server.pem", "-key", "server.key"])
            .args(["-cert_chain", "between.pem", "-port", &port.to_string()])
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..500 {
            // The server takes a connection that says nothing as one that failed.
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Server { child, port };
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "openssl s_server {options:?} ended"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("openssl s_server does not answer");
    }

    fn machine(&self) -> Machine {
        Machine::start(now(), &["allow", "*.test", "127.0.0.1", "trust", &self.root()])
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 60
}

struct Server {
    child: Child,
    port: u16,
}

impl Server {
    /// Type `line`: `s_server` sends it, or does it if it is a command.
    fn say(&mut self, line: &str) {
        // It reads a command only at the start of what it reads at once.
        std::thread::sleep(Duration::from_millis(50));
        let input = self.child.stdin.as_mut().unwrap();
        input.write_all(line.as_bytes()).unwrap();
        input.flush().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Connect to a server that sends every line back in reverse, and have it do
/// that with a few of several sizes. Gives how egress describes the session.
fn reverse(identity: &Identity, options: &[&str]) -> String {
    let server = identity.serve(&[&["-rev"], options].concat());
    let mut machine = identity.machine();
    let connection = machine
        .connect("squire.test", server.port)
        .unwrap_or_else(|why| panic!("{options:?}: {why}"));
    for size in [1, 5, 900, 5000] {
        let line: Vec<u8> = (0..size).map(|i| b'a' + (i % 26) as u8).collect();
        machine.write(&connection, &[&line[..], b"\n"].concat()).unwrap();
        let mut answer = machine.read_all(&connection, size + 1).unwrap();
        assert_eq!(answer.pop(), Some(b'\n'));
        answer.reverse();
        assert!(answer == line, "{options:?}: {size} bytes come back");
    }
    machine.close(&connection).unwrap();
    machine.last_line().rsplit(" with ").next().unwrap().to_string()
}

#[test]
fn every_cipher_and_group_works() {
    if !has_openssl() {
        return;
    }
    let identity = Identity::p256("ciphers");
    for suite in [
        "TLS_CHACHA20_POLY1305_SHA256",
        "TLS_AES_128_GCM_SHA256",
        "TLS_AES_256_GCM_SHA384",
    ] {
        for group in ["X25519", "P-256"] {
            let session = reverse(&identity, &["-ciphersuites", suite, "-groups", group]);
            assert_eq!(session, format!("TLS 1.3, {}", suite.replace("TLS_", "TLS13_")));
        }
    }
}

#[test]
fn every_kind_of_certificate_works() {
    if !has_openssl() {
        return;
    }
    let kinds: [(&str, &[&str]); 5] = [
        (
            "p384",
            &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-384", "-sha384"],
        ),
        ("ed25519", &["-newkey", "ed25519"]),
        ("rsa", &["-newkey", "rsa:2048"]),
        ("rsa-sha512", &["-newkey", "rsa:3072", "-sha512"]),
        (
            "rsa-pss",
            &[
                "-newkey",
                "rsa:2048",
                "-sigopt",
                "rsa_padding_mode:pss",
                "-sigopt",
                "rsa_pss_saltlen:32",
            ],
        ),
    ];
    for (name, key) in kinds {
        reverse(&Identity::new(name, key), &[]);
    }
}

#[test]
fn a_server_may_be_particular() {
    if !has_openssl() {
        return;
    }
    let identity = Identity::p256("particular");
    let cases: [&[&str]; 5] = [
        // It asks for a cookie, and for a cookie and another group.
        &["-stateless"],
        &["-stateless", "-groups", "P-256"],
        // It asks for a certificate, but does without.
        &["-verify", "1"],
        // Small records, and ones with much padding.
        &["-max_send_frag", "512"],
        &["-record_padding", "4096"],
    ];
    for options in cases {
        reverse(&identity, options);
    }
}

#[test]
fn keys_change_and_a_server_that_just_stops_is_an_error() {
    if !has_openssl() {
        return;
    }
    let identity = Identity::p256("keys");
    let mut server = identity.serve(&[]);
    let mut machine = identity.machine();
    let connection = machine.connect("squire.test", server.port).unwrap();
    // With `k` the server changes its keys, and with `K` it wants ours too.
    for command in ["k\n", "K\n", "K\n"] {
        server.say(command);
        server.say("hello\n");
        assert_eq!(machine.read_all(&connection, 6).unwrap(), b"hello\n");
        machine.write(&connection, b"hello too").unwrap();
    }
    // It closes the TCP connection only: what came may have been cut short.
    server.say("Q\n");
    assert!(machine.read(&connection).is_err());
}

#[test]
fn a_large_file_arrives_whole() {
    if !has_openssl() {
        return;
    }
    let identity = Identity::p256("large");
    let file: Vec<u8> = (0..3_000_000u32)
        .map(|i| (i.wrapping_mul(i) >> 7) as u8)
        .collect();
    std::fs::write(identity.0.join("large.bin"), &file).unwrap();
    let server = identity.serve(&["-HTTP", "-http_server_binmode"]);
    // Its answer starts with what is in the file.
    let mut machine = identity.machine();
    let connection = machine.connect("squire.test", server.port).unwrap();
    machine
        .write(&connection, b"GET /large.bin HTTP/1.0\r\n\r\n")
        .unwrap();
    let start = std::time::Instant::now();
    let got = machine.read_all(&connection, usize::MAX).unwrap();
    println!("3 MB in {:?}", start.elapsed());
    // It ended with an end of TLS too.
    assert!(got == file, "{} bytes", got.len());
}

#[test]
fn a_server_that_is_not_trusted_is_refused() {
    if !has_openssl() {
        return;
    }
    let identity = Identity::p256("trust");
    let server = identity.serve(&[]);
    let refused = |machine: &mut Machine, host: &str| machine.connect(host, server.port).err().unwrap();
    let mut machine = identity.machine();
    for host in ["www.squire.test", "127.0.0.1"] {
        // The server has one connection at a time.
        let connection = machine.connect(host, server.port).unwrap();
        machine.drop(connection);
    }
    for host in ["other.test", "a.b.squire.test"] {
        assert_eq!(
            refused(&mut machine, host),
            format!("TLS with {host} failed: invalid peer certificate: not for this host")
        );
    }
    let mut stranger = Machine::start(now(), &["allow", "squire.test"]);
    assert_eq!(
        refused(&mut stranger, "squire.test"),
        "TLS with squire.test failed: invalid peer certificate: not from a root that is trusted"
    );
    let words = ["allow", "squire.test", "trust", &identity.root()];
    assert_eq!(
        refused(&mut Machine::start(now() + 3 * 86400, &words), "squire.test"),
        "TLS with squire.test failed: invalid peer certificate: expired"
    );
    assert_eq!(
        refused(&mut Machine::start(now() - 3 * 86400, &words), "squire.test"),
        "TLS with squire.test failed: invalid peer certificate: not valid yet (is the clock right?)"
    );
}

#[test]
fn an_old_server_is_refused() {
    if !has_openssl() {
        return;
    }
    let identity = Identity::p256("old");
    let server = identity.serve(&["-tls1_2"]);
    assert_eq!(
        identity
            .machine()
            .connect("squire.test", server.port)
            .err()
            .unwrap(),
        "TLS with squire.test failed: the server ended TLS: protocol version"
    );
}
