use super::{CLAMPED, current_program, exempt, exempt_list, lds_clamped, with_program};

const FACE: &str = "38a65783327c30b6";

#[test]
fn an_lds_bounds_exempt_entry_names_a_whole_program_hash() {
    let (list, ignored) = exempt_list(Some(" 38A65783327C30B6 ,38a6,38a65783327c30bz"));
    assert_eq!(list, [FACE]);
    assert_eq!(ignored, ["38a6", "38a65783327c30bz"]);
    assert!(exempt(&list, FACE));
    assert!(exempt(&list, &FACE.to_uppercase()));
    assert!(!exempt(&list, "38a65783327c30b7"));
    assert!(!exempt(&list, ""));
    // A prefix exempts no program, not even the ones whose hash starts with it.
    for prefix in ["38a6", "3", "38a65783327c30b"] {
        let (list, ignored) = exempt_list(Some(prefix));
        assert!(list.is_empty() && ignored == [prefix], "{prefix}");
        assert!(!exempt(&list, FACE), "{prefix}");
    }
    // Sixteen characters that are not all hex digits are no hash either.
    let (list, ignored) = exempt_list(Some("38a65783327c30g6"));
    assert!(list.is_empty() && ignored.len() == 1);
}

#[test]
fn lds_bounds_exempt_zero_is_none_and_unset_is_the_face_programs() {
    for value in ["0", "", " , 0 "] {
        let (list, ignored) = exempt_list(Some(value));
        assert!(list.is_empty() && ignored.is_empty(), "{value:?}");
        assert!(!exempt(&list, FACE), "{value:?}");
    }
    let (faces, ignored) = exempt_list(None);
    assert_eq!(faces.len(), 25);
    assert!(ignored.is_empty());
    assert!(faces.iter().all(|h| exempt(&faces, h)));
    assert!(!exempt(&faces, "0123456789abcdef"));
    let (all, ignored) = exempt_list(Some("ALL"));
    assert!(ignored.is_empty());
    assert!(exempt(&all, "0123456789abcdef") && exempt(&all, ""));
}

#[test]
fn a_nested_with_program_gives_the_outer_program_back() {
    with_program("1111111111111111", || {
        CLAMPED.set(3);
        with_program("2222222222222222", || {
            assert_eq!(current_program(), "2222222222222222");
            assert_eq!(lds_clamped(), 0);
            CLAMPED.set(5);
        });
        assert_eq!(current_program(), "1111111111111111");
        assert_eq!(lds_clamped(), 3);
    });
    assert_eq!(current_program(), "");
}

#[test]
fn a_panicking_translation_leaves_the_program_it_found() {
    fn translation_fails() {
        panic!("a translation that panics");
    }
    let caught =
        std::panic::catch_unwind(|| with_program("3333333333333333", translation_fails));
    assert!(caught.is_err());
    assert_eq!(current_program(), "");
    with_program("1111111111111111", || {
        let caught =
            std::panic::catch_unwind(|| with_program("2222222222222222", translation_fails));
        assert!(caught.is_err());
        assert_eq!(current_program(), "1111111111111111");
    });
    assert_eq!(current_program(), "");
}
