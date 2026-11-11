//! Standalone CPython/libriscv comparison harness.
//!
//! The default build uses libriscv's interpreter. Pass
//! `--features binary-translation` to select its whole-program C
//! translation backend. Keeping this outside the workspace prevents Cargo's
//! feature unification from forcing binary translation on both variants.

use std::ffi::CStr;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use libriscv::{
    ErrorContext, Machine, Options, StdoutContext, SyscallContext, SyscallId, SyscallRegistry,
    SyscallRegistryBuilder, SyscallResult, error_handler, stdout_handler, syscall,
};

static ELF_HEAP_BASE: AtomicU64 = AtomicU64::new(0);

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().expect("ELF u16"))
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("ELF u32"))
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("ELF u64"))
}

/// Return the first page after the ELF's highest `PT_LOAD` segment.
fn elf_heap_base(elf: &[u8]) -> u64 {
    assert_eq!(elf.get(..4), Some(b"\x7fELF".as_slice()), "ELF magic");
    let phoff = read_u64(elf, 0x20) as usize;
    let phentsize = read_u16(elf, 0x36) as usize;
    let phnum = read_u16(elf, 0x38) as usize;
    let end = (0..phnum)
        .filter_map(|index| {
            let base = phoff.checked_add(index.checked_mul(phentsize)?)?;
            (read_u32(elf, base) == 1)
                .then(|| read_u64(elf, base + 0x10).saturating_add(read_u64(elf, base + 0x28)))
        })
        .max()
        .expect("ELF has a PT_LOAD segment");
    end.saturating_add(4095) & !4095
}

#[error_handler]
fn error_callback(ctx: &mut ErrorContext) {
    let message = ctx
        .message()
        .map_or_else(|| "<no message>".into(), CStr::to_string_lossy);
    eprintln!(
        "libriscv exception: type={:?} message={message} data={:#x}",
        ctx.error_type(),
        ctx.data()
    );
}

#[stdout_handler]
fn stdout_callback(ctx: &mut StdoutContext) {
    let _ = std::io::stdout().write_all(ctx.data());
}

#[syscall(id = 226)]
fn no_op_mprotect(ctx: &mut SyscallContext) -> SyscallResult<()> {
    let mut registers = ctx.registers()?;
    eprintln!(
        "libriscv mprotect workaround: addr={:#x} len={:#x} prot={:#x}",
        registers.x(10)?,
        registers.x(11)?,
        registers.x(12)?
    );
    registers.set_x(10, 0)?;
    Ok(())
}

#[syscall(id = 214)]
fn fixed_brk(ctx: &mut SyscallContext) -> SyscallResult<()> {
    // libriscv 0.3 advances the reported program break without making the
    // added pages writable. Holding the break at the ELF heap base makes
    // glibc fall back to the mmap allocator, whose pages are provisioned.
    ctx.registers()?
        .set_x(10, ELF_HEAP_BASE.load(Ordering::Relaxed))?;
    Ok(())
}

#[syscall(id = 278)]
fn deterministic_getrandom(ctx: &mut SyscallContext) -> SyscallResult<()> {
    let (destination, length) = {
        let registers = ctx.registers()?;
        (registers.x(10)?, registers.x(11)?)
    };
    if length > 1024 * 1024 {
        ctx.registers()?.set_x(10, u64::MAX - 21)?; // -EINVAL
        return Ok(());
    }
    ctx.write(destination, &vec![0; length as usize])?;
    ctx.registers()?.set_x(10, length)?;
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let executable = args
        .get(1)
        .map_or("/usr/local/bin/python3.12", String::as_str);
    let code = args.get(2).map_or("print(6*7)", String::as_str);
    let elf = std::fs::read(executable).expect("read RV64 CPython executable");
    ELF_HEAP_BASE.store(elf_heap_base(&elf), Ordering::Relaxed);

    let options = Options::builder()
        .max_memory(2u64 * 1024 * 1024 * 1024)
        .strict_sandbox(false)
        .args([executable, "-S", "-c", code])
        .error_handler(error_callback_handler())
        .stdout_handler(stdout_callback_handler())
        .build()
        .expect("libriscv options");

    let started_new = Instant::now();
    let mut machine =
        Machine::new(&elf, options, &SyscallRegistry::empty()).expect("construct libriscv machine");
    let override_mprotect = std::env::var_os("LIBRISCV_NOP_MPROTECT").is_some();
    let disable_brk = std::env::var_os("LIBRISCV_DISABLE_BRK").is_some();
    let deterministic = std::env::var_os("LIBRISCV_DETERMINISTIC").is_some();
    let _override_registry = if override_mprotect || disable_brk || deterministic {
        let mut builder = SyscallRegistryBuilder::new();
        if override_mprotect {
            builder
                .register(
                    SyscallId::new(226).expect("mprotect syscall id"),
                    no_op_mprotect_handler(),
                )
                .expect("override libriscv mprotect");
        }
        if disable_brk {
            builder
                .register(
                    SyscallId::new(214).expect("brk syscall id"),
                    fixed_brk_handler(),
                )
                .expect("override libriscv brk");
        }
        if deterministic {
            builder
                .register(
                    SyscallId::new(278).expect("getrandom syscall id"),
                    deterministic_getrandom_handler(),
                )
                .expect("override libriscv getrandom");
        }
        Some(builder.build())
    } else {
        None
    };
    machine
        .allow_file("/usr/local/lib/python3.12")
        .expect("allow CPython stdlib");
    machine
        .allow_file("/usr/local/lib/python312.zip")
        .expect("allow zipped CPython bootstrap stdlib");
    let build_ms = started_new.elapsed().as_secs_f64() * 1e3;

    let started_run = Instant::now();
    let result = machine.run(u64::MAX);
    let wall = started_run.elapsed().as_secs_f64();
    let instructions = machine.instruction_counter();
    let mips = instructions as f64 / wall / 1e6;

    match result {
        Ok(()) => println!(
            "RESULT engine=libriscv build_ms={build_ms:.1} wall_ms={:.1} instr={instructions} mips={mips:.1} ret={}",
            wall * 1e3,
            machine.return_value()
        ),
        Err(error) => {
            let registers = machine.registers().expect("registers after failure");
            println!(
                "RESULT engine=libriscv build_ms={build_ms:.1} wall_ms={:.1} instr={instructions} status=run_failed pc={:#x} ra={:#x} sp={:#x} tp={:#x} a0={:#x} a1={:#x} a2={:#x} a7={:#x} error={error:?}",
                wall * 1e3,
                registers.pc(),
                registers.x(1).expect("ra"),
                registers.x(2).expect("sp"),
                registers.x(4).expect("tp"),
                registers.x(10).expect("a0"),
                registers.x(11).expect("a1"),
                registers.x(12).expect("a2"),
                registers.x(17).expect("a7")
            );
        }
    }
}
