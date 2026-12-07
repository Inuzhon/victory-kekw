use super::{digest, fill_plane, movie_alpha_plane_format};
use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8_UINT};

#[test]
fn only_binks_alpha_plane_extends_the_gate() {
    assert!(movie_alpha_plane_format(DXGI_FORMAT_A8_UNORM));
    assert!(!movie_alpha_plane_format(DXGI_FORMAT_R8_UNORM));
    assert!(!movie_alpha_plane_format(DXGI_FORMAT_R8_UINT));
}

#[test]
fn snapshot_hashes_the_source_used_for_both_upload_pitches() {
    let desc = Desc {
        dimension: Dimension::Tex2d,
        width: 19,
        height: 3,
        depth: 1,
        mips: 1,
        element_bytes: 1,
        block: 1,
        samples: 1,
        swizzle: Swizzle(0),
    };
    let layout = Layout::new(&desc).expect("linear layout");
    let guest_pitch = layout.mips[0].pitch as usize;
    let mut input = vec![0; layout.size as usize];
    for (row, value) in [13, 57, 91].into_iter().enumerate() {
        input[row * guest_pitch..row * guest_pitch + desc.width as usize].fill(value);
    }
    for (pitch, straight) in [(guest_pitch, true), (guest_pitch + 256, false)] {
        let mut output = vec![0; pitch * desc.height as usize];
        let read = if straight { output.len() } else { input.len() };
        let snapshot = fill_plane(
            &layout,
            (input.as_ptr() as usize, read),
            output.as_mut_ptr() as usize,
            output.len(),
            pitch,
            straight,
            true,
        );
        assert_eq!(snapshot, Some(digest(&input[..read])));
        for row in 0..desc.height as usize {
            assert_eq!(
                &output[row * pitch..row * pitch + desc.width as usize],
                &input[row * guest_pitch..row * guest_pitch + desc.width as usize],
            );
        }
    }
}
