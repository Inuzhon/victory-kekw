//! The public layout contract: a texture's size, its byte offsets and the
//! coordinates those offsets map back to, for a linear chain and a tiled
//! 4 KiB one. These are the numbers the exporter and the tile/untile tools
//! outside this crate rely on.

use victory_formats::texture::{Desc, Dimension, Error, Layout, Swizzle};

fn desc(swizzle: Swizzle, width: u32, height: u32, mips: u32) -> Desc {
    Desc {
        dimension: Dimension::Tex2d,
        width,
        height,
        depth: 1,
        mips,
        element_bytes: 4,
        block: 1,
        samples: 1,
        swizzle,
    }
}

#[test]
fn a_linear_small_texture_is_padded_to_256_byte_rows() {
    let layout = Layout::new(&desc(Swizzle::LINEAR, 4, 4, 1)).unwrap();
    // Rows are aligned to 256 bytes: 64 RGBA elements of pitch, four rows.
    assert_eq!(layout.size, 64 * 4 * 4);
    assert_eq!(layout.offset(0, 0, 0, 0).unwrap(), 0);
    assert_eq!(layout.offset(0, 3, 3, 0).unwrap(), (3 * 64 + 3) * 4);
    assert_eq!(layout.coordinate((3 * 64 + 3) * 4), Some((0, 3, 3, 0)));
}

#[test]
fn a_tiled_texture_maps_every_sampled_texel_back_to_itself() {
    let layout = Layout::new(&desc(Swizzle::SW_4KB_S, 64, 64, 1)).unwrap();
    assert!(layout.size >= 64 * 64 * 4);
    for (x, y) in [(0, 0), (1, 0), (7, 7), (8, 3), (31, 17), (63, 63)] {
        let at = layout.offset(0, x, y, 0).unwrap();
        assert!(at < layout.size);
        assert_eq!(layout.coordinate(at), Some((0, x, y, 0)), "texel {x},{y}");
    }
}

#[test]
fn a_mip_chain_lays_the_smallest_mip_first() {
    let layout = Layout::new(&desc(Swizzle::LINEAR, 16, 16, 3)).unwrap();
    let base = layout.offset(0, 0, 0, 0).unwrap();
    let smaller = layout.offset(2, 0, 0, 0).unwrap();
    assert!(base > smaller, "mip 0 at {base}, mip 2 at {smaller}");
    assert_eq!(layout.mips.len(), 3);
}

#[test]
fn an_impossible_description_is_refused() {
    let mut d = desc(Swizzle::LINEAR, 4, 4, 1);
    d.width = 0;
    assert_eq!(Layout::new(&d).unwrap_err(), Error::Invalid);
    let mut d = desc(Swizzle::LINEAR, 4, 4, 1);
    d.element_bytes = 3;
    assert_eq!(Layout::new(&d).unwrap_err(), Error::Invalid);
}
