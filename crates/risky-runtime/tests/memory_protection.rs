//! Guest `mmap`, `mprotect`, and `munmap` change what the guest can access on
//! every engine, including code the JIT compiled before the change.

#![cfg(feature = "linux")]

use risky_runtime::{Engine, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig, Trap};

const BASE: u64 = 0x10000;

/// A static RV64 ELF with `code` at [`BASE`].
fn elf(code: &[u32]) -> Vec<u8> {
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut o = vec![0u8; 0x1000];
    o[0..4].copy_from_slice(b"\x7fELF");
    o[4] = 2; // 64-bit
    o[5] = 1; // little-endian
    o[6] = 1;
    o[0x10..0x12].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    o[0x12..0x14].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    o[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
    o[0x18..0x20].copy_from_slice(&BASE.to_le_bytes());
    o[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
    o[0x34..0x36].copy_from_slice(&64u16.to_le_bytes());
    o[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
    o[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
    let ph = 0x40;
    o[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    o[ph + 4..ph + 8].copy_from_slice(&5u32.to_le_bytes()); // R+X
    o[ph + 8..ph + 16].copy_from_slice(&0x1000u64.to_le_bytes());
    o[ph + 16..ph + 24].copy_from_slice(&BASE.to_le_bytes());
    o[ph + 24..ph + 32].copy_from_slice(&BASE.to_le_bytes());
    o[ph + 32..ph + 40].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
    o[ph + 40..ph + 48].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
    o[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());
    o.extend_from_slice(&bytes);
    o
}

fn engines() -> Vec<Engine> {
    let mut v = vec![Engine::Reference, Engine::Fast];
    if cfg!(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))) {
        v.push(Engine::Jit);
    }
    v
}

/// `mmap` one read-write page, then twice: store to it, `mprotect` it
/// read-only, and load from it. The second store faults.
const PROGRAM: [u32; 21] = [
    0x0de0_0893, // li a7, 222 (mmap)
    0x0000_0513, // li a0, 0
    0x0000_15b7, // lui a1, 0x1 (4096)
    0x0030_0613, // li a2, 3 (PROT_READ | PROT_WRITE)
    0x0220_0693, // li a3, 0x22 (MAP_PRIVATE | MAP_ANONYMOUS)
    0xfff0_0713, // li a4, -1
    0x0000_0793, // li a5, 0
    0x0000_0073, // ecall
    0x0005_0413, // mv s0, a0
    0x0020_0493, // li s1, 2
    0x02a0_0293, // li t0, 42
    0x0054_3023, // loop: sd t0, 0(s0)
    0x0e20_0893, // li a7, 226 (mprotect)
    0x0004_0513, // mv a0, s0
    0x0000_15b7, // lui a1, 0x1
    0x0010_0613, // li a2, 1 (PROT_READ)
    0x0000_0073, // ecall
    0x0004_3303, // ld t1, 0(s0)
    0xfff4_8493, // addi s1, s1, -1
    0xfe04_90e3, // bnez s1, loop
    0x0010_0073, // ebreak
];
const STORE_PC: u64 = BASE + 11 * 4;

/// Run `code` on every engine with both memory backends and pass each
/// outcome and final `(s0, s1, t1)` to `check`.
fn each_engine(code: &[u32], check: impl Fn(&str, RunOutcome, u64, u64, u64)) {
    let module = Module::from_elf(elf(code), &ModuleConfig::new()).unwrap();
    for engine in engines() {
        let cfg = RuntimeConfig { engine, ..RuntimeConfig::default() };
        let mut rt = Runtime::instantiate(&module, cfg.clone()).unwrap();
        let outcome = rt.run_engine();
        let c = rt.cpu();
        check(&format!("{engine:?} ContigArena"), outcome, c.x(8), c.x(9), c.x(6));
        #[cfg(feature = "sparse")]
        {
            let mut rt = Runtime::instantiate_sparse(&module, cfg).unwrap();
            let outcome = rt.run_engine();
            let c = rt.cpu();
            check(&format!("{engine:?} SparsePages"), outcome, c.x(8), c.x(9), c.x(6));
        }
    }
}

#[test]
fn mprotect_revokes_write_access_on_every_engine() {
    each_engine(&PROGRAM, |engine, outcome, page, s1, t1| {
        assert!(
            matches!(outcome, RunOutcome::Trapped(Trap::StoreFault { pc, addr }) if pc == STORE_PC && addr == page),
            "{engine}: {outcome:?}"
        );
        // The read after the first mprotect saw the first store.
        assert_eq!(t1, 42, "{engine}");
        assert_eq!(s1, 1, "{engine}: one iteration completed");
    });
}

/// Like [`PROGRAM`], but `munmap`s the page instead, so the load faults.
#[test]
fn munmap_revokes_access_on_every_engine() {
    let mut code = PROGRAM;
    code[12] = 0x0d70_0893; // li a7, 215 (munmap)
    each_engine(&code, |engine, outcome, page, _, _| {
        assert!(
            matches!(outcome, RunOutcome::Trapped(Trap::LoadFault { pc, addr }) if pc == STORE_PC + 6 * 4 && addr == page),
            "{engine}: {outcome:?}"
        );
    });
}

/// Code on the text's second page, called 100 times (so the fast
/// interpreter and the JIT have cached it), then made read-only with
/// `mprotect` and called again.
fn exec_revocation_program() -> Vec<u32> {
    let mut code = vec![
        0x0640_0493, // li s1, 100
        0x0001_1437, // lui s0, 0x11 (func, on the second page)
        0x0004_00e7, // loop: jalr ra, 0(s0)
        0xfff4_8493, // addi s1, s1, -1
        0xfe04_9ce3, // bnez s1, loop
        0x0e20_0893, // li a7, 226 (mprotect)
        0x0004_0513, // mv a0, s0
        0x0000_15b7, // lui a1, 0x1 (4096)
        0x0010_0613, // li a2, 1 (PROT_READ)
        0x0000_0073, // ecall
        0x0004_00e7, // jalr ra, 0(s0): the fetch at func faults
        0x0010_0073, // ebreak
    ];
    code.resize(0x400, 0x0000_0013); // nops up to the second page
    code.extend([
        0x0015_0513, // func: addi a0, a0, 1
        0x0000_8067, // ret
    ]);
    code
}

/// Removing execute permission from code every engine has already run
/// makes the next fetch from it fault, as in the reference interpreter.
#[test]
fn mprotect_revokes_execute_access_on_every_engine() {
    let func = BASE + 0x1000;
    each_engine(&exec_revocation_program(), |engine, outcome, _, s1, _| {
        assert!(
            matches!(outcome, RunOutcome::Trapped(Trap::InstructionFault { pc }) if pc == func),
            "{engine}: {outcome:?}"
        );
        assert_eq!(s1, 0, "{engine}: the loop completed before the mprotect");
    });
}

/// Text split by `mprotect` into a read-execute page and an execute-only
/// page, both executable but now two regions, with a 4-byte instruction
/// that starts two bytes before the boundary.
fn split_text_program() -> Vec<u32> {
    let mut code = vec![
        0x0e20_0893, // li a7, 226 (mprotect)
        0x0001_1537, // lui a0, 0x11 (the second page)
        0x0000_15b7, // lui a1, 0x1 (4096)
        0x0040_0613, // li a2, 4 (PROT_EXEC)
        0x0000_0073, // ecall
    ];
    code.resize(0x3ff, 0x0000_0013); // nops up to 0x10ffc
    code.push(0x0513_0001); // c.nop; low half of `addi a0, a0, 1` at 0x10ffe
    code.push(0x9002_0015); // its high half; c.ebreak at 0x11002
    code
}

/// `ContigArena` serves a fetch from one region only, so the reference
/// engine faults on the instruction crossing into the execute-only page.
/// The fast and JIT engines must fault there too, although both pages are
/// executable.
#[test]
fn fetch_across_a_split_region_faults_on_every_engine() {
    let module = Module::from_elf(elf(&split_text_program()), &ModuleConfig::new()).unwrap();
    for engine in engines() {
        let cfg = RuntimeConfig { engine, ..RuntimeConfig::default() };
        let mut rt = Runtime::instantiate(&module, cfg).unwrap();
        let outcome = rt.run_engine();
        assert!(
            matches!(outcome, RunOutcome::Trapped(Trap::InstructionFault { pc }) if pc == BASE + 0xffe),
            "{engine:?}: {outcome:?}"
        );
    }
}
