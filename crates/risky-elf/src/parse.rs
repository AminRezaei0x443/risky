//! ELF64 little-endian parser for the header, program headers, section
//! headers, and symbol tables. Reads only the fields the loader and symbol
//! lookups use.

use std::collections::BTreeMap;
use thiserror::Error;

/// Reason an ELF input was rejected.
#[derive(Debug, Error)]
pub enum ElfError {
    /// The input is shorter than the 64-byte ELF64 header.
    #[error("file too short for ELF header")]
    Truncated,
    /// The first four bytes are not `\x7fELF`.
    #[error("not an ELF file (bad magic)")]
    BadMagic,
    /// `EI_CLASS` (byte 4) is not `ELFCLASS64` (2). Holds the byte found.
    #[error("expected ELFCLASS64, got class {0}")]
    NotElf64(u8),
    /// `EI_DATA` (byte 5) is not `ELFDATA2LSB` (1). Holds the byte found.
    #[error("expected ELFDATA2LSB (little-endian), got data {0}")]
    NotLittleEndian(u8),
    /// `e_machine` is not `EM_RISCV` (243). Holds the value found.
    #[error("expected EM_RISCV (243), got machine {0}")]
    NotRiscV(u16),
    /// `e_type` is neither `ET_EXEC` (2) nor `ET_DYN` (3). Holds the value
    /// found.
    #[error("expected ET_EXEC or ET_DYN, got type {0}")]
    UnsupportedType(u16),
    /// `e_phnum` is nonzero and `e_phentsize` is below 56 bytes, or the
    /// table `e_phoff + e_phentsize * e_phnum` overflows or extends past the
    /// end of the input.
    #[error("program header table out of range")]
    BadPhdr,
    /// `e_shnum` is nonzero and `e_shentsize` is below 64 bytes, or the
    /// table `e_shoff + e_shentsize * e_shnum` overflows or extends past the
    /// end of the input.
    #[error("section header table out of range")]
    BadShdr,
    /// Not returned by the current parser.
    #[error("section {0} out of range")]
    SectionOutOfRange(u16),
    /// An `SHT_SYMTAB` section's `sh_link` does not name an `SHT_STRTAB`
    /// section, its `sh_entsize` is below 24 bytes, or the symbol or string
    /// table's `sh_offset + sh_size` overflows or extends past the end of
    /// the input.
    #[error("symbol table malformed")]
    BadSymtab,
}

pub(crate) const ET_EXEC: u16 = 2;
pub(crate) const ET_DYN: u16 = 3;
pub(crate) const EM_RISCV: u16 = 243;

pub(crate) const PT_LOAD: u32 = 1;
#[cfg(feature = "linux")]
pub(crate) const PT_PHDR: u32 = 6;
pub(crate) const PT_TLS: u32 = 7;

pub(crate) const PF_X: u32 = 1;
pub(crate) const PF_W: u32 = 2;
pub(crate) const PF_R: u32 = 4;

pub(crate) const SHT_SYMTAB: u32 = 2;
pub(crate) const SHT_STRTAB: u32 = 3;

/// Bytes of an `Elf64_Phdr` read by [`Elf64::program_headers`].
const PHDR_SIZE: usize = 0x38;
/// Bytes of an `Elf64_Shdr` read by [`Elf64::section_headers`].
const SHDR_SIZE: usize = 0x40;
/// Bytes of an `Elf64_Sym` read by the symbol-table walk.
const SYM_SIZE: usize = 0x18;

/// ELF64 file header that passed [`Elf64::parse`], borrowing the input.
///
/// Only the identification bytes, `e_machine`, and `e_type` are validated.
/// The other fields are copied from the header as is. Table offsets and
/// counts are bounds-checked when [`program_headers`](Self::program_headers),
/// [`section_headers`](Self::section_headers), [`symbols`](Self::symbols), or
/// [`function_symbols`](Self::function_symbols) read the tables.
#[derive(Clone, Debug)]
pub struct Elf64<'a> {
    /// The complete input file.
    pub bytes: &'a [u8],
    /// `ET_EXEC` (2) or `ET_DYN` (3).
    pub e_type: u16,
    /// Entry-point virtual address. Not checked against any segment.
    pub e_entry: u64,
    /// File offset of the program header table.
    pub e_phoff: u64,
    /// Size in bytes of one program header table entry.
    pub e_phentsize: u16,
    /// Number of program header table entries.
    pub e_phnum: u16,
    /// File offset of the section header table.
    pub e_shoff: u64,
    /// Size in bytes of one section header table entry.
    pub e_shentsize: u16,
    /// Number of section header table entries. Extended numbering (count
    /// stored in section 0 when this is 0) is not supported; 0 means no
    /// sections.
    pub e_shnum: u16,
    /// Section index of the section-name string table. Not used or checked
    /// by this crate.
    pub e_shstrndx: u16,
}

/// Fields of one `Elf64_Phdr` entry, copied without validation.
///
/// Returned by [`Elf64::program_headers`]. This type is not re-exported, so
/// it can be used only through that return value.
#[derive(Clone, Copy, Debug)]
pub struct ProgramHeader {
    /// Segment type (`PT_LOAD` = 1, `PT_TLS` = 7, ...).
    pub p_type: u32,
    /// Segment permission flags: `PF_X` = 1, `PF_W` = 2, `PF_R` = 4.
    pub p_flags: u32,
    /// File offset of the segment's first byte.
    pub p_offset: u64,
    /// Virtual address of the segment's first byte.
    pub p_vaddr: u64,
    /// Number of bytes stored in the file.
    pub p_filesz: u64,
    /// Number of bytes the segment occupies in memory.
    pub p_memsz: u64,
    /// Alignment requested by the file. Ignored by [`crate::load_into`].
    pub p_align: u64,
}

/// Fields of one `Elf64_Shdr` entry, copied without validation.
///
/// Returned by [`Elf64::section_headers`]. This type is not re-exported, so
/// it can be used only through that return value.
#[derive(Clone, Copy, Debug)]
pub struct SectionHeader {
    /// Offset of the section name in the section-name string table.
    pub sh_name: u32,
    /// Section type (`SHT_SYMTAB` = 2, `SHT_STRTAB` = 3, ...).
    pub sh_type: u32,
    /// Section attribute flags.
    pub sh_flags: u64,
    /// Virtual address of the section in memory, or 0.
    pub sh_addr: u64,
    /// File offset of the section's contents.
    pub sh_offset: u64,
    /// Size in bytes of the section's contents.
    pub sh_size: u64,
    /// Index of a related section; for `SHT_SYMTAB`, its string table.
    pub sh_link: u32,
    /// Size in bytes of one entry, for sections that hold a table.
    pub sh_entsize: u64,
}

/// One named entry from an `SHT_SYMTAB` section.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ElfSymbol {
    /// Symbol name from the table's linked string table.
    pub name: String,
    /// `st_value`. For defined symbols in an executable, the guest virtual
    /// address.
    pub value: u64,
    /// Declared byte size. Zero-sized assembler labels are retained by
    /// [`Elf64::symbols`] but excluded from [`Elf64::function_symbols`].
    pub size: u64,
    /// ELF symbol type (`STT_*`, low four bits of `st_info`).
    pub symbol_type: u8,
    /// `st_shndx`. Zero denotes `SHN_UNDEF`; reserved indices such as
    /// `SHN_ABS` (0xfff1) are kept as is.
    pub section_index: u16,
}

impl<'a> Elf64<'a> {
    /// Check the ELF header at the start of `bytes` and copy its fields.
    ///
    /// The checks run in this order, and the first failure is returned:
    ///
    /// 1. `bytes` is at least 64 bytes long ([`ElfError::Truncated`]).
    /// 2. The magic is `\x7fELF` ([`ElfError::BadMagic`]).
    /// 3. `EI_CLASS` is `ELFCLASS64` ([`ElfError::NotElf64`]).
    /// 4. `EI_DATA` is little-endian ([`ElfError::NotLittleEndian`]).
    /// 5. `e_machine` is `EM_RISCV` ([`ElfError::NotRiscV`]).
    /// 6. `e_type` is `ET_EXEC` or `ET_DYN` ([`ElfError::UnsupportedType`]).
    ///
    /// `EI_VERSION`, `EI_OSABI`, `e_version`, `e_flags` (including the
    /// floating-point ABI and RVC bits), `e_ehsize`, and `e_entry` are not
    /// checked. The program and section header tables are not read.
    ///
    /// # Example
    ///
    /// ```
    /// use risky_elf::{Elf64, ElfError};
    ///
    /// assert!(matches!(Elf64::parse(b"#!/bin/sh\n"), Err(ElfError::Truncated)));
    /// assert!(matches!(Elf64::parse(&[0u8; 64]), Err(ElfError::BadMagic)));
    ///
    /// let mut hdr = [0u8; 64];
    /// hdr[..4].copy_from_slice(b"\x7fELF");
    /// hdr[4] = 2; // ELFCLASS64
    /// hdr[5] = 1; // ELFDATA2LSB
    /// hdr[0x10..0x12].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    /// hdr[0x12..0x14].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    /// assert!(matches!(Elf64::parse(&hdr), Err(ElfError::NotRiscV(62))));
    ///
    /// hdr[0x12..0x14].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    /// let elf = Elf64::parse(&hdr)?;
    /// assert!(elf.program_headers()?.is_empty());
    /// # Ok::<(), ElfError>(())
    /// ```
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ElfError> {
        if bytes.len() < 64 {
            return Err(ElfError::Truncated);
        }
        if &bytes[0..4] != b"\x7fELF" {
            return Err(ElfError::BadMagic);
        }
        let class = bytes[4];
        if class != 2 {
            return Err(ElfError::NotElf64(class));
        }
        let data = bytes[5];
        if data != 1 {
            return Err(ElfError::NotLittleEndian(data));
        }
        let e_type = u16(bytes, 0x10);
        let e_machine = u16(bytes, 0x12);
        if e_machine != EM_RISCV {
            return Err(ElfError::NotRiscV(e_machine));
        }
        if e_type != ET_EXEC && e_type != ET_DYN {
            return Err(ElfError::UnsupportedType(e_type));
        }
        Ok(Self {
            bytes,
            e_type,
            e_entry: u64(bytes, 0x18),
            e_phoff: u64(bytes, 0x20),
            e_shoff: u64(bytes, 0x28),
            e_phentsize: u16(bytes, 0x36),
            e_phnum: u16(bytes, 0x38),
            e_shentsize: u16(bytes, 0x3a),
            e_shnum: u16(bytes, 0x3c),
            e_shstrndx: u16(bytes, 0x3e),
        })
    }

    /// Read all `e_phnum` program header entries.
    ///
    /// Entry `i` is read at `e_phoff + i * e_phentsize`. Entries larger than
    /// 56 bytes are accepted and their extra bytes ignored. Field values are
    /// not validated. `e_phnum == 0` returns an empty list.
    ///
    /// # Errors
    ///
    /// [`ElfError::BadPhdr`] if the table is out of range; see that variant.
    pub fn program_headers(&self) -> Result<Vec<ProgramHeader>, ElfError> {
        let off = self.e_phoff as usize;
        let entsz = self.e_phentsize as usize;
        let num = self.e_phnum as usize;
        if num != 0 && entsz < PHDR_SIZE {
            return Err(ElfError::BadPhdr);
        }
        let total = entsz.checked_mul(num).ok_or(ElfError::BadPhdr)?;
        if off.checked_add(total).ok_or(ElfError::BadPhdr)? > self.bytes.len() {
            return Err(ElfError::BadPhdr);
        }
        let mut out = Vec::with_capacity(num);
        for i in 0..num {
            let base = off + i * entsz;
            out.push(ProgramHeader {
                p_type: u32(self.bytes, base),
                p_flags: u32(self.bytes, base + 4),
                p_offset: u64(self.bytes, base + 8),
                p_vaddr: u64(self.bytes, base + 0x10),
                p_filesz: u64(self.bytes, base + 0x20),
                p_memsz: u64(self.bytes, base + 0x28),
                p_align: u64(self.bytes, base + 0x30),
            });
        }
        Ok(out)
    }

    /// Read all `e_shnum` section header entries.
    ///
    /// Entry `i` is read at `e_shoff + i * e_shentsize`. Entries larger than
    /// 64 bytes are accepted and their extra bytes ignored. Field values are
    /// not validated. `e_shnum == 0` returns an empty list without checking
    /// `e_shoff` or `e_shentsize`.
    ///
    /// # Errors
    ///
    /// [`ElfError::BadShdr`] if the table is out of range; see that variant.
    pub fn section_headers(&self) -> Result<Vec<SectionHeader>, ElfError> {
        if self.e_shnum == 0 {
            return Ok(Vec::new());
        }
        let off = self.e_shoff as usize;
        let entsz = self.e_shentsize as usize;
        let num = self.e_shnum as usize;
        if entsz < SHDR_SIZE {
            return Err(ElfError::BadShdr);
        }
        let total = entsz.checked_mul(num).ok_or(ElfError::BadShdr)?;
        if off.checked_add(total).ok_or(ElfError::BadShdr)? > self.bytes.len() {
            return Err(ElfError::BadShdr);
        }
        let mut out = Vec::with_capacity(num);
        for i in 0..num {
            let base = off + i * entsz;
            out.push(SectionHeader {
                sh_name: u32(self.bytes, base),
                sh_type: u32(self.bytes, base + 4),
                sh_flags: u64(self.bytes, base + 8),
                sh_addr: u64(self.bytes, base + 0x10),
                sh_offset: u64(self.bytes, base + 0x18),
                sh_size: u64(self.bytes, base + 0x20),
                sh_link: u32(self.bytes, base + 0x28),
                sh_entsize: u64(self.bytes, base + 0x38),
            });
        }
        Ok(out)
    }

    /// Map symbol names to `st_value` for every named entry in every
    /// `SHT_SYMTAB` section.
    ///
    /// Local, global, undefined, and zero-size symbols are all included.
    /// When a name occurs more than once, the entry read last (in section
    /// and table order) wins. Entries with `st_name == 0`, or whose name is
    /// out of the string table's range, not NUL-terminated within it, or not
    /// UTF-8, are skipped. `SHT_DYNSYM` sections are not read. A file
    /// without section headers or without a symbol table yields an empty map.
    ///
    /// # Errors
    ///
    /// [`ElfError::BadShdr`] from [`section_headers`](Self::section_headers),
    /// or [`ElfError::BadSymtab`] for a malformed symbol table.
    pub fn symbols(&self) -> Result<BTreeMap<String, u64>, ElfError> {
        let mut out = BTreeMap::new();
        for symbol in self.symbol_rows()? {
            out.insert(symbol.name, symbol.value);
        }
        Ok(out)
    }

    /// Return `STT_FUNC` symbols with a nonzero section index, value, and
    /// size, sorted by `(value, size, name)`.
    ///
    /// Entries are read with the same rules as [`symbols`](Self::symbols),
    /// but duplicate names are kept. Functions are taken only from symbol
    /// entries, so a binary without `.symtab` (stripped) returns an empty
    /// list.
    ///
    /// # Errors
    ///
    /// The same as [`symbols`](Self::symbols).
    pub fn function_symbols(&self) -> Result<Vec<ElfSymbol>, ElfError> {
        const STT_FUNC: u8 = 2;
        let mut out: Vec<_> = self
            .symbol_rows()?
            .into_iter()
            .filter(|symbol| {
                symbol.symbol_type == STT_FUNC
                    && symbol.section_index != 0
                    && symbol.value != 0
                    && symbol.size != 0
            })
            .collect();
        out.sort_by_key(|symbol| (symbol.value, symbol.size, symbol.name.clone()));
        Ok(out)
    }

    fn symbol_rows(&self) -> Result<Vec<ElfSymbol>, ElfError> {
        let mut out = Vec::new();
        let shdrs = self.section_headers()?;
        for sh in &shdrs {
            if sh.sh_type != SHT_SYMTAB {
                continue;
            }
            let strtab_idx = sh.sh_link as usize;
            let strtab = shdrs.get(strtab_idx).ok_or(ElfError::BadSymtab)?;
            if strtab.sh_type != SHT_STRTAB {
                return Err(ElfError::BadSymtab);
            }
            let strtab_off = strtab.sh_offset as usize;
            let strtab_end = strtab_off
                .checked_add(strtab.sh_size as usize)
                .ok_or(ElfError::BadSymtab)?;
            if strtab_end > self.bytes.len() {
                return Err(ElfError::BadSymtab);
            }
            let strbytes = &self.bytes[strtab_off..strtab_end];

            let entsz = sh.sh_entsize as usize;
            if entsz < SYM_SIZE {
                return Err(ElfError::BadSymtab);
            }
            let sym_off = sh.sh_offset as usize;
            let sym_end = sym_off
                .checked_add(sh.sh_size as usize)
                .ok_or(ElfError::BadSymtab)?;
            if sym_end > self.bytes.len() {
                return Err(ElfError::BadSymtab);
            }
            let mut p = sym_off;
            while p.checked_add(entsz).is_some_and(|end| end <= sym_end) {
                let st_name = u32(self.bytes, p);
                let st_info = self.bytes[p + 4];
                let st_value = u64(self.bytes, p + 8);
                let st_size = u64(self.bytes, p + 0x10);
                let st_shndx = u16(self.bytes, p + 6);
                if st_name != 0 {
                    if let Some(name) = cstr(strbytes, st_name as usize) {
                        out.push(ElfSymbol {
                            name: name.to_string(),
                            value: st_value,
                            size: st_size,
                            symbol_type: st_info & 0x0f,
                            section_index: st_shndx,
                        });
                    }
                }
                p += entsz;
            }
        }
        Ok(out)
    }
}

// ---- little-endian readers

#[inline]
fn u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}
#[inline]
fn u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
#[inline]
fn u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn cstr(b: &[u8], off: usize) -> Option<&str> {
    if off >= b.len() {
        return None;
    }
    let end = b[off..].iter().position(|&c| c == 0)? + off;
    std::str::from_utf8(&b[off..end]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 64-byte RISC-V ELF header followed by `table` zero bytes, with the
    /// program and section header tables both starting at offset 64.
    fn header(phentsize: u16, phnum: u16, shentsize: u16, shnum: u16, table: usize) -> Vec<u8> {
        let mut b = vec![0u8; 64 + table];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[0x10..0x12].copy_from_slice(&ET_EXEC.to_le_bytes());
        b[0x12..0x14].copy_from_slice(&EM_RISCV.to_le_bytes());
        b[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        b[0x28..0x30].copy_from_slice(&64u64.to_le_bytes());
        b[0x36..0x38].copy_from_slice(&phentsize.to_le_bytes());
        b[0x38..0x3a].copy_from_slice(&phnum.to_le_bytes());
        b[0x3a..0x3c].copy_from_slice(&shentsize.to_le_bytes());
        b[0x3c..0x3e].copy_from_slice(&shnum.to_le_bytes());
        b
    }

    #[test]
    fn undersized_program_header_entries_are_rejected() {
        // phentsize * phnum fits in the file, but the last entry's fields
        // would be read past the end.
        let bytes = header(8, 4, 64, 0, 32);
        let elf = Elf64::parse(&bytes).unwrap();
        assert!(matches!(elf.program_headers(), Err(ElfError::BadPhdr)));
    }

    #[test]
    fn undersized_section_header_entries_are_rejected() {
        let bytes = header(56, 0, 8, 4, 32);
        let elf = Elf64::parse(&bytes).unwrap();
        assert!(matches!(elf.section_headers(), Err(ElfError::BadShdr)));
        assert!(matches!(elf.symbols(), Err(ElfError::BadShdr)));
    }

    #[test]
    fn empty_tables_accept_any_entry_size() {
        let bytes = header(0, 0, 0, 0, 0);
        let elf = Elf64::parse(&bytes).unwrap();
        assert!(elf.program_headers().unwrap().is_empty());
        assert!(elf.section_headers().unwrap().is_empty());
    }

    #[test]
    fn standard_entry_sizes_parse() {
        let bytes = header(56, 1, 64, 1, 64);
        let elf = Elf64::parse(&bytes).unwrap();
        assert_eq!(elf.program_headers().unwrap().len(), 1);
        assert_eq!(elf.section_headers().unwrap().len(), 1);
    }
}
