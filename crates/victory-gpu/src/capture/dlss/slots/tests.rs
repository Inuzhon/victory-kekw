use super::*;

#[test]
fn matches_real_resource_or_its_visible_mip() {
    let mut binding = Binding {
        key: 1,
        kind: "real",
        guest: GuestView::default(),
        host: HostView { dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, width: 128, height: 256, ..HostView::default() },
    };
    assert!(binding.matches());
    binding.host.width = 512;
    binding.host.height = 1024;
    assert!(!binding.matches());
    binding.guest.mip = 2;
    assert!(binding.matches());
    binding.host.width = 1;
    binding.host.height = 1;
    assert!(!binding.matches());
}

#[test]
fn matches_the_face_bake_shape_and_bc7_format() {
    let mut binding = Binding {
        key: 1,
        kind: "real",
        guest: GuestView::default(),
        host: HostView {
            dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, width: 256, height: 256,
            format: DXGI_FORMAT_BC7_UNORM_SRGB.0, ..HostView::default()
        },
    };
    assert!(binding.matches_face_bake());
    assert!(!binding.matches());
    binding.host.format = 0;
    assert!(!binding.matches_face_bake());
    binding.host.format = DXGI_FORMAT_BC7_UNORM.0;
    binding.host.width = 128;
    assert!(!binding.matches_face_bake());
}

#[test]
fn matches_any_two_dimensional_texture_with_a_level() {
    let mut binding = Binding {
        key: 1,
        kind: "real",
        guest: GuestView::default(),
        host: HostView {
            dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, width: 1, height: 1, levels: 1,
            ..HostView::default()
        },
    };
    assert!(binding.matches_texture(), "a 1x1 title texture is what a white frame may show");
    binding.host.levels = 0;
    assert!(!binding.matches_texture(), "a null descriptor has no level");
    binding.host.levels = 8;
    binding.host.dimension = windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_BUFFER.0;
    assert!(!binding.matches_texture(), "a buffer is not a texture");
}

#[test]
fn covers_visible_needs_the_copy_base_and_the_last_upload() {
    // The copy starts at level 2 and the view samples from level 2 on.
    assert!(covers_visible(2, 2, 2));
    // The copy holds from level 0 on: everything the view samples is in it.
    assert!(covers_visible(0, 0, 2));
    // The last upload began above the sampled range: the visible levels
    // were not part of what was submitted.
    assert!(!covers_visible(0, 3, 2));
    // The copy itself starts above the sampled range.
    assert!(!covers_visible(3, 3, 2));
}

#[test]
fn an_event_writes_the_new_upload_facts() {
    let binding = Binding {
        key: 7,
        kind: "real",
        guest: GuestView { mip: 2, levels: 6, ..GuestView::default() },
        host: HostView {
            dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, width: 512, height: 1024, levels: 8,
            ..HostView::default()
        },
    };
    let event = Event {
        heap_id: 1, slot: 0x8300, handle: 11, near_present: 28305, ms: 42, started: 100, finished: 98,
        after: 99, reason: "late_flip", guest_key: 7, guest: binding.guest, old: binding, new: binding,
        mip_compare: None,
        new_upload: Some(NewUpload {
            copy_serial: 12, copy_base: 2, held_from: Some(3), visible_covered: Some(false), ready: true,
        }),
    };
    let mut out = Vec::new();
    event.write(&mut out, 1).expect("a journal line");
    let line = String::from_utf8(out).expect("utf-8");
    assert!(
        line.contains("\"new_upload\":{\"copy_serial\":12,\"copy_base\":2,\"held_from\":3,\"visible_covered\":false,\"ready\":true}"),
        "{line}"
    );
}
