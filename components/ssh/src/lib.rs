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
//! script (`ssh squire < script`). A session can also copy files, as `scp`
//! and `sftp` do ([`sftp`]). Nothing else SSH can do is there, such as port
//! forwarding.
//!
//! [`session`] is the protocol. Here are the tasks around it, for each
//! connection: one receives, one sends, and one runs each shell. They share
//! a [`Login`], and tell each other when it changed.

mod keys;
mod session;
mod sftp;

wit_bindgen::generate!({
    inline: "
        package squire:ssh;

        world ssh {
          include squire:console/app@0.1.0;
          import squire:clock/clock@0.1.0;
          import squire:clock/timer@0.1.0;
          import squire:clock/wall-clock@0.1.0;
          import squire:random/entropy@0.1.0;
          import squire:net/listen@0.1.0;
          import squire:shells/shells@0.1.0;
          import squire:storage/zones@0.1.0;
        }
    ",
    path: [
        "../../wit/console.wit",
        "../../wit/clock.wit",
        "../../wit/gen/squire-random.wit",
        "../../wit/gen/squire-net.wit",
        "../../wit/gen/squire-shells.wit",
        "../../wit/gen/squire-block.wit",
        "../../wit/gen/squire-storage.wit",
    ],
    world: "squire:ssh/ssh",
    generate_all,
});

use futures::channel::oneshot;
use futures::future::{join, join3};
use keys::Config;
use session::{Request, Session};
use sftp::{Entry, Files, Reading, Saving, Sftp};
use squire::clock::{clock, timer, wall_clock};
use squire::console::console::print;
use squire::net::listen::{Accepted, Listener, tcp_listen};
use squire::shells::shells::{self, Doing, Shell, Shown};
use squire::storage::files::Folder;
use squire::storage::zones;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Poll, Waker};
use wit_bindgen::{FutureReader, FutureWriter, StreamReader, StreamResult, StreamWriter};

const PORT: u16 = 22;

/// The most connections at a time: others wait in the network stack.
const MAX_CONNECTIONS: usize = 8;

/// How long a client may take to log in.
const LOGIN_NS: u64 = 60_000_000_000;

/// How long a client may take to read the last of what it is sent, once its
/// session is over.
const LAST_NS: u64 = 5_000_000_000;

/// How often to look whether a client took too long.
const LOOK_NS: u64 = 1_000_000_000;

/// The most bytes to take from the network at a time.
const MAX_RECEIVE: u32 = 16 * 1024;

/// The most bytes of a file to take from the store at a time.
const MAX_PART: usize = 64 * 1024;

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
    let held = Rc::new(Cell::new(0));
    let closed = Rc::new(Signal::default());
    let mut has_failed = false;
    loop {
        // The network stack restarts if it traps, and the port is gone then.
        let error = match tcp_listen(PORT) {
            Ok(port) => {
                has_failed = false;
                take_connections(&port, &config, &open, &held, &closed).await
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
    held: &Rc<Cell<usize>>,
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
        let (config, open, held, closed) = (config.clone(), open.clone(), held.clone(), closed.clone());
        wit_bindgen::spawn_local(async move {
            serve_client(&connection, config, held).await;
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
    /// The bytes of the files that are being copied, of all logins.
    held: Rc<Cell<usize>>,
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

async fn serve_client(connection: &Accepted, config: Rc<Config>, held: Rc<Cell<usize>>) {
    let peer = connection.peer().unwrap_or_else(|_| "a client".into());
    let login = Rc::new(Login {
        session: RefCell::new(Session::new(config)),
        changed: Signal::default(),
        held,
        error: RefCell::new(None),
    });
    login.step();
    join3(
        receive(connection, &login, &peer),
        send(connection, &login),
        limit_login(&login),
    )
    .await;
    let why = match login.error.take() {
        Some(e) => format!(": {e}"),
        None => String::new(),
    };
    match login.session.borrow().user() {
        Some(user) => print(&format!("{user} left {peer}{why}")),
        None => print(&format!("{peer} did not log in{why}")),
    }
}

/// End the session if the client does not log in for too long.
async fn limit_login(login: &Rc<Login>) {
    let start = clock::now();
    let is_waiting = || {
        let session = login.session.borrow();
        session.user().is_none() && !session.is_over()
    };
    while is_waiting() {
        if clock::now().saturating_sub(start) > LOGIN_NS {
            login.fail("it took too long".into());
        }
        timer::wait_for(LOOK_NS).await;
    }
}

/// Pass what comes from the client to its session, until either ends.
async fn receive(connection: &Accepted, login: &Rc<Login>, peer: &str) {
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
        if !is_logged_in && let Some(user) = login.session.borrow().user() {
            is_logged_in = true;
            print(&format!("{user} logged in from {peer}"));
        }
    }
    login.changed.raise();
}

/// Send what the session has for the client, until it is over and
/// everything was sent, or the client does not take it.
async fn send(connection: &Accepted, login: &Rc<Login>) {
    let mut over_since = None;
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
        if login.session.borrow().is_over() {
            let since = *over_since.get_or_insert_with(clock::now);
            if clock::now().saturating_sub(since) > LAST_NS {
                break;
            }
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

/// Do what the channel `number` asked for, until either ends.
async fn serve_channel(login: Rc<Login>, number: u32, request: Request) {
    let result = match request {
        Request::Terminal => serve_terminal(&login, number).await,
        Request::Script => serve_script(&login, number).await,
        Request::Command { line, has_terminal } => serve_command(&login, number, line, has_terminal).await,
        Request::Files => serve_files(&login, number).await,
    };
    let status = match result {
        Ok(has_failed) => u32::from(has_failed),
        Err(e) => {
            let why = format!("the shell failed: {e}\r\n");
            login.session.borrow_mut().show(number, why.as_bytes());
            1
        }
    };
    login.session.borrow_mut().finish(number, status);
    login.step();
}

/// Show `text` on the channel `number`.
fn show(login: &Rc<Login>, number: u32, text: &str) {
    if !text.is_empty() {
        login.session.borrow_mut().show(number, text.as_bytes());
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

/// Copy files for the client. Gives whether it broke the protocol.
async fn serve_files(login: &Rc<Login>, number: u32) -> Result<bool, String> {
    let mut sftp = Sftp::new(Store, login.held.clone());
    loop {
        let input = login.changed.until(|| {
            let mut session = login.session.borrow_mut();
            let input = session.take_input(number);
            let is_over = session.is_input_over(number) || session.is_closed(number);
            (!input.is_empty() || is_over).then_some(input)
        });
        let input = input.await;
        if input.is_empty() {
            return Ok(false);
        }
        // There is room for more.
        login.step();
        sftp.input(&input);
        loop {
            match sftp.answer().await {
                Ok(Some(answer)) => login.session.borrow_mut().show(number, &answer),
                Ok(None) => break,
                Err(e) => {
                    print(&format!("cannot copy files: {e}"));
                    return Ok(true);
                }
            }
            login.step();
            until_shown(login, number).await;
        }
    }
}

/// The files in the store, through its zones.
struct Store;

impl Store {
    /// The folder at `path`.
    fn folder(&self, path: &[String]) -> Result<Folder, String> {
        let (zone, path) = path.split_first().ok_or("this is no zone")?;
        let zone = match zone.as_str() {
            "system" => zones::system()?,
            "user" => zones::user()?,
            _ => return Err(format!("there is no zone {zone}")),
        };
        match path {
            [] => Ok(zone),
            path => zone.open_folder(&path.join("/")),
        }
    }

    /// The folder that `path` is in, and its name there.
    fn place<'a>(&self, path: &'a [String]) -> Result<(Folder, &'a str), String> {
        let (name, folder) = path.split_last().ok_or("this is no file")?;
        Ok((self.folder(folder)?, name))
    }
}

/// A file that the store sends.
struct Incoming {
    parts: StreamReader<u8>,
    /// How it ended, until that was asked.
    end: Option<FutureReader<Result<(), String>>>,
}

impl Reading for Incoming {
    async fn next(&mut self) -> Result<Option<Vec<u8>>, String> {
        while self.end.is_some() {
            let (result, part) = self.parts.read(Vec::with_capacity(MAX_PART)).await;
            if !part.is_empty() {
                return Ok(Some(part));
            }
            if result == StreamResult::Dropped
                && let Some(end) = self.end.take()
            {
                end.await?;
            }
        }
        Ok(None)
    }
}

/// A file that the store is sent. If this is dropped, `end` says that the
/// copy broke off, and the store leaves the file as it was.
struct Outgoing {
    parts: StreamWriter<u8>,
    end: FutureWriter<Result<(), String>>,
    /// What the store says once it is done.
    saved: oneshot::Receiver<Result<u32, String>>,
}

impl Saving for Outgoing {
    async fn add(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        if self.parts.write_all(bytes).await.is_empty() {
            return Ok(());
        }
        // The store takes no more.
        match (&mut self.saved).await {
            Ok(Err(e)) => Err(e),
            _ => Err("the store stopped".into()),
        }
    }

    async fn finish(self) -> Result<(), String> {
        drop(self.parts);
        // If the store took no more, `saved` says why.
        let _ = self.end.write(Ok(())).await;
        self.saved.await.map_err(|_| "the store stopped")??;
        Ok(())
    }
}

impl Files for Store {
    type Reading = Incoming;
    type Saving = Outgoing;

    fn now(&self) -> u64 {
        wall_clock::now()
    }

    fn entries(&self, path: &[String]) -> Result<Vec<Entry>, String> {
        let entries = self.folder(path)?.entries()?.into_iter().map(|entry| Entry {
            name: entry.name,
            size: entry.file.map(|file| file.size),
            modified: entry.modified,
        });
        Ok(entries.collect())
    }

    async fn read(&self, path: &[String]) -> Result<Incoming, String> {
        let (folder, name) = self.place(path)?;
        let (parts, end) = folder.open_file(name, false)?.read().await?;
        Ok(Incoming {
            parts,
            end: Some(end),
        })
    }

    fn save(&self, path: &[String]) -> Result<Outgoing, String> {
        let (folder, name) = self.place(path)?;
        let name = name.to_string();
        let (parts, all_parts) = wit_stream::new();
        let (end, ending) = wit_future::new(|| Err("the copy broke off".into()));
        let (done, saved) = oneshot::channel();
        wit_bindgen::spawn_local(async move {
            // Nobody waits for it if the copy broke off.
            let _ = done.send(folder.save(name, (all_parts, ending)).await);
        });
        Ok(Outgoing { parts, end, saved })
    }

    fn make_folder(&self, path: &[String]) -> Result<(), String> {
        let (folder, name) = self.place(path)?;
        folder.create_folder(name)?;
        Ok(())
    }

    fn remove(&self, path: &[String]) -> Result<(), String> {
        let (folder, name) = self.place(path)?;
        folder.remove(name)
    }

    fn rename(&self, from: &[String], to: &[String]) -> Result<(), String> {
        if from[0] != to[0] {
            return Err("a file cannot move to another zone".into());
        }
        self.folder(&from[..1])?
            .rename(&from[1..].join("/"), &to[1..].join("/"), false)
    }
}

/// A shell without a terminal, for the lines that the client sends. Gives
/// whether the last one failed.
async fn serve_script(login: &Rc<Login>, number: u32) -> Result<bool, String> {
    let shell = shells::open(false).await?;
    let mut is_all_read = false;
    let mut input = VecDeque::new();
    let mut shown = shell.typed(vec![]).await?;
    loop {
        shown = run_line(login, number, &shell, shown, false).await?;
        if shown.doing == Doing::Over {
            return Ok(shown.has_failed);
        }
        if login.session.borrow().is_closed(number) {
            return Ok(true);
        }
        let line = login.changed.until(|| {
            let mut session = login.session.borrow_mut();
            if !is_all_read {
                input.extend(session.take_input(number));
                is_all_read = session.is_input_over(number);
            }
            next_line(&mut input, is_all_read)
        });
        shown = match line.await {
            Line::Next(line) => shell.enter(line).await?,
            Line::End => shell.end_input().await?,
        };
    }
}

/// A shell for the command `line`. If the client `has_terminal`, that is raw:
/// it shows lines as they are, and Ctrl-C comes as a byte. Gives whether the
/// command failed.
async fn serve_command(
    login: &Rc<Login>,
    number: u32,
    line: String,
    has_terminal: bool,
) -> Result<bool, String> {
    let shell = shells::open(false).await?;
    let greeting = shell.typed(vec![]).await?;
    show_lines(login, number, &greeting, has_terminal);
    let entered = shell.enter(line).await?;
    let shown = run_line(login, number, &shell, entered, has_terminal).await?;
    Ok(shown.has_failed)
}

/// Show `shown`, and what `shell` does after it, until it waits or is over:
/// what it answered last.
async fn run_line(
    login: &Rc<Login>,
    number: u32,
    shell: &Shell,
    mut shown: Shown,
    has_terminal: bool,
) -> Result<Shown, String> {
    loop {
        show_lines(login, number, &shown, has_terminal);
        until_shown(login, number).await;
        if shown.doing != Doing::Running {
            return Ok(shown);
        }
        let is_stopped = {
            let mut session = login.session.borrow_mut();
            session.is_closed(number) || has_terminal && session.take_input(number).contains(&CTRL_C)
        };
        shown = match is_stopped {
            true => shell.typed(vec![CTRL_C]).await?,
            false => shell.more().await?,
        };
    }
}

/// Show `shown` on the channel `number`, whose terminal, if the client
/// `has_terminal`, needs to be told to go back to the start of a line.
fn show_lines(login: &Rc<Login>, number: u32, shown: &Shown, has_terminal: bool) {
    let text = match has_terminal {
        true => shown.text.replace('\n', "\r\n"),
        false => shown.text.clone(),
    };
    show(login, number, &text);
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

/// A shell on a client's terminal.
struct Terminal<'a> {
    login: &'a Rc<Login>,
    number: u32,
    shell: Shell,
    doing: Cell<Doing>,
    /// Whether the shell is taking what was typed. It does so in order, and
    /// `doing` is what it answered last.
    is_typing: Cell<bool>,
}

/// A shell on a terminal. Gives whether its last command failed.
async fn serve_terminal(login: &Rc<Login>, number: u32) -> Result<bool, String> {
    let terminal = Terminal {
        login,
        number,
        shell: shells::open(true).await?,
        doing: Cell::new(Doing::Waiting),
        is_typing: Cell::new(false),
    };
    terminal.type_(vec![]).await?;
    // One passes on what is typed, also while the other runs a command, so
    // that Ctrl-C can stop it. If one fails, so does the other.
    let give_up = |result: Result<bool, String>| {
        if result.is_err() {
            terminal.doing.set(Doing::Over);
            login.changed.raise();
        }
        result
    };
    let (typed, ran) = join(
        async { give_up(terminal.pass_on().await.map(|()| false)) },
        async { give_up(terminal.run_commands().await) },
    )
    .await;
    typed?;
    ran
}

impl Terminal<'_> {
    /// Pass `bytes` on to the shell, and show what it answers.
    async fn type_(&self, bytes: Vec<u8>) -> Result<(), String> {
        let changed = &self.login.changed;
        changed
            .until(|| (!self.is_typing.replace(true)).then_some(()))
            .await;
        let shown = self.shell.typed(bytes).await;
        self.is_typing.set(false);
        if let Ok(shown) = &shown {
            self.doing.set(shown.doing);
            show(self.login, self.number, &shown.text);
        }
        changed.raise();
        shown.map(|_| ())
    }

    /// Pass on what is typed, until the shell does nothing any more.
    async fn pass_on(&self) -> Result<(), String> {
        enum Typed {
            Bytes(Vec<u8>),
            End,
            Closed,
        }
        let Terminal { login, number, .. } = *self;
        let mut has_ended = false;
        loop {
            let typed = login.changed.until(|| {
                let mut session = login.session.borrow_mut();
                if self.doing.get() == Doing::Over || session.is_closed(number) {
                    return Some(Typed::Closed);
                }
                let bytes = session.take_input(number);
                if !bytes.is_empty() {
                    return Some(Typed::Bytes(bytes));
                }
                (!has_ended && session.is_input_over(number)).then_some(Typed::End)
            });
            match typed.await {
                Typed::Bytes(bytes) => self.type_(bytes).await?,
                Typed::End => {
                    has_ended = true;
                    self.shell.end_input().await?;
                    // For what it does now.
                    self.type_(vec![]).await?;
                }
                Typed::Closed => {
                    // Stop what runs: nobody else can.
                    if self.doing.get() == Doing::Running {
                        self.type_(vec![CTRL_C]).await?;
                    }
                    return Ok(());
                }
            }
        }
    }

    /// Run what is entered, until the shell is over or the channel is closed.
    /// Gives whether the last command failed.
    async fn run_commands(&self) -> Result<bool, String> {
        let Terminal { login, number, .. } = *self;
        let mut has_failed = false;
        loop {
            let next = login.changed.until(|| match self.doing.get() {
                Doing::Waiting => login.session.borrow().is_closed(number).then_some(Doing::Over),
                doing => Some(doing),
            });
            if next.await != Doing::Running {
                return Ok(has_failed);
            }
            let shown = self.shell.more().await?;
            show(login, number, &shown.text);
            has_failed = shown.has_failed;
            // More may have been typed since the shell answered.
            self.type_(vec![]).await?;
            until_shown(login, number).await;
        }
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
