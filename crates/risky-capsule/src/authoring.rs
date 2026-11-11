//! M33 — the authoring bridge: a friendly JSON manifest (emitted by the Python
//! SDK's `@tool` decorator) parsed into a [`ManifestSpec`].
//!
//! The signed wire format is `postcard` (M29); this module is the *authoring*
//! surface, so tool authors never hand-write postcard or serde's
//! externally-tagged enums. A `@tool(...)` decorator emits `ToolManifest` JSON;
//! `capsule build` parses it here and produces the signed capsule.

use serde::Deserialize;

use crate::{CapSpec, FileOpsSpec, ManifestSpec, NetSpec, PathSpec, RngSpec};

/// One dialable endpoint in the authoring JSON.
#[derive(Deserialize, Clone, Debug)]
pub struct NetEntry {
    /// Host name (or `"*"`).
    pub host: String,
    /// Port (or `0` for any).
    pub port: u16,
}

/// One capability in the friendly authoring JSON (internally tagged by `kind`).
#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ToolCap {
    /// Instruction budget.
    Cycles {
        /// Max retired instructions (`0` = unlimited).
        max: u64,
    },
    /// File access under `paths` (mapped to prefix matchers).
    File {
        /// Path prefixes.
        paths: Vec<String>,
        /// May read.
        #[serde(default)]
        read: bool,
        /// May write.
        #[serde(default)]
        write: bool,
        /// May stat.
        #[serde(default)]
        stat: bool,
    },
    /// Network dial allowlist.
    Net {
        /// Endpoints.
        dial: Vec<NetEntry>,
    },
    /// Clock resolution.
    Time {
        /// Nanoseconds.
        resolution_ns: u64,
    },
    /// Randomness. `seed = null` → host entropy; a number → deterministic seed.
    Rng {
        /// Optional deterministic seed.
        #[serde(default)]
        seed: Option<u64>,
    },
}

impl ToolCap {
    fn into_cap(self) -> CapSpec {
        match self {
            ToolCap::Cycles { max } => CapSpec::Cycles { max },
            ToolCap::File { paths, read, write, stat } => CapSpec::File {
                paths: paths.into_iter().map(PathSpec::Prefix).collect(),
                ops: FileOpsSpec { read, write, stat },
            },
            ToolCap::Net { dial } => CapSpec::Net {
                dial: dial.into_iter().map(|n| NetSpec { host: n.host, port: n.port }).collect(),
                listen: vec![],
            },
            ToolCap::Time { resolution_ns } => CapSpec::Time { resolution_ns },
            ToolCap::Rng { seed } => CapSpec::Rng {
                source: seed.map_or(RngSpec::HostEntropy, RngSpec::Seed),
            },
        }
    }
}

/// The friendly authoring manifest the Python SDK emits.
#[derive(Deserialize, Clone, Debug)]
pub struct ToolManifest {
    /// Tool / capsule name.
    pub name: String,
    /// Fuel budget for the envelope.
    #[serde(default)]
    pub fuel: u64,
    /// Guest memory bytes for the envelope (`0` → a default is chosen).
    #[serde(default)]
    pub mem_bytes: u64,
    /// Declared capabilities.
    pub caps: Vec<ToolCap>,
}

impl ToolManifest {
    /// Parse authoring JSON.
    pub fn from_json(s: &str) -> Result<Self, String> {
        serde_json::from_str(s).map_err(|e| e.to_string())
    }

    /// The declared caps as a [`ManifestSpec`] (validated + canonicalized).
    pub fn to_manifest(&self) -> Result<ManifestSpec, crate::CapsuleError> {
        let m = ManifestSpec::new(self.caps.iter().cloned().map(ToolCap::into_cap).collect());
        m.validate()?;
        Ok(m.canonicalized())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "name": "gh-search",
      "fuel": 5000000,
      "caps": [
        {"kind": "cycles", "max": 5000000},
        {"kind": "file", "paths": ["/input"], "read": true},
        {"kind": "net", "dial": [{"host": "api.github.com", "port": 443}]},
        {"kind": "rng", "seed": null},
        {"kind": "time", "resolution_ns": 1000000}
      ]
    }"#;

    #[test]
    fn parses_tool_manifest() {
        let t = ToolManifest::from_json(SAMPLE).unwrap();
        assert_eq!(t.name, "gh-search");
        assert_eq!(t.fuel, 5_000_000);
        let m = t.to_manifest().unwrap();
        assert_eq!(m.required.len(), 5);
        // File cap is read-only under a /input prefix.
        let has_ro_file = m.required.iter().any(|c| matches!(
            c,
            CapSpec::File { ops: FileOpsSpec { read: true, write: false, stat: false }, paths }
                if paths == &[PathSpec::Prefix("/input".into())]
        ));
        assert!(has_ro_file);
        // Rng null -> host entropy.
        assert!(m.required.contains(&CapSpec::Rng { source: RngSpec::HostEntropy }));
    }

    #[test]
    fn declared_caps_equal_embedded_manifest() {
        // The round-trip the SDK relies on: what the decorator declares is
        // exactly what the capsule embeds.
        let t = ToolManifest::from_json(SAMPLE).unwrap();
        let m = t.to_manifest().unwrap();
        let cap = crate::Capsule::new(
            &t.name,
            crate::ExecutionProfile::Mcp,
            crate::PayloadKind::Elf,
            b"payload".to_vec(),
            m.clone(),
            crate::Envelope { fuel: t.fuel, mem_bytes: 1 << 26, wall_ms: 0 },
            crate::Provenance::default(),
        )
        .unwrap();
        assert_eq!(cap.body().manifest, m);
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(ToolManifest::from_json("{not json").is_err());
    }
}
