use super::*;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapProperties {
    pub(super) kind: u32,
    pub(super) cpu_pages: u32,
    pub(super) pool: u32,
    pub(super) creation_nodes: u32,
    pub(super) visible_nodes: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapDesc {
    pub(super) size: u64,
    pub(super) properties: HeapProperties,
    pub(super) alignment: u64,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceDesc {
    pub(super) dimension: u32,
    pub(super) alignment: u64,
    pub(super) width: u64,
    pub(super) height: u32,
    pub(super) depth_or_array_size: u16,
    pub(super) mip_levels: u16,
    pub(super) format: u32,
    pub(super) sample_count: u32,
    pub(super) sample_quality: u32,
    pub(super) layout: u32,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllocationInfo {
    pub(super) size: u64,
    pub(super) alignment: u64,
}

/// The colour twin of a depth texture the title also writes as unordered
/// access. The console allows both on one texture; the host gives a depth
/// texture no unordered access, so shaders write a colour texture of the
/// same size and format family instead, and one is copied into the other
/// when a side is used after the other was written
/// (`HostList::twin_use`).
/// shortcut: whole textures are copied, not the mips and slices written.
/// A depth texture with a stencil plane gets a twin for each plane (
/// the title's tiled lighting writes each pixel's material class into
/// the depth plane and masks into the stencil plane, then draws each class
/// with the depth test "equal"): the stencil plane's is copied through a
/// buffer, the depth plane's is drawn into the plane by a pass of ours
/// (`HostList::pass_plane`). Unordered access views of a multisampled
/// texture stay null.
#[cfg(windows)]
pub(crate) struct Twin {
    /// The colour texture and the state it is in, as a host copy's.
    pub(crate) colour: std::sync::Arc<HostTexture>,
    /// Which side lacks what the other was written last, after the lists
    /// submitted so far: bit 0 the depth texture, bit 1 the twin.
    pub(crate) behind: std::sync::atomic::AtomicU32,
    /// For a depth texture with a stencil plane, `colour` is the twin of
    /// that plane (8 bits a texel) and this the buffer the two are copied
    /// through: no colour format shares a family with a depth-stencil
    /// format, but the host copies between a buffer and one plane.
    pub(crate) through: Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
    /// For a depth texture with a stencil plane: the twin of its depth
    /// plane, 16 bits a texel for the console's 16-bit depth-stencil
    /// formats and a 32-bit float otherwise. No host colour format holds
    /// the bits of a 24-bit depth plane, so the two are not copied: a pass
    /// draws the twin into the plane.
    pub(crate) plane: Option<std::sync::Arc<HostTexture>>,
    /// Immutable SRVs of the depth-plane twin, created on its first draw.
    pub(crate) plane_views: std::sync::Mutex<Option<windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap>>,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlacedFootprint {
    pub(crate) offset: u64,
    pub(super) format: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) depth: u32,
    pub(super) row_pitch: u32,
}

/// Rows written by one texture-to-buffer copy. The compact host copy has no
/// gaps between its slices. The guest advances by its full footprint height.
#[cfg(windows)]
#[derive(Clone, Copy)]
pub(crate) struct ReadbackRows {
    pub(crate) row: usize,
    pub(crate) rows: usize,
    pub(crate) depth: usize,
    pub(crate) pitch: usize,
    pub(crate) slice_pitch: usize,
}

/// The newer description: the plain one's fields, then a sampler feedback
/// mip region (width, height, depth). As a C structure the region follows
/// the flags at once, in the 4 bytes the plain description ends with as
/// padding: 64 bytes, as the host's `D3D12_RESOURCE_DESC1`, not the 72 of
/// a plain description with the region after it. An array of them is read
/// at that stride.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceDesc1 {
    pub(super) dimension: u32,
    pub(super) alignment: u64,
    pub(super) width: u64,
    pub(super) height: u32,
    pub(super) depth_or_array_size: u16,
    pub(super) mip_levels: u16,
    pub(super) format: u32,
    pub(super) sample_count: u32,
    pub(super) sample_quality: u32,
    pub(super) layout: u32,
    pub(super) flags: u32,
    pub(super) mip_region: [u32; 3],
}

/// Where one resource goes in [`allocation_info2`]'s placement.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllocationInfo1 {
    pub(super) offset: u64,
    pub(super) alignment: u64,
    pub(super) size: u64,
}

/// Zeroed host memory standing in for GPU memory.
pub(crate) struct Memory {
    pub(super) ptr: NonNull<u8>,
    pub(super) layout: Layout,
    /// Set when the memory came from the title's allocator, with these
    /// allocation attributes (it goes back there).
    pub(super) attributes: Option<u64>,
}

#[repr(C)]
pub(crate) struct Heap {
    pub(super) object: Object,
    pub(super) desc: HeapDesc,
    pub(super) memory: Memory,
}

#[repr(C)]
pub(crate) struct Resource {
    pub(super) object: Object,
    pub(super) desc: ResourceDesc,
    pub(super) heap: HeapProperties,
    pub(super) heap_flags: u32,
    pub(super) backing: Backing,
    /// Textures also live on the host GPU (decision 0007); buffers do not
    /// yet. With, for a depth texture the title also writes as unordered
    /// access, the colour texture shaders write instead ([`Twin`]).
    #[cfg(windows)]
    pub(super) host: Hosted,
}

/// A title texture's host copy and the state it is in. The title's barriers
/// name console states (looser than the host's), so we transition from this
/// one. Lists that use the texture hold it until they are reset: the title
/// may release a resource whose commands it recorded but not yet submitted
/// (console memory outlives the object; a host texture must outlive the
/// lists that name it).
#[cfg(windows)]
pub(crate) struct HostTexture {
    pub(crate) texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub(crate) state: std::sync::atomic::AtomicU32,
    /// Created with both the uint UAV and RGB9E5 SRV formats in its cast list.
    pub(super) rgb9e5_cast: bool,
    /// The bytes the host gives it.
    pub(super) bytes: u64,
    /// Whether its contents come from title memory ([`fills`]): counted in
    /// [`KINDS`] while it lives.
    pub(super) filled: bool,
    /// Made without memory of its own (`crate::tiles`): the tiles its
    /// levels have been given. Its `bytes` are 0: what it holds of the card
    /// is counted there.
    pub(crate) tiled: Option<crate::tiles::Tiled>,
    /// The title's level its level 0 is ([`held_only`]): larger levels have
    /// no place in it.
    pub(crate) base: u32,
    /// Tells host copies apart that one texture had one after the other.
    pub(crate) serial: u64,
    /// Made in place of one with fewer levels: the slots that show that one
    /// are made again once this one was filled whole.
    pub(crate) grown: std::sync::atomic::AtomicBool,
    /// What the last submitted upload put in it.
    pub(crate) holds: std::sync::Arc<Holds>,
    /// Who makes its first upload (`crate::texture::ahead`).
    pub(crate) ahead: std::sync::atomic::AtomicU8,
    /// The texture's flags (asked once: the runtime takes 100 ns to say, and
    /// every texture of every draw is asked about).
    pub(super) flags: u32,
    /// Backed by physical-page aliased Tier-2 heap tiles (`crate::alias_rt`):
    /// physical page footprint used to emit D3D12 aliasing barriers only on
    /// cross-resource write handoffs.
    pub(crate) aliased_rt: Option<crate::alias_rt::AliasFootprint>,
    /// Overflow tiles leased from `alias_rt`'s pool; dropped after `texture` so
    /// the tiles are returned only once the reserved resource is released.
    pub(super) _overflow_tiles: Option<crate::alias_rt::OverflowLease>,
}

/// A title texture's host side. The host copy is made when something first
/// uses the texture, not when the title creates it: the title
/// had created 3,871 textures (9.2 GB on the host) before its world's first
/// frame, of which a frame's lists name some hundreds (run 23), on a card
/// with 12 GB. A title texture is memory the title has either way; its host
/// copy is the card's.
#[cfg(windows)]
pub(crate) struct Hosted {
    /// The host copy (and twin) once made. Taken out again only by
    /// [`let_go_idle`] and when the title releases the resource.
    pub(super) made: std::sync::Mutex<Option<Made>>,
    /// The state and clear value the title created the texture with.
    pub(super) state: u32,
    pub(super) clear: Option<[u32; 5]>,
    /// When the host copy was last asked for (`crate::host::moment`),
    /// written under `made`'s lock.
    pub(super) used: std::sync::atomic::AtomicU64,
    /// Zero normally, or the reason the last host creation could not finish.
    pub(super) creation: std::sync::atomic::AtomicU8,
    /// Its host copy was let go as idle once.
    pub(super) gone: std::sync::atomic::AtomicBool,
    /// A texture of [`PLACED_TEXTURES`].
    pub(super) placed: std::sync::atomic::AtomicBool,
    /// The lowest level a view asked for since it had no host copy
    /// ([`want_level`]; `u32::MAX`: none said).
    pub(super) wanted: std::sync::atomic::AtomicU32,
    /// The next host copy takes the place of one with fewer levels.
    pub(super) grown: std::sync::atomic::AtomicBool,
    /// When [`slot_evict`] last let its host copy go with its slots
    /// (`crate::host::moment`; 0: not since it came back), and when a copy
    /// made after that came back: not taken so again for [`PROTECT_MS`].
    pub(super) slot_evicted: std::sync::atomic::AtomicU64,
    pub(super) slot_returned: std::sync::atomic::AtomicU64,
    /// Whether lazy depth-UAV twin creation was already attempted.
    pub(super) twin_tried: std::sync::atomic::AtomicBool,
    /// For want of the card's room its host copy is made from this level on
    /// ([`make_small`]; 0: none): the texture shows its small levels, not a
    /// stand-in or another texture, until [`grow_small`] lets it have the
    /// levels its views ask for.
    pub(super) small: std::sync::atomic::AtomicU32,
}

/// A title texture held alive by an owned reference ([`alias_of`]); the
/// reference is let go when this is dropped. Fork PR #1336 (CwWwWwW,
/// f8fab6fb), as carried in CuteBooty/victory-8gb.
#[cfg(windows)]
pub(crate) struct Held(pub(crate) This);

#[cfg(windows)]
impl Held {
    /// The texture the handle keeps alive.
    pub(crate) fn get(&self) -> This {
        self.0
    }
}

/// The allocation is still eligible after the renderer's memory cooldown.
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct TextureDeferred;

/// How near its budget the card's memory in use may come before
/// `VICTORY_ROOM_REAL` says there is no room ([`room`]).
#[cfg(any(windows, test))]
pub(crate) const REAL_MARGIN: u64 = 256 << 20;

/// Since the start: askings of [`room`] that found room by the free space in
/// texture blocks alone, with the card's memory in use at its budget.
#[cfg(windows)]
pub(crate) static ROOM_REAL: [std::sync::atomic::AtomicU64; 1] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 1];

/// What a [`slot_evict`] pass asks for: the bytes to let go, how long and
/// for how many frames a copy must have been unused, the frame of the pass
/// and the frame `evict_idle_ms` before it, how long a texture that came
/// back is not taken again, and the flush asked for (0: none).
#[cfg(windows)]
#[derive(Clone, Copy)]
pub(crate) struct SlotJob {
    pub(super) need: u64,
    pub(super) evict_idle_ms: u64,
    pub(super) frames: u64,
    pub(super) frame: u64,
    pub(super) cutoff: u64,
    pub(super) protect_ms: u64,
    pub(super) flush: u8,
}

/// What [`slot_look`] found: the idle copies (address, last use, bytes) and
/// the host texture of each (raw pointer to address).
#[cfg(windows)]
#[derive(Default)]
pub(crate) struct SlotLook {
    pub(super) copies: Vec<(usize, u64, u64)>,
    pub(super) raws: std::collections::HashMap<usize, usize>,
}

/// A texture [`slot_choose`] picked: its address, its host texture (raw
/// pointer) and its slots (heap, index, picked by index).
#[cfg(windows)]
pub(crate) struct SlotVictim {
    pub(super) at: usize,
    pub(super) raw: usize,
    pub(super) slots: Vec<crate::descriptor::EvictionSlot>,
}

#[cfg(windows)]
pub(crate) struct TextureMade {
    pub(super) texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub(super) aliased_rt: Option<(crate::alias_rt::AliasFootprint, crate::alias_rt::OverflowLease)>,
    pub(super) rgb9e5_cast: bool,
}

/// A host copy made without memory of its own (`crate::tiles`), as a
/// submission-time step of a list holds it.
#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct OnDemand(pub(crate) std::sync::Arc<HostTexture>);

// SAFETY: the host texture is named only in queue calls, which any thread
// may make; what it has been given is behind a lock of its own.
#[cfg(windows)]
unsafe impl Send for OnDemand {}

/// Keep the records of live registrations. Issued handles stay retired so a
/// late unregister cannot remove a newer pool at the same address.
pub(crate) struct PagePools {
    pub(super) last_handle: usize,
    pub(super) live: BTreeMap<usize, (u64, u32)>,
}


/// A resource's memory: its own, or a range of a heap it holds a reference
/// to.
pub(crate) enum Backing {
    Committed(Memory),
    Placed {
        heap: This,
        offset: u64,
    },
    /// Memory the title mapped itself, at this address.
    Address(*mut u8),
}

/// Why a slot that has never had a host texture was refused or admitted just
/// over the room line. The order is the order of the checks in
/// [`room_for_first_upload`], so a log can say which bound held it back.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum FirstUpload {
    Allow,
    ExplicitBudget,
    NoMemory,
    AllowanceOff,
    /// The bytes in host copies of title textures, plus this upload, reached
    /// the 72% line with the first-upload allowance (never past 80%).
    FilledCeiling,
    /// The title's whole card use, including render targets and buffer
    /// copies, plus this upload, reached the card's budget.
    WholeCard,
}


pub type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;

pub type FreeRoutine = extern "system" fn(*mut c_void, u64);

/// Maps the physical pages behind one range of title memory at another,
/// `(to, from, len)` (`from` 0 unmaps); false on failure.
pub type PageMapper = fn(u64, u64, u64) -> bool;

/// As a [`PageMapper`], many at once: `(to, from, len)` each, in order.
pub type ManyPageMapper = fn(&[(u64, u64, u64)]) -> bool;

/// What a host copy was filled with last: the first level of it and the
/// hash of the title memory it was read from.
#[cfg(windows)]
pub(crate) type Holds = std::sync::Mutex<Option<(u32, crate::texture::Digest)>>;

/// What a title texture has on the host: its host copy and, for a depth
/// texture shaders also write, the colour twin.
#[cfg(windows)]
pub(crate) type Made = (std::sync::Arc<HostTexture>, Option<std::sync::Arc<Twin>>);

#[cfg(windows)]
pub(crate) type TextureAllocation = windows::core::Result<Option<TextureMade>>;


/// The interfaces every device child also answers for.
pub(crate) const PAGEABLE_IIDS: [Iid; 3] = [
    guid(
        0x63ee58fb,
        0x1268,
        0x4835,
        [0x86, 0xda, 0xf0, 0x08, 0xce, 0x62, 0xf0, 0xd6],
    ),
    guid(
        0x905db94b,
        0xa00c,
        0x4140,
        [0x9d, 0xf5, 0x2b, 0x64, 0xca, 0x9e, 0xa3, 0x57],
    ),
    guid(
        0xc4fec28f,
        0x7966,
        0x4e95,
        [0x9f, 0x94, 0xf4, 0x31, 0xcb, 0x56, 0xc3, 0xb8],
    ),
];

pub(crate) const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x6b3b2502,
        0x6e51,
        0x45b3,
        [0x90, 0xee, 0x98, 0x84, 0x26, 0x5e, 0x8d, 0xf3],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

pub(crate) const RESOURCE_IIDS: [Iid; 4] = [
    guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

pub(crate) const KIB_64: u64 = 64 << 10;

pub(crate) const MIB_4: u64 = 4 << 20;

const _: () = assert!(size_of::<HeapProperties>() == 20);

const _: () = assert!(size_of::<HeapDesc>() == 48);

// normal_placed (descriptor.rs) clears the padding words on either side of these spans.
const _: () = assert!(std::mem::offset_of!(ResourceDesc, alignment) == 8);

const _: () = assert!(std::mem::offset_of!(ResourceDesc, flags) == 48);

const _: () = assert!(size_of::<ResourceDesc>() == 56);

pub(crate) const BUFFER: u32 = 1;

pub(crate) const TEXTURE_3D: u32 = 4;

/// sRGB formats and their linear twins.
pub(crate) const SRGB: [(u32, u32); 3] = [(29, 28), (91, 87), (93, 88)];

/// Depth formats with their typeless family: depth textures that shaders
/// read are made typeless on the host, which only allows views of
/// typeless depth resources.
pub(crate) const DEPTH_FORMATS: [(u32, u32); 4] = [(20, 19), (40, 39), (45, 44), (55, 53)];

const _: () = assert!(size_of::<PlacedFootprint>() == 32);

pub(crate) const NO_FOOTPRINT: PlacedFootprint = PlacedFootprint {
    offset: u64::MAX,
    format: 0,
    width: 0,
    height: 0,
    depth: 0,
    row_pitch: 0,
};

const _: () = assert!(size_of::<ResourceDesc1>() == 64);

const _: () = assert!(std::mem::offset_of!(ResourceDesc1, flags) == 48);

const _: () = assert!(std::mem::offset_of!(ResourceDesc1, mip_region) == 52);

#[cfg(windows)]
pub(crate) const CREATION_PRESSURED: u8 = 1;

#[cfg(windows)]
pub(crate) const CREATION_REFUSED: u8 = 2;

#[cfg(windows)]
pub(crate) const FLUSH_SOFT: u8 = 1;

#[cfg(windows)]
pub(crate) const FLUSH_HARD: u8 = 2;

/// Idle time of a copy that may go past the soft budget.
pub(crate) const SOFT_IDLE_MS: u64 = 5_000;

/// A texture back within this time was a bad victim; one that came back
/// is not a victim again for [`PROTECT_MS`].
#[cfg(windows)]
pub(crate) const FAST_BACK_MS: u64 = 2_000;

#[cfg(windows)]
pub(crate) const PROTECT_MS: u64 = 60_000;

/// Called by the sweep with the table of textures let go; holds it itself.
/// Whether a render-target / UAV host copy qualifies for dead-RT reclamation:
/// either its title memory is unmapped and idle (`UNMAPPED_IDLE_MS`), or a newer
/// target was created at the same title address ([`superseded`]) and this older
/// copy has been idle (`SUPERSEDED_IDLE_MS`).
#[cfg(windows)]
pub(crate) const SUPERSEDED_IDLE_MS: u64 = 10_000;

#[cfg(windows)]
pub(crate) const UNMAPPED_IDLE_MS: u64 = 30_000;

#[cfg(windows)]
pub(crate) const RT_IDLE_FRAMES: u64 = 60;

/// The table's entries looked at under one hold of its lock, aside.
#[cfg(windows)]
pub(crate) const SLOT_LOOK_PART: usize = 4096;

/// How long a copy of a streamed-out texture must have been unused (ms):
/// twice as long as the pass over textures picked by index waits before it
/// gives up a streamed-out slot (`VICTORY_TEXTURE_AWAY_MS`, 3,000), so that a
/// texture the title moves in its streaming memory (unmapped, then mapped
/// again soon) keeps its copy. At 3,000 the copies of streamed-out textures
/// fell from 2.0 to 0.3 GB on average, but 17,190 copies (3.7 GB) were made
/// and uploaded again against 9,226 (1.3 GB) without it (runs f-s1, f-h1).
#[cfg(windows)]
pub(crate) const STREAMED_OUT_IDLE_MS: u64 = 6_000;

const _: () = assert!(object::slots(&HEAP_FUNCTIONS) >= object::console_slots::HEAP);

const _: () = assert!(object::slots(&RESOURCE_FUNCTIONS) >= object::console_slots::RESOURCE);


/// Depth textures the title also asks unordered access for (the console
/// allows both; the host copy loses the unordered access): how many were
/// made, and how often such a texture was bound as the depth target,
/// cleared as depth, and asked for an unordered access view the host could
/// not give. Measured to decide what such textures need (a colour twin, or
/// to be colour textures altogether).
pub(crate) static DEPTH_UNORDERED: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Colour twins alive, depth textures with unordered access left without
/// one, and the copies recorded into depth textures and into twins since
/// the last frame-rate line.
#[cfg(windows)]
pub(crate) static TWINS: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Depth planes drawn from their twins by the pass since the last
/// frame-rate line; and since the start, how often a depth plane's twin
/// lacked what was written to the plane (not given to it), and how often a
/// depth plane was used in the list that had written its twin, before the
/// pass (which runs when the list closes).
#[cfg(windows)]
pub(crate) static PLANES: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Views made in another format than their typed host texture's, since the
/// start ([`note_cast`]).
pub(crate) static CAST_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) static ALLOCATOR: std::sync::OnceLock<(AllocRoutine, FreeRoutine)> = std::sync::OnceLock::new();

pub(crate) static PAGE_MAPPER: std::sync::OnceLock<PageMapper> = std::sync::OnceLock::new();

pub(crate) static MANY_PAGE_MAPPER: std::sync::OnceLock<ManyPageMapper> = std::sync::OnceLock::new();

/// [`HostTexture::serial`] of the last one made.
#[cfg(windows)]
pub(crate) static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Host copies replaced by ones with more levels, for as long as a thread
/// that asked for one may still be about to record its use
/// ([`host_resource`]): when, and the copy.
#[cfg(windows)]
pub(crate) static REPLACED: std::sync::Mutex<Vec<(u64, Made)>> = std::sync::Mutex::new(Vec::new());

/// Since the start: host copies made with a first level other than the
/// title's, and their bytes; host copies replaced by one with more levels;
/// bytes of title memory such copies' textures take whole.
#[cfg(windows)]
pub(crate) static HELD: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Textures made small for want of room ([`make_small`]), oldest first, for
/// [`grow_small`].
#[cfg(windows)]
pub(crate) static SMALL: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// Since the start: textures made small for want of room; those grown to
/// their levels again; those gone before they grew.
#[cfg(windows)]
pub(crate) static SMALL_COUNTS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Since the start: textures without a smaller level, small whole, made whole
/// for want of room ([`make_small`]).
#[cfg(windows)]
pub(crate) static SMALL_COUNTS_WHOLE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Since the start, why a texture waiting for room was not made small: the
/// switch off; not a texture the title fills; not placed; an alias; it has a
/// host copy; refused; no smaller level the host can begin at; then, counted
/// by the pass (`draw.rs`): the pass's count reached, the card past 97 % with
/// the blocks' free part, the slot's view neither a shader view of a texture
/// nor a view of a texture placed in the title's heap.
#[cfg(windows)]
pub(crate) static SMALL_WHY: [std::sync::atomic::AtomicU64; 10] = [const { std::sync::atomic::AtomicU64::new(0) }; 10];

/// Of the slots counted as with no texture view in [`SMALL_WHY`]: no view
/// read; a view of a buffer; an unordered access view; another view.
#[cfg(windows)]
pub(crate) static SMALL_NO_VIEW: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Counts for the memory line: host copies of textures the title fills
/// alive and their bytes; such copies let go as idle since the start and
/// their bytes; made again after that and their bytes; and host copies made
/// since the start.
#[cfg(windows)]
pub(crate) static KINDS: [std::sync::atomic::AtomicU64; 7] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// Title textures the host renders to or writes ([`fills`] false), since the
/// start: made, and released by the title. For the memory line: if the title
/// goes on making them and releases few, the host copies the sweep never lets
/// go are ones the title still holds (#791).
#[cfg(windows)]
pub(crate) static TARGET_TEXTURES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Every title texture alive (not buffers), by address: for the sweep and
/// the memory line. A texture leaves the table before it is freed.
#[cfg(windows)]
pub(crate) static TEXTURES: std::sync::Mutex<std::collections::BTreeSet<usize>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The title textures the host renders to or writes (targets, depth,
/// unordered access), by the address of their memory: what a view the
/// title places in that memory in another format shows ([`alias_of`]). A
/// texture leaves the table before it is freed.
#[cfg(windows)]
pub(crate) static TARGETS_AT: std::sync::Mutex<std::collections::BTreeMap<u64, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Counters for the first-upload decisions since the last frame-rate line.
#[cfg(windows)]
pub(crate) static FIRST_UPLOAD_REASONS: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// What the player asked for with a key, done by the next look of
/// [`let_go_idle`]: [`FLUSH_SOFT`] (F8) lets idle texture copies go now, to
/// make room; [`FLUSH_HARD`] (F7) takes those idle for less too, also ones
/// that just came back, and gives back what else the host only keeps:
/// texture staging buffers, spare scratch chunks, and the process's working
/// set (its pages come back as they are touched). A long hitch.
#[cfg(windows)]
pub(crate) static FLUSH_ASKED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Sweeps that went past the soft budget ([`soft_budget`]), since the start.
pub(crate) static SOFT_SWEEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts of [`slot_evict`]: textures let go though slots showed them,
/// their bytes, slots put back to waiting, textures made again since, of
/// them those back within [`FAST_BACK_MS`] (bad victims), the summed
/// tenths of a second they were away, and attempts given up because a draw
/// used the texture meanwhile.
#[cfg(windows)]
pub(crate) static SLOT_EVICT: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// [`slot_evict`] as of its last pass that looked at textures: whether it
/// is evicting (between its two lines, on the way down); of the
/// idle-looking textures (the last, their count), those it kept because a
/// draw's table showed one of their slots within the idle time, and those
/// it may not take because a slot shaders pick by index (or a dynamic one,
/// or one no table showed lately) shows them.
#[cfg(windows)]
pub(crate) static SLOT_STATE: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the start, of slot eviction aside: looks, their microseconds, the
/// longest look's; textures let go at the next sweep, those kept at their
/// second look, and the longest carrying out (microseconds).
#[cfg(windows)]
pub(crate) static SLOT_ASIDE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// A look aside is running (one at a time).
#[cfg(windows)]
pub(crate) static SLOT_LOOKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The choice of the last look aside, waiting for the next sweep.
#[cfg(windows)]
pub(crate) static SLOT_READY: std::sync::Mutex<Option<(SlotJob, Vec<SlotVictim>)>> = std::sync::Mutex::new(None);

#[cfg(windows)]
pub(crate) static SLOT_HAS_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Since the start: looks of [`let_go_idle`], their microseconds, and the
/// longest one's.
#[cfg(windows)]
pub(crate) static SWEPT_US: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Host copies the sweep let go because the PC's memory was tight, and their
/// bytes, since the start.
#[cfg(windows)]
pub(crate) static HOST_PRESSURE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the start: host copies of placed textures the title streamed out
/// that [`let_go_idle`] let go first, and their bytes.
#[cfg(windows)]
pub(crate) static STREAMED_OUT: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the start, of the sweeps that had a limit (the card over its
/// line, [`crate::host::vram_keep_below`]): how many, the bytes they were to
/// let go, the bytes they let go, and the copies old enough they looked at.
#[cfg(windows)]
pub(crate) static SWEEP_LIMITED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Host textures alive (the title's and the twins) and the bytes the host
/// gives them, for the memory line.
#[cfg(windows)]
pub(crate) static HOST_TEXTURES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

pub(crate) static PAGE_POOLS: std::sync::Mutex<PagePools> = std::sync::Mutex::new(PagePools {
    last_handle: 0,
    live: BTreeMap::new(),
});

/// Textures the title placed in its own memory and views without a
/// resource object (device 0x230, the title's streamed and
/// interface textures), by address and description: a resource at that
/// address, made the first time a draw reads one.
/// The resource is kept for the run (views and lists name its address);
/// its host texture is let go when nothing names it any more
/// ([`let_go_idle`]) and made again on the next use.
#[cfg(windows)]
pub(crate) static PLACED_TEXTURES: std::sync::Mutex<std::collections::BTreeMap<(u64, [u32; 14]), usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The placed textures asked for with filler words set, as asked
/// (address and description): for [`PLACED_TWINS`]. Diagnostics builds
/// only: nothing outside `copystat` (itself diagnostics-only) consumes
/// [`placed_filler_twins`], so a build without that feature carries
/// neither this set nor its own mutex, nor the per-call tracking in
/// [`texture_at`] that would otherwise take it on every placed-texture
/// lookup, hit or not.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) static PLACED_RAW: std::sync::Mutex<std::collections::BTreeSet<(u64, [u32; 14])>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Placed textures asked for a second time with other filler words in
/// their description: each was a second resource and host copy before the
/// filler was left out of the key ([`texture_at`]). Diagnostics builds
/// only; see [`PLACED_RAW`].
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) static PLACED_TWINS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Copies into views placed over a texture the host copied into
/// ([`placed_twins`]) left out because the view's host copy does not hold
/// the level (it begins at a later one) or is laid out otherwise: since
/// the start.
pub(crate) static TWIN_COPIES_LEFT_OUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// IUnknown 3, object 4, device child 1, heap 1.
pub(crate) static HEAP_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<HEAP, 24>());
    f[0] = heap_query as *const ();
    f[2] = heap_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = heap_desc as *const (); // 0x40
    Table(f)
};

/// IUnknown 3, object 4, device child 1, resource 10 (7 as on PC, then 3
/// console ones).
pub(crate) static RESOURCE_FUNCTIONS: Table<32> = {
    let mut f = object::d3d12_object(object::missing_table::<RESOURCE, 32>());
    f[0] = resource_query as *const ();
    f[2] = resource_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = map as *const (); // 0x40
    f[9] = unmap as *const (); // 0x48
    f[10] = resource_desc as *const (); // 0x50
    f[11] = gpu_address as *const (); // 0x58
    f[14] = heap_properties as *const (); // 0x70
    Table(f)
};
