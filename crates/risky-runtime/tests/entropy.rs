//! The handler's random source reaches the guest through both `AT_RANDOM`
//! and `getrandom`.

#![cfg(feature = "linux")]

use risky_runtime::{Module, ModuleConfig, Runtime, RuntimeConfig};
use risky_syscall::LinuxLike;
use risky_syscall::entropy::{Entropy, Seeded};

/// Any ELF works: the test reads the initial stack before running.
fn module() -> Module {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../elfs/hello/target/riscv64imac-unknown-none-elf/release/hello");
    let bytes = std::fs::read(path).unwrap_or_else(|_| {
        // A minimal static ELF: one executable page containing `ebreak`.
        let mut o = vec![0u8; 0x1000];
        o[0..4].copy_from_slice(b"\x7fELF");
        o[4] = 2;
        o[5] = 1;
        o[6] = 1;
        o[0x10] = 2;
        o[0x12] = 243;
        o[0x14] = 1;
        o[0x18..0x20].copy_from_slice(&0x10000u64.to_le_bytes());
        o[0x20] = 0x40;
        o[0x34] = 64;
        o[0x36] = 56;
        o[0x38] = 1;
        let ph = 0x40;
        o[ph] = 1;
        o[ph + 4] = 5;
        o[ph + 8..ph + 16].copy_from_slice(&0x1000u64.to_le_bytes());
        o[ph + 16..ph + 24].copy_from_slice(&0x10000u64.to_le_bytes());
        o[ph + 24..ph + 32].copy_from_slice(&0x10000u64.to_le_bytes());
        o[ph + 32..ph + 40].copy_from_slice(&4u64.to_le_bytes());
        o[ph + 40..ph + 48].copy_from_slice(&4u64.to_le_bytes());
        o[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());
        o.extend_from_slice(&0x0010_0073u32.to_le_bytes());
        o
    });
    Module::from_elf(bytes, &ModuleConfig::new()).unwrap()
}

/// The 16 bytes `AT_RANDOM` points to, found by walking the initial stack:
/// argc, argv and its NULL, envp and its NULL, then (key, value) pairs.
fn at_random(rt: &Runtime) -> [u8; 16] {
    let u64_at = |a: u64| u64::from_le_bytes(rt.read_guest(a, 8).unwrap().try_into().unwrap());
    let mut p = rt.cpu().x(2);
    let argc = u64_at(p);
    p += 8 * (argc + 2);
    while u64_at(p) != 0 {
        p += 8;
    }
    p += 8;
    loop {
        let (key, val) = (u64_at(p), u64_at(p + 8));
        assert_ne!(key, 0, "no AT_RANDOM entry");
        if key == 25 {
            return rt.read_guest(val, 16).unwrap().try_into().unwrap();
        }
        p += 16;
    }
}

#[test]
fn at_random_comes_from_the_handler() {
    let module = module();
    let rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    assert_eq!(at_random(&rt), [0; 16], "the default source is zeros");

    let handler = LinuxLike::new().with_entropy(Seeded::new(42));
    let rt = Runtime::instantiate_with(&module, RuntimeConfig::default(), handler).unwrap();
    let mut want = [0u8; 16];
    Seeded::new(42).fill(&mut want);
    assert_eq!(at_random(&rt), want);
}

#[test]
fn getrandom_continues_the_same_stream() {
    use risky_core::Cpu64;
    use risky_syscall::{SyscallContext, SyscallHandler};
    use risky_memory::{ContigArena, GuestMemory, Perm};
    let mut h = LinuxLike::new().with_entropy(Seeded::new(9));
    h.passthrough_io = false;
    let mut mem = ContigArena::new(0x1000, 0x2000);
    mem.map(0x1000, 0x2000, Perm::RW).unwrap();
    let first = h.at_random();
    let mut cpu = Cpu64::new();
    h.dispatch(SyscallContext { cpu: &mut cpu, mem: &mut mem, nr: risky_syscall::nr::GETRANDOM, args: [0x1000, 40, 0, 0, 0, 0] });
    assert_eq!(cpu.x(10), 40);
    // AT_RANDOM takes the first two 8-byte words and getrandom the next five.
    let mut want = [0u8; 56];
    Seeded::new(9).fill(&mut want);
    assert_eq!(first, want[..16]);
    let mut got = [0u8; 40];
    mem.read_bytes(0x1000, &mut got).unwrap();
    assert_eq!(got, want[16..]);
    assert_eq!(mem.read_u8(0x1000 + 40), Ok(0), "nothing past len");
}
