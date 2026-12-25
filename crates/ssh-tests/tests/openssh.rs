//! The SSH server with OpenSSH's client, over TCP on this machine. Without `ssh`
//! these are skipped, unless `SQUIRE_REQUIRE_JUDGES=1` (as in CI). `SQUIRE_SSH`
//! names another `ssh` than the installed one: ML-KEM takes version 9.9.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const CIPHERS: [&str; 3] = [
    "chacha20-poly1305@openssh.com",
    "aes128-gcm@openssh.com",
    "aes256-gcm@openssh.com",
];

fn ssh() -> Command {
    Command::new(std::env::var("SQUIRE_SSH").unwrap_or("ssh".into()))
}

/// A server, and a client with a key that may log in, `key`, and one that may not,
/// `other`.
struct Server {
    port: u16,
    folder: PathBuf,
}

impl Server {
    /// None to skip the test.
    fn start(name: &str) -> Option<Server> {
        let found = ssh().arg("-V").output().is_ok_and(|out| out.status.success());
        let required = std::env::var("SQUIRE_REQUIRE_JUDGES").as_deref() == Ok("1");
        assert!(found || !required, "ssh is missing");
        if !found {
            eprintln!("skipped: there is no ssh");
            return None;
        }
        let folder = std::env::temp_dir().join(format!("squire-ssh-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        for key in ["key", "other"] {
            let _ = std::fs::remove_file(folder.join(key));
            let made = Command::new("ssh-keygen")
                .current_dir(&folder)
                .args(["-q", "-t", "ed25519", "-N", "", "-C", name, "-f", key])
                .status();
            assert!(made.unwrap().success(), "ssh-keygen failed");
        }
        let public = std::fs::read_to_string(folder.join("key.pub")).unwrap();
        let port = squire_ssh_tests::serve(format!("host-key {}\n{public}", "5e".repeat(32)));
        Some(Server { port, folder })
    }

    /// What comes of `ssh` with these arguments and this input. Nothing here is the
    /// user's: no configuration, agent or known hosts.
    fn ssh_with(&self, key: &str, args: &[&str], input: &[u8]) -> Output {
        let port = self.port.to_string();
        let mut child = ssh()
            .current_dir(&self.folder)
            .args(["-F", "none", "-p", &port, "-i", key, "-o", "IdentitiesOnly=yes"])
            .args([
                "-o",
                "IdentityAgent=none",
                "-o",
                "BatchMode=yes",
                "-o",
                "LogLevel=INFO",
            ])
            .args([
                "-o",
                "UserKnownHostsFile=known",
                "-o",
                "StrictHostKeyChecking=accept-new",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                // The other side may be gone.
                let _ = stdin.write_all(input);
            });
            child.wait_with_output().unwrap()
        })
    }

    /// The output and status of `ssh` with these arguments.
    fn ssh(&self, args: &[&str], input: &str) -> (String, i32) {
        let out = self.ssh_with("key", args, input.as_bytes());
        let status = out.status.code().unwrap();
        assert!(
            status != 255,
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        (String::from_utf8(out.stdout).unwrap(), status)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

#[test]
fn each_key_exchange_and_cipher() {
    let Some(server) = Server::start("ciphers") else {
        return;
    };
    let known = ssh().args(["-Q", "kex"]).output().unwrap().stdout;
    let known = String::from_utf8(known).unwrap();
    let ways = [
        "curve25519-sha256",
        "curve25519-sha256@libssh.org",
        "mlkem768x25519-sha256",
    ];
    for way in ways {
        if !known.lines().any(|line| line == way) {
            eprintln!("skipped: this ssh has no {way}");
            continue;
        }
        for cipher in CIPHERS {
            let way = format!("KexAlgorithms={way}");
            let got = server.ssh(
                &["-o", &way, "-c", cipher, "localhost", "echo", "hello, squire"],
                "",
            );
            assert_eq!(got, ("hello, squire\n".into(), 0), "{way} {cipher}");
        }
    }
    // What the client takes if nobody says.
    assert_eq!(server.ssh(&["localhost", "false"], ""), (String::new(), 1));
}

#[test]
fn much_comes_whole_while_keys_change() {
    let Some(server) = Server::start("much") else {
        return;
    };
    let numbers: String = (0..400_000).map(|number| format!("{number}\n")).collect();
    let some: Vec<u8> = (0..6_000_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    for cipher in CIPHERS {
        let options = ["-c", cipher, "-o", "RekeyLimit=1M", "localhost"];
        let got = server.ssh(&[&options[..], &["count", "400000"]].concat(), "");
        assert!(got == (numbers.clone(), 0), "{cipher}: the numbers differ");
        // The server's SFTP sends back all it gets.
        let start = std::time::Instant::now();
        let out = server.ssh_with("key", &[&["-s"], &options[..], &["sftp"]].concat(), &some);
        eprintln!(
            "{cipher}: {} MB both ways in {:?}",
            some.len() / 1_000_000,
            start.elapsed()
        );
        assert!(
            out.stdout == some && out.status.success(),
            "{cipher}: the bytes differ"
        );
    }
}

#[test]
fn scripts_and_terminals() {
    let Some(server) = Server::start("terminal") else {
        return;
    };
    let script = server.ssh(&["-T", "localhost"], "echo one\nfalse\necho two\nfalse");
    assert_eq!(script, ("one\ntwo\n".into(), 1));
    let terminal = ["-tt", "localhost"];
    let got = server.ssh(&terminal, "echo one\rwait\r\u{3}exit\r");
    assert!(got.0.starts_with("echo one\r\n"), "{got:?}");
    assert!(got.0.contains("^C\r\n") && got.0.ends_with("exit\r\n"), "{got:?}");
    // One command on a terminal, which Ctrl-C ends.
    assert_eq!(server.ssh(&["-tt", "localhost", "wait"], "\u{3}").1, 1);
}

#[test]
fn only_the_right_key_logs_in() {
    let Some(server) = Server::start("keys") else {
        return;
    };
    let out = server.ssh_with("other", &["localhost", "echo", "in"], b"");
    let why = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!((out.status.code(), out.stdout.len()), (Some(255), 0));
    assert!(why.contains("Permission denied (publickey)"), "{why}");
    // Nor does one of the ways that OpenSSH has and the server does not.
    let out = server.ssh_with("key", &["-c", "aes128-ctr", "localhost", "echo", "in"], b"");
    assert_eq!((out.status.code(), out.stdout.len()), (Some(255), 0));
}

#[test]
fn several_at_once() {
    let Some(server) = Server::start("several") else {
        return;
    };
    let ask = |args: &[&str], number: usize| {
        let number = number.to_string();
        let got = server.ssh(&[args, &["localhost", "echo", &number]].concat(), "");
        assert_eq!(got, (format!("{number}\n"), 0));
    };
    std::thread::scope(|scope| {
        for number in 0..6 {
            scope.spawn(move || ask(&[], number));
        }
    });
    // Over one connection, with a channel for each.
    let mut first = ssh()
        .current_dir(&server.folder)
        .args([
            "-F",
            "none",
            "-p",
            &server.port.to_string(),
            "-i",
            "key",
            "-N",
            "-M",
            "-S",
            "shared",
        ])
        .args([
            "-o",
            "UserKnownHostsFile=known",
            "-o",
            "IdentityAgent=none",
            "localhost",
        ])
        .spawn()
        .unwrap();
    while !server.folder.join("shared").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::thread::scope(|scope| {
        for number in 0..6 {
            scope.spawn(move || ask(&["-S", "shared"], number));
        }
    });
    first.kill().unwrap();
    first.wait().unwrap();
}
