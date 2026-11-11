//! M21 — nonblocking I/O, polling, and mediated networking.
//!
//! Two independent pieces, both testable without a guest:
//!
//! - **In-sandbox plumbing** ([`Pipe`], [`EventFd`], [`Poller`]) — guest
//!   -internal readiness primitives that need no capability (a guest
//!   talking to itself). The poller is the core an `epoll`/`ppoll`
//!   syscall maps onto, and its "nobody ready" result is the
//!   [`Slice::IoWait`](crate::netpoll::PollResult::WouldBlock) shape the
//!   experimental async layer parks on.
//! - **Mediated networking** ([`Dialer`], [`Resolver`], [`connect`]) —
//!   every outbound connection is checked against [`Cap::Net`](crate::Cap::Net)
//!   scope at *connect* time (the name, pre-resolution, so a resolver
//!   can't smuggle a name-scoped grant past), then routed through an
//!   embedder-supplied `Dialer`. The default `DenyDialer` denies all.

use risky_runtime::Caps;

// ---------------------------------------------------------------------
// Mediated networking
// ---------------------------------------------------------------------

/// Why a network operation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetError {
    /// No `Cap::Net` grant covers this target (the capability layer).
    Denied,
    /// The `Dialer` refused or failed to establish the connection.
    Refused,
    /// Name resolution failed.
    Unresolved,
}

/// An established connection handle from a [`Dialer`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConnId(pub u32);

/// Embedder-supplied outbound-connection mediator. risky never opens a
/// host socket itself; it asks the `Dialer`, so "network" can be a mock,
/// a proxy, or real sockets behind a feature.
pub trait Dialer {
    /// Establish a connection to `host:port` (already capability-checked
    /// and, if a [`Resolver`] was used, name-checked). Return a handle
    /// or an error.
    fn dial(&mut self, host: &str, port: u16) -> Result<ConnId, NetError>;
    /// Send bytes on a connection. Returns bytes accepted.
    fn send(&mut self, conn: ConnId, buf: &[u8]) -> Result<usize, NetError>;
    /// Receive up to `buf.len()` bytes. Returns bytes read (0 = EOF).
    fn recv(&mut self, conn: ConnId, buf: &mut [u8]) -> Result<usize, NetError>;
    /// Close a connection.
    fn close(&mut self, conn: ConnId);
}

/// The default `Dialer`: denies every connection. Secure by default —
/// even with `Cap::Net` granted, no traffic flows until the embedder
/// installs a real `Dialer`.
#[derive(Default, Debug)]
pub struct DenyDialer;

impl Dialer for DenyDialer {
    fn dial(&mut self, _host: &str, _port: u16) -> Result<ConnId, NetError> {
        Err(NetError::Refused)
    }
    fn send(&mut self, _: ConnId, _: &[u8]) -> Result<usize, NetError> {
        Err(NetError::Refused)
    }
    fn recv(&mut self, _: ConnId, _: &mut [u8]) -> Result<usize, NetError> {
        Err(NetError::Refused)
    }
    fn close(&mut self, _: ConnId) {}
}

/// Name resolution hook. A guest's `getaddrinfo`/musl UDP:53 path routes
/// here so name lookups are explicit and can't bypass name-scoped caps.
pub trait Resolver {
    /// Resolve `host` to a canonical address string. The returned string
    /// is what the `Dialer` dials; the *capability check happens on the
    /// original name*, before this runs.
    fn resolve(&mut self, host: &str) -> Result<String, NetError>;
}

/// Capability-gated `connect`: checks `caps.allows_dial(host, port)`
/// **on the name**, then dials through `dialer`. Returns the connection
/// or `NetError::Denied` when out of scope — the single mediation point.
pub fn connect(
    caps: &Caps,
    dialer: &mut dyn Dialer,
    host: &str,
    port: u16,
) -> Result<ConnId, NetError> {
    if !caps.allows_dial(host, port) {
        return Err(NetError::Denied);
    }
    dialer.dial(host, port)
}

// ---------------------------------------------------------------------
// In-sandbox readiness primitives
// ---------------------------------------------------------------------

/// A unidirectional in-memory byte pipe (`pipe2`). Guest-internal — no
/// capability required.
#[derive(Default, Debug)]
pub struct Pipe {
    buf: std::collections::VecDeque<u8>,
    /// Write end closed — reads past the buffer return EOF.
    write_closed: bool,
}

impl Pipe {
    /// A fresh empty pipe.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Write bytes into the pipe. Returns bytes buffered.
    pub fn write(&mut self, data: &[u8]) -> usize {
        self.buf.extend(data.iter().copied());
        data.len()
    }
    /// Read up to `out.len()` bytes. Returns bytes read (0 = empty or,
    /// if the write end is closed, EOF).
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.buf.len());
        for slot in out.iter_mut().take(n) {
            *slot = self.buf.pop_front().unwrap();
        }
        n
    }
    /// Close the write end.
    pub fn close_write(&mut self) {
        self.write_closed = true;
    }
    /// Readable = has buffered bytes, or write end closed (EOF is a
    /// readable event under `poll`).
    #[must_use]
    pub fn readable(&self) -> bool {
        !self.buf.is_empty() || self.write_closed
    }
    /// Bytes currently buffered.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

/// A counting `eventfd` (semaphore-ish). Guest-internal.
#[derive(Default, Debug)]
pub struct EventFd {
    count: u64,
}

impl EventFd {
    /// Fresh eventfd with an initial count.
    #[must_use]
    pub fn new(initial: u64) -> Self {
        Self { count: initial }
    }
    /// Add to the counter (`write`).
    pub fn signal(&mut self, n: u64) {
        self.count = self.count.saturating_add(n);
    }
    /// Read: returns and clears the counter (0 if empty).
    pub fn read(&mut self) -> u64 {
        std::mem::take(&mut self.count)
    }
    /// Readable when the counter is non-zero.
    #[must_use]
    pub fn readable(&self) -> bool {
        self.count > 0
    }
}

/// Interest bits for [`Poller`] registration.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Interest {
    /// Notify when readable.
    pub readable: bool,
    /// Notify when writable.
    pub writable: bool,
}

/// The result of [`Poller::poll`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollResult {
    /// One or more fds are ready; carries `(fd, readable, writable)`.
    Ready(Vec<(i32, bool, bool)>),
    /// No fd is ready. In the async runtime this is the
    /// `Slice::IoWait` signal — the host parks the Runtime and resumes
    /// it on readiness rather than spinning.
    WouldBlock,
}

/// An `epoll`-shaped readiness poller over guest fds. The caller reports
/// each fd's current readable/writable state (from its `Pipe`/`EventFd`/
/// connection), and `poll` returns those matching their interest.
#[derive(Default, Debug)]
pub struct Poller {
    registered: std::collections::BTreeMap<i32, Interest>,
}

impl Poller {
    /// Fresh empty poller.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// `epoll_ctl(ADD/MOD)`.
    pub fn register(&mut self, fd: i32, interest: Interest) {
        self.registered.insert(fd, interest);
    }
    /// `epoll_ctl(DEL)`.
    pub fn unregister(&mut self, fd: i32) {
        self.registered.remove(&fd);
    }
    /// `epoll_wait`: given the current `(fd, readable, writable)` state
    /// of the world, return the registered fds whose ready state
    /// intersects their interest. `WouldBlock` when none — the park
    /// signal.
    #[must_use]
    pub fn poll(&self, state: &[(i32, bool, bool)]) -> PollResult {
        let mut ready = Vec::new();
        for &(fd, r, w) in state {
            if let Some(int) = self.registered.get(&fd) {
                let hit_r = int.readable && r;
                let hit_w = int.writable && w;
                if hit_r || hit_w {
                    ready.push((fd, hit_r, hit_w));
                }
            }
        }
        if ready.is_empty() {
            PollResult::WouldBlock
        } else {
            PollResult::Ready(ready)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risky_runtime::{Cap, Caps, NetTarget};

    // A dialer that records dials and echoes on recv.
    #[derive(Default)]
    struct MockDialer {
        dialed: Vec<(String, u16)>,
        next: u32,
    }
    impl Dialer for MockDialer {
        fn dial(&mut self, host: &str, port: u16) -> Result<ConnId, NetError> {
            self.dialed.push((host.to_string(), port));
            self.next += 1;
            Ok(ConnId(self.next))
        }
        fn send(&mut self, _: ConnId, buf: &[u8]) -> Result<usize, NetError> {
            Ok(buf.len())
        }
        fn recv(&mut self, _: ConnId, buf: &mut [u8]) -> Result<usize, NetError> {
            let msg = b"echo";
            let n = buf.len().min(msg.len());
            buf[..n].copy_from_slice(&msg[..n]);
            Ok(n)
        }
        fn close(&mut self, _: ConnId) {}
    }

    #[test]
    fn connect_denied_without_cap_net() {
        let caps = Caps::empty();
        let mut d = MockDialer::default();
        assert_eq!(
            connect(&caps, &mut d, "example.com", 443),
            Err(NetError::Denied)
        );
        assert!(
            d.dialed.is_empty(),
            "dialer must not be consulted when denied"
        );
    }

    #[test]
    fn connect_scope_enforced_by_cap_net() {
        let caps = Caps::empty().grant(Cap::Net {
            dial: vec![NetTarget::Host("api.example.com".into(), 443)],
            listen: vec![],
        });
        let mut d = MockDialer::default();
        // Right host+port: allowed, dialer consulted.
        assert!(connect(&caps, &mut d, "api.example.com", 443).is_ok());
        // Wrong port: denied.
        assert_eq!(
            connect(&caps, &mut d, "api.example.com", 80),
            Err(NetError::Denied)
        );
        // Wrong host: denied.
        assert_eq!(
            connect(&caps, &mut d, "evil.example.com", 443),
            Err(NetError::Denied)
        );
        assert_eq!(d.dialed, vec![("api.example.com".to_string(), 443)]);
    }

    #[test]
    fn net_any_allows_all() {
        let caps = Caps::empty().grant(Cap::Net {
            dial: vec![NetTarget::Any],
            listen: vec![],
        });
        let mut d = MockDialer::default();
        assert!(connect(&caps, &mut d, "anything", 1234).is_ok());
    }

    #[test]
    fn deny_dialer_refuses_even_when_capped() {
        // Cap allows, but the default DenyDialer still refuses — traffic
        // needs both a grant AND a real dialer.
        let caps = Caps::empty().grant(Cap::Net {
            dial: vec![NetTarget::Any],
            listen: vec![],
        });
        let mut d = DenyDialer;
        assert_eq!(connect(&caps, &mut d, "host", 80), Err(NetError::Refused));
    }

    #[test]
    fn pipe_roundtrip_and_readiness() {
        let mut p = Pipe::new();
        assert!(!p.readable());
        p.write(b"hello");
        assert!(p.readable());
        assert_eq!(p.buffered(), 5);
        let mut out = [0u8; 3];
        assert_eq!(p.read(&mut out), 3);
        assert_eq!(&out, b"hel");
        let mut rest = [0u8; 8];
        assert_eq!(p.read(&mut rest), 2);
        assert_eq!(&rest[..2], b"lo");
        // Empty + write end open → not readable.
        assert!(!p.readable());
        // EOF is a readable event.
        p.close_write();
        assert!(p.readable());
    }

    #[test]
    fn eventfd_counter_semantics() {
        let mut e = EventFd::new(0);
        assert!(!e.readable());
        e.signal(3);
        assert!(e.readable());
        assert_eq!(e.read(), 3);
        assert!(!e.readable());
        assert_eq!(e.read(), 0);
    }

    #[test]
    fn poller_returns_ready_or_would_block() {
        let mut poll = Poller::new();
        poll.register(
            4,
            Interest {
                readable: true,
                writable: false,
            },
        );
        poll.register(
            5,
            Interest {
                readable: true,
                writable: true,
            },
        );
        // Nothing ready → WouldBlock (the park signal).
        assert_eq!(
            poll.poll(&[(4, false, false), (5, false, false)]),
            PollResult::WouldBlock
        );
        // fd 5 writable, fd 4 not ready → only 5 reported.
        let r = poll.poll(&[(4, false, false), (5, false, true)]);
        assert_eq!(r, PollResult::Ready(vec![(5, false, true)]));
        // fd 4 readable → reported; interest masks fd 4's non-writable.
        let r = poll.poll(&[(4, true, true), (5, false, false)]);
        assert_eq!(r, PollResult::Ready(vec![(4, true, false)]));
    }

    #[test]
    fn poller_respects_unregister() {
        let mut poll = Poller::new();
        poll.register(
            7,
            Interest {
                readable: true,
                writable: false,
            },
        );
        assert!(matches!(
            poll.poll(&[(7, true, false)]),
            PollResult::Ready(_)
        ));
        poll.unregister(7);
        assert_eq!(poll.poll(&[(7, true, false)]), PollResult::WouldBlock);
    }
}
