# risky-syscall

Linux userspace syscall adapter and virtual filesystems for RISC-V guests.

`LinuxLike` implements the supported guest syscall subset. It starts with an empty filesystem. Use `MountTable` and `HostDirFs` to expose selected host-controlled directories, which are read-only by default. Host-backed adapters run with the process's permissions. Configure runtime grants and mount policy together.

From the repository root:

```sh
cargo test -p risky-syscall
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
