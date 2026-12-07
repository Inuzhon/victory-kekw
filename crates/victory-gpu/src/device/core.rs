use super::*;

/// What D3D returns when none of the requested feature levels is supported.
pub(crate) const UNSUPPORTED: HRESULT = 0x887A_0004_u32 as i32;

/// The device interface id (the same as on PC). Titles also import it as
/// data.
pub static IID: Iid = guid(
    0x189819f1,
    0x1db6,
    0x4b57,
    [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7],
);

/// The levels the device answers to, as on PC: `ID3D12Device1` to
/// `ID3D12Device11`, which the title creates its device as (on PC it
/// derives from `ID3D12Device10`, which derives from `ID3D12Device9`).
/// Each level's table is the one before plus its methods. The ids are the
/// Windows SDK's (d3d12.h).
pub(crate) const LEVEL_IIDS: [Iid; 11] = [
    guid(
        0x77acce80,
        0x638e,
        0x4e65,
        [0x88, 0x95, 0xc1, 0xf2, 0x33, 0x86, 0x86, 0x3e],
    ),
    guid(
        0x30baa41e,
        0xb15b,
        0x475c,
        [0xa0, 0xbb, 0x1a, 0xf5, 0xc5, 0xb6, 0x43, 0x28],
    ),
    guid(
        0x81dadc15,
        0x2bad,
        0x4392,
        [0x93, 0xc5, 0x10, 0x13, 0x45, 0xc4, 0xaa, 0x98],
    ),
    guid(
        0xe865df17,
        0xa9ee,
        0x46f9,
        [0xa4, 0x63, 0x30, 0x98, 0x31, 0x5a, 0xa2, 0xe5],
    ),
    guid(
        0x8b4f173b,
        0x2fea,
        0x4b80,
        [0x8f, 0x58, 0x43, 0x07, 0x19, 0x1a, 0xb9, 0x5d],
    ),
    guid(
        0xc70b221b,
        0x40e4,
        0x4a17,
        [0x89, 0xaf, 0x02, 0x5a, 0x07, 0x27, 0xa6, 0xdc],
    ),
    guid(
        0x5c014b53,
        0x68a1,
        0x4b9b,
        [0x8b, 0xd1, 0xdd, 0x60, 0x46, 0xb9, 0x35, 0x8b],
    ),
    guid(
        0x728f1fa2,
        0xea11,
        0x4a9f,
        [0x9b, 0x52, 0x9b, 0x42, 0xa4, 0x84, 0xd5, 0xc9],
    ),
    guid(
        0x4c80e962,
        0xf032,
        0x4f60,
        [0xbc, 0x9e, 0xeb, 0xc2, 0xcf, 0xa1, 0xd8, 0x3c],
    ),
    guid(
        0x517f8718,
        0xaa66,
        0x49f9,
        [0xb0, 0x2b, 0xa7, 0xab, 0x89, 0xc0, 0x60, 0x31],
    ),
    guid(
        0x5405c344,
        0xd457,
        0x444e,
        [0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee, 0x39],
    ),
];

/// `ID3D12Device11` in [`LEVEL_IIDS`].
#[allow(dead_code)] // read by the layout checks behind their gates
pub(crate) const DEVICE11: usize = 10;

/// Whether `iid` names the device: its first interface or a newer level.
pub(crate) fn is_device(iid: *const Iid) -> bool {
    object::is(iid, &[IID]) || object::is(iid, &LEVEL_IIDS)
}

/// The interface version these layouts were checked against (2.4). Both
/// Minecraft (March 2022) and the title (April 2026) pass it.
#[allow(dead_code)] // read by the layout checks behind their gates
pub const CHECKED_VERSION: u32 = 0x0002_0004;

/// Feature level 12_2, what the console hardware supports.
pub(crate) const HIGHEST_FEATURE_LEVEL: u32 = 0xc200;

#[repr(C)]
pub struct Device {
    pub(crate) object: Object,
    /// GPU address of a null constant buffer; none yet.
    pub(crate) null_constant_buffer: u64,
    /// Byte 0 non-zero: calls the title would otherwise inline come to the
    /// table. The rest is reserved.
    pub(crate) out_of_line: [u32; 16],
}
const _: () = assert!(size_of::<Device>() == 0x58);

/// One device per process, as on the console.
pub(crate) static DEVICE: Device = Device {
    object: Object::new(&FUNCTIONS),
    null_constant_buffer: 0,
    out_of_line: [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
};

pub(crate) fn device() -> This {
    (&raw const DEVICE).cast()
}

/// Device creation: `(adapter, parameters, iid, out)`. The parameters start
/// with the interface version; the rest (ring and scratch sizes, features
/// to leave out) does not matter to us yet.
pub extern "system" fn create(
    _adapter: *const c_void,
    parameters: *const u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if parameters.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its parameters and an id.
    let (version, iid) = unsafe { (parameters.read(), &*iid) };
    tracing::info!(version = format_args!("{version:#x}"), "D3D12.X device");
    if version != CHECKED_VERSION {
        tracing::warn!(
            version = format_args!("{version:#x}"),
            "device layouts were checked against {CHECKED_VERSION:#x} only"
        );
    }
    if !is_device(iid) {
        tracing::warn!(iid = %guid_text(iid), "device created as an unknown interface");
        return E_NOINTERFACE;
    }
    if out.is_null() {
        return S_FALSE;
    }
    let build = RUNTIME_BUILD.load(std::sync::atomic::Ordering::Relaxed);
    let newer = layout_is_newer(iid, build);
    tracing::info!(
        newer,
        runtime_build = format_args!("{}.{}", build >> 32, build & 0xffff_ffff),
        "list and queue layouts"
    );
    if newer {
        NEWER.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    object::answer(object::DEVICE, iid, Some(device()), out)
}

/// `d3d12_xs!D3D12CreateDevice(adapter, minimum feature level, iid, out)`:
/// the same device as [`create`] (there is one), made without the title's
/// creation parameters (the interface asked for is the device's). A minimum
/// level above the device's fails as on PC ([`UNSUPPORTED`]).
pub extern "system" fn create_with_level(
    adapter: *const c_void,
    minimum: u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if minimum > HIGHEST_FEATURE_LEVEL {
        tracing::warn!(minimum = format_args!("{minimum:#x}"), "device asked for a feature level above ours");
        return UNSUPPORTED;
    }
    let version = CHECKED_VERSION;
    create(adapter, &version, iid, out)
}

/// Set when the device is created for a title whose lists and queues have
/// the newer layouts (two more methods each; see `list` and `queue`),
/// although the interface version stays 2.4. See [`layout_is_newer`].
pub(crate) static NEWER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The build of the game runtime stub linked into the title, as the first
/// `InitializeApiImpl*` call passes it (major in the high 32 bits, minor in
/// the low); 0 until then.
pub(crate) static RUNTIME_BUILD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The oldest runtime stub build known to come with the newer layouts:
/// 26100.7901, the title's (April 2026). Newer stubs
/// pass later builds, such as 26100.9661. Builds
/// between Minecraft's (March 2022, older layouts) and this one are not
/// known either way.
pub const NEWER_LAYOUT_BUILD: u64 = (26100 << 32) | 7901;

/// Records the runtime stub build the title initialised with (`xgameruntime`
/// calls this). The first one counts: the title's own image initialises the
/// runtime before the DLLs it loads do, and those may be built with other
/// stubs.
pub fn note_runtime_build(build: u64) {
    use std::sync::atomic::Ordering;
    let _ = RUNTIME_BUILD.compare_exchange(0, build, Ordering::Relaxed, Ordering::Relaxed);
}

/// Whether a device created as `iid`, for a title whose runtime stub is
/// `build` (0 when unknown), has the newer list and queue layouts: a stub
/// at least [`NEWER_LAYOUT_BUILD`], or the device asked for as
/// `ID3D12Device11` (which titles before the newer layouts did not do).
/// shortcut: for an older or unknown stub the creation interface is the
/// only sign we have.
pub(crate) fn layout_is_newer(iid: &Iid, build: u64) -> bool {
    build >= NEWER_LAYOUT_BUILD || *iid == LEVEL_IIDS[DEVICE11]
}

pub(crate) fn newer() -> bool {
    NEWER.load(std::sync::atomic::Ordering::Relaxed)
}

/// The device, or its DXGI side.
pub(crate) extern "system" fn query_interface(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = if is_device(iid) {
        Some(this)
    } else if object::is(iid, &dxgi::DEVICE_IIDS) {
        Some(dxgi::device())
    } else {
        None
    };
    object::answer(object::DEVICE, iid, found, out)
}

/// What `D3D12ConfigureVirtualMemoryX` takes and fills in.
#[repr(C)]
pub struct VirtualMemory {
    pub(crate) flags: u32,
    /// GPU page table size in 4 MiB pages.
    pub(crate) page_table_pages: u32,
    /// Memory kept across title processes for the frame buffer.
    pub(crate) preserved_bytes: u32,
    /// Out: the range graphics addresses fall in.
    pub(crate) lowest: u64,
    pub(crate) highest: u64,
}
const _: () = assert!(size_of::<VirtualMemory>() == 0x20);

/// `d3d12_xs!D3D12ConfigureVirtualMemoryX`, called before any graphics
/// allocation. The inputs size console structures we do not have; the
/// range out is all of user space, since GPU addresses are CPU addresses.
pub extern "system" fn configure_virtual_memory(config: *mut VirtualMemory) -> HRESULT {
    // SAFETY: the title passes its configuration (null is tolerated).
    let Some(config) = (unsafe { config.as_mut() }) else {
        return E_INVALIDARG;
    };
    tracing::info!(
        flags = config.flags,
        page_table_pages = config.page_table_pages,
        preserved_bytes = config.preserved_bytes,
        "graphics virtual memory"
    );
    (config.lowest, config.highest) = user_space();
    S_OK
}

pub(crate) fn user_space() -> (u64, u64) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
        // SAFETY: plain data, filled in by the call.
        let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer.
        unsafe { GetSystemInfo(&mut info) };
        (
            info.lpMinimumApplicationAddress as u64,
            info.lpMaximumApplicationAddress as u64,
        )
    }
    #[cfg(not(windows))]
    (0x1_0000, 0x7fff_fffe_ffff)
}

pub(crate) extern "system" fn node_count(_: This) -> u32 {
    1
}
