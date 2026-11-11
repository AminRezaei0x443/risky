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
    let mut reader = stdin.lock();
    let mut out = std::io::stdout();
    while let Some((msg, framed)) = read_message(&mut reader) {
        if msg.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<serde_json::Value>(&msg) else {
            continue;
        };
        let resp = handle(&req, &reg);
        let s = resp.to_string();
        if framed {
            // LSP-style Content-Length framing (real MCP stdio transport).
            let _ = write!(out, "Content-Length: {}\r\n\r\n{s}", s.len());
        } else {
            let _ = writeln!(out, "{s}");
        }
        let _ = out.flush();
    }
    ExitCode::SUCCESS
}

/// Read one JSON-RPC message. Supports both LSP-style `Content-Length` framing
/// (real MCP stdio) and newline-delimited JSON (pipe-testable). Returns the
/// message text and whether it was framed.
fn read_message<R: BufRead>(r: &mut R) -> Option<(String, bool)> {
    let mut first = String::new();
    loop {
        first.clear();
        if r.read_line(&mut first).ok()? == 0 {
            return None; // EOF
        }
        let line = first.trim_end();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Content-Length:") {
            let len: usize = rest.trim().parse().ok()?;
            // Consume remaining headers up to the blank separator line.
            let mut hdr = String::new();
            loop {
                hdr.clear();
                r.read_line(&mut hdr).ok()?;
                if hdr.trim_end().is_empty() {
                    break;
                }
            }
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).ok()?;
            return Some((String::from_utf8_lossy(&buf).into_owned(), true));
        }
        return Some((line.to_string(), false));
    }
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
