use super::*;

/// The iteration count after which a translated loop is left, per lane and
/// per entry into the loop: [`DEFAULT_LOOP_LIMIT`].
///
/// With the `diagnostics` feature, `VICTORY_SHADER_LOOP_LIMIT` (decimal or
/// `0x` hex, at least 1) sets it instead. A loop that hits the limit in
/// every lane of a full-screen pass still runs for seconds (2^20 times a
/// 4K screen is about 10^13 iterations); a much lower limit shows whether
/// such loops are what makes a frame slow. The value is part of the
/// translation, so the shader cache must key on it (`victory-gpu`'s does).
pub fn loop_limit() -> u32 {
    static LIMIT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        if cfg!(feature = "diagnostics") {
            parse_loop_limit(std::env::var("VICTORY_SHADER_LOOP_LIMIT").ok().as_deref())
        } else {
            lower::LOOP_LIMIT
        }
    })
}

/// Linear highlight knee for the measured small-particle material, off by default.
pub fn particle_knee() -> Option<f32> {
    static KNEE: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *KNEE.get_or_init(|| {
        std::env::var("VICTORY_PARTICLE_KNEE").ok()?.parse::<f32>().ok()
            .filter(|value| (0.0001..=1.0).contains(value))
    })
}


/// Scale the final integrated fog radiance in the no-ray-tracing path. A
/// value of one leaves the title's composition in place.
pub fn fog_scatter_scale() -> Option<f32> {
    static SCALE: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *SCALE.get_or_init(|| {
        if !bvh_miss() || hw_rt() {
            return None;
        }
        std::env::var("VICTORY_FOG_SCATTER").ok()?.parse::<f32>().ok()
            .filter(|value| (0.0..1.0).contains(value))
    })
}

/// Whether a pixel shader's helper lane reads its own value where the console reads the first
/// lane's (`lower.rs` `first_lane`); on unless `VICTORY_HELPER_OWN=0`. Part of the translation:
/// the shader cache keys on it.
pub fn helper_own() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HELPER_OWN").is_none_or(|v| v != "0"))
}

/// `VICTORY_EARLY_DEPTH=1`: a pixel program whose console code tests depth and
/// stencil before it runs ([`DEPTH_BEFORE_SHADER`]) gets D3D12's early
/// depth-stencil test too (DXIL shader flag ForceEarlyDepthStencil). Without
/// it the host tests after the program wherever the program writes to
/// unordered views or discards, and its writes to unordered views land for
/// pixels the depth test then rejects. The title's transparent pass (glass)
/// keeps its nearest depth and motion with 64-bit atomics into a texture that
/// a later full-screen draw writes into the scene depth and motion vectors
/// with the depth test off: glass behind a character's hair took the hair's
/// place there, and the heat-haze and in-scattering pass
/// (731a39171b568298), which picks its effect by each pixel's distance, read
/// those pixels at the glass's (or the world's beyond it) distance. Off by
/// default. Part of the translation: the shader cache keys on it
/// (`victory-gpu`'s does, while it is on).
pub fn early_depth() -> bool {
    #[cfg(test)]
    if let Some(on) = EARLY_DEPTH_FOR_TESTS.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_EARLY_DEPTH").is_some_and(|v| v == "1"))
}

/// [`EarlyDepth`] of a pixel program with `db_shader_control` and these
/// outputs, with [`early_depth`] `on`. Pure, for testing.
pub(crate) fn early_depth_of(db_shader_control: u32, outputs: &[container::SigElement], on: bool) -> EarlyDepth {
    if db_shader_control & DEPTH_BEFORE_SHADER == 0 {
        EarlyDepth::NotAsked
    } else if db_shader_control & DEPTH_STENCIL_COVERAGE_EXPORT != 0
        // SV_Coverage, SV_Depth, SV_DepthLessEqual, SV_DepthGreaterEqual, SV_StencilRef.
        || outputs.iter().any(|o| matches!(o.kind, 14 | 17..=20))
    {
        EarlyDepth::Exports
    } else if on {
        EarlyDepth::Given
    } else {
        EarlyDepth::Off
    }
}

/// Pixel programs translated since the start whose console code tests depth
/// before them ([`early_depth`]): given D3D12's early test, left with the
/// late one because the switch is off, left with it because they write
/// depth, stencil or coverage. (Translations served from the shader cache are not
/// counted: a first run with the switch on translates every program anew.)
pub fn early_depth_counts() -> [u64; 3] {
    EARLY_DEPTH_COUNTS.each_ref().map(|n| n.load(std::sync::atomic::Ordering::Relaxed))
}

/// Which of a translated program's group barriers wait for the whole
/// group (`GroupMemoryBarrierWithGroupSync`); the others keep their memory
/// fence and lose the wait. A wait that some thread of the group never
/// reaches is undefined on the host, and NVIDIA's wait is for every
/// thread: the group stands until Windows resets the card. (The console's
/// barrier is the wave's, whatever lanes are live, and a wave that ended
/// is not waited for.) `VICTORY_GROUP_SYNC`:
/// - unset or `2`: every barrier waits, as before.
/// - `1`: the title's `s_barrier` waits only in a block every lane runs,
///   in a program no lane can be cut out of at the iteration limit.
/// - `0`: no barrier waits, neither the title's nor the ones the
///   translation adds (wave64 programs in two host waves exchange through
///   them, so such programs compute wrong values). For one run that tells
///   whether a barrier is what stops the card: with it no run can stand in
///   a barrier.
///
/// Part of the translation: the shader cache keys on it (`victory-gpu`'s
/// does).
pub fn group_sync() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_GROUP_SYNC").ok().as_deref().map(str::trim) {
        Some("0") => 0,
        Some("1") => 1,
        _ => 2,
    })
}

/// `VICTORY_HW_RT=1` (off by default; being measured): hardware ray tracing.
/// The console's traversal loops of the title's ray-tracing compute programs
/// (`image_bvh64_intersect_ray`, `image_bvh_intersect_ray` pairs) are lifted
/// to DXR 1.1 `RayQuery` where every value they leave behind is accounted for
/// (`lower/rayquery.rs`); a loop that is not keeps the software traversal
/// (`intersect.rs`). The host builds the acceleration structures from the
/// title's `XboxBvhBuilder` calls (`victory-gpu` `hwrt.rs`) and reads this
/// same variable (`victory_gpu::hwrt::requested`). Not with
/// `VICTORY_BVH_BUILDER=1` (the host keeps hardware RT and says so). Part of
/// the translation: the shader cache keys on it. (Ported from
/// Leslie-d-a/VIctory-NVIDIA-HWRT 570a7f7c/61e389e0; original by dakisback2
/// 85b0b11b, ecc49d5b and 72f8316a.)
pub fn hw_rt() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_HW_RT.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT").is_some_and(|v| v == "1"))
}

/// `VICTORY_HW_RT_LIFT=0` (diagnostic, #3706; unset or any other value: the
/// loops are lifted as before): with [`hw_rt`], no traversal loop is lifted
/// to `RayQuery`, so every ray takes the software walk's forced miss
/// ([`bvh_miss`]), while the host keeps everything else of the hardware path
/// (the HLE builder, bottom/top level builds and refits, the instances'
/// remap, the index/vertex copies). It tells a device removal in the
/// structure building from one in the lifted traversal. The loops are still
/// found and counted (`lifted 0 of N`, reason `VICTORY_HW_RT_LIFT=0`). Part of
/// the translation: the shader cache keys on it when set to 0.
pub fn hw_rt_lift() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_HW_RT_LIFT.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var_os("VICTORY_HW_RT_LIFT").is_some_and(|v| v == "0"))
}

/// Whether buffer atomics of the ray-tracing structure builder stand between
/// two fences (`VICTORY_BVH_FENCES=0`: they do not). Part of the
/// translation: the shader cache keys on it.
pub fn builder_fences() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_FENCES").is_none_or(|v| v != "0"))
}

/// Whether a load by address in a program that walks the title's structures
/// takes the copy an earlier load of the same 64 KiB page found, without a
/// look in the directory of its own (`lower.rs` `memory_near`;
/// `VICTORY_MEMORY_NEAR=0`: every load looks). The same bytes are read
/// either way: the switch is for measuring what the looks cost. Part of the
/// translation: the shader cache keys on it.
pub fn memory_near() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MEMORY_NEAR").is_none_or(|v| v != "0"))
}

/// Whether the structure builder's accesses through its root views stay near
/// them, and a size in a structure's header that cannot be one counts as none
/// (`VICTORY_BVH_BOUNDS=0`: neither). Part of the translation: the shader
/// cache keys on it.
pub fn builder_bounds() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_BOUNDS").is_none_or(|v| v != "0"))
}

/// Whether ray-tracing node tests answer "no hit" and read nothing
/// (opt-in via `VICTORY_BVH_NO_HIT=1`; off by default; never active with
/// `VICTORY_BVH_BUILDER=1`).
/// Part of the translation: the shader cache keys on it (`victory-gpu`'s does).
pub fn bvh_no_hit() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        bvh_no_hit_for(
            std::env::var_os("VICTORY_BVH_NO_HIT").as_deref(),
            std::env::var_os("VICTORY_BVH_BUILDER").as_deref(),
        )
    })
}

/// Whether a ray's node test misses every node: `VICTORY_BVH_MISS=1`, and the
/// title's structure builder off (`VICTORY_BVH_BUILDER=1`, the F1 menu's ray
/// tracing: then the structures are real and the walk is the title's); and
/// always with hardware ray tracing ([`hw_rt`], `VICTORY_HW_RT=1`), whose
/// loops left unlifted would otherwise walk console structures that are never
/// written.
/// Part of the translation: the shader cache keys on it (`victory-gpu`'s
/// does), and on this, not on the switch's value alone, which stays what it
/// was when the builder is turned on.
pub fn bvh_miss() -> bool {
    lower::intersect::bvh_miss()
}

/// Test initializing the colour of unresolved glass rays when tracing is off.
pub fn clear_glass_reflection_misses() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_GLASS_MISS_CLEAR").is_some_and(|v| v == "1") && bvh_miss() && !hw_rt()
    })
}

/// The name of every `VICTORY_*` switch the translator's source reads (found
/// by `build.rs`; its tests' own among them). For whoever keys a cache on a
/// translation, to notice a switch that is not in the key yet.
pub fn switches() -> impl Iterator<Item = &'static str> {
    env!("VICTORY_SHADER_SWITCHES").split(',').filter(|n| !n.is_empty())
}

/// Pure decision for [`bvh_no_hit`], for testing.
pub(crate) fn bvh_no_hit_for(
    no_hit_env: Option<&std::ffi::OsStr>,
    builder_env: Option<&std::ffi::OsStr>,
) -> bool {
    no_hit_env.is_some_and(|v| v == "1") && builder_env.is_none_or(|v| v != "1")
}

/// The clean-up passes that run over a translated program before it is
/// written (`bitcode::opt`): a set of that module's pass bits. Every pass
/// is exact, so the switch is for telling a translator fault from a
/// clean-up fault, and for measuring what the clean-up is worth.
/// `VICTORY_SHADER_OPT`:
/// - unset: every pass except `WIDE` (`447`).
/// - `0`: none (the module as the lowering made it).
/// - a number (decimal or `0x` hex): those passes; 1 dead code, 2 constants
///   and identities, 4 one instruction for one value, 8 what a branch taken
///   says about its condition, 16 one read for one place within a block,
///   thread-private store forwarding, and non-aliasing local/shared read reuse, 32 a first-lane read of two host
///   waves without the round that asks which half has a lane (where every lane
///   has one), 64 the dwords of one console load read by one call for every
///   four (not on unless asked: `511` is every pass with it), 128 pure
///   loop-invariant code motion, 256 adjacent and read-after-read redundant
///   barrier elimination.
///
/// Part of the translation: the shader cache keys on it (`victory-gpu`'s
/// does).
pub fn shader_opt() -> u32 {
    #[cfg(test)]
    if let Some(passes) = TEST_SHADER_OPT.with(std::cell::Cell::get) {
        return passes & bitcode::opt::ALL;
    }
    static PASSES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *PASSES.get_or_init(|| parse_shader_opt(std::env::var("VICTORY_SHADER_OPT").ok().as_deref()))
}

/// Runs `f` with `shader_opt()` overridden to `passes` on the current thread
/// (tests only; restores the previous override on unwind).
#[cfg(test)]
pub(crate) fn with_shader_opt<R>(passes: u32, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<u32>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SHADER_OPT.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_SHADER_OPT.with(|c| c.replace(Some(passes)));
    let _guard = Reset(prev);
    f()
}

/// On a host whose shaders run on the console's own kind of hardware (AMD
/// RDNA, [`set_host_rdna`]): which of the console's float instructions are
/// written as the one host operation the driver makes the same instruction
/// of, instead of spelled out in operations every host agrees on.
/// `VICTORY_RDNA_FLOAT`: a set of [`rdna`]'s bits (decimal or `0x` hex); all
/// of them when it is unset, `0` none. Nothing on other hosts.
///
/// Measured on an RX 7900 XTX (a frame of the yard, replayed turn by turn with
/// and without): the title's dispatches and draws 18.4 -> 17.6 ms, 0.4 of it
/// without [`rdna::LEGACY`]. Tried and worth nothing there: `v_mad_f32` as one
/// multiply-add, a fast reciprocal, scalar buffer loads of four dwords at once,
/// a wave size for every compute program (32, 64, the console's).
///
/// Part of the translation: the shader cache keys on it ([`host_settings`]).
pub fn rdna_float() -> u32 {
    static BITS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *BITS.get_or_init(|| {
        let value = std::env::var("VICTORY_RDNA_FLOAT").ok();
        parse_set(value.as_deref(), rdna::ALL, rdna::ALL)
    })
}
