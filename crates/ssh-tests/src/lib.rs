//! Runs the SSH server (`components/ssh`) on the host, compiled as for the
//! device, for clients of this machine. Its shells and files are not Squire's:
//! see [`Shell`] and `sftp`.

use futures::StreamExt;
use futures::channel::mpsc;
use squire_engine::Tier;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};
use wasmtime::component::{
    Accessor, Component, Destination, FutureReader, HasSelf, Linker, Resource, ResourceTable, Source,
    StreamConsumer, StreamProducer, StreamReader, StreamResult, VecBuffer,
};
use wasmtime::{Engine, Store, StoreContextMut};

mod bindings {
    wasmtime::component::bindgen!({
        inline: "
            package squire:ssh-tests;
            world machine {
                import squire:console/console@0.1.0;
                import squire:clock/clock@0.1.0;
                import squire:clock/timer@0.1.0;
                import squire:random/entropy@0.1.0;
                import squire:net/listen@0.1.0;
                import squire:shells/shells@0.1.0;
                import squire:sftp/sftp@0.1.0;
                import squire:link/optional@0.1.0;
                export run: async func(args: list<string>) -> result<_, string>;
            }
        ",
        path: [
            "../../wit/clock.wit",
            "../../wit/console.wit",
            "../../wit/link.wit",
            "../../wit/gen/squire-net.wit",
            "../../wit/gen/squire-random.wit",
            "../../wit/gen/squire-sftp.wit",
            "../../wit/gen/squire-shells.wit",
        ],
        world: "squire:ssh-tests/machine",
        with: {
            "squire:net/listen.listener": super::Port,
            "squire:net/listen.accepted": super::Tcp,
            "squire:shells/shells.shell": super::Shell,
        },
        exports: { default: async },
    });
}

use bindings::squire::clock::{clock, timer};
use bindings::squire::link::optional;
use bindings::squire::net::listen;
use bindings::squire::random::entropy;
use bindings::squire::sftp::sftp;
use bindings::squire::shells::shells::{self, Doing, Shown};

pub struct Port(TcpListener);

pub struct Tcp(TcpStream);

/// A shell with a few commands: `echo TEXT`, `count N`, which shows the numbers
/// below N, a thousand at a time, `false`, `wait`, which only Ctrl-C ends, and
/// `exit`. On a terminal it shows what is typed.
#[derive(Default)]
pub struct Shell {
    is_terminal: bool,
    typed: String,
    entered: Option<String>,
    /// The numbers to show next.
    counts: std::ops::Range<usize>,
    waits: bool,
    is_over: bool,
    has_failed: bool,
    answers: u64,
}

impl Shell {
    fn shown(&mut self, text: String) -> Shown {
        let is_busy = self.entered.is_some() || !self.counts.is_empty() || self.waits;
        let doing = match (is_busy, self.is_over) {
            (true, _) => Doing::Running,
            (_, true) => Doing::Over,
            _ => Doing::Waiting,
        };
        let has_failed = self.has_failed;
        let number = self.answers;
        self.answers += 1;
        Shown {
            text,
            doing,
            has_failed,
            unread: Vec::new(),
            number,
        }
    }

    fn typed(&mut self, bytes: Vec<u8>) -> Shown {
        let mut echo = String::new();
        for byte in bytes {
            match byte {
                3 => {
                    self.entered = None;
                    self.counts = 0..0;
                    self.waits = false;
                    self.has_failed = true;
                    echo.push_str("^C\r\n");
                }
                b'\r' => {
                    self.entered = Some(std::mem::take(&mut self.typed));
                    echo.push_str("\r\n");
                }
                _ => {
                    self.typed.push(byte.into());
                    echo.push(byte.into());
                }
            }
        }
        self.shown(if self.is_terminal { echo } else { String::new() })
    }

    fn more(&mut self) -> Shown {
        if let Some(line) = self.entered.take() {
            let (command, rest) = line.split_once(' ').unwrap_or((&line, ""));
            self.has_failed = command == "false";
            match command {
                "echo" => return self.shown(format!("{rest}\n")),
                "count" => self.counts = 0..rest.parse().unwrap(),
                "wait" => self.waits = true,
                "exit" => self.is_over = true,
                _ => {}
            }
        }
        let next = self.counts.start..self.counts.end.min(self.counts.start + 1000);
        self.counts.start = next.end;
        self.shown(next.map(|number| format!("{number}\n")).collect())
    }
}

struct Host {
    table: ResourceTable,
    start: Instant,
    /// The port, until the server has it.
    port: Option<TcpListener>,
}

impl bindings::squire::console::console::Host for Host {
    fn print(&mut self, line: String) {
        eprintln!("[ssh] {line}");
    }
}

impl clock::Host for Host {
    fn now(&mut self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }
}

impl timer::Host for Host {}

impl timer::HostWithStore<Host> for HasSelf<Host> {
    async fn wait_for(_: &Accessor<Host, Self>, nanoseconds: u64) {
        let end = Instant::now() + Duration::from_nanos(nanoseconds);
        while Instant::now() < end {
            wait_a_little().await;
        }
    }
}

impl entropy::Host for Host {
    fn read(&mut self, len: u32) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; len as usize];
        let mut source = std::fs::File::open("/dev/urandom").map_err(|e| e.to_string())?;
        source.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        Ok(bytes)
    }
}

impl optional::Host for Host {
    fn is_available(&mut self, _: String) -> bool {
        true
    }

    fn why_missing(&mut self, _: String) -> optional::Missing {
        unreachable!("nothing is missing")
    }
}

/// Let others work, and the network.
async fn wait_a_little() {
    std::thread::sleep(Duration::from_micros(50));
    let mut is_done = false;
    std::future::poll_fn(|cx| {
        cx.waker().wake_by_ref();
        match std::mem::replace(&mut is_done, true) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    })
    .await;
}

/// None if `result` says that there is nothing now.
fn unless_blocked<T>(result: std::io::Result<T>) -> Result<Option<T>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

impl listen::HostListener for Host {
    fn drop(&mut self, port: Resource<Port>) -> wasmtime::Result<()> {
        self.table.delete(port)?;
        Ok(())
    }
}

impl listen::HostListenerWithStore<Host> for HasSelf<Host> {
    async fn accept(
        host: &Accessor<Host, Self>,
        port: Resource<Port>,
    ) -> Result<Option<Resource<Tcp>>, String> {
        wait_a_little().await;
        host.with(|mut access| {
            let table = &mut access.get().table;
            let Some((stream, _)) = unless_blocked(table.get(&port).unwrap().0.accept())? else {
                return Ok(None);
            };
            stream.set_nonblocking(true).unwrap();
            stream.set_nodelay(true).unwrap();
            Ok(Some(table.push(Tcp(stream)).unwrap()))
        })
    }
}

impl listen::HostAccepted for Host {
    fn peer(&mut self, tcp: Resource<Tcp>) -> Result<String, String> {
        let peer = self.table.get(&tcp).unwrap().0.peer_addr();
        peer.map(|address| address.to_string()).map_err(|e| e.to_string())
    }

    fn send(&mut self, tcp: Resource<Tcp>, bytes: Vec<u8>) -> Result<u32, String> {
        let sent = self.table.get_mut(&tcp).unwrap().0.write(&bytes);
        Ok(unless_blocked(sent)?.unwrap_or(0) as u32)
    }

    fn close(&mut self, tcp: Resource<Tcp>) -> Result<(), String> {
        let _ = self.table.get(&tcp).unwrap().0.shutdown(Shutdown::Write);
        Ok(())
    }

    fn drop(&mut self, tcp: Resource<Tcp>) -> wasmtime::Result<()> {
        self.table.delete(tcp)?;
        Ok(())
    }
}

impl listen::HostAcceptedWithStore<Host> for HasSelf<Host> {
    async fn has_room(_: &Accessor<Host, Self>, _: Resource<Tcp>) -> Result<bool, String> {
        wait_a_little().await;
        Ok(true)
    }

    async fn receive(
        host: &Accessor<Host, Self>,
        tcp: Resource<Tcp>,
        max: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        let mut bytes = vec![0; max as usize];
        for _ in 0..1000 {
            let got = host.with(|mut access| {
                let tcp = access.get().table.get_mut(&tcp).unwrap();
                unless_blocked(tcp.0.read(&mut bytes))
            })?;
            if let Some(count) = got {
                bytes.truncate(count);
                return Ok(Some(bytes).filter(|bytes| !bytes.is_empty()));
            }
            wait_a_little().await;
        }
        Ok(Some(Vec::new()))
    }
}

impl listen::Host for Host {
    fn tcp_listen(&mut self, _: u16) -> Result<Resource<Port>, String> {
        let port = self.port.take().ok_or("the port is gone")?;
        Ok(self.table.push(Port(port)).unwrap())
    }
}

impl shells::HostShell for Host {
    fn drop(&mut self, shell: Resource<Shell>) -> wasmtime::Result<()> {
        self.table.delete(shell)?;
        Ok(())
    }
}

/// Have a shell do something, after others worked.
async fn with_shell(
    host: &Accessor<Host, HasSelf<Host>>,
    shell: Resource<Shell>,
    work: impl FnOnce(&mut Shell) -> Shown,
) -> Result<Shown, String> {
    wait_a_little().await;
    Ok(host.with(|mut access| work(access.get().table.get_mut(&shell).unwrap())))
}

impl shells::HostShellWithStore<Host> for HasSelf<Host> {
    async fn typed(
        host: &Accessor<Host, Self>,
        shell: Resource<Shell>,
        bytes: Vec<u8>,
    ) -> Result<Shown, String> {
        with_shell(host, shell, |shell| shell.typed(bytes)).await
    }

    async fn enter(
        host: &Accessor<Host, Self>,
        shell: Resource<Shell>,
        line: String,
    ) -> Result<Shown, String> {
        let enter = |shell: &mut Shell| {
            shell.entered = Some(line);
            shell.shown(String::new())
        };
        with_shell(host, shell, enter).await
    }

    async fn end_input(host: &Accessor<Host, Self>, shell: Resource<Shell>) -> Result<Shown, String> {
        let end = |shell: &mut Shell| {
            shell.is_over = true;
            shell.shown(String::new())
        };
        with_shell(host, shell, end).await
    }

    async fn more(host: &Accessor<Host, Self>, shell: Resource<Shell>) -> Result<Shown, String> {
        with_shell(host, shell, Shell::more).await
    }
}

impl shells::Host for Host {}

impl shells::HostWithStore<Host> for HasSelf<Host> {
    async fn open(host: &Accessor<Host, Self>, is_terminal: bool) -> Result<Resource<Shell>, String> {
        let shell = Shell {
            is_terminal,
            ..Shell::default()
        };
        Ok(host.with(|mut access| access.get().table.push(shell).unwrap()))
    }
}

impl sftp::Host for Host {}

type Bytes = (StreamReader<u8>, FutureReader<Result<(), String>>);

impl sftp::HostWithStore<Host> for HasSelf<Host> {
    /// What the client sends comes back.
    async fn serve(host: &Accessor<Host, Self>, (requests, _): Bytes) -> Result<Bytes, String> {
        let (to, from) = mpsc::channel(1);
        host.with(|mut access| {
            requests.pipe(&mut access, Taker(to))?;
            let answers = StreamReader::new(&mut access, Giver(from))?;
            let end = FutureReader::new(&mut access, async { wasmtime::error::Ok(Ok(())) })?;
            Ok((answers, end))
        })
        .map_err(|e: wasmtime::Error| e.to_string())
    }
}

/// Passes on what a stream has, a part at a time.
struct Taker(mpsc::Sender<Vec<u8>>);

impl<D: 'static> StreamConsumer<D> for Taker {
    type Item = u8;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        source: Source<'_, u8>,
        _finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        ready!(self.0.poll_ready(cx))?;
        let mut source = source.as_direct(store);
        let bytes = source.remaining()?.to_vec();
        source.mark_read(bytes.len());
        if !bytes.is_empty() {
            self.0.start_send(bytes)?;
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

/// Gives what a [`Taker`] took.
struct Giver(mpsc::Receiver<Vec<u8>>);

impl<D> StreamProducer<D> for Giver {
    type Item = u8;
    type Buffer = VecBuffer<u8>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        _: StoreContextMut<'a, D>,
        mut destination: Destination<'a, u8, VecBuffer<u8>>,
        _finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let Some(part) = ready!(self.0.poll_next_unpin(cx)) else {
            return Poll::Ready(Ok(StreamResult::Dropped));
        };
        destination.set_buffer(part.into());
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

/// Start a server for clients of this machine, which runs until the process ends:
/// its port. `config` is as `components/ssh/keys.sq` says.
pub fn serve(config: String) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || futures::executor::block_on(run(listener, config)));
    port
}

async fn run(port: TcpListener, config: String) {
    static PROGRAM: OnceLock<(Engine, Component)> = OnceLock::new();
    let (engine, component) = PROGRAM.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = lang::package::Source::load(&root.join("components/ssh")).unwrap();
        let wasm = lang::wit::component(source, &root.join("wit")).unwrap();
        let engine = Engine::new(&Tier::Optimized.config(None).unwrap()).unwrap();
        let component = Component::new(&engine, wasm).unwrap();
        (engine, component)
    });
    let mut linker = Linker::new(engine);
    bindings::Machine::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host).unwrap();
    let host = Host {
        table: ResourceTable::new(),
        start: Instant::now(),
        port: Some(port),
    };
    let mut store = Store::new(engine, host);
    // Nothing moves the engine's epoch on.
    store.set_epoch_deadline(1);
    let server = bindings::Machine::instantiate_async(&mut store, component, &linker)
        .await
        .unwrap();
    let args = vec!["ssh".to_string(), config];
    let end = store
        .run_concurrent(async |store| server.call_run(store, args).await)
        .await;
    panic!("the server ended: {end:?}");
}
