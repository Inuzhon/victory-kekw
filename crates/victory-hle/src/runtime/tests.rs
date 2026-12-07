use super::*;

#[test]
fn a_quoted_angle_bracket_does_not_end_its_tag() {
    let text = "<Game><ShellVisuals DefaultDisplayName=\"A > B\" Description='x>y'/>\
                <TitleId>639AA8DD</TitleId>\
                <PersistentLocalStorage><SizeMB>64</SizeMB></PersistentLocalStorage></Game>";
    let t = Title::from_manifest(text);
    assert_eq!((t.id, t.storage_bytes), (0x639A_A8DD, 64 << 20));
}

#[test]
fn reads_title_id_store_id_and_storage_quota() {
    let text = "\u{feff}<?xml version=\"1.0\"?>\n<Game configVersion=\"1\">\
                <!-- <TitleId>00000000</TitleId> -->\
                <Identity Name=\"x\"/>\n  <TitleId>639AA8DD</TitleId>\n\
                <![CDATA[ <TitleId>1</TitleId> ]]>                    <StoreId>9&amp;C</StoreId><Other><SizeMB>7</SizeMB></Other>\
                <PersistentLocalStorage>\n  <SizeMB>1024</SizeMB> <!-- c -->\n\
                </PersistentLocalStorage></Game>";
    let t = Title::from_manifest(text);
    assert_eq!((t.id, t.storage_bytes), (0x639A_A8DD, 1024 << 20));
    assert_eq!(t.store_id, "9&C");
    assert_eq!(Title::from_manifest("").storage_bytes, 0);
}

#[test]
fn storage_quota_conversion_saturates_instead_of_wrapping() {
    let text = format!(
        "<Game><PersistentLocalStorage><SizeMB>{}</SizeMB></PersistentLocalStorage></Game>",
        u64::MAX
    );
    assert_eq!(Title::from_manifest(&text).storage_bytes, u64::MAX);
}

#[test]
fn inline_comments_do_not_truncate_a_field() {
    let text = "<Game>\
        <TitleId><!-- generated -->639AA8DD</TitleId>\
        <StoreId>9&amp;<!-- keep -->C</StoreId>\
        <PersistentLocalStorage><SizeMB><!-- n -->1024</SizeMB></PersistentLocalStorage>\
        </Game>";
    let t = Title::from_manifest(text);
    assert_eq!(t.id, 0x639A_A8DD);
    assert_eq!(t.store_id, "9&C");
    assert_eq!(t.storage_bytes, 1024 << 20);
}

#[test]
fn staged_images_are_thread_private_until_published_or_forgotten() {
    let base_a = 0x7000_0001_0000usize;
    let base_b = 0x7000_0002_0000usize;
    let name_a = "staged_visibility_a.dll";
    let name_b = "staged_visibility_b.dll";

    stage_image_path(base_a, Path::new(name_a));
    stage_image_path(base_b, Path::new(name_b));

    // The staging thread sees both entries.
    assert_eq!(image_named(name_a), Some(base_a));
    assert_eq!(image_named(name_b), Some(base_b));
    assert!(image_path(base_a).is_some());
    assert!(image_path(base_b).is_some());

    // Another thread sees neither while they are staged.
    let other_before = std::thread::spawn(move || {
        (
            image_named(name_a),
            image_named(name_b),
            image_path(base_a).is_some(),
            image_path(base_b).is_some(),
        )
    })
    .join()
    .unwrap();
    assert_eq!(other_before, (None, None, false, false));

    // Publishing only `base_b` leaves `base_a` private to the staging thread.
    publish_images(&[base_b]);
    let other_mid = std::thread::spawn(move || {
        (
            image_named(name_a),
            image_named(name_b),
            image_path(base_a).is_some(),
            image_path(base_b).is_some(),
        )
    })
    .join()
    .unwrap();
    assert_eq!(other_mid, (None, Some(base_b), false, true));

    // Forgetting `base_a` drops it without ever exposing it to other threads.
    forget_image(base_a);
    assert_eq!(image_named(name_a), None);
    assert_eq!(image_path(base_a), None);

    forget_image(base_b);
    assert_eq!(image_named(name_b), None);
    assert_eq!(image_path(base_b), None);
}
