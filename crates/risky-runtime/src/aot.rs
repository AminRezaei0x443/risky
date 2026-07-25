//! Offline discovery and compilation support for hybrid native AOT images.
//!
//! M27 starts with a deliberately inspectable coverage audit. It answers
//! which bytes in a static RV64 ELF have function metadata, which decoded
//! operations the current wide Cranelift lowering accepts, and where a
//! hybrid image must retain baseline-JIT exits.

use crate::Module;
use risky_core::Instr;
use risky_elf::{Elf64, ElfSymbol};
use std::collections::{BTreeMap, BTreeSet};

/// One unsupported instruction class found during an AOT coverage audit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnsupportedClass {
    /// Stable instruction variant name, without operands.
    pub instruction: String,
    /// Static occurrences across unique function ranges.
    pub occurrences: u64,
    /// Number of unique functions containing at least one occurrence.
    pub functions: u64,
}

/// Static coverage report for a symbol-guided hybrid AOT image.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AotAudit {
    /// Bytes in executable `PT_LOAD` segments.
    pub executable_bytes: u64,
    /// Defined, non-empty `STT_FUNC` symbol rows, including aliases.
    pub function_symbols: u64,
    /// Unique `(address, size)` function ranges.
    pub unique_functions: u64,
    /// Union of executable bytes covered by unique function ranges.
    pub function_bytes: u64,
    /// Functions whose complete declared range decoded into valid slots.
    pub decoded_functions: u64,
    /// Functions containing only operations accepted by the current hybrid
    /// AOT body lowering or explicit side-exit terminators.
    pub supported_functions: u64,
    /// Guest instructions represented by the scanned function ranges.
    pub instructions: u64,
    /// Guest instructions accepted by the hybrid AOT lowering.
    pub supported_instructions: u64,
    /// Static conditional branch instructions.
    pub conditional_branches: u64,
    /// Static direct jumps/calls.
    pub direct_jumps: u64,
    /// Static indirect jumps/calls/returns.
    pub indirect_jumps: u64,
    /// Explicit environment/breakpoint exits.
    pub environment_exits: u64,
    /// Unsupported instruction histogram, most frequent first.
    pub unsupported: Vec<UnsupportedClass>,
}

impl AotAudit {
    /// Fraction of executable segment bytes covered by function symbols.
    #[must_use]
    pub fn function_byte_coverage(&self) -> f64 {
        ratio(self.function_bytes, self.executable_bytes)
    }

    /// Fraction of scanned guest instructions accepted by current lowering.
    #[must_use]
    pub fn instruction_coverage(&self) -> f64 {
        ratio(self.supported_instructions, self.instructions)
    }

    /// Fraction of unique functions accepted in full.
    #[must_use]
    pub fn function_coverage(&self) -> f64 {
        ratio(self.supported_functions, self.unique_functions)
    }
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

/// Audit a parsed module for symbol-guided hybrid AOT eligibility.
///
/// This is static coverage, not a performance claim. An accepted function
/// may still be unprofitable, and indirect targets may leave the AOT image
/// through the baseline dispatcher.
pub fn audit_module(module: &Module) -> Result<AotAudit, risky_elf::ElfError> {
    let elf = Elf64::parse(&module.bytes)?;
    let functions = elf.function_symbols()?;
    let executable_bytes = elf
        .program_headers()?
        .into_iter()
        .filter(|header| header.p_type == 1 && header.p_flags & 1 != 0)
        .map(|header| header.p_filesz)
        .sum();
    Ok(audit_functions(module, executable_bytes, &functions))
}

fn audit_functions(module: &Module, executable_bytes: u64, symbols: &[ElfSymbol]) -> AotAudit {
    let unique: BTreeMap<_, _> = symbols
        .iter()
        .map(|symbol| ((symbol.value, symbol.size), symbol))
        .collect();
    let ranges: Vec<_> = unique
        .keys()
        .map(|&(start, size)| (start, start.saturating_add(size)))
        .collect();
    let function_bytes = merged_len(&ranges);
    let mut audit = AotAudit {
        executable_bytes,
        function_symbols: symbols.len() as u64,
        unique_functions: unique.len() as u64,
        function_bytes,
        ..AotAudit::default()
    };
    let mut unsupported_occurrences: BTreeMap<String, u64> = BTreeMap::new();
    let mut unsupported_functions: BTreeMap<String, u64> = BTreeMap::new();

    for &(start, size) in unique.keys() {
        let end = start.saturating_add(size);
        let mut pc = start;
        let mut decoded = true;
        let mut supported = true;
        let mut function_unsupported = BTreeSet::new();
        while pc < end {
            let Some(slot) = module.predecoded.slot(pc) else {
                decoded = false;
                supported = false;
                break;
            };
            let guest_ops = if slot.length == 8 { 2 } else { 1 };
            audit.instructions += guest_ops;
            classify_control(&slot.instr, &mut audit);
            if hybrid_supported(&slot.instr) {
                audit.supported_instructions += guest_ops;
            } else {
                supported = false;
                let name = instruction_name(&slot.instr);
                *unsupported_occurrences.entry(name.clone()).or_default() += guest_ops;
                function_unsupported.insert(name);
            }
            let next = pc.saturating_add(u64::from(slot.length));
            if next <= pc || next > end {
                decoded = false;
                supported = false;
                break;
            }
            pc = next;
        }
        if decoded && pc == end {
            audit.decoded_functions += 1;
        }
        if decoded && supported && pc == end {
            audit.supported_functions += 1;
        }
        for name in function_unsupported {
            *unsupported_functions.entry(name).or_default() += 1;
        }
    }

    audit.unsupported = unsupported_occurrences
        .into_iter()
        .map(|(instruction, occurrences)| UnsupportedClass {
            functions: unsupported_functions[&instruction],
            instruction,
            occurrences,
        })
        .collect();
    audit.unsupported.sort_by(|left, right| {
        right
            .occurrences
            .cmp(&left.occurrences)
            .then_with(|| left.instruction.cmp(&right.instruction))
    });
    audit
}

fn merged_len(ranges: &[(u64, u64)]) -> u64 {
    let mut ranges = ranges.to_vec();
    ranges.sort_unstable();
    let mut total = 0u64;
    let mut current: Option<(u64, u64)> = None;
    for (start, end) in ranges {
        if start >= end {
            continue;
        }
        current = match current {
            None => Some((start, end)),
            Some((base, limit)) if start <= limit => Some((base, limit.max(end))),
            Some((base, limit)) => {
                total = total.saturating_add(limit - base);
                Some((start, end))
            }
        };
    }
    if let Some((base, limit)) = current {
        total = total.saturating_add(limit - base);
    }
    total
}

fn hybrid_supported(instruction: &Instr) -> bool {
    risky_jit::trace::body_supported(instruction)
        || matches!(
            instruction,
            Instr::Beq { .. }
                | Instr::Bne { .. }
                | Instr::Blt { .. }
                | Instr::Bge { .. }
                | Instr::Bltu { .. }
                | Instr::Bgeu { .. }
                | Instr::Jal { .. }
                | Instr::Jalr { .. }
                | Instr::FusedAuipcJalr { .. }
                | Instr::Ecall
                | Instr::Ebreak
        )
}

fn classify_control(instruction: &Instr, audit: &mut AotAudit) {
    match instruction {
        Instr::Beq { .. }
        | Instr::Bne { .. }
        | Instr::Blt { .. }
        | Instr::Bge { .. }
        | Instr::Bltu { .. }
        | Instr::Bgeu { .. } => audit.conditional_branches += 1,
        Instr::Jal { .. } | Instr::FusedAuipcJalr { .. } => audit.direct_jumps += 1,
        Instr::Jalr { .. } => audit.indirect_jumps += 1,
        Instr::Ecall | Instr::Ebreak => audit.environment_exits += 1,
        _ => {}
    }
}

fn instruction_name(instruction: &Instr) -> String {
    let debug = format!("{instruction:?}");
    debug
        .split([' ', '{'])
        .next()
        .unwrap_or("Unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::merged_len;

    #[test]
    fn overlapping_symbol_aliases_count_once() {
        assert_eq!(merged_len(&[(10, 20), (10, 20), (15, 30), (40, 44)]), 24);
    }
}
