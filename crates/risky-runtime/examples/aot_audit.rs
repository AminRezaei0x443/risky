//! Print the M27 static hybrid-AOT coverage of an RV64 ELF.

#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use risky_runtime::aot::audit_module;
    use risky_runtime::{Module, ModuleConfig};

    let path = std::env::args()
        .nth(1)
        .ok_or("usage: aot_audit <guest.elf>")?;
    let module = Module::from_elf(std::fs::read(path)?, &ModuleConfig::new())?;
    let audit = audit_module(&module)?;
    println!("executable_bytes={}", audit.executable_bytes);
    println!("function_symbols={}", audit.function_symbols);
    println!("unique_functions={}", audit.unique_functions);
    println!("function_bytes={}", audit.function_bytes);
    println!(
        "function_byte_coverage={:.2}%",
        audit.function_byte_coverage() * 100.0
    );
    println!("decoded_functions={}", audit.decoded_functions);
    println!("supported_functions={}", audit.supported_functions);
    println!("function_coverage={:.2}%", audit.function_coverage() * 100.0);
    println!("instructions={}", audit.instructions);
    println!("supported_instructions={}", audit.supported_instructions);
    println!(
        "instruction_coverage={:.2}%",
        audit.instruction_coverage() * 100.0
    );
    println!("conditional_branches={}", audit.conditional_branches);
    println!("direct_jumps={}", audit.direct_jumps);
    println!("indirect_jumps={}", audit.indirect_jumps);
    println!("environment_exits={}", audit.environment_exits);
    println!("unsupported:");
    for class in &audit.unsupported {
        println!(
            "  {} occurrences={} functions={}",
            class.instruction, class.occurrences, class.functions
        );
    }
    Ok(())
}

#[cfg(not(all(feature = "cranelift", target_arch = "x86_64")))]
fn main() {
    eprintln!("aot_audit requires x86_64 and --features cranelift");
    std::process::exit(2);
}
