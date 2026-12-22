//! The SSH server: a shell for whoever has one of the keys it was given.
//!
//! It imports the network stack's incoming connections and the shell
//! (`system/shell`), and serves port 22. Its `run` gets the keys: its own,
//! and those that may log in ([`keys`]). Init reads them from the boot
//! image, where tools/build-image.sh puts them, and does not start the
//! server if there are none.
//!
//! A login can do all that the shell can. There are no passwords, only
//! ed25519 keys, and any user name will do: Squire has no users. Each
//! session of a connection gets a shell of its own: on a terminal
//! (`ssh squire`), for one command (`ssh squire ls`), or for the lines of a
//! script (`ssh squire < script`). Nothing else SSH can do is there: no
//! files (sftp), no port forwarding.
//!
//! [`session`] is the protocol. Here are the tasks around it, for each
//! connection: one receives, one sends, and one runs each shell. They share
//! a [`Login`], and tell each other when it changed.

mod keys;
mod session;

wit_bindgen::generate!({
    inline: "
        package squire:ssh;

        world ssh {
          include squire:console/app@0.1.0;
          import squire:clock/clock@0.1.0;
          import squire:clock/timer@0.1.0;
          import squire:random/entropy@0.1.0;
          import squire:net/listen@0.1.0;
          import squire:shells/shells@0.1.0;
        }
    ",
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/gen/squire-random.wit",
        "../../wit/gen/squire-net.wit",
        "../../wit/gen/squire-shells.wit",
    ],
    world: "squire:ssh/ssh",
    generate_all,
});

use futures::future::join;
use keys::Config;
use session::{Request, Session};
use squire::clock::{clock, timer};
use squire::console::console::print;
use squire::net::listen::{Accepted, Listener, tcp_listen};
use squire::shells::shells::{self, Doing, Shell, Shown};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};

const PORT: u16 = 22;

/// The most connections at a time: others wait in the network stack.
const MAX_CONNECTIONS: usize = 8;

/// How long a client may take to log in.
const LOGIN_NS: u64 = 60_000_000_000;

/// The most bytes to take from the network at a time.
const MAX_RECEIVE: u32 = 16 * 1024;

/// A command waits once this much of what it showed has not been sent.
const MAX_UNSHOWN: usize = 64 * 1024;

/// How long to wait before listening again after a failure.
const RETRY_NS: u64 = 1_000_000_000;

const CTRL_C: u8 = 0x03;

struct Ssh;

export!(Ssh);

impl Guest for Ssh {
    async fn run(args: Vec<String>) -> Result<(), String> {
        let config = keys::parse(args.get(1).ok_or("it needs its keys")?)?;
        for line in &config.skipped {
            print(&format!("skipped a key: {line}"));
        }
        if config.users.is_empty() {
            return Err("no key may log in".into());
        }
        let count = config.users.len();
        let sunset::packets::PubKey::Ed25519(host) = config.host.pubkey() else {
            unreachable!("the host key is an ed25519 key");
        };
        print(&format!(
            "serving port {PORT} for {count} key{}: the host key is {}",
            if count == 1 { "" } else { "s" },
            keys::fingerprint(&host.key.0),
        ));
        serve(Rc::new(config)).await
    }
}

/// Take connections, forever.
async fn serve(config: Rc<Config>) -> Result<(), String> {
    let open = Rc::new(Cell::new(0));
    let closed = Rc::new(Signal::default());
    let mut has_failed = false;
    loop {
        // The network stack restarts if it traps, and the port is gone then.
        let error = match tcp_listen(PORT) {
            Ok(port) => {
                has_failed = false;
                take_connections(&port, &config, &open, &closed).await
            }
            Err(e) => e,
        };
        if !has_failed {
            print(&format!("cannot take connections, trying again: {error}"));
        }
        has_failed = true;
        timer::wait_for(RETRY_NS).await;
    }
}

/// Take connections from `port` until it fails: why.
async fn take_connections(
    port: &Listener,
    config: &Rc<Config>,
    open: &Rc<Cell<usize>>,
    closed: &Rc<Signal>,
) -> String {
    loop {
        closed
            .until(|| (open.get() < MAX_CONNECTIONS).then_some(()))
            .await;
        let connection = match port.accept().await {
            Ok(Some(connection)) => connection,
            Ok(None) => continue,
            Err(e) => return e,
        };
        open.set(open.get() + 1);
        let (config, open, closed) = (config.clone(), open.clone(), closed.clone());
        wit_bindgen::spawn_local(async move {
            serve_client(&connection, config).await;
            drop(connection);
            open.set(open.get() - 1);
            closed.raise();
        });
    }
}

/// Wakes the tasks that wait for something to change.
#[derive(Default)]
struct Signal(RefCell<Vec<Waker>>);

impl Signal {
    fn raise(&self) {
        for waker in self.0.take() {
            waker.wake();
        }
    }

    /// Wait until `look` finds something. It looks again at every change.
    async fn until<T>(&self, mut look: impl FnMut() -> Option<T>) -> T {
        poll_fn(|cx| match look() {
            Some(found) => Poll::Ready(found),
            None => {
                let mut waiting = self.0.borrow_mut();
                if !waiting.iter().any(|w| w.will_wake(cx.waker())) {
                    waiting.push(cx.waker().clone());
                }
                Poll::Pending
            }
        })
        .await
    }
}

/// A client's session, as the tasks of its connection share it.
struct Login {
    session: RefCell<Session>,
    changed: Signal,
    /// Why it ended, if it was not the client's wish.
    error: RefCell<Option<String>>,
}

impl Login {
    /// Do what there is to do after a change, and tell the other tasks.
    fn step(self: &Rc<Self>) {
        let mut session = self.session.borrow_mut();
        if let Err(e) = session.step() {
            self.error.borrow_mut().get_or_insert(e);
        }
        let requests = session.take_requests();
        drop(session);
        for (channel, request) in requests {
            wit_bindgen::spawn_local(serve_channel(self.clone(), channel, request));
        }
        self.changed.raise();
    }

    fn fail(self: &Rc<Self>, error: String) {
        self.error.borrow_mut().get_or_insert(error);
        self.session.borrow_mut().end();
        self.changed.raise();
    }
}

async fn serve_client(connection: &Accepted, config: Rc<Config>) {
    let peer = connection.peer().unwrap_or_else(|_| "a client".into());
    let login = Rc::new(Login {
        session: RefCell::new(Session::new(config)),
        changed: Signal::default(),
        error: RefCell::new(None),
    });
    login.step();
    join(receive(connection, &login, &peer), send(connection, &login)).await;
    let why = match login.error.take() {
        Some(e) => format!(": {e}"),
        None => String::new(),
    };
    match login.session.borrow().user() {
        Some(user) => print(&format!("{user} left {peer}{why}")),
        None => print(&format!("{peer} did not log in{why}")),
    }
}

/// Pass what comes from the client to its session, until either ends.
async fn receive(connection: &Accepted, login: &Rc<Login>, peer: &str) {
    let start = clock::now();
    let mut is_logged_in = false;
    loop {
        let bytes = match connection.receive(MAX_RECEIVE).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break login.session.borrow_mut().end(),
            Err(e) => break login.fail(e),
        };
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let is_open = login.changed.until(|| {
                let session = login.session.borrow();
                match session.is_over() {
                    true => Some(false),
                    false => session.is_input_ready().then_some(true),
                }
            });
            if !is_open.await {
                break;
            }
            let taken = login.session.borrow_mut().input(rest);
            match taken {
                Ok(0) => login.fail("the SSH protocol takes no input".into()),
                Ok(count) => {
                    rest = &rest[count..];
                    login.step();
                }
                Err(e) => login.fail(e),
            }
        }
        if login.session.borrow().is_over() {
            break;
        }
        if !is_logged_in {
            if let Some(user) = login.session.borrow().user() {
                is_logged_in = true;
                print(&format!("{user} logged in from {peer}"));
            } else if clock::now().saturating_sub(start) > LOGIN_NS {
                break login.fail("it took too long".into());
            }
        }
    }
    login.changed.raise();
}

/// Send what the session has for the client, until it is over and
/// everything was sent.
async fn send(connection: &Accepted, login: &Rc<Login>) {
    loop {
        let output = login.changed.until(|| {
            let mut session = login.session.borrow_mut();
            let output = session.output().to_vec();
            (!output.is_empty() || session.is_over()).then_some(output)
        });
        let output = output.await;
        if output.is_empty() {
            break;
        }
        match connection.send(&output) {
            Ok(0) => {
                if let Err(e) = connection.has_room().await {
                    break login.fail(e);
                }
            }
            Ok(count) => {
                login.session.borrow_mut().sent(count as usize);
                login.step();
            }
            Err(e) => break login.fail(e),
        }
    }
    // The client is gone already, or need not be told why.
    let _ = connection.close();
}

/// Run a shell for the channel `number`, until either ends.
async fn serve_channel(login: Rc<Login>, number: u32, request: Request) {
    let result = match request {
        Request::Terminal => serve_terminal(&login, number).await,
        Request::Script => serve_lines(&login, number, None).await,
        Request::Command(command) => serve_lines(&login, number, Some(command)).await,
    };
    let status = match result {
        Ok(has_failed) => u32::from(has_failed),
        Err(e) => {
            login
                .session
                .borrow_mut()
                .show(number, &format!("the shell failed: {e}\r\n"));
            1
        }
    };
    login.session.borrow_mut().finish(number, status);
    login.step();
}

/// Show `shown` on the channel `number`.
fn show(login: &Rc<Login>, number: u32, shown: &Shown) {
    if !shown.text.is_empty() {
        login.session.borrow_mut().show(number, &shown.text);
        login.step();
    }
}

/// Wait until the client has most of what the channel `number` shows.
async fn until_shown(login: &Rc<Login>, number: u32) {
    let is_shown = || {
        let mut session = login.session.borrow_mut();
        (session.is_closed(number) || session.unshown(number) < MAX_UNSHOWN).then_some(())
    };
    login.changed.until(is_shown).await
}

/// A shell without a terminal, for the lines of `command`, or else those
/// that the client sends. Gives whether the last one failed.
async fn serve_lines(login: &Rc<Login>, number: u32, command: Option<String>) -> Result<bool, String> {
    let shell = shells::open(false)?;
    let mut is_all_read = command.is_some();
    let mut input: VecDeque<u8> = command.unwrap_or_default().into_bytes().into();
    let mut is_interrupted = false;
    let mut shown = shell.typed(&[])?;
    loop {
        show(login, number, &shown);
        until_shown(login, number).await;
        let is_closed = login.session.borrow().is_closed(number);
        match shown.doing {
            Doing::Over => return Ok(shown.has_failed),
            Doing::Waiting if is_closed => return Ok(true),
            Doing::Running => {
                if is_closed && !is_interrupted {
                    is_interrupted = true;
                    shell.typed(&[CTRL_C])?;
                }
                shown = shell.more().await?;
            }
            Doing::Waiting => {
                let line = login.changed.until(|| {
                    let mut session = login.session.borrow_mut();
                    if !is_all_read {
                        input.extend(session.take_input(number));
                        is_all_read = session.is_input_over(number);
                    }
                    next_line(&mut input, is_all_read)
                });
                shown = match line.await {
                    Line::Next(line) => shell.enter(&line)?,
                    Line::End => shell.end_input()?,
                };
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Line {
    Next(String),
    End,
}

/// The next line of `input`, out of it, or the end if there `is_no_more`.
/// None if more has to come first.
fn next_line(input: &mut VecDeque<u8>, is_no_more: bool) -> Option<Line> {
    let end = match input.iter().position(|&b| b == b'\n') {
        Some(end) => end + 1,
        None if !is_no_more => return None,
        None if input.is_empty() => return Some(Line::End),
        None => input.len(),
    };
    let line: Vec<u8> = input.drain(..end).collect();
    let line = String::from_utf8_lossy(&line);
    Some(Line::Next(line.trim_end_matches(['\n', '\r']).into()))
}

/// A shell on a terminal. Gives whether its last command failed.
async fn serve_terminal(login: &Rc<Login>, number: u32) -> Result<bool, String> {
    let shell = shells::open(true)?;
    let first = shell.typed(&[])?;
    show(login, number, &first);
    let doing = Cell::new(first.doing);
    // One passes on what is typed, also while the other runs a command, so
    // that Ctrl-C can stop it. If one fails, so does the other.
    let give_up = |result: Result<bool, String>| {
        if result.is_err() {
            doing.set(Doing::Over);
            login.changed.raise();
        }
        result
    };
    let (typed, ran) = join(
        async { give_up(type_on(login, number, &shell, &doing).await) },
        async { give_up(run_commands(login, number, &shell, &doing).await) },
    )
    .await;
    typed?;
    ran
}

/// Pass what is typed on the channel `number` on to `shell`, until it is
/// `doing` nothing any more.
async fn type_on(login: &Rc<Login>, number: u32, shell: &Shell, doing: &Cell<Doing>) -> Result<bool, String> {
    enum Typed {
        Bytes(Vec<u8>),
        End,
        Closed,
    }
    let mut has_ended = false;
    loop {
        let typed = login.changed.until(|| {
            let mut session = login.session.borrow_mut();
            if doing.get() == Doing::Over || session.is_closed(number) {
                return Some(Typed::Closed);
            }
            let bytes = session.take_input(number);
            if !bytes.is_empty() {
                return Some(Typed::Bytes(bytes));
            }
            (!has_ended && session.is_input_over(number)).then_some(Typed::End)
        });
        let shown = match typed.await {
            Typed::Bytes(bytes) => shell.typed(&bytes)?,
            Typed::End => {
                has_ended = true;
                shell.end_input()?
            }
            Typed::Closed => {
                // Stop what runs: nobody else can.
                if doing.get() == Doing::Running {
                    shell.typed(&[CTRL_C])?;
                }
                return Ok(false);
            }
        };
        doing.set(shown.doing);
        show(login, number, &shown);
        login.changed.raise();
    }
}

/// Run what is entered in `shell`, until it is over or the channel `number`
/// is closed. Gives whether the last command failed.
async fn run_commands(
    login: &Rc<Login>,
    number: u32,
    shell: &Shell,
    doing: &Cell<Doing>,
) -> Result<bool, String> {
    let mut has_failed = false;
    loop {
        let next = login.changed.until(|| match doing.get() {
            Doing::Waiting => login.session.borrow().is_closed(number).then_some(Doing::Over),
            doing => Some(doing),
        });
        if next.await != Doing::Running {
            return Ok(has_failed);
        }
        let shown = shell.more().await?;
        show(login, number, &shown);
        has_failed = shown.has_failed;
        // More may have been typed since the shell answered.
        doing.set(shell.typed(&[])?.doing);
        login.changed.raise();
        until_shown(login, number).await;
    }
}

/// Where the `getrandom` crate, and so SSH's keys, get their random bytes
/// (.cargo/config.toml).
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    // SAFETY: `getrandom` calls this with `len` bytes that are its own.
    unsafe { core::ptr::write_bytes(dest, 0, len) };
    // SAFETY: as above, and they are initialized now.
    let bytes = unsafe { core::slice::from_raw_parts_mut(dest, len) };
    for chunk in bytes.chunks_mut(4096) {
        // The driver restarts if it traps, so ask it a second time.
        let ask = || squire::random::entropy::read(chunk.len() as u32).ok();
        let random = ask().or_else(ask).filter(|random| random.len() == chunk.len());
        chunk.copy_from_slice(&random.ok_or(getrandom::Error::UNEXPECTED)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_is_taken_a_line_at_a_time() {
        let mut input: VecDeque<u8> = b"ls\r\n\ncat a".iter().copied().collect();
        let next = |line: &str| Some(Line::Next(line.into()));
        assert_eq!(next_line(&mut input, false), next("ls"));
        assert_eq!(next_line(&mut input, false), next(""));
        // The rest of the line may still come.
        assert_eq!(next_line(&mut input, false), None);
        input.extend(b" b");
        assert_eq!(next_line(&mut input, true), next("cat a b"));
        assert_eq!(next_line(&mut input, true), Some(Line::End));
    }
}
