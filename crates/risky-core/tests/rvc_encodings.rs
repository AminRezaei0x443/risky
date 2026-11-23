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
