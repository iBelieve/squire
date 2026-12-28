//! The machine that egress runs on. Its network is this machine's: a DNS server
//! that says that every name is 127.0.0.1, and TCP to there.

use crate::compiled;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::OnceLock;
use std::task::Poll;
use std::time::{Duration, Instant};
use wasmtime::component::{Accessor, Component, HasSelf, Linker, Resource, ResourceAny, ResourceTable};
use wasmtime::{Engine, Store};

/// How long a read waits for the server, in seconds.
const PATIENCE: u32 = 30;

mod bindings {
    wasmtime::component::bindgen!({
        inline: "
            package squire:tls-tests;
            world machine {
                import squire:console/console@0.1.0;
                import squire:clock/clock@0.1.0;
                import squire:clock/wall-clock@0.1.0;
                import squire:random/entropy@0.1.0;
                import squire:net/sockets@0.1.0;
                import squire:link/optional@0.1.0;
                export run: async func(args: list<string>) -> result<_, string>;
                export squire:net/egress@0.1.0;
            }
        ",
        path: [
            "../../wit/clock.wit",
            "../../wit/console.wit",
            "../../wit/link.wit",
            "../../wit/gen/squire-net.wit",
            "../../wit/gen/squire-random.wit",
        ],
        world: "squire:tls-tests/machine",
        with: {
            "squire:net/sockets.tcp-connection": super::Tcp,
            "squire:net/sockets.udp-socket": super::Udp,
        },
        exports: { default: async | store },
    });
}

use bindings::squire::clock::{clock, wall_clock};
use bindings::squire::console::console;
use bindings::squire::link::optional;
use bindings::squire::net::sockets;
use bindings::squire::random::entropy;

const DNS: sockets::Ipv4Address = sockets::Ipv4Address {
    a: 10,
    b: 0,
    c: 0,
    d: 1,
};

/// A stream, and whether it is over.
pub struct Tcp(TcpStream);

/// The answers that nobody has read yet.
#[derive(Default)]
pub struct Udp(Vec<sockets::Datagram>);

struct Host {
    lines: Vec<String>,
    table: ResourceTable,
    start: Instant,
    seconds: u64,
}

impl console::Host for Host {
    fn print(&mut self, line: String) {
        self.lines.push(line);
    }
}

impl clock::Host for Host {
    fn now(&mut self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }
}

impl wall_clock::Host for Host {
    fn now(&mut self) -> u64 {
        self.seconds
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

impl Tcp {
    /// What came, up to `max` bytes: None once it is over.
    fn take(&mut self, max: u32) -> Result<Option<Vec<u8>>, String> {
        let mut bytes = vec![0; max as usize];
        match self.0.read(&mut bytes) {
            Ok(0) => Ok(None),
            Ok(count) => {
                bytes.truncate(count);
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(Some(Vec::new())),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Let others work, and the network.
async fn wait_a_little() {
    std::thread::sleep(Duration::from_micros(100));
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

impl sockets::HostTcpConnection for Host {
    fn send(&mut self, tcp: Resource<Tcp>, bytes: Vec<u8>) -> Result<u32, String> {
        match self.table.get_mut(&tcp).unwrap().0.write(&bytes) {
            Ok(count) => Ok(count as u32),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
            Err(e) => Err(e.to_string()),
        }
    }

    fn take(&mut self, tcp: Resource<Tcp>, max: u32) -> Result<Option<Vec<u8>>, String> {
        self.table.get_mut(&tcp).unwrap().take(max)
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

impl sockets::HostTcpConnectionWithStore<Host> for HasSelf<Host> {
    async fn established(_: &Accessor<Host, Self>, _: Resource<Tcp>) -> Result<bool, String> {
        Ok(true)
    }

    async fn has_room(_: &Accessor<Host, Self>, _: Resource<Tcp>) -> Result<bool, String> {
        wait_a_little().await;
        Ok(true)
    }

    async fn receive(
        host: &Accessor<Host, Self>,
        tcp: Resource<Tcp>,
        max: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        for _ in 0..1000 {
            let got = host.with(|mut access| access.get().table.get_mut(&tcp).unwrap().take(max))?;
            if got.as_ref().is_none_or(|bytes| !bytes.is_empty()) {
                return Ok(got);
            }
            wait_a_little().await;
        }
        Ok(Some(Vec::new()))
    }
}

impl sockets::HostUdpSocket for Host {
    fn drop(&mut self, udp: Resource<Udp>) -> wasmtime::Result<()> {
        self.table.delete(udp)?;
        Ok(())
    }
}

impl sockets::HostUdpSocketWithStore<Host> for HasSelf<Host> {
    async fn send_to(
        host: &Accessor<Host, Self>,
        udp: Resource<Udp>,
        address: sockets::Ipv4Address,
        port: u16,
        query: Vec<u8>,
    ) -> Result<(), String> {
        // The same question, one answer, and its record.
        let mut data = query;
        data[2..8].copy_from_slice(&[0x81, 0x80, 0, 1, 0, 1]);
        data.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 127, 0, 0, 1]);
        host.with(|mut access| {
            let answers = &mut access.get().table.get_mut(&udp).unwrap().0;
            answers.push(sockets::Datagram { address, port, data });
        });
        Ok(())
    }

    async fn receive_from(
        host: &Accessor<Host, Self>,
        udp: Resource<Udp>,
    ) -> Result<Option<sockets::Datagram>, String> {
        wait_a_little().await;
        Ok(host.with(|mut access| access.get().table.get_mut(&udp).unwrap().0.pop()))
    }
}

impl sockets::Host for Host {
    fn tcp_connect(&mut self, _: sockets::Ipv4Address, port: u16) -> Result<Resource<Tcp>, String> {
        let stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
        stream.set_nonblocking(true).unwrap();
        stream.set_nodelay(true).unwrap();
        Ok(self.table.push(Tcp(stream)).unwrap())
    }

    fn udp_bind(&mut self) -> Result<Resource<Udp>, String> {
        Ok(self.table.push(Udp::default()).unwrap())
    }
}

impl sockets::HostWithStore<Host> for HasSelf<Host> {
    async fn current_settings(_: &Accessor<Host, Self>) -> Result<Option<sockets::Settings>, String> {
        Ok(Some(sockets::Settings {
            address: DNS,
            prefix_len: 24,
            gateway: None,
            dns_servers: vec![DNS],
        }))
    }
}

/// Egress, running.
pub struct Machine {
    store: Store<Host>,
    egress: bindings::Machine,
}

impl Machine {
    /// Start it at a time in seconds since 1970, with this configuration.
    pub fn start(seconds: u64, config: &[&str]) -> Machine {
        static PROGRAM: OnceLock<(Engine, Component)> = OnceLock::new();
        let (engine, component) = PROGRAM.get_or_init(|| compiled("components/egress"));
        let mut linker = Linker::new(engine);
        bindings::Machine::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host).unwrap();
        let host = Host {
            lines: Vec::new(),
            table: ResourceTable::new(),
            start: Instant::now(),
            seconds,
        };
        let mut store = Store::new(engine, host);
        // Nothing moves the engine's epoch on.
        store.set_epoch_deadline(1);
        let start = bindings::Machine::instantiate_async(&mut store, component, &linker);
        let egress = futures::executor::block_on(start).unwrap();
        let mut machine = Machine { store, egress };
        let words = ["egress"].iter().chain(config).map(|word| word.to_string());
        let words: Vec<String> = words.collect();
        machine
            .run(async |store, egress| egress.call_run(store, words).await.unwrap())
            .unwrap();
        machine
    }

    fn run<T>(&mut self, work: impl AsyncFnOnce(&Accessor<Host>, &bindings::Machine) -> T) -> T {
        let egress = &self.egress;
        let work = self.store.run_concurrent(async |store| work(store, egress).await);
        futures::executor::block_on(work).expect("egress trapped")
    }

    /// What it printed last.
    pub fn last_line(&self) -> &str {
        self.store.data().lines.last().map_or("", String::as_str)
    }

    /// Connect to `host` on `port`.
    pub fn connect(&mut self, host: &str, port: u16) -> Result<Connection, String> {
        let host = host.to_string();
        self.run(async |store, egress| {
            let egress = egress.squire_net_egress();
            egress.call_connect(store, host, port).await.unwrap()
        })
        .map(Connection)
    }

    pub fn write(&mut self, to: &Connection, bytes: &[u8]) -> Result<(), String> {
        let bytes = bytes.to_vec();
        self.run(async |store, egress| {
            let connection = egress.squire_net_egress().connection();
            connection.call_write(store, to.0, bytes).await.unwrap()
        })
    }

    /// What the server sent next.
    pub fn read(&mut self, from: &Connection) -> Result<Option<Vec<u8>>, String> {
        self.run(async |store, egress| {
            let connection = egress.squire_net_egress().connection();
            connection.call_read(store, from.0, PATIENCE).await.unwrap()
        })
    }

    /// All that the server sends until it has sent `count` bytes, or ended TLS.
    pub fn read_all(&mut self, from: &Connection, count: usize) -> Result<Vec<u8>, String> {
        let mut all = Vec::new();
        while all.len() < count {
            let Some(bytes) = self.read(from)? else { break };
            all.extend(bytes);
        }
        Ok(all)
    }

    /// Drop it, as a program does that is done with it.
    pub fn drop(&mut self, connection: Connection) {
        futures::executor::block_on(connection.0.resource_drop_async(&mut self.store)).unwrap();
    }

    pub fn close(&mut self, connection: &Connection) -> Result<(), String> {
        self.run(async |store, egress| {
            let egress = egress.squire_net_egress().connection();
            egress.call_close(store, connection.0).await.unwrap()
        })
    }
}

/// A TLS connection that egress keeps.
pub struct Connection(ResourceAny);
