//! The machine that the stack runs on: its driver, clock and entropy.

use crate::cable::{Cable, Faults};
use crate::tap::{Kind, Tap};
use crate::{LINUX, STACK};
use squire_engine::Tier;
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};
use wasmtime::component::{Accessor, Component, HasSelf, Linker, ResourceAny};
use wasmtime::{Engine, Result, Store};

mod bindings {
    wasmtime::component::bindgen!({
        inline: "
            package squire:net-tests;
            world exports {
                import squire:console/console@0.1.0;
                import squire:clock/clock@0.1.0;
                import squire:clock/timer@0.1.0;
                import squire:random/entropy@0.1.0;
                import squire:ethernet/link@0.1.0;
                import squire:link/optional@0.1.0;
                export squire:net/sockets@0.1.0;
                export squire:net/listen@0.1.0;
                export run: async func(args: list<string>) -> result<_, string>;
            }
        ",
        path: [
            "../../wit/clock.wit",
            "../../wit/console.wit",
            "../../wit/link.wit",
            "../../wit/gen/squire-ethernet.wit",
            "../../wit/gen/squire-net.wit",
            "../../wit/gen/squire-random.wit",
        ],
        world: "squire:net-tests/exports",
        exports: { default: async | store },
    });
}

use bindings::exports::squire::net::{listen, sockets};
use bindings::squire::{
    clock::clock, clock::timer, console::console, ethernet::link, link::optional, random::entropy,
};

/// What waits for time to pass, or for a frame.
type Waiting = Arc<Mutex<Vec<Waker>>>;

struct Host {
    cable: Arc<Mutex<Cable>>,
    waiting: Waiting,
    start: Instant,
}

impl console::Host for Host {
    fn print(&mut self, line: String) {
        println!("[netstack] {line}");
    }
}

impl clock::Host for Host {
    fn now(&mut self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }
}

impl timer::Host for Host {}

impl timer::HostWithStore<Host> for HasSelf<Host> {
    async fn wait_for(host: &Accessor<Host, Self>, ns: u64) {
        let waiting = host.with(|mut access| access.get().waiting.clone());
        // None is later than there is a time for.
        let end = Instant::now().checked_add(Duration::from_nanos(ns));
        until(&waiting, || end.is_some_and(|end| Instant::now() >= end)).await;
    }
}

impl entropy::Host for Host {
    fn read(&mut self, len: u32) -> Result<Vec<u8>, String> {
        Ok((0..len).map(|i| i as u8).collect())
    }
}

/// The stack can do without its driver on a machine without a card.
impl optional::Host for Host {
    fn is_available(&mut self, _: String) -> bool {
        true
    }

    fn why_missing(&mut self, _: String) -> optional::Missing {
        unreachable!("nothing is missing")
    }
}

impl link::Host for Host {
    fn mac(&mut self) -> Result<Vec<u8>, String> {
        Ok(vec![2, 0, 0, 0, 0, 2])
    }

    fn send(&mut self, frame: Vec<u8>) -> Result<bool, String> {
        assert!((14..=1514).contains(&frame.len()), "a frame's size");
        self.cable.lock().unwrap().send(frame);
        Ok(true)
    }

    fn receive(&mut self) -> Result<link::Received, String> {
        let mut cable = self.cable.lock().unwrap();
        Ok(link::Received {
            frames: cable.receive(),
            so_far: cable.given,
        })
    }
}

impl link::HostWithStore<Host> for HasSelf<Host> {
    async fn arrival(host: &Accessor<Host, Self>, seen: u64) -> Result<(), String> {
        let (cable, waiting) = host.with(|mut access| {
            let host = access.get();
            (host.cable.clone(), host.waiting.clone())
        });
        until(&waiting, || {
            let cable = cable.lock().unwrap();
            cable.given != seen || cable.has_arrived()
        })
        .await;
        Ok(())
    }
}

/// Wait until `is_done`.
async fn until(waiting: &Waiting, mut is_done: impl FnMut() -> bool) {
    poll_fn(|cx| {
        if is_done() {
            return Poll::Ready(());
        }
        waiting.lock().unwrap().push(cx.waker().clone());
        Poll::Pending
    })
    .await;
}

/// The stack, compiled as for the device.
fn program() -> &'static (Engine, Component) {
    static PROGRAM: OnceLock<(Engine, Component)> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = lang::package::Source::load(&root.join("components/netstack")).unwrap();
        let wasm = lang::wit::component(source, &root.join("wit")).unwrap();
        let engine = Engine::new(&Tier::Optimized.config(None).unwrap()).unwrap();
        let component = Component::new(&engine, wasm).unwrap();
        (engine, component)
    })
}

/// A machine that runs the stack, with a cable to this one.
pub struct Machine {
    store: Store<Host>,
    instance: Arc<bindings::Exports>,
}

impl Machine {
    /// Start one, with an address. An error if this program may not make a
    /// network interface. `seed` decides which frames things happen to, and
    /// `mtu` is the largest packet that Linux sends over the cable whole.
    pub fn start(faults: Faults, seed: u64, mtu: i32) -> io::Result<Machine> {
        let tap = Tap::new(Kind::Tap, "squire0", LINUX, [255, 255, 255, 0], mtu)?;
        let cable = Arc::new(Mutex::new(Cable::new(tap, seed)));
        let (engine, component) = program();
        let mut linker = Linker::new(engine);
        bindings::Exports::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host).unwrap();
        let host = Host {
            cable: cable.clone(),
            waiting: Waiting::default(),
            start: Instant::now(),
        };
        let mut store = Store::new(engine, host);
        // Nothing moves the engine's epoch on.
        store.set_epoch_deadline(1);
        let start = bindings::Exports::instantiate_async(&mut store, component, &linker);
        let instance = Arc::new(finish(&cable, &Waiting::default(), start).unwrap());
        // It runs in the background, as in the kernel.
        let runs = instance.clone();
        let run = async move |store: &Accessor<Host>| {
            let end = runs.call_run(store, vec!["netstack".into()]).await?;
            panic!("the stack stopped: {end:?}")
        };
        store.spawn(run).unwrap();
        let mut machine = Machine { store, instance };
        machine.run(async |guest| {
            let sockets = guest.exports.squire_net_sockets();
            let settings = loop {
                if let Some(settings) = sockets.call_current_settings(guest.store).await.unwrap().unwrap() {
                    break settings;
                }
            };
            assert_eq!((bytes(settings.address), settings.prefix_len), (STACK, 24));
            assert_eq!(settings.gateway.map(bytes), Some(LINUX));
            assert!(settings.dns_servers.into_iter().map(bytes).eq([LINUX]));
        });
        cable.lock().unwrap().faults = faults;
        Ok(machine)
    }

    /// Run `work`, which uses the stack, until it is done.
    pub fn run<T>(&mut self, work: impl AsyncFnOnce(&Guest) -> T) -> T {
        let (cable, waiting) = (self.store.data().cable.clone(), self.store.data().waiting.clone());
        let exports = &*self.instance;
        let work = self.store.run_concurrent(async |store| {
            let guest = Guest {
                store,
                exports,
                waiting: waiting.clone(),
                cable: cable.clone(),
            };
            work(&guest).await
        });
        finish(&cable, &waiting, work).expect("the stack trapped")
    }
}

/// What `work` gives. Whenever it waits, `cable` is looked after, and then
/// what is `waiting` looks again.
fn finish<T>(cable: &Mutex<Cable>, waiting: &Waiting, work: impl Future<Output = T>) -> T {
    struct Flag(AtomicBool);
    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
    let mut work = pin!(work);
    let flag = Arc::new(Flag(AtomicBool::new(false)));
    let waker = Waker::from(flag.clone());
    loop {
        if let Poll::Ready(done) = work.as_mut().poll(&mut Context::from_waker(&waker)) {
            return done;
        }
        {
            let mut cable = cable.lock().unwrap();
            cable.carry();
            if !flag.0.load(Ordering::Acquire) && !cable.has_arrived() {
                cable.tap.wait(1);
                cable.carry();
            }
        }
        for waker in std::mem::take(&mut *waiting.lock().unwrap()) {
            waker.wake();
        }
        // It is polled next in any case.
        flag.0.store(false, Ordering::Release);
    }
}

fn address(of: SocketAddr) -> sockets::Ipv4Address {
    let IpAddr::V4(address) = of.ip() else {
        panic!("the stack only knows IPv4");
    };
    let [a, b, c, d] = address.octets();
    sockets::Ipv4Address { a, b, c, d }
}

fn bytes(address: sockets::Ipv4Address) -> [u8; 4] {
    [address.a, address.b, address.c, address.d]
}

/// What a caller of the stack has.
pub struct Guest<'a> {
    store: &'a Accessor<Host>,
    exports: &'a bindings::Exports,
    waiting: Waiting,
    cable: Arc<Mutex<Cable>>,
}

impl Guest<'_> {
    /// What happens to frames from now on.
    pub fn set_faults(&self, faults: Faults) {
        self.cable.lock().unwrap().faults = faults;
    }

    /// Wait until `is_done`. The stack runs meanwhile, also without a call.
    pub async fn until(&self, is_done: impl FnMut() -> bool) {
        until(&self.waiting, is_done).await;
    }

    pub async fn sleep(&self, time: Duration) {
        let end = Instant::now() + time;
        self.until(|| Instant::now() >= end).await;
    }

    pub async fn listen(&self, port: u16) -> Result<ResourceAny, String> {
        let listen = self.exports.squire_net_listen();
        listen.call_tcp_listen(self.store, port).await.unwrap()
    }

    /// The next connection to `listener`.
    pub async fn accept(&self, listener: ResourceAny) -> Result<Connection<'_>, String> {
        let listeners = self.exports.squire_net_listen().listener();
        loop {
            if let Some(handle) = listeners.call_accept(self.store, listener).await.unwrap()? {
                return Ok(Connection {
                    guest: self,
                    handle,
                    is_accepted: true,
                });
            }
        }
    }

    /// Connect to `to`, on Linux.
    pub async fn connect(&self, to: SocketAddr) -> Result<Connection<'_>, String> {
        let sockets = self.exports.squire_net_sockets();
        let connect = sockets.call_tcp_connect(self.store, address(to), to.port());
        let connection = Connection {
            guest: self,
            handle: connect.await.unwrap()?,
            is_accepted: false,
        };
        let connections = sockets.tcp_connection();
        while !connections
            .call_established(self.store, connection.handle)
            .await
            .unwrap()?
        {}
        Ok(connection)
    }

    pub async fn bind(&self) -> Result<ResourceAny, String> {
        let sockets = self.exports.squire_net_sockets();
        sockets.call_udp_bind(self.store).await.unwrap()
    }

    /// Send `data` to `to`, on Linux.
    pub async fn send_to(&self, socket: ResourceAny, to: SocketAddr, data: &[u8]) -> Result<(), String> {
        let sockets = self.exports.squire_net_sockets().udp_socket();
        let send = sockets.call_send_to(self.store, socket, address(to), to.port(), data.to_vec());
        send.await.unwrap()
    }

    /// The next datagram, and where on Linux it came from.
    pub async fn receive_from(&self, socket: ResourceAny) -> Result<(SocketAddr, Vec<u8>), String> {
        let sockets = self.exports.squire_net_sockets().udp_socket();
        loop {
            if let Some(datagram) = sockets.call_receive_from(self.store, socket).await.unwrap()? {
                let from = SocketAddr::from((bytes(datagram.address), datagram.port));
                return Ok((from, datagram.data));
            }
        }
    }

    pub async fn drop(&self, handle: ResourceAny) {
        handle.resource_drop_concurrent(self.store).await.unwrap();
    }
}

/// A connection of the stack's, either way.
pub struct Connection<'a> {
    guest: &'a Guest<'a>,
    handle: ResourceAny,
    is_accepted: bool,
}

impl Connection<'_> {
    fn sockets(&self) -> sockets::GuestTcpConnection<'_> {
        self.guest.exports.squire_net_sockets().tcp_connection()
    }

    fn listen(&self) -> listen::GuestAccepted<'_> {
        self.guest.exports.squire_net_listen().accepted()
    }

    /// What `receive` gives: bytes, none yet, or the end.
    pub async fn receive(&self, max: u32) -> Result<Option<Vec<u8>>, String> {
        let store = self.guest.store;
        let received = match self.is_accepted {
            true => self.listen().call_receive(store, self.handle, max).await,
            false => self.sockets().call_receive(store, self.handle, max).await,
        };
        received.unwrap()
    }

    /// All that comes until the peer closes its side.
    pub async fn receive_all(&self) -> Result<Vec<u8>, String> {
        let mut all = Vec::new();
        while let Some(more) = self.receive(65536).await? {
            all.extend(more);
        }
        Ok(all)
    }

    pub async fn send_all(&self, mut data: &[u8]) -> Result<(), String> {
        let store = self.guest.store;
        while !data.is_empty() {
            let part = data[..data.len().min(65536)].to_vec();
            let sent = match self.is_accepted {
                true => self.listen().call_send(store, self.handle, part).await,
                false => self.sockets().call_send(store, self.handle, part).await,
            };
            data = &data[sent.unwrap()? as usize..];
            if !data.is_empty() {
                match self.is_accepted {
                    true => self.listen().call_has_room(store, self.handle).await,
                    false => self.sockets().call_has_room(store, self.handle).await,
                }
                .unwrap()?;
            }
        }
        Ok(())
    }

    pub async fn close(&self) -> Result<(), String> {
        let store = self.guest.store;
        let closed = match self.is_accepted {
            true => self.listen().call_close(store, self.handle).await,
            false => self.sockets().call_close(store, self.handle).await,
        };
        closed.unwrap()
    }

    pub async fn drop(self) {
        self.guest.drop(self.handle).await;
    }

    /// Send back all that comes, until the peer closes.
    pub async fn echo(self) -> Result<(), String> {
        while let Some(data) = self.receive(65536).await? {
            self.send_all(&data).await?;
        }
        self.close().await?;
        self.drop().await;
        Ok(())
    }
}
