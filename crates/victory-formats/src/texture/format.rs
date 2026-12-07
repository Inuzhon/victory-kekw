use super::*;

/// What a DXGI format stores per element: bytes, texels per element side
/// (4 for block compression), and whether its stencil is a second plane
/// (the GPU keeps depth and stencil apart).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub bytes: u32,
    pub block: u32,
    pub stencil: bool,
}

/// By DXGI format number. `None` for 96-bit, 1-bit, packed 4:2:2 and video
/// formats.
///
/// shortcut: those formats have no layout here; add them when a title uses
/// one.
pub fn format(dxgi: u32) -> Option<Format> {
    let (bytes, block, stencil) = match dxgi {
        1..=4 => (16, 1, false),
        9..=18 => (8, 1, false),
        19..=22 | 44..=47 => (4, 1, true),
        23..=43 | 67 | 87..=93 | 116 | 117 | 189 | 191 => (4, 1, false),
        48..=59 | 85 | 86 | 115 => (2, 1, false),
        118..=120 => (2, 1, true),
        60..=65 | 190 => (1, 1, false),
        70..=72 | 79..=81 => (8, 4, false),
        73..=78 | 82..=84 | 94..=99 => (16, 4, false),
        _ => return None,
    };
    Some(Format {
        bytes,
        block,
        stencil,
    })
}

/// `D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET` (`XG12_RESOURCE_MISC_ALLOW_RENDER_TARGET`).
pub const ALLOW_RENDER_TARGET: u32 = 1;
/// `D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL` (`XG12_RESOURCE_MISC_ALLOW_DEPTH_STENCIL`).
pub const ALLOW_DEPTH_STENCIL: u32 = 2;

/// `XG_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE`: 64 KiB tiles in a swizzle of
/// the driver's choosing, how a reserved (tiled) resource is described
/// (`XGSuggestSwizzleMode`).
pub const LAYOUT_64KB_UNDEFINED: u32 = 2;
/// `XG_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE`: 64 KiB tiles in the standard
/// swizzle.
pub const LAYOUT_64KB_STANDARD: u32 = 3;

/// The swizzle mode of a D3D12-style description (`XG_RESOURCE_DESC`): its
/// layout field (`XG_TEXTURE_LAYOUT`) and flags. One rule for the console's
/// layout library (`victory-hle`'s `xg`) and the device, which must agree on
/// every texture's size and placement.
///
/// - 0, the library's pick: linear for 1D, the XOR modes for depth and
///   render targets, else 4 KiB standard. shortcut: the rule of the
///   library's older optimal-mode function; the driver's own choice for
///   large textures is not known.
/// - 1: row major (linear).
/// - 2 and 3, 64 KiB tiles: `SW_64KB_S`, the standard swizzle (`S`) in
///   64 KiB blocks without pipe or bank XOR, so a tile's bytes do not depend
///   on where it is mapped. For 3 this is what the layout names; 2 leaves
///   the swizzle to the driver, and titles reach those bytes only through
///   the library (copies, offsets), which uses the same mode. Not for 1D
///   textures, and not for depth and stencil, whose 64 KiB modes here are
///   XOR modes (`None`).
/// - `0x100 | mode`: that mode.
pub fn layout_swizzle(dimension: Dimension, layout: u32, flags: u32) -> Option<Swizzle> {
    Some(match layout {
        0 if dimension == Dimension::Tex1d => Swizzle::LINEAR,
        0 if flags & ALLOW_DEPTH_STENCIL != 0 => Swizzle::SW_64KB_Z_X,
        0 if flags & ALLOW_RENDER_TARGET != 0 => Swizzle::SW_64KB_R_X,
        0 => Swizzle::SW_4KB_S,
        1 => Swizzle::LINEAR,
        LAYOUT_64KB_UNDEFINED | LAYOUT_64KB_STANDARD
            if dimension != Dimension::Tex1d && flags & ALLOW_DEPTH_STENCIL == 0 =>
        {
            Swizzle::SW_64KB_S
        }
        l if l & !0xff == 0x100 => Swizzle(l & 0xff),
        _ => return None,
    })
}
