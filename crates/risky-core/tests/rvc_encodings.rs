use risky_core::{Instr, decode, rvc::decompress};

#[test]
fn every_compressed_halfword_decompresses_to_a_decodable_word_or_zero() {
    for halfword in 0..=u16::MAX {
        let word = decompress(halfword);
        if word != 0 {
            assert_eq!(word & 3, 3, "compressed halfword {halfword:#06x}");
            assert!(
                !matches!(decode(word), Instr::Illegal),
                "{halfword:#06x} decompressed to illegal {word:#010x}"
            );
        }
    }
}

/// RVC HINT encodings execute as no-ops: they expand to an instruction that
/// writes only `x0`.
#[test]
fn hint_encodings_expand_to_instructions_that_write_only_x0() {
    let hints: [(&str, u16); 7] = [
        ("c.nop 3", 0b000_0_00000_00011_01),
        ("c.li x0, 5", 0b010_0_00000_00101_01),
        ("c.lui x0, 1", 0b011_0_00000_00001_01),
        ("c.mv x0, x1", 0b100_0_00000_00001_10),
        ("c.add x0, x1", 0b100_1_00000_00001_10),
        ("c.slli x0, 3", 0b000_0_00000_00011_10),
        ("c.slli x0, 0", 0b000_0_00000_00000_10),
    ];
    for (name, halfword) in hints {
        let instr = decode(decompress(halfword));
        assert!(
            matches!(instr, Instr::Addi { rd: 0, .. } | Instr::Add { rd: 0, .. }),
            "{name} ({halfword:#06x}) decoded as {instr:?}"
        );
    }
}

/// Reserved RVC encodings expand to 0, which decodes as illegal.
#[test]
fn reserved_encodings_expand_to_zero() {
    let reserved: [(&str, u16); 5] = [
        ("all zero", 0x0000),
        ("c.jr x0", 0b100_0_00000_00000_10),
        ("c.lui x0, 0", 0b011_0_00000_00000_01),
        ("c.lui x5, 0", 0b011_0_00101_00000_01),
        ("c.addi16sp 0", 0b011_0_00010_00000_01),
    ];
    for (name, halfword) in reserved {
        assert_eq!(decompress(halfword), 0, "{name} ({halfword:#06x})");
    }
}
