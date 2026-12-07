use super::{AliasPart, through_fits};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

fn texture(format: DXGI_FORMAT, levels: u16) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 256,
        Height: 256,
        DepthOrArraySize: 1,
        MipLevels: levels,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    }
}

/// The layouts `alias` makes for `written` into `read`: one pair a level.
fn layouts(written: &D3D12_RESOURCE_DESC, read: &D3D12_RESOURCE_DESC) -> Vec<AliasPart> {
    let part = |d: &D3D12_RESOURCE_DESC, level: u32| D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: d.Format,
            Width: (d.Width >> level) as u32,
            Height: d.Height >> level,
            Depth: 1,
            RowPitch: 1024,
        },
    };
    (0..u32::from(written.MipLevels))
        .map(|level| (part(written, level), part(read, level)))
        .collect()
}

/// The layouts of a view's copy hold while its two textures are as
/// they were made for, and not once the written one is another texture
/// of another format of the same width (the copy into the old layouts
/// is one the host refuses at the list's close) or the view's host copy
/// has fewer levels.
#[test]
fn alias_layouts_are_made_again_for_other_textures() {
    let written = texture(DXGI_FORMAT_R32_UINT, 3);
    let read = texture(DXGI_FORMAT_R9G9B9E5_SHAREDEXP, 3);
    let parts = layouts(&written, &read);
    assert!(through_fits(&parts, true, &written, &read));
    // Another target at the view's memory, of the same size and width.
    let other = texture(DXGI_FORMAT_R16G16_FLOAT, 3);
    assert!(!through_fits(&parts, true, &other, &read));
    // The same format with another level count, either side.
    let fewer = texture(DXGI_FORMAT_R32_UINT, 2);
    assert!(!through_fits(&parts, true, &fewer, &read));
    let held = texture(DXGI_FORMAT_R9G9B9E5_SHAREDEXP, 1);
    assert!(!through_fits(&parts, true, &written, &held));
    // Without the buffer they were made with (`VICTORY_ALIAS_DIRECT` is off here).
    assert!(!through_fits(&parts, false, &written, &read));
    assert!(!through_fits(&[], true, &written, &read));
}
