# risky-syscall

Linux userspace syscall adapter and virtual filesystems for RISC-V guests.

`LinuxLike` implements a subset of the Linux RV64 syscall ABI; its rustdoc lists every handled syscall and its result. Outside file syscalls, its only host effect is copying guest writes to fds 1 and 2 to the host's stdout and stderr, which `passthrough_io = false` turns off. Clocks, randomness, and process identity are fixed values, and `brk`/`mmap` only hand out addresses in regions the embedder has already mapped.

File syscalls go to a `VirtualFs` backend. The default backend has no files. `HostDirFs` exposes one host directory, read-only unless built with `writable(true)`, and `MountTable` places backends at guest path prefixes. `HostDirFs` runs with the host process's permissions and checks each path by canonicalizing it and requiring the result to stay under the directory before using it. That check does not stop another host process that swaps in a symbolic link between the check and the use; the `HostDirFs` rustdoc lists this and the other cases it does not cover.

From the repository root:

```sh
cargo test -p risky-syscall
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
