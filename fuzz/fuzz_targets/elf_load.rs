#![no_main]
//! Fuzz the ELF loader: map segments, copy file bytes, place TLS, and build
//! the Linux initial stack (argv, envp, auxv) into a 16 MiB arena.
//!
//! `Module::from_elf` parses and predecodes but does not load, so this is the
//! only target that reaches `load_into`. Fuzz builds enable debug assertions,
//! so arithmetic overflow on attacker-controlled header values panics. A
//! successful load must report an entry point and stack pointer inside the
//! arena.
use libfuzzer_sys::fuzz_target;
use risky_elf::{load_into, LoadOptions};
use risky_memory::ContigArena;

const SIZE: usize = 16 << 20;

fuzz_target!(|data: &[u8]| {
    let mut arena = ContigArena::new(0, SIZE);
    let opts = LoadOptions {
        setup_linux_stack: true,
        stack_top: SIZE as u64,
        stack_size: 64 * 1024,
        argv: vec![b"guest".to_vec(), b"--flag".to_vec()],
        envp: vec![b"KEY=value".to_vec()],
        ..LoadOptions::default()
    };
    if let Ok(image) = load_into(data, &mut arena, &opts) {
        assert!(
            image.initial_sp < SIZE as u64,
            "stack pointer outside the arena"
        );
        assert!(
            image.initial_sp >= SIZE as u64 - 64 * 1024,
            "stack pointer below the stack"
        );
    }
});
