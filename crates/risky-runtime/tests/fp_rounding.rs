//! Rounding modes on every engine: static and dynamic `rm`, and the traps
//! for reserved static modes and invalid `frm` values.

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

fn runtime(code: &[u32], engine: Engine) -> Runtime {
    let module = Module::from_elf(elf(code), &ModuleConfig::new()).unwrap();
    let cfg = RuntimeConfig {
        mem_size: 16 << 20,
        stack_top: 0x80_0000,
        engine,
        ..RuntimeConfig::default()
    };
    Runtime::instantiate(&module, cfg).unwrap()
}

const ADDI_T2_X0: u32 = 0x0000_0393; // addi t2, x0, imm (imm in bits 31:20)
const CSRW_FRM_T2: u32 = 0x0023_9073; // csrrw x0, frm, t2
/// Ends a program without depending on a syscall handler: `addi a7, x0,
/// 93`, so a later test can tell whether it ran, then `ebreak`, which every
/// engine reports as [`Trap::Breakpoint`].
const END: [u32; 2] = [
    0x05d0_0893, // addi a7, x0, 93
    0x0010_0073, // ebreak
];

/// `1.0f / 3.0f` with the dynamic mode set to `frm`, and with static RUP and
/// RTZ, on every engine.
#[test]
fn dynamic_and_static_rounding_modes() {
    // 1/3 in units of the last place is 0x3eaaaaaa.aaa...
    let expected = [0x3eaa_aaab, 0x3eaa_aaaa, 0x3eaa_aaaa, 0x3eaa_aaab, 0x3eaa_aaab];
    for (frm, want) in expected.into_iter().enumerate() {
        let mut code = vec![
            0x3f80_02b7, // lui t0, 0x3f800 (1.0f)
            0xf002_8153, // fmv.w.x f2, t0
            0x4040_0337, // lui t1, 0x40400 (3.0f)
            0xf003_01d3, // fmv.w.x f3, t1
            ADDI_T2_X0 | ((frm as u32) << 20),
            CSRW_FRM_T2,
            0x1831_70d3, // fdiv.s f1, f2, f3, dyn
            0x1831_3253, // fdiv.s f4, f2, f3, rup
            0x1831_12d3, // fdiv.s f5, f2, f3, rtz
        ];
        code.extend_from_slice(&END);
        for engine in engines() {
            let mut rt = runtime(&code, engine);
            let outcome = rt.run_engine();
            assert!(matches!(outcome, RunOutcome::Trapped(Trap::Breakpoint { .. })), "{engine:?} frm={frm}: {outcome:?}");
            let cpu = rt.cpu();
            let f = |i: usize| cpu.fregs[i] as u32;
            assert_eq!(f(1), want, "{engine:?} frm={frm}: dynamic");
            assert_eq!(f(4), 0x3eaa_aaab, "{engine:?} frm={frm}: static rup");
            assert_eq!(f(5), 0x3eaa_aaaa, "{engine:?} frm={frm}: static rtz");
            assert_eq!(cpu.fcsr, (frm as u32) << 5 | 0x01, "{engine:?} frm={frm}: fcsr = frm | NX");
        }
    }
}

/// With `frm` set to 5, 6, or 7, an instruction using the dynamic mode traps
/// as illegal, reporting its encoding, before any later instruction runs.
#[test]
fn invalid_dynamic_mode_traps() {
    let dyn_ops = [
        0x0031_70d3, // fadd.s f1, f2, f3, dyn
        0xc001_7553, // fcvt.w.s a0, f2, dyn
        0x4201_70d3, // fcvt.d.s f1, f2, dyn (exact, but rm is still checked)
        0x2231_70c3, // fmadd.d f1, f2, f3, f4, dyn
    ];
    for frm in 5..=7u32 {
        for op in dyn_ops {
            let mut code = vec![ADDI_T2_X0 | (frm << 20), CSRW_FRM_T2, op];
            code.extend_from_slice(&END);
            for engine in engines() {
                let mut rt = runtime(&code, engine);
                let outcome = rt.run_engine();
                let pc = BASE + 8;
                assert!(
                    matches!(outcome, RunOutcome::Trapped(Trap::IllegalInstruction { pc: p, raw }) if p == pc && raw == op),
                    "{engine:?} frm={frm} op={op:#x}: {outcome:?}"
                );
                let cpu = rt.cpu();
                assert_eq!(cpu.fcsr, frm << 5, "{engine:?}: no flags raised");
                // The trap is precise: nothing after the instruction ran.
                assert_eq!(cpu.x(17), 0, "{engine:?} frm={frm} op={op:#x}: a7 written after the trap");
            }
        }
    }
}

/// Static `rm` values 5 and 6 are reserved: the instruction is illegal
/// whatever `frm` holds.
#[test]
fn reserved_static_modes_trap() {
    for rm in [5u32, 6] {
        let op = 0x0031_00d3 | (rm << 12); // fadd.s f1, f2, f3, rm
        let mut code = vec![op];
        code.extend_from_slice(&END);
        for engine in engines() {
            let mut rt = runtime(&code, engine);
            let outcome = rt.run_engine();
            assert!(
                matches!(outcome, RunOutcome::Trapped(Trap::IllegalInstruction { pc: BASE, raw }) if raw == op),
                "{engine:?} rm={rm}: {outcome:?}"
            );
        }
    }
}
