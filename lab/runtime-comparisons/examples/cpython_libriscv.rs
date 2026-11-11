//! Run CPython under libriscv (binary-translation build) for a
//! head-to-head with risky's JIT. Uses the standard prefix layout
//! (`/usr/local/bin/python3.12` + `/usr/local/lib/python3.12`) so
//! CPython finds its stdlib without env vars (libriscv's Rust wrapper
//! has no envp support). The benchmark holds libriscv's broken `brk`
//! implementation at the ELF heap base so glibc falls back to `mmap`,
//! and uses an uncompressed stdlib zip because directory enumeration
//! returns EBADF. See `lab/libriscv-cpython` for the interp/BT switch.
//!
//! Usage: cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example cpython_libriscv -- "<code>"

use std::ffi::CStr;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use libriscv::{
    ErrorContext, StdoutContext, SyscallContext, SyscallId, SyscallRegistryBuilder, SyscallResult,
    error_handler, stdout_handler, syscall,
};
use risky_elf::Elf64;

static ELF_HEAP_BASE: AtomicU64 = AtomicU64::new(0);

fn elf_heap_base(elf: &[u8]) -> u64 {
    let parsed = Elf64::parse(elf).expect("parse RV64 CPython ELF");
    let end = parsed
        .program_headers()
        .expect("read RV64 CPython program headers")
        .into_iter()
        .filter(|header| header.p_type == 1) // PT_LOAD
        .map(|header| header.p_vaddr.saturating_add(header.p_memsz))
        .max()
        .expect("RV64 CPython ELF has a load segment");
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

#[syscall(id = 214)]
fn fixed_brk(ctx: &mut SyscallContext) -> SyscallResult<()> {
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
        ctx.registers()?.set_x(10, u64::MAX - 21)?;
        return Ok(());
    }
    ctx.write(destination, &vec![0; length as usize])?;
    ctx.registers()?.set_x(10, length)?;
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let code = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "print(6*7)".to_string());
    let exe = "/usr/local/bin/python3.12";
    let elf = std::fs::read(exe).expect("cpython not at /usr/local/bin/python3.12");
    ELF_HEAP_BASE.store(elf_heap_base(&elf), Ordering::Relaxed);

    use libriscv::{Machine, Options, SyscallRegistry};
    let options = Options::builder()
        .max_memory(2u64 * 1024 * 1024 * 1024)
        .strict_sandbox(false) // allow host filesystem for the stdlib
        .args([exe, "-S", "-c", &code])
        .error_handler(error_callback_handler())
        .stdout_handler(stdout_callback_handler())
        .build()
        .expect("libriscv options");
    let registry = SyscallRegistry::empty();

    let t_new = Instant::now();
    let mut machine = match Machine::new(&elf, options, &registry) {
        Ok(m) => m,
        Err(e) => {
            println!("RESULT engine=libriscv status=new_failed error={e:?}");
            return;
        }
    };
    let mut overrides = SyscallRegistryBuilder::new();
    overrides
        .register(SyscallId::new(214).unwrap(), fixed_brk_handler())
        .expect("override libriscv brk");
    overrides
        .register(
            SyscallId::new(278).unwrap(),
            deterministic_getrandom_handler(),
        )
        .expect("override libriscv getrandom");
    let _overrides = overrides.build();
    let _ = machine.allow_file("/usr/local/lib/python3.12");
    let _ = machine.allow_file("/usr/local/lib/python312.zip");
    let build_ms = t_new.elapsed().as_secs_f64() * 1e3;

    let t0 = Instant::now();
    let run = machine.run(u64::MAX);
    let wall = t0.elapsed().as_secs_f64();
    let instr = machine.instruction_counter();
    let mips = (instr as f64 / wall) / 1e6;
    match run {
        Ok(()) => println!(
            "RESULT engine=libriscv build_ms={build_ms:.1} wall_ms={:.1} instr={instr} mips={mips:.1} ret={}",
            wall * 1e3,
            machine.return_value()
        ),
        Err(e) => {
            let regs = machine
                .registers()
                .expect("libriscv registers after failure");
            let pc = regs.pc();
            let sp = regs.x(2).expect("sp");
            let tp = regs.x(4).expect("tp");
            let ra = regs.x(1).expect("ra");
            println!(
                "RESULT engine=libriscv build_ms={build_ms:.1} wall_ms={:.1} instr={instr} status=run_failed pc={pc:#x} ra={ra:#x} sp={sp:#x} tp={tp:#x} error={e:?}",
                wall * 1e3
            );
        }
    }
}
