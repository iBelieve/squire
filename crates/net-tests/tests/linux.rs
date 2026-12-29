//! The network stack and Linux's, at two ends of a cable.
//!
//! Making the cable takes root. So each test runs itself again, as root and
//! with a network of its own, which goes when it ends, however it does.
//! Where that does not work they are skipped, unless `SQUIRE_REQUIRE_JUDGES=1`
//! (as in CI).
#![cfg(target_os = "linux")]

use futures::future::{join, join_all, select};
use squire_net_tests::{FAR, Far, Faults, Guest, LINUX, Machine, STACK};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::FromRawFd;
use std::pin::pin;
use std::process::Command;
use std::thread::{JoinHandle, spawn};
use std::time::{Duration, Instant};

/// Set in the runs that are root.
const IS_ROOT: &str = "SQUIRE_TEST_IS_ROOT";

const GOOD: Faults = Faults {
    lost: 0,
    repeated: 0,
    late: 0,
    forged: 0,
    silent: false,
    delay: Duration::ZERO,
};
const BAD: Faults = Faults {
    lost: 20,
    repeated: 20,
    late: 100,
    forged: 0,
    silent: false,
    delay: Duration::ZERO,
};
/// A cable that is cut.
const CUT: Faults = Faults { lost: 1000, ..GOOD };

/// Do `work` on a machine with the stack and a cable with `faults`, in a run
/// of its own of the test `name`; or skip it, where that does not work.
fn on_a_cable(name: &str, faults: Faults, work: impl AsyncFnOnce(&Guest)) {
    on_a_cable_of(1500, name, faults, work);
}

/// `on_a_cable`, over which Linux sends packets of at most `mtu` bytes whole.
fn on_a_cable_of(mtu: i32, name: &str, faults: Faults, work: impl AsyncFnOnce(&Guest)) {
    if std::env::var_os(IS_ROOT).is_some() {
        let seed = std::env::var("SQUIRE_TEST_SEED").map_or(1, |seed| seed.parse().expect("a number"));
        Machine::start(faults, seed, mtu)
            .expect("a network interface")
            .run(work);
        return;
    }
    let required = std::env::var("SQUIRE_REQUIRE_JUDGES").as_deref() == Ok("1");
    // Nobody is asked for a password, or finds that the tests used sudo
    // without being told to.
    let command = || {
        let mut command = match required {
            true => Command::new("sudo"),
            false => Command::new("env"),
        };
        if required {
            command.args(["-n", "env"]);
        }
        if let Ok(seed) = std::env::var("SQUIRE_TEST_SEED") {
            command.arg(format!("SQUIRE_TEST_SEED={seed}"));
        }
        // Where the compiler keeps what it compiled of itself.
        if let Ok(kept) = std::env::var("SQUIRE_KEPT") {
            command.arg(format!("SQUIRE_KEPT={kept}"));
        }
        command.args([&format!("{IS_ROOT}=1"), "unshare", "--net"]);
        command
    };
    let can = command().args(["test", "-c", "/dev/net/tun"]).output();
    if !can.is_ok_and(|out| out.status.success()) {
        assert!(!required, "a network of its own has to work here");
        eprintln!("skipping: needs root, unshare and /dev/net/tun");
        return;
    }
    let ran = command()
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .output()
        .unwrap();
    println!("{}", String::from_utf8_lossy(&ran.stdout));
    eprintln!("{}", String::from_utf8_lossy(&ran.stderr));
    assert!(ran.status.success(), "it failed as root");
}

fn stack(port: u16) -> SocketAddr {
    (IpAddr::from(STACK), port).into()
}

fn linux(port: u16) -> SocketAddr {
    (IpAddr::from(LINUX), port).into()
}

/// Linux's work, on a thread. It fails rather than wait for good.
fn on_linux<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> JoinHandle<T> {
    spawn(work)
}

/// What the thread gives, once it is done. Nobody has to call the stack for
/// that: it runs by itself.
async fn done<T>(guest: &Guest<'_>, thread: JoinHandle<T>) -> T {
    let end = Instant::now() + Duration::from_secs(60);
    guest
        .until(|| {
            assert!(Instant::now() < end, "Linux waits for good");
            thread.is_finished()
        })
        .await;
    thread.join().expect("Linux's side failed")
}

fn connected(port: u16) -> TcpStream {
    let stream = TcpStream::connect_timeout(&stack(port), Duration::from_secs(20)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    stream
}

/// `len` bytes that are nowhere the same for long.
fn data(len: usize) -> Vec<u8> {
    let mut state = len as u32;
    let next = |_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    (0..len).map(next).collect()
}

fn same(got: &[u8], want: &[u8]) {
    let first = got.iter().zip(want).position(|(a, b)| a != b);
    assert_eq!((got.len(), first), (want.len(), None), "other bytes came");
}

/// Send `sent` and read until the end, at the same time.
fn exchange(stream: &TcpStream, sent: &[u8]) -> Vec<u8> {
    let mut got = Vec::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            (&mut &*stream).write_all(sent).unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
        });
        (&mut &*stream).read_to_end(&mut got).unwrap();
    });
    got
}

/// The stack sends back what `count` connections from Linux send it, `len`
/// bytes each.
async fn echoes(guest: &Guest<'_>, count: usize, len: usize) {
    let listener = guest.listen(7).await.unwrap();
    let callers = on_linux(move || {
        let callers: Vec<_> = (0..count)
            .map(|i| {
                spawn(move || {
                    let sent = data(len + i);
                    same(&exchange(&connected(7), &sent), &sent);
                })
            })
            .collect();
        callers.into_iter().for_each(|caller| caller.join().unwrap());
    });
    let serve = async || guest.accept(listener).await?.echo().await;
    let served = join_all((0..count).map(|_| serve()));
    let (served, ()) = join(served, done(guest, callers)).await;
    served.into_iter().for_each(|served| served.unwrap());
    guest.drop(listener).await;
}

#[test]
fn linux_calls() {
    on_a_cable("linux_calls", GOOD, async |guest| {
        echoes(guest, 1, 1).await;
        echoes(guest, 1, 3_000_000).await;
        echoes(guest, 10, 200_000).await;
    });
}

#[test]
fn linux_calls_over_a_bad_cable() {
    on_a_cable("linux_calls_over_a_bad_cable", BAD, async |guest| {
        echoes(guest, 1, 500_000).await;
        echoes(guest, 8, 50_000).await;
    });
}

async fn calls_out(guest: &Guest<'_>, len: usize) {
    calls(guest, TcpListener::bind(linux(0)).unwrap(), len).await;
}

/// The stack connects to Linux's `listener`, and each sends `len` bytes and
/// closes its side.
async fn calls(guest: &Guest<'_>, listener: TcpListener, len: usize) {
    let address = listener.local_addr().unwrap();
    let server = on_linux(move || {
        let (stream, from) = listener.accept().unwrap();
        assert_eq!(from.ip(), IpAddr::from(STACK));
        stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        same(&exchange(&stream, &data(len)), &data(len + 1));
    });
    let connection = guest.connect(address).await.unwrap();
    let send = async {
        connection.send_all(&data(len + 1)).await?;
        connection.close().await
    };
    let (sent, got) = join(send, connection.receive_all()).await;
    sent.unwrap();
    same(&got.unwrap(), &data(len));
    connection.drop().await;
    done(guest, server).await;
}

#[test]
fn it_calls_linux() {
    on_a_cable("it_calls_linux", GOOD, async |guest| {
        calls_out(guest, 0).await;
        calls_out(guest, 2_000_000).await;
    });
}

#[test]
fn it_calls_linux_over_a_bad_cable() {
    on_a_cable("it_calls_linux_over_a_bad_cable", BAD, async |guest| {
        for len in [0, 1000, 300_000] {
            calls_out(guest, len).await;
        }
    });
}

#[test]
fn what_is_not_read_waits() {
    on_a_cable("what_is_not_read_waits", GOOD, async |guest| {
        let listener = guest.listen(7).await.unwrap();
        let len = 5_000_000;
        // Neither reads for a while: both windows close, and open again.
        let caller = on_linux(move || {
            let stream = connected(7);
            std::thread::sleep(Duration::from_secs(2));
            same(&exchange(&stream, &data(len)), &data(len));
        });
        let connection = guest.accept(listener).await.unwrap();
        let ours = data(len);
        let send = connection.send_all(&ours);
        let receive = async {
            guest.sleep(Duration::from_secs(4)).await;
            connection.receive_all().await
        };
        let (sent, got) = join(send, receive).await;
        sent.unwrap();
        same(&got.unwrap(), &data(len));
        connection.close().await.unwrap();
        done(guest, caller).await;
    });
}

/// Whether the stack answers a ping.
fn pings() -> bool {
    // SAFETY: this makes a socket, of which the descriptor is.
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_ICMP) };
    assert!(socket >= 0, "a socket for pings");
    // SAFETY: the descriptor is a socket's, and nobody else has it.
    let socket = unsafe { UdpSocket::from_raw_fd(socket) };
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    // An echo request with its checksum, number 0 and no data.
    socket.send_to(&[8, 0, 0xf7, 0xff, 0, 0, 0, 0], stack(0)).unwrap();
    let mut answer = [0; 100];
    // Its IPv4 header comes with it.
    matches!(socket.recv(&mut answer), Ok(28)) && answer[20..28] == [0, 0, 0xff, 0xff, 0, 0, 0, 0]
}

#[test]
fn it_runs_while_nobody_calls() {
    on_a_cable("it_runs_while_nobody_calls", GOOD, async |guest| {
        assert!(done(guest, on_linux(pings)).await, "no answer to a ping");
        let listener = guest.listen(7).await.unwrap();
        let caller = on_linux(|| {
            let mut stream = connected(7);
            let mut got = Vec::new();
            stream.read_to_end(&mut got).unwrap();
            got
        });
        let connection = guest.accept(listener).await.unwrap();
        // The bytes and the end get lost, with all calls about them over.
        guest.set_faults(CUT);
        connection.send_all(&data(50_000)).await.unwrap();
        connection.close().await.unwrap();
        connection.drop().await;
        guest.sleep(Duration::from_millis(50)).await;
        assert!(!caller.is_finished());
        guest.set_faults(GOOD);
        same(&done(guest, caller).await, &data(50_000));
    });
}

#[test]
fn a_port_nobody_has_refuses() {
    on_a_cable("a_port_nobody_has_refuses", GOOD, async |guest| {
        let caller = on_linux(|| {
            let refused = TcpStream::connect_timeout(&stack(9), Duration::from_secs(5)).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
            // UDP says so too.
            let socket = UdpSocket::bind(linux(0)).unwrap();
            socket.connect(stack(9)).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            socket.send(b"hello").unwrap();
            let refused = socket.recv(&mut [0; 9]).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
        });
        done(guest, caller).await;
        let refused = guest.connect(linux(9)).await.err();
        assert_eq!(refused.as_deref(), Some("the connection was refused"));
    });
}

#[test]
fn a_reset_ends_a_connection() {
    on_a_cable("a_reset_ends_a_connection", GOOD, async |guest| {
        let listener = guest.listen(7).await.unwrap();
        // Linux resets a connection that is dropped with bytes unread.
        let caller = on_linux(|| {
            let mut stream = connected(7);
            stream.write_all(b"hello").unwrap();
            stream.peek(&mut [0]).unwrap();
        });
        let connection = guest.accept(listener).await.unwrap();
        connection.send_all(b"unread").await.unwrap();
        done(guest, caller).await;
        let end = connection.receive_all().await;
        assert_eq!(end.unwrap_err(), "the connection was reset");
        connection.drop().await;
        // The other way: the stack resets one that its caller left, if Linux
        // does not stop.
        let caller = on_linux(|| {
            let mut stream = connected(7);
            let ended = loop {
                if let Err(e) = stream.write_all(&[0; 100_000]) {
                    break e;
                }
            };
            // That is what a reset is once a FIN has come.
            assert_eq!(ended.kind(), ErrorKind::BrokenPipe);
        });
        guest.accept(listener).await.unwrap().drop().await;
        done(guest, caller).await;
    });
}

#[test]
fn forged_frames_do_no_harm() {
    let forged = Faults { forged: 300, ..BAD };
    on_a_cable("forged_frames_do_no_harm", forged, async |guest| {
        let listener = guest.listen(7).await.unwrap();
        let end = Instant::now() + Duration::from_secs(8);
        // Connections of both kinds, which may fail in any way, and datagrams.
        let server = TcpListener::bind(linux(8)).unwrap();
        spawn(move || {
            for stream in server.incoming().flatten() {
                spawn(move || std::io::copy(&mut &stream, &mut &stream));
            }
        });
        let callers = on_linux(move || {
            while Instant::now() < end {
                let Ok(stream) = TcpStream::connect_timeout(&stack(7), Duration::from_millis(500)) else {
                    continue;
                };
                stream.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                let _ = (&stream).write_all(&data(50_000));
                let _ = (&stream).read_exact(&mut [0; 50_000]);
                let _ = UdpSocket::bind(linux(0)).unwrap().send_to(b"hello", stack(9));
                // This goes in fragments.
                let _ = UdpSocket::bind(linux(0)).unwrap().send_to(&data(5000), stack(9));
            }
        });
        let accept = async {
            while let Ok(connection) = guest.accept(listener).await {
                if Instant::now() >= end {
                    break;
                }
                if let Ok(Some(data)) = connection.receive(65536).await {
                    let _ = connection.send_all(&data).await;
                }
                connection.drop().await;
            }
        };
        let connect = async {
            while Instant::now() < end {
                if let Ok(connection) = guest.connect(linux(8)).await {
                    let _ = connection.send_all(&data(20_000)).await;
                    for _ in 0..3 {
                        let _ = connection.receive(65536).await;
                    }
                    connection.drop().await;
                }
            }
        };
        let last = async {
            done(guest, callers).await;
            guest.set_faults(GOOD);
            // Enough time for what is left of those connections to end, and
            // then one that lets `accept` see that it is late. If it saw
            // that before, nobody takes this one. It has to be gone before
            // the port is listened on again, or it takes a caller's place.
            guest.sleep(Duration::from_secs(12)).await;
            done(guest, on_linux(|| drop(connected(7)))).await;
        };
        futures::join!(accept, connect, last);
        guest.drop(listener).await;
        echoes(guest, 4, 100_000).await;
    });
}

#[test]
fn datagrams_go_both_ways() {
    on_a_cable("datagrams_go_both_ways", GOOD, async |guest| {
        let theirs = UdpSocket::bind(linux(0)).unwrap();
        let address = theirs.local_addr().unwrap();
        let echo = on_linux(move || {
            let mut buffer = [0; 65536];
            for _ in 0..6 {
                let (len, from) = theirs.recv_from(&mut buffer).unwrap();
                theirs.send_to(&buffer[..len], from).unwrap();
            }
        });
        let socket = guest.bind().await.unwrap();
        for len in [0, 1, 1472, 1473, 20_000, 65_507] {
            guest.send_to(socket, address, &data(len)).await.unwrap();
            assert_eq!(guest.receive_from(socket).await, Ok((address, data(len))));
        }
        guest.drop(socket).await;
        done(guest, echo).await;
    });
}

/// How long `work` takes.
async fn time(work: impl Future<Output = ()>) -> Duration {
    let start = Instant::now();
    work.await;
    start.elapsed()
}

#[test]
fn a_path_behind_linux_takes_smaller_packets() {
    on_a_cable("a_path_behind_linux_takes_smaller_packets", GOOD, async |guest| {
        // Each is less than the stack knows from before.
        for mtu in [1400, 1000, 576] {
            let far = Far::new(mtu).unwrap();
            let took = time(calls(guest, far.listener.try_clone().unwrap(), 1_000_000)).await;
            // It does not have to find out by waiting.
            assert!(took < Duration::from_secs(5), "{mtu}: {took:?}");
            assert_eq!(far.seen(), (mtu as usize, 0));
        }
        // That is less than it goes down to, so Linux splits what it sends.
        let far = Far::new(300).unwrap();
        calls(guest, far.listener.try_clone().unwrap(), 200_000).await;
        let (_, fragments) = far.seen();
        assert!(fragments > 700, "{fragments} fragments");
    });
}

#[test]
fn a_narrow_path_over_a_bad_cable() {
    on_a_cable("a_narrow_path_over_a_bad_cable", BAD, async |guest| {
        for mtu in [1300, 400] {
            let far = Far::new(mtu).unwrap();
            calls(guest, far.listener.try_clone().unwrap(), 100_000).await;
        }
    });
}

#[test]
fn a_narrow_path_that_nobody_tells_of() {
    let silent = Faults { silent: true, ..GOOD };
    on_a_cable("a_narrow_path_that_nobody_tells_of", silent, async |guest| {
        for mtu in [1400, 1000] {
            let far = Far::new(mtu).unwrap();
            calls(guest, far.listener.try_clone().unwrap(), 1_000_000).await;
            // It finds out what the size is, but for a few bytes.
            let (largest, fragments) = far.seen();
            let is_close = largest <= mtu as usize && largest > mtu as usize - 32;
            assert!(is_close && fragments == 0, "{mtu}: {largest}, {fragments}");
        }
    });
}

/// Send `socket` datagrams of several sizes from `from`, each until it
/// comes: some of its fragments may get lost.
async fn split_datagrams(guest: &Guest<'_>, from: &UdpSocket, sizes: &[usize]) {
    let socket = guest.bind().await.unwrap();
    let address = from.local_addr().unwrap();
    // Linux learns the port from this, and only this.
    from.set_nonblocking(true).unwrap();
    let mut port = None;
    while port.is_none() {
        guest.send_to(socket, address, b"hello").await.unwrap();
        guest.sleep(Duration::from_millis(20)).await;
        port = from.recv_from(&mut [0; 9]).ok().map(|(_, port)| port);
    }
    for &size in sizes {
        let sent = data(size);
        let receive = async {
            loop {
                let (got_from, got) = guest.receive_from(socket).await.unwrap();
                assert_eq!(got_from, address);
                // It may be one of the size before that was sent again.
                if got.len() == size {
                    break same(&got, &sent);
                }
            }
        };
        let send = async {
            for _ in 0..100 {
                from.send_to(&sent, port.unwrap()).unwrap();
                guest.sleep(Duration::from_millis(200)).await;
            }
            panic!("{size} bytes never came");
        };
        select(pin!(receive), pin!(send)).await;
    }
    guest.drop(socket).await;
}

#[test]
fn datagrams_come_in_fragments() {
    on_a_cable("datagrams_come_in_fragments", GOOD, async |guest| {
        let near = UdpSocket::bind(linux(0)).unwrap();
        split_datagrams(guest, &near, &[1472, 1473, 4096, 20_000, 65_507]).await;
    });
}

#[test]
fn datagrams_come_in_fragments_over_a_bad_cable() {
    on_a_cable(
        "datagrams_come_in_fragments_over_a_bad_cable",
        BAD,
        async |guest| {
            for _ in 0..5 {
                // A new one each time: a late datagram may still come from the
                // stack's port of before.
                let near = UdpSocket::bind(linux(0)).unwrap();
                split_datagrams(guest, &near, &[1473, 4096, 10_000, 20_000]).await;
            }
        },
    );
}

#[test]
fn a_router_splits_an_answer() {
    // From far away it comes whole to Linux, which has to split it.
    on_a_cable_of(600, "a_router_splits_an_answer", GOOD, async |guest| {
        let far = Far::new(1500).unwrap();
        assert_eq!(far.socket.local_addr().unwrap().ip(), IpAddr::from(FAR));
        split_datagrams(guest, &far.socket, &[500, 1232, 1472, 4096]).await;
    });
}

/// A round trip takes 100 ms.
const FAR_AWAY: Faults = Faults {
    delay: Duration::from_millis(50),
    ..GOOD
};

#[test]
fn much_is_under_way_over_a_long_way() {
    on_a_cable("much_is_under_way_over_a_long_way", FAR_AWAY, async |guest| {
        // At 64 KiB for each round trip this takes more than 9 seconds on any
        // machine. It takes less than 2 now, but more on a busy one.
        let took = time(calls_out(guest, 6_000_000)).await;
        assert!(took < Duration::from_secs(9), "it took {took:?}");
        // Several at once share the memory for that.
        echoes(guest, 10, 500_000).await;
    });
}

#[test]
fn a_bad_cable_over_a_long_way() {
    let faults = Faults {
        delay: FAR_AWAY.delay,
        ..BAD
    };
    on_a_cable("a_bad_cable_over_a_long_way", faults, async |guest| {
        calls_out(guest, 300_000).await;
        echoes(guest, 4, 50_000).await;
    });
}
