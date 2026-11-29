//! `capsule`: create, sign, verify, and inspect capsule files.
//!
//! ```text
//! capsule keygen       <key-file>
//! capsule sign         <payload-elf> <key-file> <out.capsule> [name] [fuel]
//! capsule build        <payload-elf> <tool-manifest.json> <key-file> <out.capsule>
//! capsule build-python <cpython-elf> <tool.py> <tool-manifest.json> <key-file> <out.capsule>
//! capsule build-js     <qjs-elf> <tool.js> <tool-manifest.json> <key-file> <out.capsule>
//! capsule verify       <capsule> [signer-pubkey-hex]
//! capsule inspect      <capsule>
//! ```
//!
//! - `keygen` writes a random 32-byte seed as hex. The file is the secret
//!   signing key and is created with default permissions.
//! - `sign` packages an ELF with a single `Cycles` cap of `fuel` (default
//!   10,000,000) and a 64 MiB envelope.
//! - `build` takes caps and envelope from an authoring JSON manifest
//!   (`risky_capsule::authoring`). `build-python` and `build-js` also freeze an
//!   interpreter argv with the tool source (`python3 -S -c <source>`, or
//!   `<name> -e <source>`).
//! - `verify` checks the capsule; without a public key it accepts any signer.
//! - `inspect` prints the body without verifying it.
//!
//! All capsules are built with the `Mcp` profile and the `Elf` payload kind.
//! Exits with status 1 on any error.

use std::process::ExitCode;

use risky_capsule::{
    Capsule, CapSpec, Envelope, ExecutionProfile, ManifestSpec, PayloadKind, Provenance,
    SignedCapsule, authoring::ToolManifest, signing_key_from_seed,
};

fn to_hex(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    // Byte-index slicing below needs ASCII; reject anything else.
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map_or("", String::as_str);
    let r = match cmd {
        "keygen" => keygen(&args),
        "sign" => sign(&args),
        "build" => build(&args),
        "build-python" => build_python(&args),
        "build-js" => build_js(&args),
        "verify" => verify(&args),
        "inspect" => inspect(&args),
        _ => {
            eprintln!(
                "usage:\n  capsule keygen  <key-file>\n  capsule sign    <payload-elf> <key-file> <out.capsule> [name] [fuel]\n  capsule build   <payload-elf> <tool-manifest.json> <key-file> <out.capsule>\n  capsule build-python <cpython-elf> <tool.py> <manifest.json> <key-file> <out.capsule>\n  capsule verify  <capsule> [signer-pubkey-hex]\n  capsule inspect <capsule>"
            );
            return ExitCode::FAILURE;
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn keygen(args: &[String]) -> Result<(), String> {
    use std::io::Read;
    let out = args.get(2).ok_or("keygen <key-file>")?;
    let mut seed = [0u8; 32];
    // Read exactly 32 bytes — /dev/urandom is an infinite stream, so a
    // read-to-EOF would never return.
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut seed))
        .map_err(|e| e.to_string())?;
    let sk = signing_key_from_seed(&seed);
    std::fs::write(out, to_hex(&seed)).map_err(|e| e.to_string())?;
    println!("wrote key: {out}");
    println!("public key: {}", to_hex(&sk.verifying_key().to_bytes()));
    Ok(())
}

fn sign(args: &[String]) -> Result<(), String> {
    let payload_path = args.get(2).ok_or("sign <payload> <key> <out> [name] [fuel]")?;
    let key_path = args.get(3).ok_or("sign <payload> <key> <out> [name] [fuel]")?;
    let out = args.get(4).ok_or("sign <payload> <key> <out> [name] [fuel]")?;
    let name = args.get(5).cloned().unwrap_or_else(|| "capsule".into());
    let fuel: u64 = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(10_000_000);

    let payload = std::fs::read(payload_path).map_err(|e| e.to_string())?;
    let seed_hex = std::fs::read_to_string(key_path).map_err(|e| e.to_string())?;
    let seed_bytes = from_hex(&seed_hex).ok_or("bad key file")?;
    let mut seed = [0u8; 32];
    if seed_bytes.len() != 32 {
        return Err("key must be 32 bytes".into());
    }
    seed.copy_from_slice(&seed_bytes);
    let sk = signing_key_from_seed(&seed);

    let manifest = ManifestSpec::new(vec![CapSpec::Cycles { max: fuel }]);
    let cap = Capsule::new(
        name,
        ExecutionProfile::Mcp,
        PayloadKind::Elf,
        payload,
        manifest,
        Envelope { fuel, mem_bytes: 1 << 26, wall_ms: 1000 },
        Provenance { builder: "capsule-cli".into(), ..Default::default() },
    )
    .map_err(|e| e.to_string())?;
    let signed = cap.sign(&sk);
    std::fs::write(out, signed.to_bytes()).map_err(|e| e.to_string())?;
    println!("signed capsule: {out}");
    println!("content hash: {}", to_hex(&signed.content_hash()));
    println!("signer: {}", to_hex(&signed.signer()));
    Ok(())
}

fn load_key(path: &str) -> Result<[u8; 32], String> {
    let seed_hex = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let b = from_hex(&seed_hex).ok_or("bad key file")?;
    let mut seed = [0u8; 32];
    if b.len() != 32 {
        return Err("key must be 32 bytes".into());
    }
    seed.copy_from_slice(&b);
    Ok(seed)
}

fn build(args: &[String]) -> Result<(), String> {
    let payload_path = args.get(2).ok_or("build <payload> <manifest.json> <key> <out>")?;
    let manifest_path = args.get(3).ok_or("build <payload> <manifest.json> <key> <out>")?;
    let key_path = args.get(4).ok_or("build <payload> <manifest.json> <key> <out>")?;
    let out = args.get(5).ok_or("build <payload> <manifest.json> <key> <out>")?;

    let payload = std::fs::read(payload_path).map_err(|e| e.to_string())?;
    let json = std::fs::read_to_string(manifest_path).map_err(|e| e.to_string())?;
    let tool = ToolManifest::from_json(&json)?;
    let manifest = tool.to_manifest().map_err(|e| e.to_string())?;
    let mem = if tool.mem_bytes == 0 { 1 << 26 } else { tool.mem_bytes };
    let seed = load_key(key_path)?;
    let sk = signing_key_from_seed(&seed);

    let cap = Capsule::new(
        &tool.name,
        ExecutionProfile::Mcp,
        PayloadKind::Elf,
        payload,
        manifest,
        Envelope { fuel: tool.fuel, mem_bytes: mem, wall_ms: 0 },
        Provenance { builder: "capsule build".into(), ..Default::default() },
    )
    .map_err(|e| e.to_string())?;
    let signed = cap.sign(&sk);
    std::fs::write(out, signed.to_bytes()).map_err(|e| e.to_string())?;
    println!("built + signed capsule: {out}");
    println!("name: {}  caps: {}", tool.name, tool.caps.len());
    println!("content hash: {}", to_hex(&signed.content_hash()));
    Ok(())
}

fn build_python(args: &[String]) -> Result<(), String> {
    // Freeze a CPython interpreter payload + a Python tool source into one
    // signed capsule: the entry runs `python3 -S -c <source>`, so `tools/call`
    // passes only JSON input, never code.
    let cpython = args.get(2).ok_or("build-python <cpython-elf> <tool.py> <manifest.json> <key> <out>")?;
    let src_path = args.get(3).ok_or("build-python <cpython-elf> <tool.py> <manifest.json> <key> <out>")?;
    let manifest_path = args.get(4).ok_or("build-python <cpython-elf> <tool.py> <manifest.json> <key> <out>")?;
    let key_path = args.get(5).ok_or("build-python <cpython-elf> <tool.py> <manifest.json> <key> <out>")?;
    let out = args.get(6).ok_or("build-python <cpython-elf> <tool.py> <manifest.json> <key> <out>")?;

    let payload = std::fs::read(cpython).map_err(|e| e.to_string())?;
    let source = std::fs::read_to_string(src_path).map_err(|e| e.to_string())?;
    let json = std::fs::read_to_string(manifest_path).map_err(|e| e.to_string())?;
    let tool = ToolManifest::from_json(&json)?;
    let manifest = tool.to_manifest().map_err(|e| e.to_string())?;
    let mem = if tool.mem_bytes == 0 { 512 << 20 } else { tool.mem_bytes };
    let seed = load_key(key_path)?;
    let sk = signing_key_from_seed(&seed);

    let entry = vec!["python3".into(), "-S".into(), "-c".into(), source];
    let cap = Capsule::new(
        &tool.name,
        ExecutionProfile::Mcp,
        PayloadKind::Elf,
        payload,
        manifest,
        Envelope { fuel: tool.fuel, mem_bytes: mem, wall_ms: 0 },
        Provenance { builder: "capsule build-python".into(), ..Default::default() },
    )
    .map_err(|e| e.to_string())?
    .with_entry(entry);
    let signed = cap.sign(&sk);
    std::fs::write(out, signed.to_bytes()).map_err(|e| e.to_string())?;
    println!("built + signed Python capsule: {out}");
    println!("name: {}  frozen entry: python3 -S -c <{} bytes>", tool.name, signed.unverified_body().entry.last().map_or(0, String::len));
    println!("content hash: {}", to_hex(&signed.content_hash()));
    Ok(())
}

fn build_js(args: &[String]) -> Result<(), String> {
    // Freeze a qjs interpreter payload + a JS tool source into one signed
    // capsule: entry runs `qjs -e <source>`. Self-contained (no stdlib mount).
    let qjs = args.get(2).ok_or("build-js <qjs-elf> <tool.js> <manifest.json> <key> <out>")?;
    let src_path = args.get(3).ok_or("build-js <qjs-elf> <tool.js> <manifest.json> <key> <out>")?;
    let manifest_path = args.get(4).ok_or("build-js <qjs-elf> <tool.js> <manifest.json> <key> <out>")?;
    let key_path = args.get(5).ok_or("build-js <qjs-elf> <tool.js> <manifest.json> <key> <out>")?;
    let out = args.get(6).ok_or("build-js <qjs-elf> <tool.js> <manifest.json> <key> <out>")?;

    let payload = std::fs::read(qjs).map_err(|e| e.to_string())?;
    let source = std::fs::read_to_string(src_path).map_err(|e| e.to_string())?;
    let json = std::fs::read_to_string(manifest_path).map_err(|e| e.to_string())?;
    let tool = ToolManifest::from_json(&json)?;
    let manifest = tool.to_manifest().map_err(|e| e.to_string())?;
    let mem = if tool.mem_bytes == 0 { 805_306_368 } else { tool.mem_bytes };
    let seed = load_key(key_path)?;
    let sk = signing_key_from_seed(&seed);

    let entry = vec![tool.name.clone(), "-e".into(), source];
    let cap = Capsule::new(
        &tool.name,
        ExecutionProfile::Mcp,
        PayloadKind::Elf,
        payload,
        manifest,
        Envelope { fuel: tool.fuel, mem_bytes: mem, wall_ms: 0 },
        Provenance { builder: "capsule build-js".into(), ..Default::default() },
    )
    .map_err(|e| e.to_string())?
    .with_entry(entry);
    let signed = cap.sign(&sk);
    std::fs::write(out, signed.to_bytes()).map_err(|e| e.to_string())?;
    println!("built + signed JS capsule: {out}");
    println!("content hash: {}", to_hex(&signed.content_hash()));
    Ok(())
}

fn verify(args: &[String]) -> Result<(), String> {
    let path = args.get(2).ok_or("verify <capsule> [pubkey-hex]")?;
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let signed = SignedCapsule::from_bytes(&bytes).map_err(|e| e.to_string())?;
    let trusted: Vec<[u8; 32]> = match args.get(3) {
        Some(pk) => {
            let b = from_hex(pk).ok_or("bad pubkey hex")?;
            let mut k = [0u8; 32];
            if b.len() != 32 {
                return Err("pubkey must be 32 bytes".into());
            }
            k.copy_from_slice(&b);
            vec![k]
        }
        None => vec![],
    };
    let v = signed.verify(&trusted).map_err(|e| e.to_string())?;
    println!("VERIFIED  name={}  hash={}", v.body().name, to_hex(&v.content_hash()));
    println!("signer={}", to_hex(&v.signer()));
    println!("payload={} bytes  caps={}", v.payload().len(), v.manifest().required.len());
    Ok(())
}

fn inspect(args: &[String]) -> Result<(), String> {
    let path = args.get(2).ok_or("inspect <capsule>")?;
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let signed = SignedCapsule::from_bytes(&bytes).map_err(|e| e.to_string())?;
    let b = signed.unverified_body();
    println!("name          {}", b.name);
    println!("profile       {:?}", b.profile);
    println!("payload_kind  {:?}", b.payload_kind);
    println!("payload_sha   {}", to_hex(&b.payload_sha256));
    println!("content_hash  {}", to_hex(&signed.content_hash()));
    println!("signer        {}", to_hex(&signed.signer()));
    println!("envelope      fuel={} mem={} wall_ms={}", b.envelope.fuel, b.envelope.mem_bytes, b.envelope.wall_ms);
    println!("grammar_ver   {}", b.manifest.grammar_version);
    if b.entry.is_empty() {
        println!("entry         (host-supplied argv)");
    } else {
        let shown: Vec<String> = b.entry.iter().map(|s| if s.len() > 40 { format!("<{} bytes>", s.len()) } else { s.clone() }).collect();
        println!("entry         {}", shown.join(" "));
    }
    println!("caps ({}):", b.manifest.required.len());
    for c in &b.manifest.required {
        println!("  - {c:?}");
    }
    println!("(inspect does NOT verify the signature; use `capsule verify`)");
    Ok(())
}
