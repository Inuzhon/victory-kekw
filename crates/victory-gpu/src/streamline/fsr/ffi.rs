use super::*;

pub(crate) const GET_VERSIONS: u64 = 4;
pub(crate) const OVERRIDE_VERSION: u64 = 5;
pub(crate) const GET_PROVIDER_VERSION: u64 = 6;

pub(crate) const LOADER: &str = "amd_fidelityfx_loader_dx12.dll";
pub(crate) const FRAMEGEN: &str = "amd_fidelityfx_framegeneration_dx12.dll";

// Structure types (ffx_api.h, ffx_framegeneration.h, ffx_api_dx12.h,
// ffx_api_framegeneration_dx12.h of FidelityFX SDK 2.x).
pub(crate) const CREATE_BACKEND_DX12: u64 = 0x0000_0002;
pub(crate) const CREATE_FRAMEGENERATION: u64 = 0x0002_0001;
pub(crate) const CONFIGURE_FRAMEGENERATION: u64 = 0x0002_0002;
pub(crate) const DISPATCH_PREPARE_V2: u64 = 0x0002_000c;
pub(crate) const CREATE_FRAMEGENERATION_VERSION: u64 = 0x0002_000e;
/// `ffxCreateContextDescFrameGenerationHudless` (a header and one format, laid
/// out as [`Version`]).
pub(crate) const CREATE_FRAMEGENERATION_HUDLESS: u64 = 0x0002_0009;
pub(crate) const CREATE_SWAPCHAIN_FOR_HWND_DX12: u64 = 0x0003_0006;
pub(crate) const CREATE_SWAPCHAIN_VERSION_DX12: u64 = 0x0003_000b;
pub(crate) const DISPATCH_WAIT_FOR_PRESENTS_DX12: u64 = 0x0003_0007;
/// The versions our structures are those of.
pub(crate) const FRAMEGENERATION_VERSION: u32 = (4 << 22) | 2;
pub(crate) const SWAPCHAIN_VERSION: u32 = 4 << 22;

// Frame generation context creation flags.
pub(crate) const FG_DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
pub(crate) const FG_MV_JITTER_CANCELLATION: u32 = 1 << 2;
pub(crate) const FG_DEPTH_INVERTED: u32 = 1 << 3;
pub(crate) const FG_DEPTH_INFINITE: u32 = 1 << 4;
pub(crate) const FG_HIGH_DYNAMIC_RANGE: u32 = 1 << 5;
/// Dispatch flag: draws the tear and pacing lines (`VICTORY_FSR_FRAMEGEN_DEBUG=1`).
pub(crate) const FG_DRAW_DEBUG_TEAR_LINES: u32 = 1 << 0;
pub(crate) const FG_DRAW_DEBUG_PACING_LINES: u32 = 1 << 4;

// Resource states and types.
pub(crate) const STATE_COMMON: u32 = 1 << 0;
pub(crate) const STATE_UNORDERED_ACCESS: u32 = 1 << 1;
pub(crate) const STATE_COMPUTE_READ: u32 = 1 << 2;
pub(crate) const STATE_PIXEL_READ: u32 = 1 << 3;
pub(crate) const STATE_COPY_SRC: u32 = 1 << 4;
pub(crate) const STATE_COPY_DEST: u32 = 1 << 5;
pub(crate) const STATE_RENDER_TARGET: u32 = 1 << 8;
pub(crate) const STATE_DEPTH_ATTACHMENT: u32 = 1 << 9;
pub(crate) const TYPE_TEXTURE2D: u32 = 2;
pub(crate) const USAGE_UAV: u32 = 1 << 1;
pub(crate) const USAGE_DEPTHTARGET: u32 = 1 << 2;
pub(crate) const USAGE_STENCILTARGET: u32 = 1 << 5;

pub(crate) const OK: u32 = 0;

#[repr(C)]
pub(crate) struct Header {
    pub(crate) kind: u64,
    pub(crate) next: *mut Header,
}

impl Header {
    pub(crate) fn new(kind: u64) -> Self {
        Header { kind, next: std::ptr::null_mut() }
    }
}

// SDK 2.4 ffx_api.h. Provider IDs are scoped to their effect.
#[repr(C)]
pub(crate) struct Versions {
    pub(crate) header: Header,
    pub(crate) effect: u64,
    pub(crate) device: *mut c_void,
    pub(crate) count: *mut u64,
    pub(crate) ids: *mut u64,
    pub(crate) names: *mut *const std::ffi::c_char,
}

#[repr(C)]
pub(crate) struct ProviderOverride {
    pub(crate) header: Header,
    pub(crate) id: u64,
}

#[repr(C)]
pub(crate) struct ProviderVersion {
    pub(crate) header: Header,
    pub(crate) id: u64,
    pub(crate) name: *const std::ffi::c_char,
}

const _: () = {
    assert!(size_of::<Versions>() == 56);
    assert!(size_of::<ProviderOverride>() == 24);
    assert!(size_of::<ProviderVersion>() == 32);
};

#[derive(Clone, Copy)]
pub(crate) struct MlProviders {
    pub(crate) generator: u64,
    pub(crate) swap_chain: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Dims {
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl From<[u32; 2]> for Dims {
    fn from([width, height]: [u32; 2]) -> Self {
        Dims { width, height }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Floats {
    pub(crate) x: f32,
    pub(crate) y: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct ResourceDescription {
    pub(crate) kind: u32,
    pub(crate) format: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) mip_count: u32,
    pub(crate) flags: u32,
    pub(crate) usage: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Resource {
    pub(crate) resource: *mut c_void,
    pub(crate) description: ResourceDescription,
    pub(crate) state: u32,
}

impl Resource {
    pub(crate) const NONE: Resource =
        Resource { resource: std::ptr::null_mut(), description: ResourceDescription { kind: 0, format: 0, width: 0, height: 0, depth: 0, mip_count: 0, flags: 0, usage: 0 }, state: STATE_COMMON };

    /// `ffxApiGetResourceDX12` of a 2D texture in D3D12 state `state`.
    pub(crate) fn texture(texture: &ID3D12Resource, state: u32) -> Resource {
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let usage = match desc.Format {
            DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_D32_FLOAT => USAGE_DEPTHTARGET,
            DXGI_FORMAT_D24_UNORM_S8_UINT | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => USAGE_DEPTHTARGET | USAGE_STENCILTARGET,
            _ => 0,
        } | if desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) { USAGE_UAV } else { 0 };
        Resource {
            resource: texture.as_raw(),
            description: ResourceDescription {
                kind: TYPE_TEXTURE2D,
                format: surface_format(desc.Format),
                width: desc.Width as u32,
                height: desc.Height,
                depth: u32::from(desc.DepthOrArraySize),
                mip_count: u32::from(desc.MipLevels),
                flags: 0,
                usage,
            },
            state: ffx_state(state),
        }
    }
}

#[repr(C)]
pub(crate) struct CreateSwapChainForHwnd {
    pub(crate) header: Header,
    pub(crate) swap_chain: *mut *mut c_void,
    pub(crate) hwnd: HWND,
    pub(crate) desc: *const DXGI_SWAP_CHAIN_DESC1,
    pub(crate) fullscreen: *const c_void,
    pub(crate) factory: *mut c_void,
    pub(crate) queue: *mut c_void,
}

#[repr(C)]
pub(crate) struct Version {
    pub(crate) header: Header,
    pub(crate) version: u32,
}

#[repr(C)]
pub(crate) struct CreateFrameGeneration {
    pub(crate) header: Header,
    pub(crate) flags: u32,
    pub(crate) display_size: Dims,
    pub(crate) max_render_size: Dims,
    pub(crate) back_buffer_format: u32,
}

#[repr(C)]
pub(crate) struct CreateBackend {
    pub(crate) header: Header,
    pub(crate) device: *mut c_void,
}

pub(crate) type FrameGenerationCallback = unsafe extern "C" fn(params: *mut Header, user: *mut c_void) -> u32;

#[repr(C)]
pub(crate) struct ConfigureFrameGeneration {
    pub(crate) header: Header,
    pub(crate) swap_chain: *mut c_void,
    pub(crate) present_callback: *const c_void,
    pub(crate) present_callback_user: *mut c_void,
    pub(crate) frame_generation_callback: Option<FrameGenerationCallback>,
    pub(crate) frame_generation_callback_user: *mut c_void,
    pub(crate) frame_generation_enabled: bool,
    pub(crate) allow_async_workloads: bool,
    pub(crate) hudless_color: Resource,
    pub(crate) flags: u32,
    pub(crate) only_present_generated: bool,
    pub(crate) generation_rect: Rect,
    pub(crate) frame_id: u64,
}

#[repr(C)]
pub(crate) struct PrepareV2 {
    pub(crate) header: Header,
    pub(crate) frame_id: u64,
    pub(crate) flags: u32,
    pub(crate) command_list: *mut c_void,
    pub(crate) render_size: Dims,
    pub(crate) jitter_offset: Floats,
    pub(crate) motion_vector_scale: Floats,
    pub(crate) frame_time_delta: f32,
    pub(crate) reset: bool,
    pub(crate) camera_near: f32,
    pub(crate) camera_far: f32,
    pub(crate) camera_fov_angle_vertical: f32,
    pub(crate) view_space_to_meters_factor: f32,
    pub(crate) depth: Resource,
    pub(crate) motion_vectors: Resource,
    pub(crate) camera_position: [f32; 3],
    pub(crate) camera_up: [f32; 3],
    pub(crate) camera_right: [f32; 3],
    pub(crate) camera_forward: [f32; 3],
}
