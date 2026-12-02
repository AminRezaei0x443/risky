//! Write starting corpora for the `risky_image` and `jit_cache` fuzz
//! targets from real programs.
//!
//! ```sh
//! cargo run --example fuzz_seeds --features linux,jit,image-cache -- fuzz/corpus prog1 prog2 ...
//! ```
//!
//! For each ELF it writes `<corpus>/risky_image/<name>.risky`, then runs the
//! program on the JIT with an on-disk cache and writes each cache file to
//! `<corpus>/jit_cache/<name>-<n>.rjc`, prefixed with the 32-byte module
//! hash the `jit_cache` target reads first. Every cache file must pass the
//! target's round-trip check, and the run fails if none was written.

use risky_runtime::{jit_cache_fuzzing, Engine, Limits, Module, ModuleConfig, Runtime, RuntimeConfig};
use std::path::{Path, PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let corpus = PathBuf::from(args.next().ok_or("usage: fuzz_seeds <corpus dir> <elf>...")?);
    let images = corpus.join("risky_image");
    let caches = corpus.join("jit_cache");
    std::fs::create_dir_all(&images)?;
    std::fs::create_dir_all(&caches)?;
    let mut total = 0;
    for elf in args {
        let name = Path::new(&elf).file_name().ok_or("bad path")?.to_string_lossy().into_owned();
        let bytes = std::fs::read(&elf)?;
        std::fs::write(images.join(format!("{name}.risky")), Module::from_elf(bytes.clone(), &ModuleConfig::new())?.to_risky())?;
        let hash = jit_cache_fuzzing::module_hash(&bytes);

        let dir = std::env::temp_dir().join(format!("risky-fuzz-seeds-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let module = Module::from_elf(bytes, &ModuleConfig::new().with_ondisk_cache_dir(&dir))?;
            let mut cfg = RuntimeConfig::default().with_engine(Engine::Jit);
            cfg.limits = Limits { instruction_limit: 5_000_000, ..Limits::default() };
            let mut rt = Runtime::instantiate(&module, cfg)?;
            let outcome = rt.run_engine();
            eprintln!("{name}: {outcome:?}");
        }
        let mut n = 0;
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let file = std::fs::read(entry.path())?;
            // A file the runtime just wrote must decode and re-encode to
            // itself; anything else means this tool and the format disagree.
            if jit_cache_fuzzing::cache_round_trip(&file, &hash).as_deref() != Some(&file[..]) {
                return Err(format!("{name}: cache file {} does not round-trip", entry.path().display()).into());
            }
            let mut seed = hash.to_vec();
            seed.extend_from_slice(&file);
            std::fs::write(caches.join(format!("{name}-{n}.rjc")), seed)?;
            n += 1;
        }
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!("{name}: {n} cache file(s)");
        total += n;
    }
    if total == 0 {
        return Err("no JIT cache seeds were written".into());
    }
    Ok(())
}
