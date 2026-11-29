//! The `risky-gateway` binary refuses to start without a trust configuration.

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run(args: &[&str], env_keys: Option<&str>, stdin: &[u8]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_risky-gateway"));
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.env_remove("RISKY_GATEWAY_TRUSTED");
    if let Some(keys) = env_keys {
        cmd.env("RISKY_GATEWAY_TRUSTED", keys);
    }
    let mut child = cmd.spawn().expect("spawn risky-gateway");
    // A gateway that refuses to start can exit before reading its input,
    // which closes the pipe; the exit status and stderr are what matter.
    match child.stdin.take().unwrap().write_all(stdin) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        result => result.unwrap(),
    }
    child.wait_with_output().unwrap()
}

const KEY: &str = "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
const INIT: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n";

#[test]
fn refuses_to_start_without_trusted_signers() {
    let out = run(&[], None, INIT);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no trusted signer"));
    assert!(out.stdout.is_empty(), "must not serve");
}

#[test]
fn rejects_malformed_keys() {
    let out = run(&["--trust", "abcd"], None, b"");
    assert_eq!(out.status.code(), Some(2));
    let out = run(&[], Some("not-hex"), b"");
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn serves_with_a_trusted_key_from_flag_or_env() {
    for (args, env) in [(vec!["--trust", KEY], None), (vec![], Some(KEY))] {
        let out = run(&args, env, INIT);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains(env!("CARGO_PKG_VERSION")));
    }
}

#[test]
fn trust_any_signer_is_an_explicit_development_opt_in() {
    let out = run(&["--trust-any-signer"], None, INIT);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("development only"));
}

#[test]
fn trust_file_is_read() {
    let path = std::env::temp_dir().join(format!("risky-gateway-trust-{}", std::process::id()));
    std::fs::write(&path, format!("# trusted publishers\n\n{KEY}\n")).unwrap();
    let out = run(&["--trust-file", path.to_str().unwrap()], None, b"");
    let _ = std::fs::remove_file(&path);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
}
