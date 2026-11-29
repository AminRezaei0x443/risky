//! JSON tool manifests for authoring capsules.
//!
//! [`ToolManifest`] is the JSON format read by the `capsule build`,
//! `build-python`, and `build-js` commands and emitted by the Python helper
//! in `sdk/python`. [`ToolManifest::to_manifest`] converts it to a
//! [`ManifestSpec`]. The format covers a subset of the grammar: no `Mem` or
//! `Spawn` caps, no listen ports, and file paths only as prefixes.
//!
//! ```
//! use risky_capsule::authoring::ToolManifest;
//!
//! let tool = ToolManifest::from_json(r#"{
//!     "name": "word-count",
//!     "fuel": 5000000,
//!     "caps": [
//!         {"kind": "cycles", "max": 5000000},
//!         {"kind": "file", "paths": ["/input/"], "read": true},
//!         {"kind": "rng", "seed": 7}
//!     ]
//! }"#)?;
//! let manifest = tool.to_manifest().map_err(|e| e.to_string())?;
//! assert_eq!(manifest.required.len(), 3);
//! # Ok::<(), String>(())
//! ```

use serde::Deserialize;

use crate::{CapSpec, FileOpsSpec, ManifestSpec, NetSpec, PathSpec, RngSpec};

/// A dial target in the authoring JSON, converted to a [`NetSpec`].
#[derive(Deserialize, Clone, Debug)]
pub struct NetEntry {
    /// Host name (or `"*"`).
    pub host: String,
    /// Port (or `0` for any).
    pub port: u16,
}

/// One capability in the authoring JSON, tagged by a lowercase `"kind"`
/// field.
#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ToolCap {
    /// `{"kind": "cycles", "max": N}`: [`CapSpec::Cycles`].
    Cycles {
        /// Max retired instructions (`0` = unlimited).
        max: u64,
    },
    /// `{"kind": "file", "paths": [...], "read": bool, "write": bool,
    /// "stat": bool}`: [`CapSpec::File`] with every path as a
    /// [`PathSpec::Prefix`]. Omitted flags are `false`.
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
    /// `{"kind": "net", "dial": [{"host": ..., "port": ...}]}`:
    /// [`CapSpec::Net`] with no listen ports.
    Net {
        /// Endpoints.
        dial: Vec<NetEntry>,
    },
    /// `{"kind": "time", "resolution_ns": N}`: [`CapSpec::Time`].
    Time {
        /// Nanoseconds.
        resolution_ns: u64,
    },
    /// `{"kind": "rng", "seed": N}`: [`CapSpec::Rng`] with
    /// [`RngSpec::Seed`], or [`RngSpec::HostEntropy`] if `seed` is `null`
    /// or omitted.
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

/// A tool's authoring manifest. Unknown JSON fields are ignored.
#[derive(Deserialize, Clone, Debug)]
pub struct ToolManifest {
    /// Capsule name.
    pub name: String,
    /// [`Envelope::fuel`](crate::Envelope::fuel) for the `capsule build`
    /// commands (default 0). Independent of any `cycles` cap.
    #[serde(default)]
    pub fuel: u64,
    /// [`Envelope::mem_bytes`](crate::Envelope::mem_bytes) for the `capsule
    /// build` commands; 0 (the default) lets the command choose.
    #[serde(default)]
    pub mem_bytes: u64,
    /// Declared capabilities.
    pub caps: Vec<ToolCap>,
}

impl ToolManifest {
    /// Parse a manifest from JSON.
    ///
    /// # Errors
    ///
    /// The `serde_json` error message.
    pub fn from_json(s: &str) -> Result<Self, String> {
        serde_json::from_str(s).map_err(|e| e.to_string())
    }

    /// The caps as a validated, canonicalized [`ManifestSpec`].
    ///
    /// # Errors
    ///
    /// As for [`ManifestSpec::validate`].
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
