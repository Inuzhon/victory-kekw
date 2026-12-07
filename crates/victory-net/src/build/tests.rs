use super::*;

#[test]
fn parses_the_loader_hash() {
    let id = BuildId::from_hex(
        "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
    )
    .unwrap();
    assert_eq!(id.bytes()[0], 0xb9);
    assert_eq!(id.short(), "b99f876b");
    assert_eq!(id.to_string().len(), 64);
}

#[test]
fn refuses_wrong_lengths_and_characters() {
    assert_eq!(BuildId::from_hex("abc"), Err(BuildIdError::Length(3)));
    let mut text = "0".repeat(63);
    text.push('g');
    assert_eq!(BuildId::from_hex(&text), Err(BuildIdError::Digit));
}
