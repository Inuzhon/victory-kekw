//! DXIL emission (decision 0003, step 3): a console vertex, pixel, compute
//! or mesh shader as a PC DXIL container (SM 6.6) that host D3D12 accepts.
//! Compute shaders keep the console's thread-group size; one that depends
//! on the lane layout (cross-lane operations) declares the console's wave
//! size (`WaveSize`), so the host device must support it.
//!
//! What the host binds for a translated shader ([`HostShader`]):
//!
//! * **User data** at `b0, space 0` (32-bit root constants or a constant
//!   buffer, per stage): dword `index` holds a root parameter's value, as
//!   [`UserData`] lists. A root-constant dword is the constant. A
//!   descriptor table is the byte offset of its first descriptor in its
//!   heap: the descriptor index times 32 for CBV/SRV/UAV tables, times 16
//!   for sampler tables (the console's descriptor sizes; the code adds
//!   offsets in those units). The heap bases of dynamic resources are 0
//!   and not listed.
//! * **Descriptors** through SM 6.6 `ResourceDescriptorHeap[]` and
//!   `SamplerDescriptorHeap[]`, at the index the console address gives, so
//!   the host heaps keep the title's descriptor order. The root signature
//!   needs `CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED` and
//!   `SAMPLER_HEAP_DIRECTLY_INDEXED`.
//! * **Immediate samplers** as static samplers `s<n>, space 0`, `n` the
//!   position in [`HostShader::samplers`] (the console sampler words) and
//!   [`HostShader::static_samplers`] (the same decoded into a D3D12 static
//!   sampler description). Comparison sampling (added 2026-11-23): an
//!   immediate sampler it uses has a comparison filter there (bit 0x80);
//!   a heap sampler it uses must be a comparison sampler on the host.
//! * **Root CBVs and root SRVs** (raw buffers) as root descriptors
//!   `b<i>` / `t<i>` in [`ROOT_CBV_SPACE`], `i` the title's root parameter
//!   index ([`HostShader::root_cbvs`], [`HostShader::root_srvs`]); the
//!   address the title sets is the buffer's.
//! * **Vertex fetch** (added 2026-11-23). The title's mesh and
//!   vertex programs fetch vertices themselves with typed-format loads
//!   (`tbuffer_load_format_*`): the format (8_8_8_8 unorm, 16_16 snorm,
//!   2_10_10_10 unorm, 8_8_8_8 and 16_16_16_16 uint...) is in the
//!   instruction, so the translation reads raw bytes and converts them
//!   itself. Their descriptors are built around a root SRV (stride 1, no
//!   record limit): the host binds the root SRV `t<slot>` above with the
//!   address the title sets, nothing more. The vertex index, the stride
//!   and the attribute offset are the shader's own arithmetic on data in
//!   that buffer (per-stream headers), not descriptor fields.
//! * **Buffer views in the heap** are declared by how the shader reads
//!   them: raw (ByteAddressBuffer) for dword loads and stores, atomics and
//!   typed-format loads without an index; structured with the used-resource
//!   entry's stride when indexed; typed with four 32-bit float channels for
//!   `buffer_load_format_*` and `buffer_store_format_*`. The host's view at
//!   that index must be of that kind and start at the console descriptor's
//!   base address (raw: `R32_TYPELESS` with the raw flag), whatever kind the
//!   title's view description says. Typed-format loads from heap
//!   descriptors (1,024 world compute programs, ray-tracing material
//!   resolves) read raw views this way.
//!
//! * **Texture atomics** use a scalar integer UAV. The host binds R32_UINT
//!   for 32-bit operations and R32G32_UINT for 64-bit operations. The latter
//!   require SM 6.6 atomic support on typed and descriptor-heap resources.
//!
//! Entry points: [`translate`] (container bytes as the title passes them
//! at pipeline creation → [`HostShader`]), [`emit`] (the same with the
//! earlier stages already run). The root constants of each stage must
//! cover [`HostShader::user_data_dwords`]. Stability: these types and the
//! binding scheme are what pipeline creation builds on; changes are
//! announced.
//! * **Signatures** as the console container has them (same semantics,
//!   registers and masks), so the input layout and stage linking are the
//!   title's; pixel outputs are plain 32-bit values.
//! * **Mesh shaders** ([`HwStage::Ms`], `ms_6_6`): user data and
//!   descriptors as above (the root constants visible to the mesh stage);
//!   the pipeline is a mesh pipeline (pipeline-state stream, no input
//!   layout) with the title's pixel shader. The thread group is the
//!   console's in lanes (`[numthreads]` in the DXIL), the vertex and
//!   primitive maxima its own, triangles only, no wave size required. The
//!   console numbers groups in x only: the draw path passes the title's
//!   count as `DispatchMesh(x, 1, 1)`. Per-primitive outputs (`PSG1`) are
//!   the console's, without `SV_PrimitiveID` and `SV_CullPrimitive` (the
//!   console never exports them).
//! * **Rectangle lists** ([`rect_list_gs`], `gs_6_6`): the console draws a
//!   rectangle from three vertices; the host has no such topology. A
//!   pipeline the title makes for rectangles (topology type 19) gets a
//!   geometry shader of ours between the translated vertex and pixel
//!   shaders and draws triangle lists with the title's own vertex counts.
//!   It binds nothing.

mod options;
mod translate;
mod program;
mod widen;
mod signature;

pub use options::*;
pub use translate::*;
pub use program::*;
pub(crate) use widen::*;
pub(crate) use signature::*;

mod bitcode;
#[cfg(test)]
mod census_tests;
#[cfg(test)]
mod gs_probe_tests;
#[cfg(test)]
mod folded_join_tests;
mod container;
mod cost;
#[cfg(all(test, windows))]
mod crosslane_tests;
#[cfg(all(test, windows))]
mod ds_permute_tests;
#[cfg(all(test, windows))]
mod cube_lod_tests;
#[cfg(all(test, windows))]
mod diff_tests;
#[cfg(all(test, windows))]
mod filter3d_tests;
#[cfg(all(test, windows))]
mod intersect_tests;
#[cfg(all(windows, any(test, feature = "host")))]
pub mod host;
mod lds;
#[cfg(test)]
mod lds_loop_tests;
mod lower;
#[cfg(all(test, windows))]
mod mask_number_tests;
mod own_bits;
#[cfg(all(test, windows))]
mod permlane_tests;
mod rect;
#[cfg(all(test, windows))]
mod sample_offsets_tests;
mod sampler;
mod shader;
mod threading;
#[cfg(windows)]
pub mod validator;
#[cfg(all(test, windows))]
mod probe_tests;
#[cfg(all(test, windows))]
mod rayquery_tests;
#[cfg(all(test, windows))]
mod size_tests;
#[cfg(all(test, windows))]
mod valu_tests;
#[cfg(all(test, windows))]
mod water_tiles_tests;
#[cfg(all(test, windows))]
mod waterfall_tests;
#[cfg(all(test, windows))]
mod wave64_tests;
#[cfg(all(test, windows))]
mod folded_tests;
mod wave;

use crate::dxbc::{Container, FourCC};
use crate::native::{HwStage, NativeProgram, RootType};
use crate::{ShaderError, io, ir, resource, structure};

pub use bitcode::census;
pub use sampler::StaticSampler;
pub use lower::{host_settings, lds_clamped, lds_clamped_mesh, sampled_marks_on, set_host_max_wave, set_host_rdna, with_pixel_mask, with_program};
pub use rect::rect_list_gs;
pub use shader::{
    LAUNCH_SPACE, MESH_PAYLOAD_BYTES,
    MEMORY_FAULTS, MEMORY_PAGES, MEMORY_READ_ONLY, PAIR_MISS_ENTRIES, ROOT_CBV_SPACE, SAMPLED_MARKS, SAMPLER_SPACE, SLOT_FAULTS, SLOT_MEET, SLOT_MEMORY, SLOT_PAIR_MISSES, SLOT_SAMPLED, SLOT_STRIDES, SLOT_TLAS_BASE, SLOT_TLAS_MAX,
    SLOT_STRIDES_COUNT, SLOT_TABLE_STRIDES, SLOT_VIEW_ADDRESSES, USER_DATA_SPACE, VIEW_INTEGER, VIEW_SIGNED, VIEW_STRIDE_BITS, USER_DISPATCH_THREADS_X, USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS, USER_PIXEL_MASK,
    constants_raw, program_key, raw_views, set_raw_views, set_view_heap_limit, set_view_remap, view_heap_limit, view_remap,
};

/// The loop limit without an override: 2^20.
pub const DEFAULT_LOOP_LIMIT: u32 = lower::LOOP_LIMIT;

/// `DB_SHADER_CONTROL.DEPTH_BEFORE_SHADER` of a console pixel program: the
/// depth and stencil tests (and the depth write) run before the program, as
/// HLSL's `[earlydepthstencil]` asks.
pub(crate) const DEPTH_BEFORE_SHADER: u32 = 1 << 12;
/// `DB_SHADER_CONTROL`'s Z_EXPORT_ENABLE, STENCIL_TEST_VAL_EXPORT_ENABLE,
/// STENCIL_OP_VAL_EXPORT_ENABLE and MASK_EXPORT_ENABLE.
const DEPTH_STENCIL_COVERAGE_EXPORT: u32 = 0b111 | (1 << 8);

#[cfg(test)]
thread_local! {
    /// [`early_depth`] for the tests of one thread.
    static EARLY_DEPTH_FOR_TESTS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// What a pixel program gets of its console code's early depth test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EarlyDepth {
    /// The console tests after the program (or it is no pixel program).
    NotAsked,
    /// D3D12's early test ([`early_depth`] on).
    Given,
    /// The late test: [`early_depth`] is off.
    Off,
    /// The late test: the program writes depth, stencil or coverage.
    Exports,
}

static EARLY_DEPTH_COUNTS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

#[cfg(test)]
thread_local! {
    /// A test's choice for [`hw_rt`], for its thread only.
    pub(crate) static TEST_HW_RT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`hw_rt_lift`], for its thread only.
    pub(crate) static TEST_HW_RT_LIFT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// What became of a compute program's ray queries with [`hw_rt`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RayQueries {
    /// Root `RaytracingAccelerationStructure` SRVs of the lifted queries:
    /// `(tlas_root_slot, table_root_slot, table_dword)`, `tlas_root_slot` in
    /// `SLOT_TLAS_BASE..=SLOT_TLAS_MAX` (also in `root_srvs`). The host binds
    /// there the host structure of the console structure whose address is in
    /// the buffer descriptor at dword `table_dword` of the table of root
    /// parameter `table_root_slot`.
    pub tlas_srvs: Vec<(u8, u8, u32)>,
    /// Traversal loops found: per-lane (`image_bvh64_intersect_ray`), and
    /// wave-shared pairs (`image_bvh_intersect_ray`).
    pub found: [u16; 2],
    /// Of those, lifted to `RayQuery` (the others keep the software walk).
    pub lifted: [u16; 2],
    /// Why the first loop not lifted was not (short).
    pub why: Option<String>,
}

impl RayQueries {
    /// Traversal loops found.
    pub fn found(&self) -> u32 {
        u32::from(self.found[0]) + u32::from(self.found[1])
    }

    /// Of those, lifted.
    pub fn lifted(&self) -> u32 {
        u32::from(self.lifted[0]) + u32::from(self.lifted[1])
    }
}

#[cfg(test)]
thread_local! {
    static TEST_SHADER_OPT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// The bits of [`rdna_float`].
pub mod rdna {
    /// `v_max_f32` and the like: the host's FMax and FMin, without the code
    /// that orders -0 below +0.
    pub const MAX_MIN: u32 = 1;
    /// `v_mul_legacy_f32` and the like (0 times anything is 0): a plain product
    /// where no factor can be an infinity or no number where the other is 0,
    /// and one comparison where it can. A zero may have the other sign.
    pub const LEGACY: u32 = 2;
    /// `v_med3_f32` of a value between two ordered constants: a minimum of a
    /// maximum.
    pub const MED3: u32 = 4;
    /// `v_fract_f32`: the host's Frc as it is.
    pub const FRACT: u32 = 8;
    pub const ALL: u32 = 15;
}

/// Every `VICTORY_*` switch the translator's sources name (`build.rs`,
/// comma-separated): for a cache's check that each one that changes a
/// translation is in its key (`victory-gpu`'s shader cache).
pub const SWITCHES: &str = env!("VICTORY_SHADER_SWITCHES");

/// A translated shader and what the host binds for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostShader {
    pub stage: HwStage,
    /// The DXIL container, hashed as D3D12 expects.
    pub dxil: Vec<u8>,
    /// The user-data dwords the shader reads.
    pub user_data: Vec<UserData>,
    /// Immediate samplers: the four sampler words of `s<n>`.
    pub samplers: Vec<[u32; 4]>,
    /// The same samplers decoded, `s<n>` at position n: the static sampler
    /// descriptions the host's root signature declares.
    pub static_samplers: Vec<StaticSampler>,
    /// Root CBVs the shader reads: root parameter indices, each bound as
    /// `b<index>` in [`ROOT_CBV_SPACE`].
    pub root_cbvs: Vec<u8>,
    /// Root SRVs (raw buffers) the shader reads: `t<index>` in
    /// [`ROOT_CBV_SPACE`].
    pub root_srvs: Vec<u8>,
    /// Root UAVs (raw buffers) the shader reads or writes: `u<index>` in
    /// [`ROOT_CBV_SPACE`].
    pub root_uavs: Vec<u8>,
    /// Heap descriptors that can be selected from root state at bind time.
    pub root_indexed_views: Vec<crate::resource::RootIndexedView>,
    /// With [`hw_rt`]: its ray queries (empty otherwise, and for programs
    /// without any).
    pub ray_queries: RayQueries,
}

impl HostShader {
    /// Size of the user-data buffer the shader declares, in dwords (a
    /// multiple of 4; 0 when it reads none). Root constants must cover it.
    pub fn user_data_dwords(&self) -> u32 {
        let n = self
            .user_data
            .iter()
            .map(|u| u.index + 1)
            .max()
            .unwrap_or(0);
        n.next_multiple_of(4)
    }
}

/// One dword of user data and the root parameter that fills it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserData {
    /// Dword in the user-data buffer (the console's user-data index).
    pub index: u32,
    /// Root parameter index in the title's root signature.
    pub slot: u8,
    /// `Constants` or `Table` (see the module notes for the value).
    pub root: RootType,
    /// Dword within the parameter.
    pub dword: u32,
}

mod mesh_link;
pub use mesh_link::{link_mesh, link_pixel, mesh_link_enabled, mesh_link_is_automatic, mesh_requires_link};
mod water_tile_append;

const NO_WAVE32_LOWERING: &str = "no wave32 lowering for this wave64 program";

thread_local! {
    /// [`emit`]'s second try: [`loops_wave`] off.
    static LOOPS_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// The wave-wide form as the last resort ([`with_wide_fallback`]).
    static WIDE_FALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WidenMode {
    /// Any branch (explicit `VICTORY_WAVE_WIDE=1`, `scene_kernel`, or 32-lane `LANE_MASK`).
    All,
    /// Single-wave64 group: only widen forward branches, and only when every
    /// natural loop enclosing a block in `needs` or `more` has strictly
    /// uniform back-edges and exits (so both 32-lane halves execute the exact
    /// same iterations and can never deadlock at a group barrier).
    SafeSingleWave,
    /// Driver compute route: only a single active-lane loop latch.
    DriverLoop,
}

/// Whether a console wave64 compute program with container digest `digest` and `threads`
/// threads to a group has its per-lane branches taken wave-wide ([`widen`]) when no other form
/// translates it, with `VICTORY_WAVE_WIDE` unset. Off for every other program: that form puts
/// group barriers inside branches and loops (see [`emit_once`]).
fn wide_by_default(digest: &[u8; 16], threads: u32) -> bool {
    const GROUPS_OF_64: [[u8; 16]; 17] = [
        [0x58, 0x1d, 0xab, 0x2c, 0xd8, 0xbc, 0xf2, 0x2e, 0x5c, 0x96, 0x4b, 0x98, 0xe9, 0x03, 0x48, 0xd1],
        [0x24, 0x31, 0xbb, 0xe7, 0xdc, 0x15, 0x4a, 0xd7, 0x59, 0xd2, 0x0b, 0xc9, 0x54, 0x82, 0x9c, 0x1c],
        [0x24, 0x12, 0x6c, 0x14, 0xdc, 0x76, 0x19, 0xb0, 0x82, 0xef, 0x57, 0x12, 0x96, 0x03, 0x88, 0x90],
        [0x70, 0x99, 0xa5, 0x7f, 0xde, 0xd1, 0x42, 0x61, 0x3b, 0x44, 0xf4, 0x10, 0x46, 0x3d, 0x6b, 0xe6],
        [0xf1, 0xf1, 0x61, 0xe4, 0x7e, 0xef, 0xa3, 0x64, 0x69, 0x18, 0x39, 0xfd, 0x72, 0x06, 0xcc, 0xf6],
        // Four more programs of that shape, refused on RTX runs of 1.0.2.1
        // ("no wave32 lowering", pipeline hashes 5e3dd99e0f067aee,
        // ae0deeafe219c15c, a10179ab7eda0dc3, 57f1b81de55c2842): groups of 64,
        // an LDS read and write in one lane-branch region; widened they
        // translate (4, 5, 15 and 15 branches taken wave-wide).
        [0xb3, 0x0a, 0x8c, 0x4e, 0xe5, 0x8b, 0x40, 0x88, 0x85, 0x61, 0xd5, 0x2b, 0x15, 0xa8, 0x0a, 0xe2],
        [0x27, 0x7f, 0x65, 0x9e, 0x06, 0xf0, 0x2b, 0xa2, 0x68, 0x5a, 0xff, 0x1d, 0x0d, 0xf0, 0x3f, 0x5e],
        [0x4f, 0xa5, 0x83, 0x20, 0xd7, 0x61, 0xbf, 0x55, 0x81, 0x20, 0xf9, 0x2c, 0x19, 0xd3, 0x84, 0xaa],
        [0xe4, 0x91, 0x94, 0x2b, 0xdc, 0xb5, 0x01, 0x47, 0x3a, 0x9a, 0x4a, 0x00, 0xa0, 0xbd, 0x59, 0x33],
        // CS_CollisionRaytraced
        [0xd3, 0x2c, 0xbc, 0xbf, 0xff, 0x6a, 0x0c, 0x04, 0x80, 0xb5, 0x06, 0xd8, 0xf7, 0xd6, 0x58, 0xf9],
        // The trees' instance culling (`InstanceCulling:CS_Tree_BatchCull`, its
        // `_ImposterOnly`, `_ValidateInst` and `_ValidateInstInv`; pipeline hashes
        // 55679a0547649d0b, 89d08e561897d4e5, 7c9a6a83826cdfac, 21f7ad7863620328),
        // of the same shape. Refused, their dispatches were dropped in nearly every
        // ten seconds of world (9, 1, and ~0 a frame; an RTX 5070 Ti, 2026-11-28)
        // and trees and bushes showed only up close, and went again farther
        // off. Widened they translate, validate and make RTX pipelines (7 and 8
        // loop branches taken by each host wave together).
        [0xc0, 0xf4, 0xa2, 0x3c, 0xaa, 0xa3, 0xe2, 0x34, 0xdc, 0xac, 0x7c, 0x40, 0x4c, 0x57, 0x48, 0x57],
        [0x6a, 0xc0, 0x3a, 0x0d, 0xa9, 0xb6, 0x80, 0x0d, 0xac, 0x87, 0x42, 0x32, 0x9d, 0x4f, 0x84, 0x82],
        [0xcc, 0x6a, 0x32, 0x5b, 0xc3, 0x17, 0xec, 0x87, 0x16, 0xde, 0xe7, 0x3f, 0x03, 0xd0, 0x2d, 0xf8],
        [0xa2, 0xa8, 0x3b, 0x0c, 0x51, 0x01, 0xd1, 0xfe, 0x9e, 0xd2, 0x14, 0xd3, 0x3f, 0xb6, 0x76, 0xff],
        // `CS_IrradianceCache_IntegrateIrradianceSH_cb05754f` (`#0a5d4f9047b3dce4`,
        // groups of 64) performs a 5-stage LDS tree reduction across all 64 lanes
        // followed by a bounded (<= 6 iterations) SH ringing-suppression loop
        // (`002b68..002c98`) where `exec == -1` and every lane evaluates the exact
        // same wave64-reduced scalar minimum and loop counter `v45`. Without
        // wave-wide lowering it falls back to `local waves (APPROXIMATE, any mask)`,
        // dropping the cross-half LDS barrier and masking `v_readlane(..., 32)` to
        // lane 0, corrupting the 3D IrradianceCache SH buffer.
        [0xeb, 0x1c, 0x06, 0x2c, 0xf6, 0xb4, 0x91, 0xb7, 0xf4, 0xaf, 0xa6, 0x5b, 0xd8, 0x1f, 0x0e, 0x48],
        // Two of the ray-tracing structure builder's 53 programs (pipeline hashes
        // 28918b7150a7aad5 and caa78b8ca62bc3d6; local run 2026-11-28, 32ecacfa): groups of
        // 64, per-lane loops writing LDS that other lanes read, inside per-lane skips
        // (`s_cbranch_execz`). Refused on 32-lane hosts, so the builder stayed off; widened
        // they translate for waves of 32 (3 branches taken wave-wide each). One console wave
        // is the whole group, so the group barriers meet exactly its two host waves.
        [0xba, 0x30, 0x55, 0x38, 0xe2, 0x8d, 0x41, 0x4c, 0xaf, 0x39, 0xa5, 0x1a, 0x4b, 0xc2, 0xf3, 0x08],
        [0xd6, 0x35, 0x3b, 0xf6, 0xdf, 0x15, 0xff, 0x8e, 0xc4, 0xaa, 0xae, 0xc1, 0x0d, 0xbf, 0x39, 0x74],
    ];
    const GROUPS_OF_128: [[u8; 16]; 1] =
        [[0x50, 0xcf, 0x28, 0x32, 0x8b, 0x58, 0x05, 0x3d, 0xa8, 0x9a, 0x8d, 0xa0, 0x1a, 0xa1, 0x23, 0xc6]];
    // The builder's third (pipeline hash e63d22c4def9ba6a): eight console waves to a group,
    // eight rounds of a 4-bit ballot that the first lane of each console wave counts
    // (`s_bcnt1`) inside a skip; 8 branches taken wave-wide, its host waves meeting per console
    // wave, the ballots exchanged with the whole group where every thread of it is
    // (`lower::once_per_thread`).
    const GROUPS_OF_512: [[u8; 16]; 1] =
        [[0xcf, 0xde, 0x86, 0x1e, 0x43, 0xde, 0x13, 0x88, 0xac, 0x25, 0xea, 0x24, 0xdf, 0xce, 0xdc, 0xd8]];
    match threads {
        64 => GROUPS_OF_64.contains(digest),
        128 => GROUPS_OF_128.contains(digest),
        512 => GROUPS_OF_512.contains(digest),
        _ => false,
    }
}

/// For finding which folded program does what: `VICTORY_WAVE_FOLDED_ONLY=<text>,<text>...`
/// folds only containers holding one of the texts (a program name, `CS_ShadowRender`...),
/// `VICTORY_WAVE_FOLDED_SKIP=<text>,...` none that hold one. Unset, the skip list is
/// [`UNFOLDED_BY_DEFAULT`]; set empty (`VICTORY_WAVE_FOLDED_SKIP=`), nothing is skipped.
///
/// The particle light atlas programs (`ptfx_CS_lightAtlas_Sprite` and `_Trail`, game
/// build 1.0.2.1) are clustered-lighting loops: the wave takes the min and max of its
/// lanes' light-grid cells, ORs its lanes' light masks one 32-light word at a time and
/// walks the set bits (`s_ff1`), each lane taking only the lights of its own mask. Every
/// wave operation is a union, so each 32-lane half doing it on its own (`local waves`)
/// gives every lane the same lights: exact, no LDS, no barrier. Folded they hold 2 x 129
/// VGPRs a host lane (past the 255 an NVIDIA thread has, so they spill) and walk the
/// 64-lane union with both halves' work in every step: 13 to 124 ms a frame of card time
/// indoors on an RTX 5070, where many lights meet many particles.
const UNFOLDED_BY_DEFAULT: &[&str] = &["lightAtlas"];

#[cfg(test)]
mod tests;

#[cfg(test)]
mod atomic_tests;

#[cfg(test)]
mod barycentric_tests;
