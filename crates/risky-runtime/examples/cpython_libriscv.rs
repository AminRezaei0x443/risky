//! Run CPython under libriscv (binary-translation build) for a
//! head-to-head with risky. Uses the standard prefix layout
//! (`/usr/local/bin/python3.12` + `/usr/local/lib/python3.12`) so
//! CPython finds its stdlib without env vars (libriscv's Rust wrapper
//! has no envp support). `strict_sandbox(false)` + `allow_file` give it
//! host filesystem access.
//!
//! Usage: cargo run --release -p risky-runtime --example cpython_libriscv -- "<code>"

use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let code = args.get(1).cloned().unwrap_or_else(|| "print(6*7)".to_string());
    let exe = "/usr/local/bin/python3.12";
    let elf = std::fs::read(exe).expect("cpython not at /usr/local/bin/python3.12");

    use libriscv::{Machine, Options, SyscallRegistry};
    let options = Options::builder()
        .max_memory(2u64 * 1024 * 1024 * 1024)
        .strict_sandbox(false) // allow host filesystem for the stdlib
        .args([exe, "-S", "-c", &code])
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
    let _ = machine.allow_file("/usr/local/lib/python3.12");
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
        Err(e) => println!(
            "RESULT engine=libriscv build_ms={build_ms:.1} wall_ms={:.1} instr={instr} status=run_failed error={e:?}",
            wall * 1e3
        ),
    }
}
