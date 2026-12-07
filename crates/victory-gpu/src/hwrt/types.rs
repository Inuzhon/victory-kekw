use super::*;

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBuildInputs {
    /// 0 = TOP_LEVEL, 1 = BOTTOM_LEVEL.
    pub kind: u32,
    pub flags: u32,
    pub num_descs: u32,
    /// 0 = ARRAY, 1 = ARRAY_OF_POINTERS.
    pub descs_layout: u32,
    /// `InstanceDescs` (GPU VA) for TLAS, or `pGeometryDescs` / `ppGeometryDescs` for BLAS.
    pub descs: u64,
}

/// `D3D12_RAYTRACING_GEOMETRY_DESC` (56 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxGeometryDesc {
    /// 0 = TRIANGLES, 1 = PROCEDURAL_PRIMITIVE_AABBS.
    pub kind: u32,
    pub flags: u32,
    /// Triangles or AABBs payload (48 bytes).
    pub data: [u64; 6],
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBuildDesc {
    pub dest_va: u64,
    pub inputs: XboxBuildInputs,
    pub source_va: u64,
    pub scratch_va: u64,
}

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxPostbuildDesc {
    pub dest_buffer: u64,
    pub info_type: u32,
    pub _pad: u32,
}

/// `D3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2` (80 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBatchedBuildDesc2 {
    pub desc: XboxBuildDesc,
    pub num_postbuild_info_descs: u32,
    pub _pad: u32,
    pub postbuild_info_descs: *const XboxPostbuildDesc,
    pub stream_desc: [u64; 2],
}

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XboxPrebuildInfo {
    pub result_data_max_size: u64,
    pub scratch_data_size: u64,
    pub update_scratch_data_size: u64,
}

#[derive(Clone)]
pub struct OwnedBuild {
    pub dest_va: u64,
    pub source_va: u64,
    pub is_tlas: bool,
    pub is_rehydrate: bool,
    pub flags: u32,
    pub num_descs: u32,
    pub instance_descs_va: u64,
    pub geometries: Vec<OwnedGeometry>,
    pub postbuild: Vec<(u64, u32)>,
}

/// Pieces of card memory for the structure builds' scratch, instances and
/// sanitised copies, by size (powers of two from [`LEASE_MIN`]). A piece
/// taken is the taker's alone until it is given back, which happens when the
/// list that used it is reset after its last execution ([`HostList::hold`]):
/// two lists, or two executions in flight, never share one. Before, one
/// scratch buffer and one instance buffer served every list. (Idea from
/// akimfomin/VIctory-NVIDIA-Lab issue #8 (TuxBox #455).)
pub struct LeasePool<T> {
    pub(super) free: Vec<(u64, T)>,
    pub(super) free_bytes: u64,
}

/// A piece of [`LeasePool`] that a list holds until it is reset.
pub struct Lease {
    pub(super) buffer: Option<ID3D12Resource>,
    pub(super) bucket: u64,
}

/// The BLAS buffers a TLAS may name (those of the remap table it was built
/// from): kept with it until it is built again or let go, then retired, so
/// that a BLAS built anew elsewhere or evicted is never freed under a TLAS
/// still used. (Idea from akimfomin/VIctory-NVIDIA-Lab issue #8 (TuxBox
/// #455).)
#[derive(Default)]
pub struct BlasRefs {
    #[allow(dead_code)]
    pub(super) held: Vec<ID3D12Resource>,
    /// Their memory ([`BlasMemory`]): counted pinned while a TLAS or a
    /// table in flight holds it.
    #[allow(dead_code)]
    pub(super) memory: Vec<Arc<BlasMemory>>,
    /// The console BLAS of each slot of the table (0: empty): what the
    /// card's marks of use ([`Feedback`]) name.
    pub(super) slots: Vec<u64>,
}

/// BLAS memory since the start: made, and let go after the last fence that
/// could see it (all, and of those evicted).
#[derive(Default)]
pub struct Ledger {
    pub(super) alive: AtomicU64,
    pub(super) freed: AtomicU64,
    pub(super) freed_evicted: AtomicU64,
}

/// The bytes of one BLAS, from its making until no holder is left: the
/// lookup table ([`HostAs`], retired past the fences at its drop) and every
/// TLAS or table in flight that may name it ([`BlasRefs`], retired likewise).
/// Counted freed at its drop, never before.
pub struct BlasMemory {
    pub(super) bytes: u64,
    pub(super) evicted: std::sync::atomic::AtomicBool,
    pub(super) ledger: &'static Ledger,
}

/// A BLAS of the lookup table as the eviction sees it: its console keys
/// (copies share one structure) and bytes.
pub struct LiveBlas {
    pub(super) keys: Vec<u64>,
    pub(super) bytes: u64,
}

/// When each BLAS was last named or asked for, the title's last request for
/// each (what it is built again from), and those evicted.
pub struct BlasLru {
    pub(super) keep: u64,
    pub(super) last: HashMap<u64, u64>,
    pub(super) recipes: HashMap<u64, OwnedBuild>,
    pub(super) evicted: HashMap<u64, OwnedBuild>,
    /// TLAS builds whose marks have not come back: stamp, frame.
    pub(super) in_flight: std::collections::BTreeMap<u32, u64>,
    pub(super) stamp: u32,
    /// Evicted BLASes an instance named: to build again.
    pub(super) wanted: Vec<u64>,
    /// Queued to be built again; counted when given.
    pub(super) rebuilding: std::collections::HashSet<u64>,
}

/// The card's marks of the BLASes a TLAS's instances named
/// ([`REMAP_HLSL`]'s `g_used`, a `u32` per table slot equal to `stamp`
/// where found), copied into `readback`. Held by the list
/// ([`HostList::hold`]): read when it is reset after its last execution.
pub struct Feedback {
    pub(super) stamp: u32,
    pub(super) cap: u32,
    pub(super) readback: Option<ID3D12Resource>,
    pub(super) bucket: u64,
    /// The table the list was given at submission ([`BlasRefs::slots`]).
    pub(super) table: Arc<Mutex<Option<Arc<BlasRefs>>>>,
}

/// The sanitised copies of one BLAS batch: pieces of [`LeasePool`] filled in
/// turn, 16-byte aligned.
#[derive(Default)]
pub struct Work {
    /// The piece being filled: its buffer, GPU address and size.
    pub(super) piece: Option<(ID3D12Resource, u64, u64)>,
    pub(super) used: u64,
    /// The pieces written since the last flush: made readable by the builds
    /// (`NON_PIXEL_SHADER_RESOURCE`) before them, unordered access again
    /// after.
    pub(super) touched: Vec<ID3D12Resource>,
}

#[derive(Clone, Copy, Debug)]
pub struct Caps {
    pub(super) builds: u32,
    pub(super) bytes: u64,
    pub(super) refits: u32,
}

/// What the current frame has given so far.
#[derive(Debug)]
pub struct Budget {
    pub(super) caps: Caps,
    pub(super) frame: u64,
    pub(super) builds: u32,
    pub(super) bytes: u64,
    pub(super) refits: u32,
    pub(super) deferred: u32,
}

pub struct Waiting<T> {
    pub(super) item: T,
    pub(super) job: BlasJob,
    pub(super) bytes: u64,
}

/// Requests waiting for a later frame, by destination, in order of first
/// request.
pub struct Backlog<T> {
    pub(super) order: std::collections::VecDeque<u64>,
    pub(super) items: HashMap<u64, Waiting<T>>,
}

/// The waiting requests and the frame's budget.
pub struct BlasQueue {
    pub(super) budget: Budget,
    pub(super) waiting: Backlog<OwnedBuild>,
}

pub struct PreparedBlas<'a> {
    pub(super) dest_va: u64,
    pub(super) source_va: u64,
    pub(super) was_update_req: bool,
    pub(super) flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    pub(super) geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    /// The title's index buffer of each geometry ([`GeomKey`]).
    pub(super) topology: Vec<u64>,
    pub(super) patches: Vec<(usize, u8)>,
    pub(super) postbuild: &'a [(u64, u32)],
}

pub struct ReadyBlas<'a> {
    pub(super) was_update_req: bool,
    pub(super) is_refit: bool,
    pub(super) flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    pub(super) geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    pub(super) dest_as: Arc<HostAs>,
    pub(super) src_as: Option<Arc<HostAs>>,
    pub(super) source_gpu_va: u64,
    pub(super) scratch_off: u64,
    pub(super) postbuild: &'a [(u64, u32)],
}

pub struct HostAs {
    pub(super) kind: AsKind,
    pub(super) buffer: ID3D12Resource,
    pub(super) gpu_va: u64,
    pub(super) size: u64,
    pub(super) allow_update: bool,
    pub(super) base_flags: i32,
    pub(super) update_scratch: u64,
    pub(super) geom_keys: Vec<GeomKey>,
    pub(super) num_descs: u32,
    /// A TLAS: the BLASes its last build may name ([`BlasRefs`]).
    pub(super) refs: Mutex<Option<Arc<BlasRefs>>>,
    /// A BLAS: its bytes in the budget's ledger ([`BlasMemory`]).
    pub(super) memory: Option<Arc<BlasMemory>>,
}

pub struct ScratchPool {
    pub(super) postbuild: ID3D12Resource,
    pub(super) stats: ID3D12Resource,
    pub(super) stats_rb: Option<(ID3D12Resource, *const u32)>,
}

/// CPU-cached linear-probing BLAS remap hash table (`console_va -> host_va`).
/// Rebuilt in cached RAM only when `as_map_version` changes, then copied
/// sequentially (write-only) into each TLAS upload buffer with zero WC reads.
#[derive(Default)]
pub struct CachedBlasTable {
    pub(super) version: u64,
    pub(super) cap: u32,
    pub(super) entries: Vec<[u64; 2]>,
    /// The buffers of the BLASes in `entries`.
    pub(super) refs: Option<Arc<BlasRefs>>,
}

pub struct DecodedIb {
    pub(super) buffer: ID3D12Resource,
    pub(super) gpu_va: u64,
    pub(super) icount: u32,
}

pub struct HwRtManager {
    pub(super) device: ID3D12Device,
    pub(super) device5: ID3D12Device5,
    pub(super) remap_root: ID3D12RootSignature,
    pub(super) remap_pso: ID3D12PipelineState,
    /// `SANITIZE_HLSL`: its root signature, `clamp_ib`, `copy_vb`.
    pub(super) sanitize_root: ID3D12RootSignature,
    pub(super) clamp_ib_pso: ID3D12PipelineState,
    pub(super) copy_vb_pso: ID3D12PipelineState,
    /// Three NaN vertices (at 0) and a NaN box (at 64): what a geometry that
    /// cannot be given is built from, inactive, in its place.
    pub(super) inactive: ID3D12Resource,
    pub(super) leases: Mutex<LeasePool<ID3D12Resource>>,
    pub(super) empty_tlas: Arc<HostAs>,
    pub(super) as_map: RwLock<HashMap<u64, Arc<HostAs>>>,
    /// Monotonically incremented whenever a BLAS `console_va -> host_va`
    /// mapping is inserted, replaced with a new GPU VA, copied, or evicted.
    pub(super) as_map_version: AtomicU64,
    pub(super) blas_table: Mutex<CachedBlasTable>,
    /// Cache of decoded title meshlet index buffers (`(ib_va, icount, vcount, flip)` -> UPLOAD buffer).
    /// Skinned dynamic BLAS updates reuse the same immutable meshlet IB every frame.
    pub(super) decoded_ibs: RwLock<HashMap<(u64, u32, u32, bool), Arc<DecodedIb>>>,
    /// Cache of scanned `max_idx` for standard (non-meshlet) index buffers so
    /// per-frame dynamic BLAS updates skip `VirtualQuery` + linear CPU scans.
    /// Only a hint for widening `VertexCount`: every build's indices are
    /// clamped on the card against the count given (`clamp_ib`).
    pub(super) validated_ibs: RwLock<HashMap<(u64, u32, i32), u32>>,
    pub(super) pool: Mutex<ScratchPool>,
    /// BLAS requests past the frame's budget (#3706). Lock order:
    /// `blas_table`, this, `as_map`.
    pub(super) queue: Mutex<BlasQueue>,
    /// The BLAS budget's LRU (#3706). Lock order: `blas_table`, `queue`,
    /// this, `as_map`.
    pub(super) lru: Mutex<BlasLru>,
    /// Readback buffers for the TLASes' marks ([`Feedback`]).
    pub(super) readbacks: Mutex<LeasePool<ID3D12Resource>>,
    /// The BLAS budget in bytes and the frame it was looked at.
    pub(super) blas_budget: Mutex<(u64, u64)>,
}


#[derive(Clone)]
pub enum OwnedGeometry {
    Triangles {
        flags: u32,
        transform3x4: u64,
        index_format: u32,
        vertex_format: u32,
        index_count: u32,
        vertex_count: u32,
        index_buffer: u64,
        vertex_buffer: u64,
        vertex_stride: u64,
    },
    Aabbs {
        flags: u32,
        count: u64,
        start_address: u64,
        stride: u64,
    },
}

pub enum HwRtOp {
    Build(Vec<OwnedBuild>),
    Copy { dest: u64, src: u64, mode: u32 },
}

/// What a BLAS request costs: builds and rehydrates share one budget.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlasJob {
    Build,
    Rehydrate,
    Refit,
}

/// What [`REMAP_HLSL`] finds for console BLAS `key` in `entries`.
#[cfg(test)]
#[derive(PartialEq, Eq, Debug)]
pub enum Remap {
    Host(u64),
    NotReady,
    Missing,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AsKind {
    Blas,
    Tlas,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum GeomKey {
    Triangles {
        flags: i32,
        has_transform: bool,
        index_format: i32,
        vertex_format: i32,
        index_count: u32,
        vertex_count: u32,
        /// The title's index buffer (0 without one): the topology must be
        /// the same under a DXR 1.1 `PERFORM_UPDATE` refit. The host's copy
        /// moves at every build (`clamp_ib`), the title's buffer does not.
        index_buffer: u64,
    },
    Aabbs {
        flags: i32,
        count: u64,
    },
}

/// How a postbuild-info request of the title is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostbuildAnswer {
    /// Written as a constant (`WriteBufferImmediate`, two dwords): a size.
    Size(u64),
    /// Emitted by the host and copied: this type, this many bytes.
    Host(D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_TYPE, u64),
    Skip,
}


const _: () = assert!(size_of::<XboxBuildInputs>() == 0x18);

const _: () = assert!(size_of::<XboxGeometryDesc>() == 0x38);

const _: () = assert!(size_of::<XboxBuildDesc>() == 0x30);

const _: () = assert!(size_of::<XboxPostbuildDesc>() == 0x10);

const _: () = assert!(size_of::<XboxBatchedBuildDesc2>() == 0x50);

const _: () = assert!(size_of::<XboxPrebuildInfo>() == 0x18);

/// The title builder's own geometry formats (worked out from
/// `XboxBvhBuilder.dll::LoadTriangles`):
/// - `IndexFormat == 53` (`DXGI_FORMAT_R16_TYPELESS`): meshlet-compressed index buffer.
/// - `VertexFormat == 16` (`DXGI_FORMAT_R32G32_FLOAT`): 24-24-16 quantized 3D
///   positions (8 bytes/vertex) with a 32-byte `(bias.xyz, swizzle, scale.xyz)`
///   header at `VertexBuffer.StartAddress - 0x20`.
pub const TITLE_MESHLET_IFMT: u32 = 53;

pub const TITLE_QUANT24_VFMT: u32 = 16;

/// The bits of 1e10 as an `f32`: a position component whose magnitude's bits
/// are above these is farther than 1e10, infinite or NaN (`copy_vb` compares
/// the same bits).
pub const FAR_BITS: u32 = 0x5015_02F9;

/// A quiet NaN: a vertex DXR is given with it makes its triangle inactive.
pub const NAN_BITS: u32 = 0x7FC0_0000;

/// The copies made on the card before a BLAS build: `clamp_ib` (title
/// indices, 16 or 32 bits, to 32-bit ones in range) and `copy_vb` (float
/// positions to float3 with [`sane_position`]'s rule). Integer work on the
/// bits only, so no compiler folds a NaN test away. Sources are read through
/// a root view 16-byte aligned, `src_bias` bytes in.
pub const SANITIZE_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0)"

cbuffer Params : register(b0) {
    uint count;     // triangles (clamp_ib) or vertices (copy_vb)
    uint limit;     // vertex count (clamp_ib) or source stride in bytes (copy_vb)
    uint src_bias;
    uint mode;      // clamp_ib: 1 for 32-bit indices; copy_vb: components (2 or 3)
};
ByteAddressBuffer g_src : register(t0);
RWByteAddressBuffer g_dst : register(u0);

uint index_at(uint i) {
    if (mode == 1) {
        return g_src.Load(src_bias + i * 4);
    }
    uint at = src_bias + i * 2;
    uint w = g_src.Load(at & ~3u);
    return (at & 2u) != 0 ? (w >> 16) : (w & 0xFFFFu);
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void clamp_ib(uint3 tid : SV_DispatchThreadID) {
    uint t = tid.x;
    if (t >= count) {
        return;
    }
    uint3 tri = uint3(index_at(t * 3), index_at(t * 3 + 1), index_at(t * 3 + 2));
    if (tri.x >= limit || tri.y >= limit || tri.z >= limit) {
        tri = uint3(0, 0, 0);
    }
    g_dst.Store3(t * 12, tri);
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void copy_vb(uint3 tid : SV_DispatchThreadID) {
    uint v = tid.x;
    if (v >= count) {
        return;
    }
    uint at = src_bias + v * limit;
    uint3 p = uint3(g_src.Load(at), g_src.Load(at + 4), mode >= 3 ? g_src.Load(at + 8) : 0u);
    uint3 m = p & 0x7FFFFFFFu;
    if (m.x > 0x501502F9u || m.y > 0x501502F9u || m.z > 0x501502F9u) {
        p = uint3(0x7FC00000u, 0x7FC00000u, 0x7FC00000u);
    }
    g_dst.Store3(v * 12, p);
}
"#;

/// The most threads one of the sanitising copies is given (one dimension of
/// 64-thread groups).
pub const SANITIZE_MOST: u32 = 65_535 * 64;

/// The smallest piece of scratch or instance memory handed out.
pub const LEASE_MIN: u64 = 64 << 10;

/// The most bytes of pieces given back kept for the next builds; past it a
/// piece given back is let go.
pub const LEASE_SPARE: u64 = 256 << 20;

/// The BLAS budget: this share (percent) of the card's local budget (DXGI)...
pub const BLAS_BUDGET_SHARE: u64 = 10;

/// ...at most...
pub const BLAS_BUDGET_MOST: u64 = 1536 << 20;

/// ...and at least (before the budget is known too).
pub const BLAS_BUDGET_LEAST: u64 = 256 << 20;

/// Past the budget, BLASes go until live is this share (percent) of it.
pub const BLAS_EVICT_DOWN_TO: u64 = 90;

/// A BLAS named by an instance (or asked for by the title) in the last this
/// many frames whose TLASes all came back stays.
pub const BLAS_KEEP_FRAMES: u64 = 120;

/// BLASes evicted per frame, at most.
pub const BLAS_EVICT_PER_FRAME: usize = 512;

/// A TLAS whose marks have not come back after this many frames (a list
/// never reset) no longer holds the judgement back.
pub const FEEDBACK_LOST_FRAMES: u64 = 600;

/// Frames between two looks at the card's budget.
pub const BUDGET_LOOK_FRAMES: u64 = 300;

/// Builds and rehydrates given per frame, at most. At least one is always
/// given, whatever its size, so nothing waits for ever.
pub const BUILDS_PER_FRAME: u32 = 256;

/// Bytes of their inputs (indices, vertices, boxes) per frame, at most.
pub const BUILD_BYTES_PER_FRAME: u64 = 64 << 20;

/// Refits per frame, at most: cheap each, but thousands still add up.
pub const REFITS_PER_FRAME: u32 = 2048;

/// One chunk of BLAS work (its own DRED marker): builds and input bytes.
pub const CHUNK_BUILDS: usize = 64;

pub const CHUNK_BYTES: u64 = 16 << 20;

pub const CAPS: Caps = Caps { builds: BUILDS_PER_FRAME, bytes: BUILD_BYTES_PER_FRAME, refits: REFITS_PER_FRAME };

/// Remaps `D3D12_RAYTRACING_INSTANCE_DESC::AccelerationStructure` (+0x38)
/// from console BLAS GPU VA to host DXR BLAS GPU VA via a power-of-2 linear
/// probing hash table. Missing/zero BLASes get `InstanceMask = 0` and VA = 0
/// so hardware traversal cleanly skips them without page faulting.
pub const REMAP_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1), UAV(u2)"

cbuffer Params : register(b0) {
    uint num_instances;
    uint table_mask;
    uint src_bias;
    // This build's mark (never 0) in `g_used`, a word per table slot.
    uint stamp;
};
ByteAddressBuffer g_src : register(t0);
ByteAddressBuffer g_table : register(t1);
RWByteAddressBuffer g_dst : register(u0);
RWByteAddressBuffer g_stats : register(u1);
RWByteAddressBuffer g_used : register(u2);

uint hash_u64(uint lo, uint hi) {
    uint h = lo ^ (hi * 0x9e3779b9u);
    h ^= h >> 16;
    h *= 0x85ebca6bu;
    h ^= h >> 13;
    h *= 0xc2b2ae35u;
    h ^= h >> 16;
    return h;
}

groupshared uint gs_matched;

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void remap(uint3 tid : SV_DispatchThreadID, uint gtid : SV_GroupIndex) {
    if (gtid == 0) {
        gs_matched = 0;
    }
    GroupMemoryBarrierWithGroupSync();

    uint idx = tid.x;
    if (idx < num_instances) {
        uint src_off = src_bias + idx * 64;
        uint dst_off = idx * 64;

        uint4 d0 = g_src.Load4(src_off + 0);
        uint4 d1 = g_src.Load4(src_off + 16);
        uint4 d2 = g_src.Load4(src_off + 32);
        uint4 d3 = g_src.Load4(src_off + 48);

        uint c_lo = d3.z;
        uint c_hi = d3.w;
        uint h_lo = 0;
        uint h_hi = 0;
        bool found = false;
        bool not_ready = false;

        if ((c_lo | c_hi) != 0) {
            uint slot = hash_u64(c_lo, c_hi) & table_mask;
            // Probe up to 64 slots (table load factor <= 0.5).
            [loop]
            for (uint step = 0; step < 64; ++step) {
                uint at = (slot + step) & table_mask;
                uint4 entry = g_table.Load4(at * 16);
                if ((entry.x | entry.y) == 0) {
                    break;
                }
                if (entry.x == c_lo && entry.y == c_hi) {
                    // Named by an instance (built, waiting or evicted): the
                    // LRU's mark, read back once the list has run.
                    g_used.Store(at * 4, stamp);
                    h_lo = entry.z;
                    h_hi = entry.w;
                    // Host address 0: its build waits for a later frame
                    // (the per-frame budget): masked meanwhile.
                    found = (h_lo | h_hi) != 0;
                    not_ready = !found;
                    break;
                }
            }
        }

        if (found) {
            d3.z = h_lo;
            d3.w = h_hi;
            uint dummy;
            InterlockedAdd(gs_matched, 1, dummy);
        } else {
            // Mask off InstanceMask (high 8 bits of dword 12 = d3.x) and clear VA.
            d3.x &= 0x00FFFFFFu;
            d3.z = 0;
            d3.w = 0;
            if (not_ready) {
                uint seen;
                g_stats.InterlockedAdd(16, 1, seen);
            } else if ((c_lo | c_hi) != 0) {
                uint prev;
                g_stats.InterlockedAdd(4, 1, prev);
                if (prev == 0) {
                    g_stats.Store2(8, uint2(c_lo, c_hi));
                }
            }
        }

        g_dst.Store4(dst_off + 0, d0);
        g_dst.Store4(dst_off + 16, d1);
        g_dst.Store4(dst_off + 32, d2);
        g_dst.Store4(dst_off + 48, d3);
    }

    GroupMemoryBarrierWithGroupSync();
    if (gtid == 0 && gs_matched != 0) {
        uint dummy;
        g_stats.InterlockedAdd(0, gs_matched, dummy);
    }
}
"#;


pub static LEDGER: Ledger = Ledger {
    alive: AtomicU64::new(0),
    freed: AtomicU64::new(0),
    freed_evicted: AtomicU64::new(0),
};

/// The eviction, since the start: 0 BLASes evicted, 1 their bytes, 2 built
/// again after eviction, 3 named again after eviction, 4 the budget (bytes),
/// 5 TLAS marks read, 6 lost (a list dropped unread).
pub static LRU: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// The budget, since the start: 0 builds deferred, 1 rehydrates deferred,
/// 2 refits deferred, 3 frames that began with requests waiting, 4 chunks,
/// 5 given past the budget (with postbuild info, or a copy's source); since
/// the last line: 6 the most builds and rehydrates a frame gave, 7 the most
/// a frame deferred, 8 the most waiting at once; 9 instances masked for a
/// BLAS not built yet at the last line (the card's count).
pub static BUDGET: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

pub static STATS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];

/// What the builds were given since the start (#3706): 0 index buffers
/// clamped on the card, 1 vertex buffers sanitised on the card, 2 geometries
/// given inactive in their place, 3 geometries whose `VertexCount` stays
/// below an index the CPU saw (those triangles degenerate), 4 pieces of
/// scratch/instance/copy memory made, 5 their bytes.
pub static SANITY: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Compute programs with traversal loops, as their translations come (from
/// the translator or the shader cache): all lifted, some, none.
pub static PROGRAMS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Their dispatches since the last report line: all lifted, some, none.
pub static DISPATCHES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
