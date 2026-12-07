use super::*;

#[test]
fn dlss_depth_readback_preserves_the_next_depth_clear() {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::core::Interface;

    let Some(host) = crate::host::host() else {
        eprintln!("no D3D12 device; depth readback test skipped");
        return;
    };
    if crate::switch::on("VICTORY_D3D12_DEBUG") {
        assert!(host.device.cast::<ID3D12InfoQueue>().is_ok(), "D3D12 debug layer requested");
    }

    let [width, height] = [3u32, 2u32];
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(width),
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R32G8X24_TYPELESS,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
        ..Default::default()
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let write = D3D12_RESOURCE_STATE_DEPTH_WRITE;
    let mut depth = None;
    // SAFETY: the default heap and description define a single-sample depth texture.
    unsafe {
        host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, write, None, &mut depth).unwrap();
    }
    let depth: ID3D12Resource = depth.unwrap();
    let dsv = host.dsv(&depth, Some(&D3D12_DEPTH_STENCIL_VIEW_DESC {
        Format: DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
        ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
        ..Default::default()
    }));
    let footprint = DepthFootprint::new(&depth).expect("D32S8 depth footprint");
    let list = host.new_list().unwrap();
    let samples = [0.125f32, 0.75].map(|value| {
        // SAFETY: this texture and view remain live until submission completes.
        unsafe {
            list.list.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH | D3D12_CLEAR_FLAG_STENCIL, value, 35, None);
            crate::barstat::rb(&list.list, &[crate::host::transition(&depth, write, SHADER_READ)]);
        }
        let readback = footprint.copy(&list, &depth, SHADER_READ).expect("DLSS input depth readback");
        // SAFETY: the capture restored plane 0 and left plane 1 in SHADER_READ.
        unsafe { crate::barstat::rb(&list.list, &[crate::host::transition(&depth, SHADER_READ, write)]) };
        (value, readback)
    });
    list.close();
    assert_eq!(host.log_messages(), None, "D3D12 rejected depth capture commands");
    host.execute(&[&list]);
    assert_eq!(host.log_messages(), None, "D3D12 rejected depth capture submission");
    for (value, readback) in samples {
        assert_eq!(readback.extent(), [width, height]);
        assert_eq!(readback.pixels_prefix(4).unwrap(), value.to_le_bytes().repeat((width * height) as usize));
    }
}

#[test]
fn input_depth_is_written_with_its_colour_pair() {
    let folder = tempfile::tempdir().unwrap();
    let depth = 0.125f32.to_le_bytes();
    let pair = ImageCapture {
        stage: "dlss",
        id: 8,
        metadata: "depth=1x1\ndepth_format=R32_FLOAT_LE\ndepth_inverted=true\n".to_owned(),
        first: ("in.rgba16f", vec![0; 8]),
        second: Some(("out.rgba16f", vec![1; 8])),
        extra: vec![("depth.f32le", depth.to_vec())],
        arguments: None,
    };

    write_capture(folder.path(), &pair).unwrap();

    assert_eq!(std::fs::read(folder.path().join("dlss-00000008-in.rgba16f")).unwrap(), [0; 8]);
    assert_eq!(std::fs::read(folder.path().join("dlss-00000008-out.rgba16f")).unwrap(), [1; 8]);
    assert_eq!(std::fs::read(folder.path().join("dlss-00000008-depth.f32le")).unwrap(), depth);
    assert_eq!(std::fs::read_to_string(folder.path().join("dlss-00000008-txt")).unwrap(), pair.metadata);
}

#[test]
fn early_capture_checks_ordinal_predecessors_and_render_targets() {
    let marks = [10, 20, 30];
    let serials = [41, 42];
    let mut mark = EarlyRt1Mark {
        burst: 1, near_present: 70, rt0_serial: serials[0], rt1_serial: serials[1],
        draw_orders: marks, all_native: true,
    };
    let mut prefix = ThirdDrawPrefix {
        burst: 1, near_present: 70, ordinal: 1, previous_serials: None, previous_orders: [0; 2],
    };
    assert!(prefix.matches_mark(&mark, serials, 10));
    assert!(!prefix.matches_mark(&mark, serials, 30));
    assert!(!prefix.matches_mark(&mark, [serials[0], 43], 10));
    prefix.ordinal = 2;
    assert!(!prefix.matches_mark(&mark, serials, 20));
    prefix.previous_orders[0] = 10;
    assert!(prefix.matches_mark(&mark, serials, 20));
    mark.all_native = false;
    assert!(!prefix.matches_mark(&mark, serials, 20));
    prefix.ordinal = 3;
    prefix.previous_orders[1] = 20;
    assert!(prefix.matches_mark(&mark, serials, 30));
    assert!(!prefix.matches_mark(&mark, serials, 10));
}

#[test]
fn third_region_respects_box_and_byte_budget() {
    let region = ThirdRegion::parse("160,140,240,260", None, false).unwrap();
    assert_eq!(region.bounds, [160, 140, 240, 260]);
    assert!(region.fits([240, 260]));
    assert!(!region.fits([239, 260]));
    assert!(!region.fits([240, 259]));
    assert_eq!(region.frames, 600);
    assert_eq!(third_draw_bytes(80, 120), 245_760);
    assert_eq!(third_region_bytes(80, 120, true), 245_772);
    assert_eq!(ThirdRegion::parse("0,0,640,360", None, false).unwrap().frames, 72);
    assert!(ThirdRegion::parse("160,140,160,260", None, false).is_none());
    assert!(ThirdRegion::parse("160,140,240,260,261", None, false).is_none());
    assert!(ThirdRegion::parse("160,140,240,260", Some("0"), false).is_none());
}

#[test]
fn slot_history_window_accepts_only_positive_bounded_frame_counts() {
    assert_eq!(requested_frames(None), Some(600));
    assert_eq!(requested_frames(Some(" 900 ")), Some(900));
    assert_eq!(requested_frames(Some("3600")), Some(1800));
    assert_eq!(requested_frames(Some("0")), None);
    assert_eq!(requested_frames(Some("invalid")), None);
}

#[test]
fn third_region_uses_the_next_present_and_keeps_full_selection_separate() {
    let mut selection = Selection::new();
    assert!(!selection.active(100));
    selection.remaining = BURST;
    assert!(selection.active(100));
    assert!(selection.third_windows.is_empty());
    selection.remaining = 0;
    selection.third_windows.push([101, 700]);
    assert!(!selection.active(99));
    assert!(selection.active(100));
    assert!(selection.active(699));
    assert!(!selection.active(700));
}
