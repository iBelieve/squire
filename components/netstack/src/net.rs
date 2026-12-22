//! Waiting for the network: any number of calls at once, on one [`Stack`].
//!
//! One of the calls that wait listens to the link for all of them: it waits
//! there for frames, takes them in, and wakes the others, which look
//! whether theirs came. When it returns, another one takes over.

use crate::stack::{Link, Listener as Port, Settings, Stack};
use smoltcp::iface::SocketHandle;
use smoltcp::wire::Ipv4Address;
use std::cell::{Cell, RefCell};
use std::task::{Poll, Waker};

/// The longest a call waits before it returns empty-handed.
pub const WAIT_NS: u64 = 1_000_000_000;

/// The longest to wait for frames at a time: what other calls send
/// meanwhile can be due again sooner than what the wait was for.
const LISTEN_NS: u64 = 100_000_000;

/// A stack, and the calls that wait on it.
pub struct Net<L> {
    pub stack: RefCell<Stack<L>>,
    waiting: RefCell<Vec<Waker>>,
    /// Counts the times the waiting calls were woken.
    round: Cell<u64>,
}

/// The one call that waits on the link. When it stops, all look again.
struct Listener<'a, L: Link>(&'a Net<L>);

impl<'a, L: Link> Listener<'a, L> {
    fn new(net: &'a Net<L>) -> Self {
        net.stack.borrow_mut().listening = true;
        Listener(net)
    }
}

impl<L: Link> Drop for Listener<'_, L> {
    fn drop(&mut self) {
        self.0.stack.borrow_mut().listening = false;
        self.0.wake();
    }
}

impl<L: Link> Net<L> {
    pub fn new(stack: Stack<L>) -> Self {
        Net {
            stack: RefCell::new(stack),
            waiting: RefCell::default(),
            round: Cell::new(0),
        }
    }

    /// Run the stack until `ready` says so, for [`WAIT_NS`] at most.
    async fn until(&self, mut ready: impl FnMut(&mut Stack<L>) -> bool) -> Result<(), String> {
        let deadline = self.stack.borrow().now_ns().saturating_add(WAIT_NS);
        loop {
            let left = {
                let stack = &mut *self.stack.borrow_mut();
                stack.poll()?;
                let now = stack.now_ns();
                if ready(stack) || now >= deadline {
                    return Ok(());
                }
                deadline - now
            };
            if self.stack.borrow().listening {
                self.woken().await;
                continue;
            }
            if self.stack.borrow_mut().take_arrived()? {
                // More may keep coming, so the other calls get a turn.
                self.wake();
                yield_now().await;
                continue;
            }
            let _listener = Listener::new(self);
            let idle = self.stack.borrow_mut().idle_ns();
            L::arrival(&self.stack, idle.min(left).min(LISTEN_NS)).await?;
        }
    }

    /// Let the calls that wait look again.
    fn wake(&self) {
        self.round.set(self.round.get() + 1);
        for waker in self.waiting.take() {
            waker.wake();
        }
    }

    /// Wait until [`wake`](Self::wake).
    async fn woken(&self) {
        let round = self.round.get();
        std::future::poll_fn(|cx| {
            if self.round.get() != round {
                return Poll::Ready(());
            }
            self.waiting.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    /// The settings DHCP gave, after waiting for them.
    pub async fn settings(&self) -> Result<Option<Settings>, String> {
        self.until(|stack| stack.settings().is_some()).await?;
        Ok(self.stack.borrow().settings().cloned())
    }

    /// Whether the connection is established, after waiting for it.
    pub async fn tcp_established(&self, handle: SocketHandle) -> Result<bool, String> {
        self.until(|stack| stack.tcp_established(handle) != Ok(false))
            .await?;
        self.stack.borrow_mut().tcp_established(handle)
    }

    /// A connection that came in to `port`, after waiting for one.
    pub async fn tcp_accept(&self, port: &RefCell<Port>) -> Result<Option<SocketHandle>, String> {
        self.until(|stack| stack.tcp_called(&port.borrow())).await?;
        self.stack.borrow_mut().tcp_accept(&mut port.borrow_mut())
    }

    /// Whether the connection has room to send, or cannot any more, after
    /// waiting for it.
    pub async fn tcp_has_room(&self, handle: SocketHandle) -> Result<bool, String> {
        self.until(|stack| stack.tcp_has_room(handle)).await?;
        Ok(self.stack.borrow_mut().tcp_has_room(handle))
    }

    /// Up to `max` bytes that arrived, after waiting for some. `None` at the
    /// end.
    pub async fn tcp_receive(&self, handle: SocketHandle, max: usize) -> Result<Option<Vec<u8>>, String> {
        self.until(|stack| stack.tcp_ready(handle)).await?;
        self.stack.borrow_mut().tcp_receive(handle, max)
    }

    /// Like `tcp_receive`, but of what arrived already, without waiting. It
    /// takes that in even if a call listens for it, so that a connection the
    /// peer closed is not taken for a good one. The one that listens learns
    /// of what came for it when its wait ends, [`LISTEN_NS`] later at most.
    pub fn tcp_take(&self, handle: SocketHandle, max: usize) -> Result<Option<Vec<u8>>, String> {
        let arrived = self.stack.borrow_mut().tcp_arrived(handle);
        self.wake();
        arrived?;
        self.stack.borrow_mut().tcp_receive(handle, max)
    }

    /// A datagram and where it came from, after waiting for one.
    pub async fn udp_receive(
        &self,
        handle: SocketHandle,
    ) -> Result<Option<(Ipv4Address, u16, Vec<u8>)>, String> {
        self.until(|stack| stack.udp_ready(handle)).await?;
        self.stack.borrow_mut().udp_receive(handle)
    }
}

/// Let the other calls run.
async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if std::mem::replace(&mut yielded, true) {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}
