//! GFX10 decoding's public contract: a lone s_endpgm is one instruction and
//! a partial word is refused.

use victory_shader::gfx10;

#[test]
fn a_lone_end_of_program_decodes_to_one_instruction() {
    let code = 0xBF81_0000u32.to_le_bytes();
    let instructions = gfx10::decode(&code).unwrap();
    assert_eq!(instructions.len(), 1);
}

#[test]
fn a_partial_word_is_refused() {
    assert!(gfx10::decode(&[0x00, 0x00, 0x81]).is_err());
}
