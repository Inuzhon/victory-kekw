use super::*;

#[repr(C)]
pub(crate) struct Allocator {
    pub(super) object: Object,
    pub(super) kind: u32,
}

/// The layout the title's inlined code reads.
#[repr(C)]
pub(crate) struct List {
    pub(super) object: Object,
    pub(super) kind: u32,
    /// The put pointer, then the plain, draw, API and unbiased API limits:
    /// all zero, so every inline check fails.
    pub(super) put: [u64; 5],
    pub(super) reserved: [u32; 64],
    /// State the inline code keeps for building packets; unused by us.
    pub(super) graphics_root_headers: [u32; 128],
    pub(super) compute_root_headers: [u32; 128],
    pub(super) pipeline_shadow: [u32; 8],
    /// Newer titles' lists are larger: the title's state flush
    /// (title+0x32786) copies a pipeline's 32 bytes to +0x544..+0x564 and
    /// tests +0x548, so its layout runs past 0x560. Its size is unknown;
    /// this keeps our fields clear of whatever the title writes there.
    pub(super) newer: [u32; 256],
    /// Ours, after the console layout: memory handed out by
    /// [`allocate_upload`], kept until the list is reset; the host list the
    /// calls record into (decision 0007), and the draw state the title set.
    pub(super) uploads: std::sync::Mutex<Vec<Upload>>,
    /// Explicit guest closed state (distinct from internal segment cuts).
    pub(super) closed: AtomicBool,
    #[cfg(windows)]
    pub(super) host: Option<crate::host::HostList>,
    #[cfg(windows)]
    pub(super) state: std::sync::Mutex<crate::draw::State>,
    /// The parts of the recording before `host`, in order, each closed: the
    /// list is cut at its waits for memory values ([`cut`]).
    #[cfg(windows)]
    pub(super) earlier: Vec<Part>,
    /// The waits recorded before the first work of `host`: the queue stands
    /// at them before it runs `host`.
    #[cfg(windows)]
    pub(super) gate: Vec<ValueWait>,
    /// With `VICTORY_THIN=1`, of a list the title has: what it wrote down
    /// ([`thin`]; then there is no `host`).
    #[cfg(windows)]
    pub(super) thin: thin::Front,
}

/// One part of a title list cut at its waits: the waits the queue stands
/// at, then the host list that runs once they are met.
#[cfg(windows)]
pub(crate) struct Part {
    pub(super) waits: Vec<ValueWait>,
    pub(super) host: crate::host::HostList,
}

/// The host side of a submitted list, taken from it: a queue that waits
/// for a fence runs it later, and the title may reset the list meanwhile.
/// With it go the upload memory and the dynamic descriptor slots its
/// commands name, kept until it has run.
#[cfg(windows)]
pub(crate) struct Detached {
    pub(super) host: crate::host::HostList,
    pub(super) _uploads: Vec<Upload>,
    pub(super) _state: crate::draw::State,
}

/// A host list that has run and waits to be used again, the bytes of
/// upload memory it keeps, and when it was put there ([`idle_trim`]).
#[cfg(windows)]
pub(crate) struct Idle(pub(crate) crate::host::HostList, pub(crate) u64, pub(crate) u64);

// SAFETY: D3D12 objects are free-threaded, and an idle list is touched by
// nobody until it is taken out again.
#[cfg(windows)]
unsafe impl Send for Idle {}

/// The console's list creation: type, flags, node mask and barrier batch
/// size in a description.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ListDesc {
    pub(super) kind: u32,
    pub(super) flags: u32,
    pub(super) nodes: u32,
    pub(super) barrier_batch: u32,
}

/// A resource barrier as titles pass it: type, flags, then a resource and
/// either a subresource and two states (transition) or a second resource
/// (aliasing). The same layout as the host's.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Barrier {
    pub(super) kind: u32,
    pub(super) flags: u32,
    pub(super) first: This,
    pub(super) second: u64,
    pub(super) last: u64,
}

/// The steps of one [`copy_texture_region`], timed: a read back whole; the
/// source (its upload or the footprint's buffer); the destination's first
/// contents (zeros or its upload); its levels on demand; the states and the
/// copy itself. Seen: 6 such copies a frame at about 10 ms each, with
/// nothing to say which step. A call of 4 ms or more is logged with its
/// steps.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) struct CopyLaps {
    pub(super) began: std::time::Instant,
    pub(super) at: std::time::Instant,
    pub(super) us: [u64; 5],
}

/// A copy location as titles pass it, laid out as the host's: a resource,
/// then a subresource index (type 0) or a placed footprint (type 1).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CopyLocation {
    pub(super) resource: This,
    pub(super) kind: u32,
    pub(super) footprint: crate::resource::PlacedFootprint,
}

#[repr(C)]
pub(crate) struct Rect {
    pub(super) left: i32,
    pub(super) top: i32,
    pub(super) right: i32,
    pub(super) bottom: i32,
}

/// The views clears take: a ring of slots in a shader-visible heap and the
/// same in a CPU-only one (the host's clear takes both). A slot comes round
/// again after `ClearViews::SLOTS` clears, long after the frames in flight
/// that could read it.
#[cfg(windows)]
pub(crate) struct ClearViews {
    pub(super) shader: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    pub(super) cpu: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    pub(super) step: u32,
    pub(super) next: u32,
}

/// The memory of [`allocate_upload`] where no host GPU reads it by address.
#[cfg(not(windows))]
pub(crate) struct Upload(pub(crate) Vec<u8>);

#[cfg(not(windows))]
impl Upload {
}

/// The distinct values a state the host does not apply has been set to,
/// the first eight: the same value again costs two loads.
pub(crate) struct Noted {
    pub(super) last: std::sync::atomic::AtomicU64,
    pub(super) any: std::sync::atomic::AtomicBool,
    pub(super) seen: std::sync::Mutex<Vec<u64>>,
}

/// A GPU wait for a memory value: the list's commands after it run when
/// the 32 or 64 bits at `address` compare as asked with `reference`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ValueWait {
    pub(super) address: u64,
    pub(super) comparison: u32,
    pub(super) reference: u64,
    pub(super) wide: bool,
}

/// One of the title's barrier groups, laid out as the PC's
/// `D3D12_BARRIER_GROUP`: the kind of its barriers (0 global, 1 texture,
/// 2 buffer), how many, and where they are.
#[repr(C)]
pub(crate) struct Group {
    pub(super) kind: u32,
    pub(super) count: u32,
    pub(super) barriers: *const u8,
}

/// Standard D3D12 Enhanced Barriers group descriptor as passed by the title.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TitleBarrierGroup {
    pub(super) kind: u32,
    pub(super) num: u32,
    pub(super) ptr: *const u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TitleGlobalBarrier {
    pub(super) sync_before: u32,
    pub(super) sync_after: u32,
    pub(super) access_before: u32,
    pub(super) access_after: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TitleBufferBarrier {
    pub(super) sync_before: u32,
    pub(super) sync_after: u32,
    pub(super) access_before: u32,
    pub(super) access_after: u32,
    pub(super) resource: This,
    pub(super) offset: u64,
    pub(super) size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TitleTextureBarrier {
    pub(super) sync_before: u32,
    pub(super) sync_after: u32,
    pub(super) access_before: u32,
    pub(super) access_after: u32,
    pub(super) layout_before: u32,
    pub(super) layout_after: u32,
    pub(super) resource: This,
    pub(super) subresources: [u32; 6],
    pub(super) flags: u32,
}

/// Compact narrowed barrier record carried across the thin recording tape.
/// `kind`: 0 = global, 1 = texture UAV, 2 = buffer.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CompactBarrier {
    pub(super) kind: u32,
    pub(super) sync_before: u32,
    pub(super) sync_after: u32,
    pub(super) _pad: u32,
    pub(super) resource: This,
}


/// What a clear of an unordered access view sets: four integers or four
/// floats.
#[derive(Clone, Copy)]
pub(crate) enum ClearValues {
    Uint([u32; 4]),
    Float([f32; 4]),
}

/// What the barriers of a call say of unordered access (what shaders write).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GroupWrites {
    /// A barrier ends an unordered access: what shaders wrote is used next.
    /// Also what is not understood (a kind unknown, no groups given).
    Ended,
    /// Unordered access only begins.
    Begun,
    /// Other accesses and layouts alone.
    Other,
}

pub(crate) enum PackedGroups {
    Skip,
    Global,
    Narrow(Vec<CompactBarrier>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextureBarrierKind {
    Skip,
    UavOnly,
    ScopedGlobal,
}


/// Work of ours at a place in a title list (DLSS in place of the title's
/// FidelityFX upscaling, `crate::streamline`): it is given the host list
/// there and says whether it recorded into it; if it did, what the title set
/// is set again before the title's next draw or dispatch.
#[cfg(windows)]
pub(crate) type External = Box<dyn FnOnce(&crate::host::HostList) -> bool + Send>;

/// What a queue is given for submitted lists that were cut at their waits:
/// the waits it stands at, the host lists it runs once they are met, and
/// the order those run in.
#[cfg(windows)]
pub(crate) type Parts = Vec<(Vec<ValueWait>, Vec<Detached>, Vec<usize>)>;

#[cfg(windows)]
pub(crate) type ListMap<T> = std::collections::HashMap<
    This,
    T,
    std::hash::BuildHasherDefault<crate::host::AddressHash>,
>;


pub(crate) const ALLOCATOR_IIDS: [Iid; 4] = [
    guid(
        0x6102dee4,
        0xaf59,
        0x4b09,
        [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The list interfaces up to `ID3D12GraphicsCommandList6` (the table has
/// all their slots): those whose ids are the same as on PC, the console's
/// own List5 and List6 (the title asks for List6), then the
/// device child's.
pub(crate) const LIST_IIDS: [Iid; 10] = [
    guid(
        0x7116d91c,
        0xe7e4,
        0x47ce,
        [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5],
    ),
    guid(
        0x5b160d0f,
        0xac1b,
        0x4185,
        [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
    ),
    guid(
        0x553103fb,
        0x1fe7,
        0x4557,
        [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7],
    ),
    guid(
        0x38c3e585,
        0xff17,
        0x412c,
        [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28],
    ),
    guid(
        0x6fda83a7,
        0xb84c,
        0x4e38,
        [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d],
    ),
    guid(
        0x8754318e,
        0xd3a9,
        0x4541,
        [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74],
    ),
    guid(
        0x55050859,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    guid(
        0xc3827890,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

const _: () = assert!(offset_of!(List, put) == 0x18);

const _: () = assert!(offset_of!(List, pipeline_shadow) + 32 == 0x560);

/// The most host lists kept idle (128 were too few: flights land several at
/// a time, so lists were thrown away and others made in the same frame, with
/// their preludes and buffers, 12 % of the submitting thread in the opening,
/// profile cpu-1), and the most upload memory they may keep
/// between them (a list keeps scratch chunks over a reset only while lists
/// do not share them, `VICTORY_SCRATCH_POOL=0`).
#[cfg(windows)]
pub(crate) const IDLE_MOST: (usize, u64) = (512, 256 << 20);

/// An unordered access barrier on every resource: earlier shader writes
/// finish before later work reads or writes.
pub(crate) const UAV_BARRIER: Barrier = Barrier {
    kind: 2,
    flags: 0,
    first: std::ptr::null(),
    second: 0,
    last: 0,
};

#[cfg(windows)]
pub(crate) const COPY_DEST: u32 = 0x400;

#[cfg(windows)]
pub(crate) const COPY_SOURCE: u32 = 0x800;

const _: () = assert!(object::slots(&ALLOCATOR_FUNCTIONS) >= object::console_slots::ALLOCATOR);

#[cfg(windows)]
const _: () = {
    use windows::Win32::Graphics::Direct3D12::*;
    assert!(size_of::<TitleBarrierGroup>() == size_of::<D3D12_BARRIER_GROUP>());
    assert!(size_of::<TitleGlobalBarrier>() == size_of::<D3D12_GLOBAL_BARRIER>());
    assert!(size_of::<TitleBufferBarrier>() == size_of::<D3D12_BUFFER_BARRIER>());
    assert!(size_of::<TitleTextureBarrier>() == size_of::<D3D12_TEXTURE_BARRIER>());
};

/// The list methods by their slot in older titles' lists (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, list 1, graphics list 96
/// (59 as on PC, then console ones), then versions 1-6 (6 + 1 + 1 + 11 + 3
/// + 13): 140 slots.
pub(crate) const METHODS: [(usize, *const ()); 55] = [
    (0, list_query as *const ()),
    (2, list_release as *const ()),
    (7, object::parent_device as *const ()),      // 0x38
    (8, list_type as *const ()),                  // 0x40
    (9, close as *const ()),                      // 0x48
    (10, reset as *const ()),                     // 0x50
    (11, clear_state as *const ()),               // 0x58
    (12, state::draw as *const ()),               // 0x60 instanced
    (13, state::draw_indexed as *const ()),       // 0x68 indexed
    (14, state::dispatch as *const ()),           // 0x70
    (15, copy_buffer_region as *const ()),        // 0x78
    (16, copy_texture_region as *const ()),       // 0x80
    (17, copy_resource as *const ()),             // 0x88
    (19, resolve as *const ()),                   // 0x98
    (20, state::topology as *const ()),           // 0xa0
    (21, state::viewports as *const ()),          // 0xa8
    (22, state::scissors as *const ()),           // 0xb0
    (23, state::blend_factor as *const ()),       // 0xb8
    (24, state::stencil_ref as *const ()),        // 0xc0
    (25, set_pipeline as *const ()),              // 0xc8
    (26, barrier as *const ()),                   // 0xd0
    (32, state::heaps as *const ()),              // 0x100
    (33, ignored_state as *const ()),             // 0x108 compute root signature
    (34, ignored_state as *const ()),             // 0x110 graphics root signature
    (35, state::compute_table as *const ()),      // 0x118
    (36, state::graphics_table as *const ()),     // 0x120
    (37, state::compute_constant as *const ()),   // 0x128
    (38, state::graphics_constant as *const ()),  // 0x130
    (39, state::compute_constants as *const ()),  // 0x138
    (40, state::graphics_constants as *const ()), // 0x140
    (41, state::compute_view as *const ()),       // 0x148 CBV
    (42, state::graphics_view as *const ()),      // 0x150 CBV
    (43, state::compute_view as *const ()),       // 0x158 SRV
    (44, state::graphics_view as *const ()),      // 0x160 SRV
    (45, state::compute_view as *const ()),       // 0x168 UAV
    (46, state::graphics_view as *const ()),      // 0x170 UAV
    (47, state::index_buffer as *const ()),       // 0x178
    (48, state::vertex_buffers as *const ()),     // 0x180
    (50, state::targets as *const ()),            // 0x190
    (51, clear_dsv as *const ()),                 // 0x198
    (52, clear_rtv as *const ()),                 // 0x1a0
    (53, clear_uav_uint as *const ()),            // 0x1a8
    (54, clear_uav_float as *const ()),           // 0x1b0
    (59, execute_indirect as *const ()),          // 0x1d8 indirect
    (60, copy_memory as *const ()),               // 0x1e0
    (68, state::depth_bounds as *const ()),       // 0x220 depth bounds
    (69, write32 as *const ()),                   // 0x228
    (70, write64 as *const ()),                   // 0x230
    (71, wait_value as *const ()),                // 0x238, 32 bits
    (72, wait_value64 as *const ()),              // 0x240, 64 bits
    (73, depth_force_z_order_x as *const ()),     // 0x248 pixel shader depth order
    (83, copy_texture_region_x as *const ()),     // 0x298
    (84, copy_resource_x as *const ()),           // 0x2a0
    (124, shading_rate as *const ()),             // 0x3e0 shading rate
    (127, state::dispatch_mesh as *const ()),     // 0x3f8 mesh dispatch
];

/// The rest of [`METHODS`], kept apart only to stay readable.
pub(crate) const MORE_METHODS: [(usize, *const ()); 9] = [
    (28, begin_query as *const ()),            // 0xe0 BeginQuery
    (29, end_query as *const ()),              // 0xe8 EndQuery
    (30, resolve_queries as *const ()),        // 0xf0
    (78, dispatch_x as *const ()),             // 0x270
    (98, state::dispatch_mesh_x as *const ()), // 0x310
    (99, driver_hint as *const ()),            // 0x318
    // Pipeline syncs at the top and bottom of the pipe, 0x408 and 0x410.
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, reset_x as *const ()), // 0x448
];

/// Newer titles' lists have two more methods in the console part of the
/// base list, after the clears (0x198/0x1a0 as before) and before
/// ExecuteIndirect, which moved from 0x1d8 to 0x1e8: every slot from 0x1d8
/// on is two later. First inferred from the title's call shapes, now as
/// the console's `ID3D12GraphicsCommandList8` has it
/// (the test `newer_list_slots_are_where_the_console_puts_them` names each one
/// we fill): ExecuteIndirect 0x1e8, bottom-of-pipe writes 0x238/0x240,
/// waits 0x248/0x250, depth bounds 0x230, `RSSetShadingRate` 0x3f0
/// (`RSSetShadingRateX` 0x400 is not written), syncs 0x418/0x420, ResetX
/// 0x458 (asserts on failure).
pub(crate) const fn newer_slot(slot: usize) -> usize {
    if slot >= 59 { slot + 2 } else { slot }
}

pub(crate) static NEWER_LIST_FUNCTIONS: Table<160> = Table(list_table(true));
/// Of lists whose calls are written down.
#[cfg(windows)]
pub(crate) static THIN_FUNCTIONS: Table<160> = Table(thin::table(false));
#[cfg(windows)]
pub(crate) static NEWER_THIN_FUNCTIONS: Table<160> = Table(thin::table(true));



/// Methods only newer titles' lists have. 0x490: the enhanced barrier
/// `Barrier(group count, groups)`, with 16-byte groups `(type, count,
/// barriers)` and 40-byte buffer barriers (title+0x95e0 builds them).
/// 0x470: `OMSetSampleMaskX(quad sample mask)`, from the title's state
/// flush. 0x4a0: `AllocateFromCommandAllocatorX`.
pub(crate) const NEWER_METHODS: [(usize, *const ()); 3] = [
    (142, sample_mask_x as *const ()),
    (146, barrier_groups as *const ()),
    (148, allocate_upload as *const ()),
];

pub(crate) const fn list_table(newer: bool) -> [*const (); 160] {
    let mut f = object::d3d12_object(object::missing_table::<LIST, 160>());
    let mut i = 0;
    while i < METHODS.len() + MORE_METHODS.len() {
        let (slot, method) = if i < METHODS.len() {
            METHODS[i]
        } else {
            MORE_METHODS[i - METHODS.len()]
        };
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    let mut i = 0;
    while newer && i < NEWER_METHODS.len() {
        f[NEWER_METHODS[i].0] = NEWER_METHODS[i].1;
        i += 1;
    }
    f
}

/// Every slot up to the limit exists and logs, for the methods newer
/// titles add.
pub(crate) static LIST_FUNCTIONS: Table<160> = Table(list_table(false));

const _: () = assert!(object::slots(&LIST_FUNCTIONS) >= object::console_slots::LIST);

const _: () = assert!(object::slots(&NEWER_LIST_FUNCTIONS) >= object::console_slots::LIST);

#[cfg(windows)]
const _: () = assert!(object::slots(&THIN_FUNCTIONS) >= object::console_slots::LIST);

#[cfg(windows)]
const _: () = assert!(object::slots(&NEWER_THIN_FUNCTIONS) >= object::console_slots::LIST);


/// Host lists that have run, reset and ready to record: the host side of
/// a list a queue held, or of a part of a list cut at a wait, is taken
/// from the title's list at its submission, and the title's list needs
/// another. Each was made new and thrown away after its run: a hundred a
/// frame in gameplay, each two command allocators and two lists, and for
/// four in ten a budget and an argument buffer (run 61: "104 host lists
/// made 21.2 ms" a frame, and the graphics kernel's time to free them).
#[cfg(windows)]
pub(crate) static IDLE: std::sync::Mutex<(Vec<Idle>, u64)> = std::sync::Mutex::new((Vec::new(), 0));

/// Idle lists destroyed by [`idle_trim`] since the start.
#[cfg(windows)]
pub(crate) static TRIMMED_LISTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Copies left out because both sides were one host texture
/// ([`copy_resource`], [`copy_texture_region`]), since the start.
#[cfg(windows)]
pub(crate) static SELF_COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// IUnknown 3, object 4, device child 1, allocator 2.
pub(crate) static ALLOCATOR_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ALLOCATOR, 24>());
    f[0] = allocator_query as *const ();
    f[2] = allocator_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = allocator_reset as *const (); // 0x40
    f[9] = object::ignore as *const (); // 0x48 allocation callback
    Table(f)
};

/// Every draw recorded since the start (the warm-up start watches it).
pub(crate) static DRAWS_EVER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static INDIRECT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static DISPATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The waits lists recorded since their last reset, by list.
pub(crate) static VALUE_WAITS: std::sync::Mutex<Vec<(usize, ValueWait)>> = std::sync::Mutex::new(Vec::new());
