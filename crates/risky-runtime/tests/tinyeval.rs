//! M15: drive the tiny expression-language guest end-to-end through the
//! embedding stack — host stages an expression string, the guest interpreter
//! parses + evaluates it, the result comes back.

use risky_runtime::{Caps, Module, ModuleConfig, Runtime, RuntimeConfig, TypedCallResult};
use std::path::PathBuf;

fn load_tinyeval() -> Option<Module> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release/tinyeval");
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap())
}

fn eval(rt: &mut Runtime, module: &Module, expr: &[u8]) -> i64 {
    let r: Result<TypedCallResult<i64>, _> = rt.typed_call(module, "eval_expr", (expr,));
    match r.unwrap() {
        TypedCallResult::Returned(v) => v,
        other => panic!("eval({:?}) -> {other:?}", core::str::from_utf8(expr)),
    }
}

#[test]
fn tinyeval_runs_a_guest_language_end_to_end() {
    let Some(module) = load_tinyeval() else { return };
    // Default-deny + explicit Cap::Mem grant (the buffer arg host-allocs).
    let mut rt = Runtime::instantiate(
        &module,
        RuntimeConfig::default().with_caps(Caps::permissive_legacy()),
    )
    .unwrap();

    assert_eq!(eval(&mut rt, &module, b"2+3*4"), 14, "precedence");
    assert_eq!(eval(&mut rt, &module, b"(2+3)*4"), 20, "parens");
    assert_eq!(eval(&mut rt, &module, b"100 - 7 * 3"), 79, "whitespace + precedence");
    assert_eq!(eval(&mut rt, &module, b"-5 + 2"), -3, "unary minus");
    assert_eq!(eval(&mut rt, &module, b"84 / 2 / 3"), 14, "left-assoc divide");
    assert_eq!(eval(&mut rt, &module, b"((1+2)*(3+4))"), 21, "nested");
}
