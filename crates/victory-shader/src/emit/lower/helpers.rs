use super::*;

pub(crate) fn lower(parts: &Parts) -> Result<Lowered, ShaderError> {
    lower_counted(parts, counted_in_threads(parts))
}

/// `VICTORY_NAN_SCRUB=1` (off by default): see `Lower::scrub_nan`. Ported
/// from rorodev6's victory-nvidia-megafork.
pub(crate) fn nan_scrub() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NAN_SCRUB").is_some_and(|v| v == "1"))
}

/// Whether dword-or-wider `buffer_load_*`/`buffer_store_*` clear the two low
/// bits of their byte address, as the console does in DWORD alignment mode
/// (RDNA2 ISA 8.1.7). `VICTORY_VMEM_ALIGN4=0`: off. A console that runs
/// with UNALIGNED mode (SH_MEM_CONFIG) reads a dword at any byte, so the
/// switch tells the two apart. Part of the translation: the shader cache
/// keys on it.
pub(crate) fn vmem_align4() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VMEM_ALIGN4").is_none_or(|v| v != "0"))
}

/// Whether the title dispatches the program by a count of threads whose last
/// group may be partial: the structure builder's programs of one dimension.
/// Where no group barrier, two-wave exchange, or loop back to the entry
/// block keeps threads together, lanes past the count leave at entry;
/// otherwise they stay (`partial_active`) with memory, LDS, ballot, wave-op,
/// and active-mask effects masked out.
pub(crate) fn counted_in_threads(parts: &Parts) -> bool {
    let crate::native::StageIo::Cs(cs) = &parts.native.io else {
        return false;
    };
    cs.threads[0] > 1
        && cs.threads[1..] == [1, 1]
        && crate::spill::is_spilled(parts.native)
}

/// [`lower`]; `counted`: enforce `shader.rs` `USER_DISPATCH_THREADS_X` for lanes
/// past the thread count (early return when safe, else `partial_active`).
pub(crate) fn lower_counted(parts: &Parts, counted: bool) -> Result<Lowered, ShaderError> {
    lower_adjusted(parts, counted, TitleAdjustment::None)
}

#[derive(Clone, Copy)]
pub(crate) enum TitleAdjustment {
    None,
    ParticleKnee(f32),
    GlassMissSurface(usize),
    FogScatter(f32),
    WaterNormal,
}

pub(crate) fn lower_container(parts: &Parts, digest: [u8; 16]) -> Result<Lowered, ShaderError> {
    // The two identically named materials have different output behaviour (#695).
    const DUST: [u8; 16] = [0x5a, 0xff, 0x83, 0x7f, 0x99, 0xef, 0xce, 0x46, 0xe9, 0xb8, 0xbd, 0x74, 0xd1, 0x18, 0x3b, 0xbe];
    if digest == DUST && parts.native.stage == HwStage::Ps && let Some(knee) = super::particle_knee() {
        return lower_adjusted(parts, counted_in_threads(parts), TitleAdjustment::ParticleKnee(knee));
    }
    // CS_RayMiss_de6b91a6 writes one radiance texel for each unresolved ray.
    const RAY_MISS: [u8; 16] = [0xd9, 0x23, 0xed, 0x25, 0xc5, 0xd8, 0xa3, 0x9b, 0x15, 0xeb, 0xb3, 0x28, 0x1b, 0xed, 0x60, 0x53];
    if digest == RAY_MISS && super::clear_glass_reflection_misses()
        && let Some(surface) = parts.native.layout.iter().position(|p| p.root == RootType::Constants && p.slot == 2)
    {
        return lower_adjusted(parts, counted_in_threads(parts), TitleAdjustment::GlassMissSurface(surface));
    }
    // CS_ApplyCombinedDeferred_1e5750b4. The volume cap after local lights
    // does not change this pass's visible veil in the recorded bar frame.
    const FOG_COMPOSITE: [u8; 16] = [0xc5, 0x57, 0xe1, 0x0e, 0x99, 0xf8, 0x64, 0xc8, 0x03, 0x12, 0x5b, 0xe6, 0x70, 0xbe, 0x43, 0x90];
    if digest == FOG_COMPOSITE && let Some(scale) = super::fog_scatter_scale() {
        return lower_adjusted(parts, counted_in_threads(parts), TitleAdjustment::FogScatter(scale));
    }
    // PS_ResolveDeferred_2_1cb4ed87 uses quad differences to construct the
    // normal for the water's material lookup. Its zero-length case needs a
    // zero offset so that texture coordinates stay finite at tile boundaries.
    const WATER_RESOLVE: [u8; 16] = [0x73, 0x9e, 0x9b, 0xd6, 0x2c, 0x1d, 0xea, 0x6b, 0x55, 0xe9, 0x84, 0xc8, 0x7f, 0x02, 0x84, 0xdc];
    if digest == WATER_RESOLVE && std::env::var_os("VICTORY_WATER_NORMAL_GUARD").is_none_or(|v| v != "0") {
        return lower_adjusted(parts, counted_in_threads(parts), TitleAdjustment::WaterNormal);
    }
    lower(parts)
}

pub(crate) fn lower_adjusted(parts: &Parts, counted: bool, adjustment: TitleAdjustment) -> Result<Lowered, ShaderError> {
    let plan = rayquery::analyze(parts);
    if !plan.is_active() {
        let mut l = lower_with(parts, counted, adjustment, rayquery::Plan::default())?;
        l.ray_queries = plan.counts();
        return Ok(l);
    }
    let counts = plan.counts();
    // A program the lifted form does not lower is lowered as it was: the
    // software traversal (`intersect.rs`), every query of it.
    match lower_with(parts, counted, adjustment, plan) {
        Ok(mut l) => {
            l.ray_queries = counts;
            Ok(l)
        }
        Err(e) => {
            let mut l = lower_with(parts, counted, adjustment, rayquery::Plan::default())?;
            l.ray_queries = super::RayQueries {
                found: counts.found,
                why: Some(rayquery::lowering_refused(&e)),
                ..Default::default()
            };
            Ok(l)
        }
    }
}

pub(super) fn lower_with(parts: &Parts, counted: bool, adjustment: TitleAdjustment, plan: rayquery::Plan) -> Result<Lowered, ShaderError> {
    let primitive_masks = (parts.native.stage == HwStage::Gs)
        .then(|| geometry::primitive_masks(parts.p))
        .transpose()
        .map_err(|what| ShaderError::Unsupported { offset: 0, what })?;
    let mut bad = HashMap::new();
    let lift = plan.is_active();
    let mut plan = Some(plan);
    loop {
        let rq = plan.take().unwrap_or_default();
        let mut lower = Lower::new_with(parts, &bad, rq, primitive_masks);
        lower.title_adjustment = adjustment;
        match lower.run(counted) {
            Ok(l) => return Ok(l),
            Err(Stop::Retry(v, why)) => {
                if bad.insert(v, why).is_some() {
                    return Err(ShaderError::Unsupported {
                        offset: 0,
                        what: "a phi that does not settle",
                    });
                }
                if lift {
                    plan = Some(rayquery::analyze(parts));
                }
            }
            Err(Stop::Fail(e)) => return Err(e),
        }
    }
}

/// Whether pixel float colour outputs are held to the console's HDR range
/// `[-65024, 65024]` (`VICTORY_HDR_CLAMP=0`: off). From aki-gta6/aki-runtime
/// 01f6f31 via ProjectLeonida/mandy 1411b6c.
pub(crate) fn hdr_clamp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HDR_CLAMP").is_none_or(|v| v != "0"))
}

/// The instructions inside a pixel program's ordered section
/// (primitive-ordered pixel shading, which the console compiler makes of
/// rasterizer ordered views): from the write of `POPS_PACKER`, along every
/// path, to the message that ends the section or the program's end. The
/// console waits there until the waves holding earlier primitives' samples
/// of the same pixels have left their sections; a host's rasterizer ordered
/// views wait by themselves, at their first access. Empty for a program
/// without such a section.
pub(crate) fn ordered_section(p: &Program) -> HashSet<Site> {
    let starts = |i: &Inst| {
        i.name() == "s_setreg_b32"
            && matches!(i.fields, Fields::Sop { imm: Some(imm), .. } if imm & 0x3F == POPS_PACKER)
    };
    let ends = |i: &Inst| {
        i.name() == "s_sendmsg"
            && matches!(i.fields, Fields::Sopp { imm } if imm & 0xF == ORDERED_PS_DONE)
    };
    let mut section = HashSet::new();
    let mut entered = vec![false; p.blocks.len()];
    let mut work: Vec<Site> = p
        .blocks
        .iter()
        .enumerate()
        .flat_map(|(b, block)| {
            (0..block.insts.len())
                .filter(|&i| starts(&block.insts[i]))
                .map(move |i| (b, i))
        })
        .collect();
    while let Some((b, from)) = work.pop() {
        let block = &p.blocks[b];
        let mut done = false;
        for i in from..block.insts.len() {
            if ends(&block.insts[i]) {
                done = true;
                break;
            }
            section.insert((b, i));
        }
        if done {
            continue;
        }
        for (t, next) in p.blocks.iter().enumerate() {
            if next.preds.contains(&b) && !std::mem::replace(&mut entered[t], true) {
                work.push((t, 0));
            }
        }
    }
    section
}

/// The f16 bits of inline float constant `c` (240..=248: 0.5, -0.5, 1.0,
/// -1.0, 2.0, -2.0, 4.0, -4.0, 1/(2 pi)).
pub(crate) fn inline_f16(c: u8) -> u32 {
    [
        0x3800, 0xB800, 0x3C00, 0xBC00, 0x4000, 0xC000, 0x4400, 0xC400, 0x3118,
    ][usize::from(c - 240)]
}

/// A GFX10 buffer format (the unified format of typed buffer loads): the
/// channel widths from the lowest bits up, and how the channels convert.
/// Formats are numbered in families (`8`, `16`, `8_8`, ...: AMD names
/// list channels from the highest bits), each with its numeric formats in
/// the order unorm, snorm, uscaled, sscaled, uint, sint, float.
pub(crate) fn buffer_format(format: u8) -> Option<(&'static [u32], Numeric)> {
    use Numeric::*;
    const NORM: &[Numeric] = &[Unorm, Snorm, Uscaled, Sscaled, Uint, Sint];
    const ALL: &[Numeric] = &[Unorm, Snorm, Uscaled, Sscaled, Uint, Sint, Float];
    const WIDE: &[Numeric] = &[Uint, Sint, Float];
    // Numbers and order from LLVM's `UfmtGFX10` (`SIDefines.h`); the GFX10
    // buffer formats have no 5_9_9_9. Channel order from Mesa
    // (`ac_formats.c`): R11G11B10_FLOAT is 10_11_11, and 10_10_10_2 has
    // its 2-bit channel in the lowest bits.
    const FAMILIES: [(&[u32], &[Numeric]); 14] = [
        (&[8], NORM),
        (&[16], ALL),
        (&[8, 8], NORM),
        (&[32], WIDE),
        (&[16, 16], ALL),
        (&[11, 11, 10], ALL),     // 10_11_11
        (&[10, 11, 11], ALL),     // 11_11_10
        (&[2, 10, 10, 10], NORM), // 10_10_10_2
        (&[10, 10, 10, 2], NORM), // 2_10_10_10
        (&[8, 8, 8, 8], NORM),
        (&[32, 32], WIDE),
        (&[16, 16, 16, 16], ALL),
        (&[32, 32, 32], WIDE),
        (&[32, 32, 32, 32], WIDE),
    ];
    let mut n = usize::from(format.checked_sub(1)?);
    for (bits, numerics) in FAMILIES {
        if n < numerics.len() {
            return Some((bits, numerics[n]));
        }
        n -= numerics.len();
    }
    None
}

/// How far a float channel of `width` bits (16, or the unsigned 11- and
/// 10-bit floats of the packed formats) shifts up to be a half:
/// the small floats are a half's exponent (5 bits, biased 15) and the top
/// of its mantissa, without the sign, so `legacyF16ToF32` widens them
/// exactly, denormals, infinities and NaNs included.
pub(crate) fn half_shift(width: u32) -> u32 {
    debug_assert!(matches!(width, 10 | 11 | 16), "{width}-bit float");
    if width == 16 { 0 } else { 15 - width }
}

pub(crate) fn ir_dominates(idom: &[usize], a: usize, mut b: usize) -> bool {
    loop {
        if b == a {
            return true;
        }
        if idom[b] == b || idom[b] == usize::MAX {
            return false;
        }
        b = idom[b];
    }
}

/// The host GPU's `WaveLaneCountMax`: 32 lets console wave64 compute programs whose cross-lane
/// code stays inside 32-lane halves run in waves of 32 instead of being refused.
pub fn set_host_max_wave(lanes: u32) {
    HOST_MAX_WAVE.store(lanes, std::sync::atomic::Ordering::Relaxed);
}

/// Runs `f` while a group of two console waves orders its halves with a per-wave meet
/// instead of a group barrier, where not every thread of the group arrives.
pub(crate) fn with_half_meets<R>(f: impl FnOnce() -> R) -> R {
    let was = HALF_MEETS.replace(true);
    let r = f();
    HALF_MEETS.set(was);
    r
}

pub(crate) fn half_meets() -> bool {
    HALF_MEETS.get()
}

pub(crate) fn meet_sites() -> u32 {
    MEET_SITES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Shader LDS reads and writes that got their own half-meet, or `(0, 0)` before translation.
pub(crate) fn meet_lds_sites() -> (u32, u32) {
    (
        MEET_LDS_READS.load(std::sync::atomic::Ordering::Relaxed),
        MEET_LDS_WRITES.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Runs `f` with the two host waves of each console wave meeting on their own
/// ([`Lower::meet`]) in console wave64 programs on 32-lane hosts whose thread group holds
/// several console waves, instead of with the whole group. Every console wave of such a group
/// takes its wave-wide branches ([`crate::structure::structure_wide`]) its own way, as the
/// console does: a group barrier inside one would wait for threads that took the other way.
/// The meeting is an LDS counter per console wave that its 64 lanes count up and wait on
/// (spinning, bounded): the host has no barrier for part of a group. Groups of whole console
/// waves only.
pub(crate) fn with_pair_meetings<R>(f: impl FnOnce() -> R) -> R {
    let was = PAIR_MEETINGS.replace(true);
    let r = f();
    PAIR_MEETINGS.set(was);
    r
}

/// As [`with_local_waves`], with every other use of a lane mask as a number
/// and every lane read and write taken per host wave too: the program runs
/// as it would on a console of 32-lane waves, lanes numbered 0..31 or
/// 32..63 by half. Right for code that only relies on what HLSL's wave
/// operations promise; a program that takes one wave to be its whole
/// thread group gets per-half results. The last resort for programs that
/// do not translate otherwise.
pub(crate) fn with_local_waves_any<R>(f: impl FnOnce() -> R) -> R {
    let was = LOCAL_ANY.replace(true);
    let r = with_local_waves(f);
    LOCAL_ANY.set(was);
    r
}

/// Runs `f` with console wave64 programs on 32-lane hosts lowered with each
/// host wave as a wave of its own ("local"): no exchange between the two
/// halves of a console wave, so no barriers and no need for every lane to
/// reach the code. What HLSL's wave operations promise holds for any
/// division of the threads into waves, and the idiom the title's compute
/// programs use them for does not care which wave a thread is in: count or
/// sum over the wave, the first lane reserves that many slots with an atomic
/// add, every lane takes the base (`WaveReadLaneFirst`) plus its prefix.
/// Each lane still gets a slot of its own; only the order differs.
/// Only that idiom's operations are lowered this way: a lane mask read as
/// a number by anything but a bit count, a first-set-bit or `v_mbcnt`, and
/// lane reads and writes outside whole-wave sections, stop the translation.
/// shortcut: where a count or sum goes is not checked. A program that uses
/// a wave-wide result as data for the whole console wave (a tile's maximum,
/// say, with one wave per thread group) gets its half's result. It is used
/// only for programs that do not translate otherwise.
/// Lowers a folded program (`crate::fold`): one host wave is one console wave, so a mask
/// written in a block every lane runs is a ballot of every console lane's bit, whatever
/// lanes it holds outside EXEC ([`Lower::mask_dword`]).
pub(crate) fn with_folded<R>(f: impl FnOnce() -> R) -> R {
    let was = FOLDED.replace(true);
    let r = f();
    FOLDED.set(was);
    r
}

pub(crate) fn with_local_waves<R>(f: impl FnOnce() -> R) -> R {
    let was = LOCAL_WAVES.replace(true);
    let r = f();
    LOCAL_WAVES.set(was);
    r
}

/// `VICTORY_F16_NEAREST=1`: the results of 16-bit float operations (`v_add_f16`,
/// `v_mul_f16`, `v_cvt_f16_f32` ...) are rounded to nearest as the console rounds them
/// ([`Lower::f16_nearest`]) instead of as the host's `f32tof16` does (toward zero on NVIDIA:
/// the last place of a result that is not exact is then one lower than the console's).
/// Off by default: it is exact but untried in a game run, and adds instructions to every
/// such operation. The wave sum of 16-bit floats ([`Lower::half_sum`]) is always exact.
pub(crate) fn f16_nearest_on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_F16_NEAREST.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_F16_NEAREST").is_some_and(|v| v == "1"))
}

pub(crate) fn uav_order_on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_UAV_ORDER.get() {
        return on;
    }
    true
}

/// `VICTORY_FILTER_3D=1`: a level-0 sample of a 3D texture with an immediate
/// sampler that filters linearly and clamps (`image_sample_lz`: the colour
/// grading's 33^3 and 64^3 tables in PS_CompositeNMB) is done in the shader:
/// the eight texels around the point are read as they are (`textureLoad`)
/// and weighted by distance, instead of the card's filtered sample.
/// Off by default: an experiment. In some runs the composite's first table
/// came out unfiltered (each pixel exactly one table entry: posterized light
/// in steps of 0.44 stops, green and magenta fringes where the channels step
/// apart), with every static part right: the root signature's sampler
/// linear, the view a Texture3D of the 33^3 RGBA16F texture, its contents
/// smooth, and the card filtering such a texture in a test program. Reads
/// that bypass the sampler say whether the sampling is what fails.
pub(crate) fn filter_3d_on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_FILTER_3D.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FILTER_3D").is_some_and(|v| v == "1"))
}

/// Whether immediate sampler words filter linearly in both directions
/// (any mip filter) without anisotropy, comparison or min/max reduction,
/// and clamp on all three axes: what [`filter_3d_on`] does by hand.
pub(crate) fn linear_clamp_sampler(words: &[u32]) -> bool {
    let Some(&[w0, w1, w2, w3]) = words.get(..4) else {
        return false;
    };
    let s = super::sampler::StaticSampler::from_words([w0, w1, w2, w3]);
    s.filter & !1 == 0x14 && s.address == [3, 3, 3]
}

/// Whether LDS atomics in loops go without a meeting of the host waves ([`LdsOrder::looped`];
/// `VICTORY_LDS_LOOP_ATOMICS=0`: they meet, as before 2026-11-27).
pub(crate) fn loop_atomics_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LDS_LOOP_ATOMICS").is_none_or(|v| v != "0"))
}

/// `VICTORY_WAVE_OWN_BITS=0`: a wave OR where not every lane runs is refused as before
/// ([`super::own_bits`]).
pub(crate) fn own_bits_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAVE_OWN_BITS").is_none_or(|v| v != "0"))
}

/// `VICTORY_QUAD_DIVERGENT=0`: a pixel quad read inside divergent control flow is refused as
/// before, and the whole program with it. On (the default), it is read with the host's quad
/// operations where it stands. Where its whole quad takes the branch (what the title's
/// programs do: they branch on what a quad shares, a material or a sample) the read is the
/// console's. A lane of the quad that took the other way gives what the host has for it, where
/// the console gives its register or 0. Refusing dropped every draw with one of these programs:
/// about a quarter of the title's shaders.
pub(crate) fn quad_divergent_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUAD_DIVERGENT").is_none_or(|v| v != "0"))
}

/// Runs `f` (a translation) with pixel programs made for draws under the
/// console's sample mask (`OMSetSampleMaskX`): each pixel whose position in
/// its 2x2 quad has its bit clear in the dword the host sets
/// ([`super::USER_PIXEL_MASK`]) is discarded at entry, and the program loses
/// the console's early depth test (a discarded pixel must not write depth).
/// The title fades between the levels of detail of an object this way: the
/// old and the new one drawn with complementary masks, a quarter of each
/// quad more every few frames. Host pipelines have no such per-draw mask,
/// so the host draws these draws with this second translation, and every
/// other draw with the first.
pub fn with_pixel_mask<T>(f: impl FnOnce() -> T) -> T {
    let before = PIXEL_MASK.replace(true);
    let out = f();
    PIXEL_MASK.set(before);
    out
}

/// `VICTORY_SAMPLED_MARKS=1` (off by default): texture reads and samples
/// through a slot picked from the heap set that slot's bit in
/// [`super::shader::SLOT_SAMPLED`].
pub fn sampled_marks_on() -> bool {
    #[cfg(test)]
    if let Some(on) = SAMPLED_MARKS_HERE.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SAMPLED_MARKS").is_some_and(|v| v == "1"))
}

/// What the translator was told of the host, for a cache's key: the widest
/// wave, the view heap's limit (bit 31: view indices are placed through the
/// host's table, `set_view_remap`), where the raw twins of its views start,
/// and what it writes for the console's own hardware.
pub fn host_settings() -> [u32; 4] {
    let limit = super::shader::view_heap_limit() | u32::from(super::shader::view_remap()) << 31;
    [host_max_wave(), limit, super::shader::raw_views(), host_rdna()]
}

/// Tells the translator that the host's shaders run on AMD RDNA hardware
/// ([`super::rdna_float`]).
pub fn set_host_rdna(on: bool) {
    HOST_RDNA.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// The bits of [`super::rdna`] that count on this host.
pub(crate) fn host_rdna() -> u32 {
    #[cfg(test)]
    if let Some(bits) = TEST_RDNA.get() {
        return bits;
    }
    if HOST_RDNA.load(std::sync::atomic::Ordering::Relaxed) { super::rdna_float() } else { 0 }
}

/// Runs `translate` with first halves of interpolations evaluated as the
/// pair they start: the translation of a program refused with
/// [`FIRST_HALF`] (`VICTORY_FIRST_HALF=0`: refused again, as before).
pub(crate) fn with_first_half_pairs<R>(translate: impl FnOnce() -> R) -> R {
    let before = FIRST_HALF_PAIRS.replace(true);
    let result = translate();
    FIRST_HALF_PAIRS.set(before);
    result
}

/// Whether programs with console lanes in groups of several host waves take their console
/// threads from a group counter (`ticket`). `VICTORY_THREAD_TICKET=0`: as before.
pub(crate) fn ticket_on() -> bool {
    std::env::var_os("VICTORY_THREAD_TICKET").is_none_or(|v| v != "0")
}

pub(crate) fn host_max_wave() -> u32 {
    #[cfg(test)]
    if let Some(lanes) = TEST_HOST_WAVE.get() {
        return lanes;
    }
    HOST_MAX_WAVE.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn reads_mask_as_data(st: &Structured, i: &Inst) -> bool {
    // A scalar select uses the condition of the whole guest wave, even
    // when the preceding mask operation has no scalar-dword consumers.
    if matches!(i.fields, Fields::Sop { .. } | Fields::Valu(_))
        && i.read(Reg::Scc).is_some_and(|s| st.scc_some.contains_key(&s))
    {
        return true;
    }
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let ops: Vec<&Operand> = match &i.fields {
        // A mask operation (its result a mask) is no data use.
        Fields::Sop { .. }
            if i.writes
                .iter()
                .any(|&(r, w)| matches!(r, Reg::S(_)) && is_mask(w)) =>
        {
            return false;
        }
        Fields::Sop { src, .. } => src.iter().collect(),
        Fields::Valu(v)
            if !matches!(i.name(), "v_cndmask_b32") && !i.name().contains("_co_ci_") =>
        {
            v.src.iter().collect()
        }
        _ => return false,
    };
    ops.into_iter().any(|op| match *op {
        Operand::Scalar { code, .. } if code != NULL => i.read(Reg::S(code)).is_some_and(is_mask),
        _ => false,
    })
}

/// A select (`v_cndmask_b32`) on a mask the code holds as a number, not one it
/// tracks as lanes (a constant bit pattern, one loaded from memory): the
/// lowering takes this lane's bit of it, which is the console's bit only where
/// host lanes are the console's.
pub(crate) fn selects_on_mask_data(st: &Structured, i: &Inst) -> bool {
    let Fields::Valu(v) = &i.fields else {
        return false;
    };
    i.name() == "v_cndmask_b32"
        && matches!(v.src.get(2), Some(&Operand::Scalar { code, .. })
            if i.read(Reg::S(code)).is_some_and(|m| !st.masks.contains_key(&m)))
}

pub(crate) fn packed_layout(elements: &[SigElement], packs: &[(u8, Option<u8>)]) -> PackedLayout {
    let of_row = |r: u8| {
        let mut of: Vec<&SigElement> = elements
            .iter()
            .filter(|e| e.row == Some(u32::from(r)))
            .collect();
        of.sort_by_key(|e| e.col);
        of
    };
    let mut packs = packs.to_vec();
    packs.sort_unstable();
    packs.dedup_by_key(|p| p.0);
    // Per parameter: its first row, the dwords used, the elements.
    let mut layout: Vec<(u8, u8, Vec<(u8, u8, u8, u8)>)> = Vec::new();
    let mut behind = Vec::new();
    for &(a, b) in &packs {
        let mut placed = Vec::new();
        let mut at = 0u8;
        if !of_row(a).is_empty() {
            for r in [Some(a), b].into_iter().flatten() {
                let of = of_row(r);
                let Some((lead, more)) = of.split_first() else {
                    continue;
                };
                placed.push((at, r, lead.col, lead.cols));
                at += lead.cols.div_ceil(2);
                behind.extend(more.iter().map(|e| (r, e.col, e.cols)));
            }
        }
        layout.push((a, at, placed));
    }
    behind.sort_unstable();
    for (r, col, cols) in behind {
        let need = cols.div_ceil(2);
        if let Some(p) = layout.iter_mut().find(|p| p.1 + need <= 4) {
            p.2.push((p.1, r, col, cols));
            p.1 += need;
        }
    }
    layout.into_iter().map(|(a, _, of)| (a, of)).collect()
}

/// Where half `h` (dword h / 2, the high half when odd) of the parameter
/// whose first 16-bit row is `a` comes from: a register and column of
/// `elements`, none for padding ([`packed_layout`]; `packs` lists every
/// parameter packing two 16-bit rows per dword).
pub(crate) fn packed_half(
    elements: &[SigElement],
    packs: &[(u8, Option<u8>)],
    a: u8,
    h: u8,
) -> Option<(u8, u8)> {
    let layout = packed_layout(elements, packs);
    let (_, of) = layout.iter().find(|p| p.0 == a)?;
    of.iter().find_map(|&(dword, row, col, cols)| {
        let k = h.checked_sub(2 * dword)?;
        (k < cols).then_some((row, col + k))
    })
}

/// The pixel inputs packing two 16-bit rows per dword, as (first row,
/// second row) ([`packed_layout`]).
pub(crate) fn input_packs(io: &StageIo, inputs: &[SigElement]) -> Vec<(u8, Option<u8>)> {
    let StageIo::Ps {
        inputs: entries, ..
    } = io
    else {
        return Vec::new();
    };
    let partners = half_input_partners(io, inputs);
    entries
        .iter()
        .filter(|i| i.fp16 && i.pack2)
        .map(|i| {
            let b = if i.row2 != i.row {
                Some(i.row2)
            } else {
                partners.get(&i.row).copied()
            };
            (i.row, b)
        })
        .collect()
}

/// Vertex or mesh outputs of 16-bit values (see [`Lower::half_outputs`]):
/// a packed row's partner is the next 16-bit row of the signature that no
/// output entry names, taken in row order.
pub(crate) fn half_outputs(io: &StageIo, outputs: &[SigElement]) -> HashMap<u8, (bool, Option<u8>)> {
    let entries = match io {
        StageIo::Vs { outputs, .. } => outputs,
        StageIo::Ms(ms) => &ms.outputs,
        _ => return HashMap::new(),
    };
    let per_vertex = || entries.iter().filter(|o| o.param & 0x80 == 0);
    let mut free: Vec<u8> = outputs
        .iter()
        .filter(|e| e.half && e.kind == 0)
        .filter_map(|e| u8::try_from(e.row?).ok())
        .filter(|&r| !per_vertex().any(|o| o.row == r))
        .collect();
    free.sort_unstable();
    free.dedup();
    let mut halves: Vec<_> = per_vertex().filter(|o| o.fp16).collect();
    halves.sort_by_key(|o| o.row);
    halves
        .into_iter()
        .map(|o| {
            let b = o
                .pack2
                .then(|| free.iter().position(|&r| r > o.row))
                .flatten();
            (o.row, (o.pack2, b.map(|i| free.remove(i))))
        })
        .collect()
}

/// Pixel inputs packing two 16-bit rows per dword whose second row the
/// metadata leaves out (`row2` = `row`): as for outputs
/// ([`half_outputs`]), the next 16-bit row of the signature that no input
/// entry names, taken in row order (rows the metadata does give are taken
/// first).
pub(crate) fn half_input_partners(io: &StageIo, inputs: &[SigElement]) -> HashMap<u8, u8> {
    let StageIo::Ps {
        inputs: entries, ..
    } = io
    else {
        return HashMap::new();
    };
    let packed = || entries.iter().filter(|i| i.fp16 && i.pack2);
    let mut free: Vec<u8> = inputs
        .iter()
        .filter(|e| e.half && e.kind == 0)
        .filter_map(|e| u8::try_from(e.row?).ok())
        .filter(|&r| !entries.iter().any(|i| i.row == r))
        .filter(|&r| !packed().any(|i| i.row2 != i.row && i.row2 == r))
        .collect();
    free.sort_unstable();
    free.dedup();
    let mut missing: Vec<_> = packed().filter(|i| i.row2 == i.row).collect();
    missing.sort_by_key(|i| i.row);
    let mut partners = HashMap::new();
    for i in missing {
        if let Some(k) = free.iter().position(|&r| r > i.row) {
            partners.insert(i.row, free.remove(k));
        }
    }
    partners
}

/// Where a program's constant table starts in its code: where its
/// instructions end, unless a load at a fixed offset reads below that (then
/// at `lowest`, the lowest offset any load or descriptor names). The
/// program's constants follow its instructions, and a load at a computed
/// offset reads them, not instruction bytes. A table from offset 0 holds
/// those bytes as constants, and the driver reserves video memory for it in
/// every thread (desplmfao's change, Marvisak/VIctory#2143).
pub(crate) fn code_table_start(p: &Program, addresses: &[&Address], lowest: u32) -> u32 {
    let code_end = p
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .map(|i| i.machine.offset + 4 * i.machine.words.len())
        .max()
        .unwrap_or(0) as u32;
    let fixed_below = addresses
        .iter()
        .any(|a| a.dynamic.is_none() && a.offset < code_end);
    if fixed_below {
        lowest
    } else {
        lowest.max(code_end & !3)
    }
}

pub(crate) fn unsupported(offset: usize, what: Why) -> Stop {
    Stop::Fail(ShaderError::Unsupported { offset, what })
}

pub(crate) fn has_memory_or_export_side_effect(inst: &Inst) -> bool {
    let name = inst.name();
    matches!(inst.fields, Fields::Exp { .. })
        || matches!(inst.fields, Fields::Flat { .. }) && !name.starts_with("global_load_")
        || name.contains("store")
        || name.contains("atomic")
        || matches!(inst.fields, Fields::Ds { .. })
            && !(name.starts_with("ds_read")
                || name.starts_with("ds_swizzle")
                || name.contains("permute")
                || name == "ds_nop")
}

pub(crate) fn whole_wave_side_effect(inst: &Inst) -> bool {
    has_memory_or_export_side_effect(inst)
        || inst.name() == "s_barrier"
        || matches!(inst.fields, Fields::Buffer { lds: true, .. } | Fields::Flat { lds: true, .. })
}

/// Whether a program's constant table starts where its instructions end
/// ([`code_table_start`]; `VICTORY_CODE_TABLE_AFTER=1`) instead of at the
/// lowest offset any load or descriptor names. Off by default.
///
/// A table from offset 0 is the whole program (16 to 18 KiB in the lighting
/// computes), which NVIDIA's compiler copies into every thread's local memory:
/// Xid 13 on an RTX 5090, gigabytes of video memory reserved on an RTX 5080.
/// Taken by default, the shorter table cost an RTX 3080 Ti 76 to 224 ms of card
/// time a frame instead of 18 to 19 on the Series X profile, with the picture
/// unchanged (A/B on #550); a computed load below the start reads the last
/// dword there, not the code's bytes. The switch is in the shader cache's key.
pub(crate) fn code_table_after() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CODE_TABLE_AFTER").is_some_and(|v| v == "1"))
}

/// The DXIL interpolation mode of a kind of barycentrics (none for the
/// pull model).
pub(crate) fn interp_mode(kind: Barycentric) -> Option<u8> {
    Some(match kind {
        Barycentric::PerspectiveCenter => 2,
        Barycentric::PerspectiveCentroid => 3,
        Barycentric::PerspectiveSample => 6,
        Barycentric::LinearCenter => 4,
        Barycentric::LinearCentroid => 5,
        Barycentric::LinearSample => 7,
        Barycentric::PerspectivePullModel => return None,
    })
}
