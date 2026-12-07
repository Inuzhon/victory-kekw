use super::*;

#[repr(C)]
pub(crate) struct Vtable(pub(crate) [*const (); 22]);
// SAFETY: function addresses only.
unsafe impl Sync for Vtable {}

pub(crate) static VTABLE: Vtable = Vtable([
    add_ref as *const (),   // 0x00
    release as *const (),   // 0x08
    layout as *const (),          // 0x10
    size_bytes as *const (),      // 0x18
    alignment_bytes as *const (), // 0x20
    mip_offset as *const (),      // 0x28
    element_offset as *const (),  // 0x30
    texel_coordinate as *const (), // 0x38 GetTexelCoordinate
    copy_into as *const (),       // 0x40
    copy_from as *const (),       // 0x48
    tiling as *const (),          // 0x50
    view_descriptor as *const (), // 0x58 GetTextureViewDescriptor
    is_tiled as *const (),        // 0x60 IsTiledResource
    swizzle_pattern as *const (), // 0x68 GetSwizzlePatternInfo
    beyond::<0x70> as *const (),
    beyond::<0x78> as *const (),
    beyond::<0x80> as *const (),
    beyond::<0x88> as *const (),
    beyond::<0x90> as *const (),
    beyond::<0x98> as *const (),
    beyond::<0xa0> as *const (),
    beyond::<0xa8> as *const (),
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "xg",
        dlls: &["xg_xs.dll"],
        exports: vec![
            hle_export!(XGCreateTextureComputer),
            hle_export!(XGSuggestSwizzleMode),
            hle_export!(XGCreateTexture1DComputer),
            hle_export!(XGCreateTexture2DComputer),
            hle_export!(XGCreateTexture3DComputer),
            hle_export!(XGComputeTexture1DLayout),
            hle_export!(XGComputeTexture2DLayout),
            hle_export!(XGComputeTexture3DLayout),
            hle_export!(XGComputeOptimalSwizzleMode),
            hle_export!(XGComputeBufferLayout),
            hle_export!(XGComputeOptimalDepthStencilSwizzleMode),
            hle_export!(XGValidateDepthStencilSwizzleMode),
            hle_export!(XGValidateDescriptor),
            hle_export!(XGComputeTileShape),
            hle_export!(XGInitializeLibrary),
            hle_export!(XGTerminateLibrary),
            hle_export!(XGSetHardwareVersion),
            hle_export!(XGEnableExclusiveLocking),
            hle_export!(XGEnterExclusiveLock),
            hle_export!(XGLeaveExclusiveLock),
        ],
    }
}
