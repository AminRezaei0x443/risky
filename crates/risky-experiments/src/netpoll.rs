//! Model of nonblocking I/O primitives, readiness polling, and
//! capability-checked outbound connections.
//!
//! Not connected to the runtime: `LinuxLike` implements none of `pipe2`,
//! `eventfd`, `epoll`, or sockets, and nothing here is called from a run.
//!
//! - In-memory readiness: [`Pipe`], [`EventFd`], and [`Poller`], which
//!   models the `epoll` interest/readiness contract over caller-supplied
//!   state.
//! - Networking: [`connect`] checks
//!   [`Caps::allows_dial`](risky_runtime::Caps::allows_dial) on the
//!   requested name and then calls an embedder-supplied [`Dialer`].
//!   [`DenyDialer`] refuses everything. [`Resolver`] is a separate hook that
//!   `connect` does not call.

use risky_runtime::Caps;

// ---------------------------------------------------------------------
// Mediated networking
// ---------------------------------------------------------------------

/// Why a network operation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetError {
    /// [`connect`]: no granted `Cap::Net` dial target matches.
    Denied,
    /// The [`Dialer`] refused or failed the operation.
    Refused,
    /// A [`Resolver`] could not resolve the name.
    Unresolved,
}

/// A connection identifier chosen by a [`Dialer`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConnId(pub u32);

/// Embedder-supplied network transport used by [`connect`]. This module
/// opens no host sockets itself; a `Dialer` can be a mock, a proxy, or
/// real sockets.
pub trait Dialer {
    /// Connect to `host:port`. When called by [`connect`], the name has
    /// already passed the capability check.
    fn dial(&mut self, host: &str, port: u16) -> Result<ConnId, NetError>;
    /// Send bytes on `conn` and return how many were accepted. Not
    /// capability-checked.
    fn send(&mut self, conn: ConnId, buf: &[u8]) -> Result<usize, NetError>;
    /// Receive up to `buf.len()` bytes and return how many were read
    /// (0 = end of stream). Not capability-checked.
    fn recv(&mut self, conn: ConnId, buf: &mut [u8]) -> Result<usize, NetError>;
    /// Close `conn`.
    fn close(&mut self, conn: ConnId);
}

/// A [`Dialer`] whose every operation fails with [`NetError::Refused`].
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

/// Name-resolution hook. Not called by [`connect`]; an embedder that
/// resolves names should check capabilities on the original name first.
pub trait Resolver {
    /// Resolve `host` to an address string.
    fn resolve(&mut self, host: &str) -> Result<String, NetError>;
}

/// Dial `host:port` through `dialer` if
/// [`caps.allows_dial(host, port)`](risky_runtime::Caps::allows_dial).
///
/// The check is a string comparison on the name as given (see
/// `allows_dial` for how `Cidr` targets are compared).
///
/// # Errors
///
/// [`NetError::Denied`] if no grant matches; otherwise whatever
/// [`Dialer::dial`] returns.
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

/// A one-directional in-memory byte buffer modeling a pipe. Unbounded: a
/// write always accepts every byte.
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
    /// Append `data` and return `data.len()`. Writing after
    /// [`close_write`](Self::close_write) still succeeds.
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

/// A counter modeling a non-semaphore `eventfd`.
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
    /// Add `n` to the counter, saturating at `u64::MAX`.
    pub fn signal(&mut self, n: u64) {
        self.count = self.count.saturating_add(n);
    }
    /// Return the counter and reset it to 0 (0 if nothing was signaled).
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
    /// The ready descriptors as `(fd, readable, writable)`, with each flag
    /// already masked by the registered interest.
    Ready(Vec<(i32, bool, bool)>),
    /// No registered descriptor is ready.
    WouldBlock,
}

/// A model of `epoll` registration and readiness. The caller supplies each
/// descriptor's current state to [`poll`](Self::poll); the poller tracks
/// only interests.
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
    /// Set the interest for `fd`, replacing any previous one.
    pub fn register(&mut self, fd: i32, interest: Interest) {
        self.registered.insert(fd, interest);
    }
    /// Stop reporting `fd`.
    pub fn unregister(&mut self, fd: i32) {
        self.registered.remove(&fd);
    }
    /// For each `(fd, readable, writable)` in `state` whose `fd` is
    /// registered and whose state intersects its interest, report it, in
    /// `state` order. Returns [`PollResult::WouldBlock`] if none is ready.
    /// Never blocks.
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
