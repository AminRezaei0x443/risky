use risky_runtime::{Module, ModuleConfig, RunMode, RunOutcome, Runtime, RuntimeConfig};
use std::{env, fs};

#[test]
#[ignore = "requires Sail signature and guest ELF; run scripts/check-sail-integer.sh"]
fn engines_match_sail_integer_signature() {
    let elf = env::var_os("RISKY_SAIL_ELF").expect("guest ELF path");
    let signature = env::var_os("RISKY_SAIL_SIGNATURE").expect("Sail signature path");
    let expected: Vec<u8> = fs::read_to_string(signature)
        .unwrap()
        .lines()
        .flat_map(|line| u64::from_str_radix(line, 16).unwrap().to_le_bytes())
        .collect();
    let module = Module::from_elf(fs::read(elf).unwrap(), &ModuleConfig::new()).unwrap();
    let start = module.symbol("begin_signature").unwrap();
    let end = module.symbol("end_signature").unwrap();
    assert_eq!((end - start) as usize, expected.len());

    let engines = [
        ("reference", <Runtime>::run as fn(&mut Runtime) -> RunOutcome),
        ("predecoded", <Runtime>::run_fast),
        #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
        ("jit", <Runtime>::run_jit),
    ];
    for (name, run) in engines {
        let config = RuntimeConfig {
            mem_base: 0x8000_0000,
            mem_size: 2 * 1024 * 1024,
            linux_stack: false,
            mode: RunMode::TestRunner {
                tohost_addr: module.symbol("tohost").unwrap(),
            },
            ..RuntimeConfig::default()
        };
        let mut runtime = Runtime::instantiate(&module, config).unwrap();
        assert!(
            matches!(run(&mut runtime), RunOutcome::TestSignal { raw: 1 }),
            "{name}"
        );
        let actual = runtime
            .mem()
            .read_bytes_unchecked(start, expected.len())
            .unwrap();
        for (index, (actual, expected)) in actual
            .chunks_exact(8)
            .zip(expected.chunks_exact(8))
            .enumerate()
        {
            assert_eq!(actual, expected, "{name} signature word {index}");
        }
    }
}
