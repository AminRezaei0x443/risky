//! Immutable, parsed program. M0 stores the ELF bytes and metadata; future
//! milestones add predecoded ops, basic-block tables, and code caches.

use risky_elf::Elf64;
use std::collections::BTreeMap;
use std::sync::Arc;
use thiserror::Error;

#[derive(Clone, Debug, Default)]
pub struct ModuleConfig {
    /// 4 KiB on RISC-V psABI.
    pub page_size: u64,
}

impl ModuleConfig {
    pub fn new() -> Self {
        Self { page_size: 0x1000 }
    }
}

#[derive(Clone, Debug)]
pub struct Module {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) entry: u64,
    pub(crate) symbols: BTreeMap<String, u64>,
    pub(crate) page_size: u64,
}

#[derive(Debug, Error)]
pub enum ModuleError {
    #[error("elf parse: {0}")]
    Elf(#[from] risky_elf::ElfError),
}

impl Module {
    pub fn from_elf(bytes: impl Into<Arc<[u8]>>, cfg: &ModuleConfig) -> Result<Self, ModuleError> {
        let bytes: Arc<[u8]> = bytes.into();
        let elf = Elf64::parse(&bytes)?;
        let entry = elf.e_entry;
        let symbols = elf.symbols()?;
        let page_size = if cfg.page_size == 0 { 0x1000 } else { cfg.page_size };
        Ok(Self { bytes, entry, symbols, page_size })
    }

    pub fn entry(&self) -> u64 {
        self.entry
    }

    pub fn symbol(&self, name: &str) -> Option<u64> {
        self.symbols.get(name).copied()
    }
}
