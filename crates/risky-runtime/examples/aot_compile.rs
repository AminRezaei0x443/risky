//! Offline compiler for M27 hybrid Cranelift AOT artifacts.

#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use risky_runtime::aot::{AotCompileConfig, compile_module};
    use risky_runtime::{Module, ModuleConfig};

    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.len() != 2 && arguments.len() != 4 {
        return Err("usage: aot_compile <guest.elf> <output.risky-aot> [--min-instrs N]".into());
    }
    let input = &arguments[0];
    let output = &arguments[1];
    let minimum = if arguments.len() == 4 {
        if arguments[2] != "--min-instrs" {
            return Err(
                "usage: aot_compile <guest.elf> <output.risky-aot> [--min-instrs N]".into(),
            );
        }
        arguments[3]
            .to_str()
            .ok_or("minimum is not UTF-8")?
            .parse::<u64>()?
    } else {
        2
    };

    let bytes = std::fs::read(&input)?;
    let module = Module::from_elf(bytes, &ModuleConfig::new())?;
    let config = AotCompileConfig {
        min_function_instructions: minimum,
        ..AotCompileConfig::default()
    };
    let (artifact, report) = compile_module(&module, &config)?;
    artifact.write(&output)?;
    let artifact_bytes = std::fs::metadata(&output)?.len();
    println!("input={}", std::path::Path::new(&input).display());
    println!("output={}", std::path::Path::new(&output).display());
    println!("min_function_instructions={minimum}");
    println!("considered_functions={}", report.considered_functions);
    println!("compiled_functions={}", report.compiled_functions);
    println!("unsupported_functions={}", report.unsupported_functions);
    println!("policy_rejections={}", report.policy_rejections);
    println!("compile_failures={}", report.compile_failures);
    println!("entry_pcs={}", report.entry_pcs);
    println!("guest_instructions={}", report.guest_instructions);
    println!("native_bytes={}", report.native_bytes);
    println!("artifact_bytes={artifact_bytes}");
    println!("compile_ms={:.3}", report.compile_ms);
    Ok(())
}

#[cfg(not(all(feature = "cranelift", target_arch = "x86_64")))]
fn main() {
    eprintln!("aot_compile requires x86_64 and --features cranelift");
    std::process::exit(2);
}
