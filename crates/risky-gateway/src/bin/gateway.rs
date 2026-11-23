//! `risky-gateway`: a minimal MCP server over stdio.
//!
//! ```text
//! risky-gateway [--trust HEX]... [--trust-file PATH]... [--trust-any-signer] <capsule-file>...
//! ```
//!
//! The gateway needs to know whose capsules to run. Trusted Ed25519 signer
//! keys (64 hex digits each) come from `--trust`, from `--trust-file` (one key
//! per line; blank lines and `#` comments are ignored), and from the
//! comma-separated `RISKY_GATEWAY_TRUSTED` environment variable. With no
//! trusted key, the gateway refuses to start unless `--trust-any-signer` is
//! given, which accepts capsules from any signer and is for development only.
//!
//! Each capsule file is verified against the trusted keys and registered as a
//! tool named after the capsule; files that fail are reported on stderr and
//! skipped. A tool gets the envelope's `mem_bytes` (768 MiB if unset) and,
//! without a signed entry, runs as `<name> -e <script>`. Code-mode capsules
//! sent by clients are checked against the same keys. Every manifest is
//! narrowed by `risky_gateway::mcp::default_policy()`, and every run is bounded
//! by `risky_gateway::RunLimits::default()`. No auth token is configured.
//!
//! The server reads JSON-RPC from stdin until EOF and writes responses to
//! stdout, using the framing of each request (newline-delimited JSON or a
//! `Content-Length` header block); see `risky_gateway::mcp::serve`.
//!
//! Exit status: 0 at end of input, 2 for invalid arguments or a missing trust
//! configuration, 1 for an I/O error while serving.

use std::process::ExitCode;

use risky_gateway::mcp::{Registry, ToolEntry, serve};

/// Environment variable holding comma-separated trusted signer keys.
const TRUSTED_ENV: &str = "RISKY_GATEWAY_TRUSTED";

fn main() -> ExitCode {
    let cfg = match Config::parse(std::env::args().skip(1), std::env::var(TRUSTED_ENV).ok()) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("risky-gateway: {e}");
            eprintln!(
                "usage: risky-gateway [--trust HEX]... [--trust-file PATH]... [--trust-any-signer] <capsule-file>..."
            );
            return ExitCode::from(2);
        }
    };
    if cfg.trusted.is_empty() {
        eprintln!("risky-gateway: WARNING: --trust-any-signer accepts capsules from any signer (development only)");
    }

    let mut reg = Registry::new()
        .with_trusted(cfg.trusted)
        .with_trust_any_signer(cfg.trust_any);
    for path in &cfg.capsules {
        match load_tool(&reg, path) {
            Ok(t) => {
                eprintln!("registered tool: {}", t.name);
                reg.add(t);
            }
            Err(e) => eprintln!("skip {path}: {e}"),
        }
    }

    match serve(std::io::stdin().lock(), std::io::stdout(), &reg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("risky-gateway: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Parsed command line.
struct Config {
    trusted: Vec<[u8; 32]>,
    trust_any: bool,
    capsules: Vec<String>,
}

impl Config {
    fn parse(args: impl Iterator<Item = String>, env_keys: Option<String>) -> Result<Self, String> {
        let mut trusted = Vec::new();
        let mut trust_any = false;
        let mut capsules = Vec::new();
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--trust" => {
                    let key = args.next().ok_or("--trust needs a key")?;
                    trusted.push(parse_key(&key)?);
                }
                "--trust-file" => {
                    let path = args.next().ok_or("--trust-file needs a path")?;
                    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
                    for line in text.lines().map(str::trim) {
                        if !line.is_empty() && !line.starts_with('#') {
                            trusted.push(parse_key(line)?);
                        }
                    }
                }
                "--trust-any-signer" => trust_any = true,
                "--" => capsules.extend(args.by_ref()),
                flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
                _ => capsules.push(arg),
            }
        }
        for key in env_keys.iter().flat_map(|v| v.split(',')).map(str::trim) {
            if !key.is_empty() {
                trusted.push(parse_key(key)?);
            }
        }
        if trusted.is_empty() && !trust_any {
            return Err(format!(
                "no trusted signer keys; pass --trust, --trust-file, or {TRUSTED_ENV} \
                 (or --trust-any-signer for development)"
            ));
        }
        Ok(Self { trusted, trust_any, capsules })
    }
}

fn parse_key(hex: &str) -> Result<[u8; 32], String> {
    let hex = hex.trim();
    let bytes: Option<Vec<u8>> = (hex.len() == 64 && hex.is_ascii())
        .then(|| (0..32).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()).collect())
        .flatten();
    bytes
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| format!("invalid signer key {hex:?} (expected 64 hex digits)"))
}

fn load_tool(reg: &Registry, path: &str) -> Result<ToolEntry, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let verified = reg.verify_capsule(&bytes)?;
    let name = verified.body().name.clone();
    let mem = verified.body().envelope.mem_bytes;
    let mem_bytes = if mem == 0 { 805_306_368 } else { usize::try_from(mem).map_err(|e| e.to_string())? };
    Ok(ToolEntry {
        name: name.clone(),
        description: format!("capsule {name}"),
        capsule: verified,
        mem_bytes,
        argv_prefix: vec![name, "-e".into()],
    })
}
