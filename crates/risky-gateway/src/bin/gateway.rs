//! `risky-gateway` — a minimal MCP server that runs each registered capsule per
//! `tools/call`. Reads newline-delimited JSON-RPC on stdin, writes responses on
//! stdout. (Real MCP uses LSP-style `Content-Length` framing; line-delimited
//! JSON keeps this core small and pipe-testable.)
//!
//! ```text
//! risky-gateway <capsule-file>...        # register capsules, then serve on stdio
//! ```

use std::io::{BufRead, Write};
use std::process::ExitCode;

use risky_capsule::SignedCapsule;
use risky_gateway::mcp::{Registry, ToolEntry, handle};

fn main() -> ExitCode {
    let mut reg = Registry::new();
    for path in std::env::args().skip(1) {
        match load_tool(&path) {
            Ok(t) => {
                eprintln!("registered tool: {}", t.name);
                reg.add(t);
            }
            Err(e) => eprintln!("skip {path}: {e}"),
        }
    }

    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let resp = handle(&req, &reg);
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
    ExitCode::SUCCESS
}

fn load_tool(path: &str) -> Result<ToolEntry, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    // Accept any valid signature here; a real deployment passes a trusted
    // signer set (and intersects the manifest with host policy, M30).
    let verified = SignedCapsule::from_bytes(&bytes)
        .map_err(|e| e.to_string())?
        .verify(&[])
        .map_err(|e| e.to_string())?;
    let name = verified.body().name.clone();
    let mem = verified.body().envelope.mem_bytes;
    let mem_bytes = if mem == 0 { 805_306_368 } else { mem as usize };
    Ok(ToolEntry {
        name: name.clone(),
        description: format!("capsule {name}"),
        capsule: verified,
        mem_bytes,
        argv_prefix: vec![name, "-e".into()],
    })
}
