//! The session against sunset's own client, in memory. The QEMU test
//! (tools/qemu-test.sh) logs in with OpenSSH's.

use super::*;
use crate::keys;
use ed25519_dalek::SigningKey;
use sunset::packets::WinChange;
use sunset::{ChanHandle, CliEvent, CliSessionExit, Client, Pty, SignKey};

/// What the client does in its session.
enum Ask {
    Terminal,
    Shell,
    Exec(&'static str),
    ExecOnTerminal(&'static str),
    Subsystem(&'static str),
}

struct Peer {
    runner: Runner<'static, Client>,
    /// The keys to offer, last first.
    keys: Vec<SignKey>,
    ask: Ask,
    is_in: bool,
    session: Option<ChanHandle>,
    seen: Vec<u8>,
    status: Option<u32>,
    /// What waits until the server can take it.
    unsent: Vec<u8>,
}

fn key(seed: u8) -> SignKey {
    SignKey::Ed25519(SigningKey::from_bytes(&[seed; 32]))
}

fn config(users: &[u8]) -> Rc<Config> {
    let users = users.iter().map(|&seed| {
        let key = key(seed);
        let PubKey::Ed25519(public) = key.pubkey() else {
            panic!()
        };
        keys::UserKey {
            key: public.key.0,
            name: format!("user {seed}"),
        }
    });
    Rc::new(Config {
        host: key(0),
        users: users.collect(),
        skipped: Vec::new(),
    })
}

fn terminal() -> Pty {
    Pty {
        term: "xterm".try_into().unwrap(),
        cols: 80,
        rows: 24,
        width: 0,
        height: 0,
        modes: Default::default(),
    }
}

fn command(line: &str, has_terminal: bool) -> Request {
    let line = line.into();
    Request::Command { line, has_terminal }
}

fn peer(keys: Vec<SignKey>, ask: Ask) -> Peer {
    Peer {
        runner: Runner::new_client_owned(),
        keys,
        ask,
        is_in: false,
        session: None,
        seen: Vec::new(),
        status: None,
        unsent: Vec::new(),
    }
}

impl Peer {
    /// Handle all there is for now, as the session's `step` does.
    fn step(&mut self) -> Result<(), Error> {
        loop {
            let mut is_idle = false;
            match self.runner.progress()? {
                Event::Cli(event) => match event {
                    CliEvent::Hostkey(ask) => {
                        assert!(ask.hostkey()? == key(0).pubkey());
                        ask.accept()?;
                    }
                    CliEvent::Username(ask) => ask.username("anyone")?,
                    CliEvent::Pubkey(ask) => match self.keys.pop() {
                        Some(key) => ask.pubkey(key)?,
                        None => ask.skip()?,
                    },
                    CliEvent::Password(ask) => ask.password("password")?,
                    CliEvent::Authenticated => self.is_in = true,
                    CliEvent::SessionOpened(mut opener) => match self.ask {
                        Ask::Terminal => {
                            opener.pty(terminal())?;
                            opener.shell()?;
                        }
                        Ask::ExecOnTerminal(command) => {
                            opener.pty(terminal())?;
                            opener.exec(command)?;
                        }
                        Ask::Shell => opener.shell()?,
                        Ask::Exec(command) => opener.exec(command)?,
                        Ask::Subsystem(name) => opener.subsystem(name)?,
                    },
                    CliEvent::SessionExit(CliSessionExit::Status(status)) => self.status = Some(status),
                    _ => {}
                },
                Event::None => is_idle = true,
                _ => {}
            }
            let mut buffer = [0; 512];
            let has_seen = match &self.session {
                Some(session) => match self.runner.read_channel(session, ChanData::Normal, &mut buffer) {
                    Ok(count) => {
                        self.seen.extend(&buffer[..count]);
                        count > 0
                    }
                    Err(Error::ChannelEOF) => false,
                    Err(e) => return Err(e),
                },
                None => false,
            };
            if self.is_in && self.session.is_none() {
                self.session = Some(self.runner.open_client_session()?);
            } else if is_idle && !has_seen {
                return Ok(());
            }
        }
    }

    fn type_(&mut self, bytes: &[u8]) {
        let session = self.session.as_ref().unwrap();
        let count = self.runner.write_channel(session, ChanData::Normal, bytes);
        assert_eq!(count.unwrap(), bytes.len());
    }
}

/// Pass what each has to send to the other, until neither has any.
fn talk(client: &mut Peer, server: &mut Session) -> Result<(), String> {
    // What is on its way: each sends even while the other cannot take more.
    let (mut to_server, mut to_client) = (std::mem::take(&mut client.unsent), Vec::new());
    loop {
        client.step().map_err(|e| format!("client: {e}"))?;
        server.step()?;
        let before = (to_server.len(), to_client.len());
        to_server.extend(client.runner.output_buf());
        client.runner.consume_output(to_server.len() - before.0);
        to_client.extend(server.output());
        server.sent(to_client.len() - before.1);
        let mut has_moved = (to_server.len(), to_client.len()) != before;
        if !to_server.is_empty() && server.is_input_ready() {
            // In small pieces, as a network could.
            let taken = server.input(&to_server[..to_server.len().min(700)])?;
            to_server.drain(..taken);
            has_moved = true;
        }
        if !to_client.is_empty() && client.runner.is_input_ready() {
            let taken = client.runner.input(&to_client).unwrap();
            to_client.drain(..taken);
            has_moved = true;
        }
        if !has_moved {
            client.unsent = to_server;
            return Ok(());
        }
    }
}

/// A client that logged in with a known key, and the server.
fn logged_in(ask: Ask) -> (Peer, Session) {
    let mut client = peer(vec![key(1)], ask);
    let mut server = Session::new(config(&[1, 2]));
    talk(&mut client, &mut server).unwrap();
    assert_eq!(server.user(), Some("user 1"));
    (client, server)
}

#[test]
fn a_command_shows_its_output_and_how_it_ended() {
    let (mut client, mut server) = logged_in(Ask::Exec("ls /"));
    assert_eq!(server.take_requests(), [(0, command("ls /", false))]);
    // More than fits in SSH's window at once.
    let text = "a line of what it shows\n".repeat(5000);
    server.show(0, text.as_bytes());
    server.finish(0, 3);
    talk(&mut client, &mut server).unwrap();
    assert!(client.seen == text.as_bytes(), "{} bytes", client.seen.len());
    assert_eq!(client.status, Some(3));
    assert!(server.channels.is_empty());
    assert!(!server.is_over());
}

#[test]
fn a_terminal_goes_both_ways() {
    let (mut client, mut server) = logged_in(Ask::Terminal);
    assert_eq!(server.take_requests(), [(0, Request::Terminal)]);
    server.show(0, b"Files> ");
    talk(&mut client, &mut server).unwrap();
    assert_eq!(client.seen, b"Files> ");
    client.type_(b"ls\r");
    let size = WinChange {
        cols: 100,
        rows: 30,
        width: 0,
        height: 0,
    };
    let session = client.session.as_ref().unwrap();
    client.runner.term_window_change(session, &size).unwrap();
    talk(&mut client, &mut server).unwrap();
    assert_eq!(server.take_input(0), b"ls\r");
    assert_eq!(server.take_input(0), b"");
    assert!(!server.is_input_over(0));
}

#[test]
fn a_command_gets_what_is_typed_only_on_a_terminal() {
    for (ask, has_terminal) in [(Ask::Exec("run x"), false), (Ask::ExecOnTerminal("run x"), true)] {
        let (mut client, mut server) = logged_in(ask);
        assert_eq!(server.take_requests(), [(0, command("run x", has_terminal))]);
        client.type_(b"\x03");
        talk(&mut client, &mut server).unwrap();
        assert_eq!(server.take_input(0) == b"\x03", has_terminal);
    }
}

#[test]
fn a_script_ends_with_its_input() {
    let (mut client, mut server) = logged_in(Ask::Shell);
    assert_eq!(server.take_requests(), [(0, Request::Script)]);
    client.type_(b"ls\nps\n");
    let session = client.session.as_ref().unwrap();
    client.runner.channel_send_eof(session).unwrap();
    talk(&mut client, &mut server).unwrap();
    assert!(server.is_input_over(0));
    assert!(!server.is_closed(0));
    assert_eq!(server.take_input(0), b"ls\nps\n");
    server.show(0, b"nothing\n");
    server.finish(0, 0);
    talk(&mut client, &mut server).unwrap();
    assert_eq!(
        (client.seen.as_slice(), client.status),
        (&b"nothing\n"[..], Some(0))
    );
}

#[test]
fn a_channel_the_client_closes_is_closed() {
    let (mut client, mut server) = logged_in(Ask::Terminal);
    let session = client.session.take().unwrap();
    client.runner.channel_done(session).unwrap();
    // Not another one.
    client.is_in = false;
    talk(&mut client, &mut server).unwrap();
    assert!(server.is_closed(0));
    // It is there until its shell is.
    assert_eq!(server.channels.len(), 1);
    server.finish(0, 1);
    server.step().unwrap();
    assert!(server.channels.is_empty());
}

#[test]
fn only_a_known_key_logs_in() {
    // No other does, and no password.
    let mut client = peer(vec![key(8), key(9)], Ask::Terminal);
    let mut server = Session::new(config(&[1]));
    let _ = talk(&mut client, &mut server);
    assert!(!client.is_in);
    assert_eq!(server.user(), None);
    assert_eq!(server.take_requests(), []);

    // One of several is enough.
    let mut client = peer(vec![key(1), key(9)], Ask::Terminal);
    let mut server = Session::new(config(&[2, 1]));
    talk(&mut client, &mut server).unwrap();
    assert_eq!(server.user(), Some("user 1"));
}

#[test]
fn a_client_may_offer_only_so_many_keys() {
    let keys = (100..100 + MAX_REFUSED as u8 + 1).map(key);
    let mut client = peer(keys.collect(), Ask::Terminal);
    let mut server = Session::new(config(&[1]));
    let error = talk(&mut client, &mut server).unwrap_err();
    assert_eq!(error, "it offered too many keys");
    assert!(server.is_over());
}

#[test]
fn the_only_subsystem_is_sftp() {
    let (_, mut server) = logged_in(Ask::Subsystem("sftp"));
    assert_eq!(server.take_requests(), [(0, Request::Files)]);
    let (_, mut server) = logged_in(Ask::Subsystem("netconf"));
    assert_eq!(server.take_requests(), []);
}

/// Send `count` bytes, or until the client has no more room to: how many.
fn send(client: &mut Peer, server: &mut Session, count: usize) -> Result<usize, String> {
    let mut sent = 0;
    while sent < count {
        let session = client.session.as_ref().unwrap();
        let part = [7; 8192];
        let part = &part[..part.len().min(count - sent)];
        let wrote = match client.runner.write_channel(session, ChanData::Normal, part) {
            Ok(count) => count,
            Err(e) => {
                assert!(is_busy(&e));
                0
            }
        };
        sent += wrote;
        talk(client, server)?;
        if wrote == 0 {
            break;
        }
    }
    Ok(sent)
}

#[test]
fn files_can_come_faster_than_they_are_saved() {
    let (mut client, mut server) = logged_in(Ask::Subsystem("sftp"));
    let total = 5 * MAX_INPUT;
    let (mut sent, mut taken) = (0, 0);
    while taken < total {
        sent += send(&mut client, &mut server, total - sent).unwrap();
        let input = server.take_input(0);
        // The rest waits at the client.
        assert!(!input.is_empty() && input.len() < MAX_INPUT + 100_000);
        taken += input.len();
        talk(&mut client, &mut server).unwrap();
    }
    assert_eq!((sent, taken), (total, total));
}

#[test]
fn a_script_can_only_be_so_long() {
    let (mut client, mut server) = logged_in(Ask::Shell);
    let error = send(&mut client, &mut server, 2 * MAX_INPUT).unwrap_err();
    assert_eq!(error, "its input is too long");
}

#[test]
fn what_is_not_ssh_is_an_error() {
    let mut server = Session::new(config(&[1]));
    server.step().unwrap();
    let result = server.input(b"GET / HTTP/1.1\r\n").and_then(|_| server.step());
    assert!(result.is_err());
}
