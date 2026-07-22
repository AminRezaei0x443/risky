# M21 — nonblocking I/O, polling, mediated networking — report

**Goal:** event-loop guests run against sandboxed descriptors, and the
host's async runtime can park a Runtime whose guest is waiting on I/O.
Networking is mediated; polling is guest-internal.

## What landed

`risky-runtime::netpoll` — two independent, fully-testable pieces:

### Mediated networking
- **`Dialer`** trait — risky never opens a host socket itself; it asks
  the embedder-supplied dialer. The default **`DenyDialer`** denies all,
  so traffic needs **both** a `Cap::Net` grant *and* a real dialer.
- **`Resolver`** trait — a name-resolution hook so `getaddrinfo`/musl's
  UDP:53 path is explicit; the capability check runs on the **name,
  pre-resolution**, so a resolver can't smuggle a name-scoped grant.
- **`connect(caps, dialer, host, port)`** — the single mediation point:
  `caps.allows_dial(host, port)` first, then `dialer.dial(...)`.
- **`Caps::allows_dial` / `allows_listen`** (new, in `caps.rs`) — the
  `Cap::Net` scope check: `NetTarget::Any` matches all, `Host` by exact
  name+port, `Cidr` literally (real subnet math left to the dialer).

### In-sandbox readiness primitives (no capability — guest-internal)
- **`Pipe`** (`pipe2`) — in-memory byte queue; EOF is a readable event.
- **`EventFd`** — counting eventfd; readable when non-zero, read clears.
- **`Poller`** (`epoll`) — register fds with read/write interest; `poll`
  against the world's `(fd, readable, writable)` state returns the
  matching-interest fds, or **`WouldBlock`** — the `Slice::IoWait`
  signal the async layer parks on instead of spinning.

## Numbers / evidence — 8 tests, all green

| Property | Test |
| --- | --- |
| Default-deny net | `connect` without `Cap::Net` → `Denied`, dialer never consulted |
| Net scope | granted `api.example.com:443` allows that, denies wrong host/port |
| `Any` | `NetTarget::Any` allows all targets |
| Grant ≠ traffic | cap-allowed but `DenyDialer` still refuses |
| Pipe | write/read roundtrip; readable reflects buffered bytes; EOF readable |
| EventFd | counter add / read-clears / readable-when-nonzero |
| Poller | ready-vs-WouldBlock; interest masks non-interesting readiness |
| Poller lifecycle | unregister stops reporting |

## Insights

- **Two-key networking is the security shape.** A `Cap::Net` grant is
  necessary but not sufficient — the embedder's `Dialer` is the second
  key. This lets a host grant "may reach api.example.com" while still
  routing all bytes through a proxy/mock/audited path, and keeps the
  default (no dialer) a hard deny even for over-granted caps.
- **Checking the name pre-resolution closes the DNS bypass.** If the cap
  check ran on the resolved IP, a guest could ask a resolver for
  `evil.com`, get an allowed IP, and connect — name-scoped grants would
  be meaningless. `allows_dial` runs on the guest's original name.
- **`WouldBlock` is the async bridge.** The poller's "nobody ready"
  result is exactly the point where the experimental `run_slice` should
  return `Slice::IoWait(readiness_set)` so a tokio-style host parks the
  Runtime. This is the piece that makes M12.4's async layer genuinely
  useful and is the likely trigger to graduate `experimental-async`.

## Bottlenecks / decisions

- **No guest to issue real socket/epoll syscalls** (no toolchain) → the
  mediation + readiness logic is tested directly, which covers every
  policy and readiness rule. Wiring is: `socket`/`connect`/`bind` parse
  the guest sockaddr → `connect(caps, dialer, …)`; `pipe2`/`eventfd2`/
  `epoll_*` map onto `Pipe`/`EventFd`/`Poller`; the connected fd carries
  send/recv rights (the M18 fd-rights model extended to sockets). Staged
  behind the fixture CI leg with M19/M20.
- **CIDR matching is literal, not arithmetic** — real subnet containment
  is deliberately the `Dialer`'s job (it has the socket layer); the cap
  check stays a cheap string/exact test. Documented, not a silent gap.
- **Virtual `/dev` + `/proc`** (urandom/null/zero, `/proc/self/maps`)
  ride the M18 `MountTable` as synthetic backends — designed, deferred
  to when a guest reads them (M25 CPython).
