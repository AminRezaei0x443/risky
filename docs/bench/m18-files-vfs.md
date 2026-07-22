# M18 — Files & VFS v2 — report

**Goal (per `docs/roadmap-m18-m21.md`):** the everyday file-syscall
family works against a mount-table VFS with capability scoping enforced
at open and a host-directory backend that cannot be escaped.

## What landed

- **`risky-syscall::vfs_v2`** — the VFS v2 layer:
  - **`HostDirFs`** — real host-directory access, confined. Read-only by
    default; `.writable(true)` opts into create/write/unlink.
  - **`MountTable`** — longest-prefix path routing to child backends
    over one global fd namespace.
  - **`FileRights`** — read/write frozen at open (Capsicum-style); the
    hot path checks a bitmask, never re-walks a path pattern.
- **`VirtualFs` trait widened** with default-`Unsupported` M18 ops
  (`write`/`statat`/`readdir`/`unlinkat`) so the M3 `Empty`/`InMemory`
  backends compile unchanged.
- **Syscall wiring** into `LinuxLike::dispatch`: `write` routes real fds
  through the VFS; `newfstatat`, `getdents64` (with the `linux_dirent64`
  serialization), and `unlinkat` are new; `read`/`openat`/`close`/
  `lseek`/`fstat` already routed.

## The confinement design (security centerpiece)

`HostDirFs::resolve` denies escapes in two layers, both required:

1. **Lexical** — normalize `.`/`..`/`//` against the root; a `..` that
   would climb above the root is rejected before touching the disk. The
   *textual* path can never point outside.
2. **Symlink** — the resolved path (or, for a create, its parent) is
   `canonicalize`d and required to still start with the canonical root,
   so a symlink *inside* the mount pointing *outside* it is rejected.

Guest-absolute paths (`/etc/passwd`) are treated as mount-relative — the
guest's `/` **is** the mount root — so they resolve under the mount and
simply don't exist rather than reaching the host's real `/etc`.

## Numbers / evidence

- **10 tests, all green** (7 VFS-layer + 3 handler-level end-to-end):
  - Escape-attempt suite: `../` climb, targeted `../<outside-file>`,
    deep `/sub/../../../../etc/passwd`, guest-absolute `/etc/passwd`,
    and **symlink-inside-pointing-outside** — every one denied; the
    legit inside file still opens.
  - fd rights: write-open on a read-only mount → `Denied`; write on an
    `O_RDONLY` fd of a writable mount → `Denied`; `O_RDWR` writes.
  - create + unlink; readdir listing; longest-prefix mount routing.
  - Handler-level: openat→write→read roundtrip hits the real host file;
    getdents64 buffer parses back to the right names; unlinkat removes;
    write to a read-only mount surfaces `-EPERM` through `a0`.

## Bottlenecks / decisions

- **openat2(RESOLVE_BENEATH) vs pure-Rust confinement.** The roadmap
  named the kernel-enforced `openat2(RESOLVE_BENEATH)`. That needs a
  raw syscall (libc/nix dep) that risky-syscall doesn't carry. Chose a
  dependency-free **lexical + canonicalize-contain** confinement, which
  is fully unit-testable and blocks every escape in the suite. Honest
  limit: it is resolve-then-open, so not perfectly TOCTOU-safe against a
  concurrent rename of a path component — but the host directory is
  embedder-controlled, not guest-reachable, so the race window isn't a
  guest capability. openat2 is a documented hardening follow-up.
- **No riscv cross-toolchain locally**, so there is no real guest that
  calls these syscalls end-to-end. Resolved by driving `dispatch`
  directly against a `ContigArena` with hand-placed path strings — the
  same technique the limit/halt tests use. Confirms the syscall-number
  wiring, not just the library API.

## Cap::File integration status

The M13.7 `openat` path-scope check (`Caps::allows_file_path`) already
gates *which* paths a guest may open at the `Runtime` mediator layer.
M18's `HostDirFs` confinement is the orthogonal *backend* guarantee
(even a granted path can't escape the mount). Wiring the fd-rights mask
back through `Cap::File{ops}` at the mediator (so a `FileOps::READ`
grant forbids a writable open before it reaches the backend) is the
clean follow-up; the backend already enforces it defensively today.

## Deferred (documented, not silently dropped)

`fstatat`/`statx` full field set, `renameat2`, `mkdirat`, `ftruncate`,
`pread`/`pwrite`, `readv`, `dup`/`fcntl`, per-mount write quotas, and
`max_open_fds` — all straightforward extensions on the same
trait+dispatch seam, added when a guest workload (M25 CPython stdlib
import) drives them.
