use super::window_mapped_default;

#[test]
fn big_cards_get_windows_in_card_memory_small_hosts_as_before() {
    // The small hosts, whatever the card: as before.
    for big_card in [false, true] {
        assert_eq!(window_mapped_default(true, true, big_card), 4096);
        assert_eq!(window_mapped_default(true, false, big_card), 4096);
        assert_eq!(window_mapped_default(false, true, big_card), 3072);
    }
    // A bigger host: only with a big card.
    assert_eq!(window_mapped_default(false, false, true), 4096);
    assert_eq!(window_mapped_default(false, false, false), 0);
}
