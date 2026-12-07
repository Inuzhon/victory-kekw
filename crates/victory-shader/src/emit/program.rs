use super::*;

/// Meet sites the face-relocation compute emitted, or 0 before it is translated.
pub fn defrag_meet_sites() -> u32 {
    lower::meet_sites()
}

/// Shader LDS reads and writes that received their own half-meet.
pub fn defrag_lds_sites() -> (u32, u32) {
    lower::meet_lds_sites()
}

/// Emits a program whose earlier stages already ran ([`emit_once`]). A wave64 compute program
/// that does not translate with the branches that close or leave its loops taken by each host
/// wave together ([`loops_wave`]) is tried once more without them, as before that step: the
/// underwater picture's program (`926c46bab3b86bd6`) translated before it and no longer did, so
/// its dispatch was dropped and diving showed a field of white flares (#539, #570).
pub fn emit(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    let first = emit_with_loop_retry(c, native, p, st, io, res);
    if matches!(&first, Err(ShaderError::Unsupported { what, .. }) if *what == NO_WAVE32_LOWERING)
        && native.stage == HwStage::Cs
        && native.wave64
        && lower::host_max_wave() == 32
        && matches!(native.io, crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() == 64)
        && known_write_only_kernel(c.digest)
        && std::env::var_os("VICTORY_LDS_WRITE_ONLY_OK").is_none()
        && let Ok(shader) = lds::with_known_write_only_retry(|| emit_with_loop_retry(c, native, p, st, io, res))
    {
        if std::env::var_os("VICTORY_WAVE_WHY").is_some() {
            eprintln!("WAVE64-RETRY known write-only LDS kernel: wave Some(32)");
        }
        return Ok(shader);
    }
    first
}

/// These captured compute kernels already emitted Wave32 before the strict
/// LDS analysis. Try that write-only policy only after normal lowering fails.
pub(crate) fn known_write_only_kernel(digest: [u8; 16]) -> bool {
    matches!(
        digest,
              [0x2c, 0xf2, 0x1c, 0x78, 0xc9, 0x05, 0xae, 0xb6, 0xee, 0x3a, 0xe5, 0x6d, 0xed, 0x94, 0xa6, 0xf5] // CS_Classification_Water
            | [0x49, 0x98, 0xaa, 0xd0, 0x74, 0x54, 0x01, 0x59, 0x85, 0x96, 0x0a, 0x4e, 0x1f, 0x56, 0x67, 0x85] // CS_ProjDecalReduceClassification_Scalarized
            | [0xc0, 0xf4, 0xa2, 0x3c, 0xaa, 0xa3, 0xe2, 0x34, 0xdc, 0xac, 0x7c, 0x40, 0x4c, 0x57, 0x48, 0x57] // CS_Tree_BatchCull
            | [0xfa, 0xf2, 0xf5, 0x39, 0xe1, 0x4d, 0x98, 0x63, 0x1b, 0x0b, 0xd8, 0x4a, 0x99, 0xbd, 0x3b, 0x83] // CS_VarianceFilterAlpha
            | [0x6a, 0xc0, 0x3a, 0x0d, 0xa9, 0xb6, 0x80, 0x0d, 0xac, 0x87, 0x42, 0x32, 0x9d, 0x4f, 0x84, 0x82] // CS_Tree_BatchCull_ImposterOnly
            | [0xd3, 0x2c, 0xbc, 0xbf, 0xff, 0x6a, 0x0c, 0x04, 0x80, 0xb5, 0x06, 0xd8, 0xf7, 0xd6, 0x58, 0xf9] // CS_CollisionRaytraced
    )
}

pub(crate) fn emit_with_loop_retry(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    let first = emit_once(c, native, p, st, io, res);
    if !matches!(first, Err(ShaderError::Unsupported { .. })) || !loops_wave(native) {
        return first;
    }
    LOOPS_OFF.with(|off| off.set(true));
    let again = emit_once(c, native, p, st, io, res);
    LOOPS_OFF.with(|off| off.set(false));
    match again {
        Ok(shader) => {
            if std::env::var_os("VICTORY_WAVE_WHY").is_some() {
                eprintln!("WAVE-LOOPS left out: the program translates without them");
            }
            Ok(shader)
        }
        Err(_) => first,
    }
}

/// One try of [`emit`].
pub(crate) fn emit_once(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    let strict = emit_strict(c, native, p, st, io, res);
    // A wave64 program left at 64 lanes on a 32-lane host is dropped: try it once more with
    // the LDS write-only shortcut, the rule before #43 ([`lds::with_last_resort`]).
    let refused = |r: &Result<HostShader, ShaderError>| {
        matches!(r, Err(ShaderError::Unsupported { what, .. }) if *what == "no wave32 lowering for this wave64 program")
            && lower::host_max_wave() == 32
    };
    // First the wave-wide form ([`widen`]), which the listed scene kernels already take: tried
    // only for a program that would be dropped, so none that translates changes.
    let strict = if refused(&strict) && wide_fallback_on() && !lower::wide_fallback_skipped() && std::env::var_os("VICTORY_WAVE_WIDE").is_none() {
        let wide = with_wide_fallback(|| emit_strict(c, native, p, st, io, res));
        if wide.is_ok() { wide } else { strict }
    } else {
        strict
    };
    if refused(&strict) && lower::last_resort_wanted() {
        return match lds::with_last_resort(|| emit_strict(c, native, p, st, io, res)) {
            Ok(shader) => Ok(shader),
            Err(_) => strict,
        };
    }
    strict
}

/// Runs `f` (a translation) with the wave-wide form on, as `VICTORY_WAVE_WIDE=1` has it for
/// every program.
pub(crate) fn with_wide_fallback<T>(f: impl FnOnce() -> T) -> T {
    let before = WIDE_FALLBACK.replace(true);
    let out = f();
    WIDE_FALLBACK.set(before);
    out
}

/// `VICTORY_WAVE_WIDE_FALLBACK=0`: a wave64 compute program no other form lowers on a 32-lane
/// host is dropped. On (the default), it is tried in the wave-wide form, as the listed scene
/// kernels are: 77 of the 79 the title's set had refused translate so (the screen probes and
/// their gather, the shadow and decal classification, the TAA and reflection resolves, the
/// particles; 2026-11-28). Unlike `VICTORY_WAVE_WIDE=1`, the programs that translate without it
/// are left as they are (that switch lost the card on two of those).
pub(crate) fn wide_fallback_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAVE_WIDE_FALLBACK").is_none_or(|v| v != "0"))
}

pub(crate) fn emit_strict(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    st: &structure::Structured,
    io: &io::Io,
    res: &resource::Resources,
) -> Result<HostShader, ShaderError> {
    // (what an earlier program's lowering on this thread left behind)
    lower::take_needs();
    let original = emit_program(c, native, p, st, io, res);
    // A console wave64 compute program on a host of 32-lane waves that
    // still needs 64 lanes, or whose cross-lane code sits where not every
    // lane runs: once more with its early-outs left out
    // ([`ir::without_early_outs`]), which is what usually keeps the whole
    // body from being a block every lane runs.
    let stuck = match &original {
        Ok((_, wave)) => *wave == Some(64),
        Err(ShaderError::Unsupported { what, .. }) => lower::needs_every_lane(what),
        Err(_) => false,
    };
    // (a mask with lanes elsewhere is only helped by the exact forms: not by each half-wave
    // on its own)
    let exact_only = matches!(&original, Err(ShaderError::Unsupported { what, .. }) if *what == lower::MASK_ELSEWHERE);
    if stuck && native.stage == HwStage::Cs && native.wave64 && lower::host_max_wave() == 32 {
        let why = std::env::var_os("VICTORY_WAVE_WHY").is_some();
        if why {
            // (the digest names the program in `scene_kernel` below)
            eprintln!("WAVE64-SHADER digest={:02x?}", c.digest);
        }
        let report = |what: &str, r: &Result<(HostShader, Option<u32>), ShaderError>| {
            if why {
                match r {
                    Ok((_, wave)) => eprintln!("WAVE64-RETRY {what}: wave {wave:?}"),
                    Err(e) => eprintln!("WAVE64-RETRY {what}: {e}"),
                }
            }
        };
        let done = |r: &Result<(HostShader, Option<u32>), ShaderError>| matches!(r, Ok((_, wave)) if *wave != Some(64));
        let try_fold = || {
            let r = folded(c, native, why);
            if why {
                match &r {
                    Ok(_) => eprintln!("WAVE64-RETRY folded: wave Some(32)"),
                    Err(e) => eprintln!("WAVE64-RETRY folded: {e}"),
                }
            }
            r
        };
        // Each host wave as a wave of its own (`lower::with_local_waves`),
        // for programs still stopped where not every lane runs.
        let local_on = std::env::var_os("VICTORY_WAVE_LOCAL").is_none_or(|v| v != "0");
        // Where the wave operations are the allocation idiom
        // ([`lower::wave_local`]) that is exact. Other programs are taken
        // the same way last of all, each half-wave giving its own results
        // (approximate: a tile-wide result becomes two half-tile ones);
        // `VICTORY_WAVE_LOCAL=idiom` refuses those instead.
        let strict = std::env::var_os("VICTORY_WAVE_LOCAL").is_some_and(|v| v == "idiom");
        let idiom = |p: &ir::Program, st: &structure::Structured| match lower::wave_local(p, st) {
            Ok(()) => true,
            Err((offset, what)) => {
                if why {
                    eprintln!("WAVE64-RETRY local waves: not the allocation idiom at {offset:#x}: {what}");
                }
                false
            }
        };
        // The program in two other forms: without its early-outs, and
        // without any branch that only skips code no lane is left for.
        let form = |label: &str, p: Option<ir::Program>| {
            let Some(p) = p else {
                if why {
                    eprintln!("WAVE64-FORM {label}: ir returned None");
                }
                return None;
            };
            let st = match structure::structure(&p) {
                Ok(st) => st,
                Err(e) => {
                    if why {
                        eprintln!("WAVE64-FORM {label}: structure failed: {e}");
                    }
                    return None;
                }
            };
            let io = match io::raise(&p, native) {
                Ok(io) => io,
                Err(e) => {
                    if why {
                        eprintln!("WAVE64-FORM {label}: io::raise failed: {e}");
                    }
                    return None;
                }
            };
            let res = match resource::track(&p, &native.layout, native.stage, Some(&st)) {
                Ok(res) => res,
                Err(e) => {
                    if why {
                        eprintln!("WAVE64-FORM {label}: resource::track failed: {e}");
                    }
                    return None;
                }
            };
            Some((p, st, io, res))
        };
        let forms = [
            ("without early-outs", form("without early-outs", ir::without_early_outs(p))),
            ("without skips", form("without skips", ir::without_skips(p, false))),
        ];
        // A wave reduction or first-lane read that wants the two host waves together where a
        // per-lane branch has them apart: a group of one console wave can take that branch
        // wave-wide (below), both halves reaching the exchange's barrier. The form without
        // skips is where those two water programs (`CS_TransmissionVolumetrics` and
        // `_VolumePortalsOnly`) stop; the form with scalars followed is where the two liquid
        // trail programs (`CS_SpawnLiquidTrail_SampleDecalRaycastTriangleTest` and `_Nodes`)
        // stop. A missing `VICTORY_WAVE_WIDE` lets these choose it; an explicit `0` or `1`
        // decides for every program.
        let mut without_skips_masked = false;
        for (name, f) in &forms {
            if let Some((p, st, io, res)) = f {
                let again = emit_program(c, native, p, st, io, res);
                report(name, &again);
                if *name == "without skips" {
                    without_skips_masked = matches!(&again, Err(ShaderError::Unsupported { what, .. }) if lower::masked_halves(what));
                }
                if done(&again) {
                    return again.map(|(shader, _)| shader);
                }
            }
        }
        // (the whole group is the one console wave: both of its host waves take the branch)
        let one_wave = matches!(&native.io, crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() == 64);
        // Off unless asked for (`VICTORY_WAVE_WIDE=1`), for a console wave run as two host
        // waves: this form puts group barriers inside branches and loops, and runs 121-124
        // lost the card in a submission of two programs that had just moved to it
        // (`ptfx_CS_lightAtlas_Sprite` and `_Trail`). The 32-lane programs' form below, which
        // has no barrier, stays on. A group of one console wave (`one_wave`) takes it too
        // when a form without skips stops at a masked reduction or first-lane read: both
        // host waves are the whole group, so every thread reaches the exchange's barrier.
        // (Only with the variable unset: `VICTORY_WAVE_WIDE=0` turns this path off too.)
        let wide_option = std::env::var_os("VICTORY_WAVE_WIDE");
        // Both archived kernels use one logical wave per group and have
        // validated wave32 PSOs on RTX. Explicit policy wins.
        // The volumetric light's two tiled programs (`CS_TransmissionVolumetrics_Tiled`
        // and `_Tiled_LocalLights`, the game, build 1.0.2.1) are of that shape too: groups of 64,
        // an LDS read and write in one lane-branch region, so no other form translates
        // them on 32-lane hosts and their dispatches were dropped (no volumetric light
        // or fog on NVIDIA). Widened, they translate (4 and 7 branches taken wave-wide).
        // The underwater one (`CS_TransmissionVolumetricsSubmerged`) likewise (29 branches).
        // The triangle clip's heap defragmentation (`vfx_triangleClip:CS_DefragHeap_
        // ComputeRelocations`, groups of 128) holds two console waves, which walk the heap
        // each its own way: their host waves meet per console wave ([`widen`]). (Its
        // `CS_CollectTriangles_Meshlets`, groups of 1024, does not fit that way: its own LDS
        // is the host group's whole 32 KiB.)
        let threads = match &native.io {
            crate::native::StageIo::Cs(cs) => cs.threads.iter().product::<u32>(),
            _ => 0,
        };
        let scene_kernel = wide_by_default(&c.digest, threads);
        // The preferred build validates this one additional 64-thread water
        // lighting program with its wave-wide route. Keep it isolated for a
        // matched trial on this renderer, where the lowering has diverged.
        let water_portals = std::env::var_os("VICTORY_WATER_VOLUME_PORTALS").is_some_and(|v| v == "1")
            && c.digest == [0x4f, 0xa5, 0x83, 0x20, 0xd7, 0x61, 0xbf, 0x55, 0x81, 0x20, 0xf9, 0x2c, 0x19, 0xd3, 0x84, 0xaa]
            && threads == 64;
        let wide_on = WIDE_FALLBACK.get() || wide_option.as_ref().map_or(scene_kernel || water_portals, |v| v == "1");
        // CS_DefragHeap_ComputeRelocations: a group of two console waves. Its
        // divergent LDS is read and written in one region, so it only lowers
        // once that region is taken by both halves of a wave. The other wave
        // of the group does not wait (`with_half_meets`). Not the global switch.
        // `VICTORY_DEFRAG=0` leaves this compute untranslated, so its dispatches
        // are dropped and a run can be compared with one where it executes.
        let defrag_off = std::env::var_os("VICTORY_DEFRAG").is_some_and(|v| v == "0");
        let defrag = !defrag_off
            && c.digest
                == [
                    0x50, 0xcf, 0x28, 0x32, 0x8b, 0x58, 0x05, 0x3d, 0xa8, 0x9a, 0x8d, 0xa0, 0x1a,
                    0xa1, 0x23, 0xc6,
                ];
        // A single guest wave can iterate an active-lane loop until both host
        // halves have finished. The precise latch and convergence conditions
        // for the driver compute route are checked by widen().
        let driver_loop = wide_option.is_none()
            && c.part(FourCC::DXIL).is_none()
            && c.part(FourCC::ACCC).is_some()
            && matches!(&original, Err(ShaderError::Unsupported { what, .. })
                if *what == lower::DIVERGENT_MASK_EXCHANGE);
        // The reservation idiom through the program's own shared memory (`ds_add_rtn_u32`;
        // the two trail-attachment programs `vfx_proj_decal_trail:
        // CS_UpdateProjDecalTrailAttachment_8780f578` and `_Nodes`): the wave's first lane
        // adds the count of a console-wide ballot to the program's shared counter, and every
        // lane takes the counter's old value plus its prefix. `wave_local` refuses it (the
        // reservation is no buffer atomic, [`lower::wave_count_as_data`]), and the forms keep
        // 64-lane waves (the shared memory sits in one lane-branch region with its reads). A
        // group of one console wave takes the branches wave-wide instead ([`widen`]): both
        // host waves reach every shared-memory barrier, and the ballot, the count and the
        // prefix over it stay the console's.
        // (`f38f83439083b9ef` matches the shape too; its widened translation is not proven
        // yet, so it stays out until its own task — an explicit `VICTORY_WAVE_WIDE=1` still
        // reaches it. The trace-shadow family's count-as-data refusals are groups of several
        // console waves, which a wave-wide branch would hold apart.)
        const SHARED_COUNTER_UNPROVEN: [u8; 16] =
            [0x61, 0x17, 0x29, 0x40, 0xe7, 0x2a, 0x47, 0xc7, 0x7a, 0xd1, 0xe2, 0x6d, 0x9d, 0xed, 0x0a, 0xf1];
        let shared_counter = one_wave
            && !matches!(c.digest, SHARED_COUNTER_UNPROVEN)
            && matches!(lower::wave_local(p, st), Err((_, what)) if lower::wave_count_as_data(what));
        // The one-console-wave group's own forms choosing the wave-wide branches, unless the
        // variable says otherwise (an explicit `0` keeps them out).
        let mut deep_masked = false;
        // Single-wave64 compute groups (`threads == 64`): widening forward
        // branches that are outside any divergent (per-lane) loop never puts a
        // barrier inside a divergent loop and keeps both 32-lane halves in
        // lockstep. This prevents critical 64-lane shaders such as
        // `CS_GenerateShaderBinOffsets` and `CS_IrradianceCache_IntegrateIrradianceSH`
        // from falling back to `local waves (APPROXIMATE, any mask)`, which
        // breaks cross-half prefix sums, LDS reductions, and lane-63 broadcasts.
        // `VICTORY_SAFE_SINGLE_WAVE=0` leaves these to the forms before #1006 (a test while
        // foliage flickered in the combined build only, 2026-11-28).
        let safe_single_wave = wide_option.is_none()
            && std::env::var_os("VICTORY_SAFE_SINGLE_WAVE").is_none_or(|v| v != "0")
            && !wide_on
            && !driver_loop
            && !lower::wide_fallback_skipped()
            && matches!(native.io, crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() == 64);
        // exact first: each host wave on its own where that is exact (the idiom, every
        // form; no barriers), then the other exact forms; then approximate
        for exact in [true, false] {
            if !exact {
                // Before the forms that cost group barriers (deep skips, wave-wide branches)
                // and the approximate ones, the program folded: foliage flickered from an
                // empty shader cache with folding off and those forms taken (v2026.11.29.02).
                // `VICTORY_WAVE_FOLDED=0` leaves this out.
                if !crate::fold::enabled() && crate::fold::last_resort() && fold_named(c) {
                    let r = folded(c, native, why);
                    if why {
                        match &r {
                            Ok(_) => eprintln!("WAVE64-RETRY folded (before wave-wide): wave Some(32)"),
                            Err(e) => eprintln!("WAVE64-RETRY folded (before wave-wide): {e}"),
                        }
                    }
                    if let Ok(shader) = r {
                        return Ok(shader);
                    }
                }
                // Before anything approximate, the exact forms that cost group barriers.
                // Every skip left out that the code after it cannot see
                // ([`ir::without_skips`], `deep`): most of the body is then code every
                // lane runs, where the two host waves can exchange.
                // (`VICTORY_WAVE_DEEP_SKIPS=0` and `VICTORY_WAVE_WIDE=0` turn the two off.)
                let deep_on = std::env::var_os("VICTORY_WAVE_DEEP_SKIPS").is_none_or(|v| v != "0");
                let deep = if deep_on { form("without skips, scalars followed", ir::without_skips(p, true)) } else { None };
                if let Some((p, st, io, res)) = &deep {
                    let again = emit_program(c, native, p, st, io, res);
                    report("without skips, scalars followed", &again);
                    deep_masked = matches!(&again, Err(ShaderError::Unsupported { what, .. }) if lower::masked_halves(what));
                    if done(&again) {
                        return again.map(|(shader, _)| shader);
                    }
                }
                // Two console lanes per host lane (`crate::fold`) before `widen`:
                // exact 64-lane semantics without wave-wide barrier transformations
                // that break reflections/screen-probe passes (`WIDE_SKIP_DEFAULT`),
                // capped to 255 host VGPRs so >126-VGPR shaders do not spill to VRAM.
                if crate::fold::enabled() && fold_named(c) && crate::fold::fits_host_regs(native.vgprs)
                    && let Ok(shader) = try_fold()
                {
                    return Ok(shader);
                }
                // Still stopped where not every lane runs: the per-lane branches around
                // those places taken as the console takes them, by the whole wave at once
                // ([`widen`]), at two group barriers per such branch.
                // DRED stopped at indirect dispatches of these two light-atlas programs
                // on RTX 3060 with automatic widening. Keep their local-wave translations.
                // An explicit WIDE=1 remains available to reproduce the issue.
                const LIGHT_ATLAS_SPRITE: [u8; 16] =
                    [0x92, 0x32, 0x87, 0x56, 0x09, 0x1f, 0x4d, 0xd7, 0x62, 0x49, 0x4d, 0xc0, 0x7e, 0x8d, 0x80, 0xac];
                const LIGHT_ATLAS_TRAIL: [u8; 16] =
                    [0xcb, 0xa7, 0x9e, 0xd7, 0xe1, 0xb4, 0xe5, 0x27, 0x3f, 0xa4, 0x89, 0x5a, 0x50, 0x2c, 0xef, 0x0a];
                let auto_wide = wide_option.is_none()
                    && one_wave
                    && !matches!(c.digest, LIGHT_ATLAS_SPRITE | LIGHT_ATLAS_TRAIL)
                    && (without_skips_masked || deep_masked || shared_counter);
                if wide_on || driver_loop || defrag || safe_single_wave || auto_wide {
                    let bases = [
                        deep.as_ref().map(|f| &f.0),
                        forms[1].1.as_ref().map(|f| &f.0),
                        forms[0].1.as_ref().map(|f| &f.0),
                        Some(p),
                    ];
                    if let Some(base) = bases.into_iter().flatten().next() {
                        let mode = if wide_on || defrag {
                            WidenMode::All
                        } else if driver_loop {
                            WidenMode::DriverLoop
                        } else {
                            WidenMode::SafeSingleWave
                        };
                        let again = if defrag {
                            lower::with_half_meets(|| widen(c, native, base, why, mode, wide_on))
                        } else {
                            widen(c, native, base, why, mode, wide_on)
                        };
                        report("wave-wide branches", &again);
                        if done(&again) {
                            return again.map(|(shader, _)| shader);
                        }
                    }
                }
                if strict {
                    break;
                }
            }
            if !local_on || exact_only {
                continue;
            }
            for (name, f) in &forms {
                if let Some((p, st, io, res)) = f
                    && idiom(p, st) == exact
                {
                    let local = lower::with_local_waves(|| emit_program(c, native, p, st, io, res));
                    report(&format!("local waves ({}), {name}", if exact { "idiom" } else { "APPROXIMATE" }), &local);
                    if done(&local) {
                        return local.map(|(shader, _)| shader);
                    }
                }
            }
            if idiom(p, st) == exact {
                let local = lower::with_local_waves(|| emit_program(c, native, p, st, io, res));
                report(if exact { "local waves (idiom)" } else { "local waves (APPROXIMATE)" }, &local);
                if done(&local) {
                    return local.map(|(shader, _)| shader);
                }
            }
        }
        if local_on && !exact_only {
            // Last: every mask and lane read per host wave.
            if !strict {
                for (name, f) in &forms {
                    if let Some((p, st, io, res)) = f {
                        let local = lower::with_local_waves_any(|| emit_program(c, native, p, st, io, res));
                        report(&format!("local waves (APPROXIMATE, any mask), {name}"), &local);
                        if done(&local) {
                            return local.map(|(shader, _)| shader);
                        }
                    }
                }
                let local = lower::with_local_waves_any(|| emit_program(c, native, p, st, io, res));
                report("local waves (APPROXIMATE, any mask)", &local);
                if done(&local) {
                    return local.map(|(shader, _)| shader);
                }
            }
        }
        // Last of all, for a program of several console waves to a group that no other form
        // takes: the wave-wide branches with the two host waves of each console wave meeting on
        // their own ([`lower::pair`]), which is what lets the group's other console waves take
        // those branches another way. Only here (the digests above and `VICTORY_WAVE_WIDE=1`
        // keep their place): every form that translated before comes out as it did, and a
        // program reaches this one only when none does. `VICTORY_WAVE_PAIR=0` leaves it out,
        // and so does `VICTORY_WAVE_WIDE=0`, which turns the wave-wide forms off.
        let several = matches!(native.io, crate::native::StageIo::Cs(cs)
            if cs.threads.iter().product::<u32>() > 64 && cs.threads.iter().product::<u32>() % 64 == 0);
        let wide_off = wide_option.as_ref().is_some_and(|v| v == "0");
        if several && !wide_on && !wide_off && lower::pair::pair_allowed() {
            let deep_on = std::env::var_os("VICTORY_WAVE_DEEP_SKIPS").is_none_or(|v| v != "0");
            let deep = if deep_on { form("without skips, scalars followed", ir::without_skips(p, true)) } else { None };
            let bases = [
                deep.as_ref().map(|f| &f.0),
                forms[1].1.as_ref().map(|f| &f.0),
                forms[0].1.as_ref().map(|f| &f.0),
                Some(p),
            ];
            if let Some(base) = bases.into_iter().flatten().next() {
                let again = widen(c, native, base, why, WidenMode::All, true);
                report("wave-wide branches, halves meeting on their own", &again);
                if done(&again) {
                    return again.map(|(shader, _)| shader);
                }
            }
        }
        if crate::fold::enabled() && fold_named(c) && !crate::fold::fits_host_regs(native.vgprs)
            && let Ok(shader) = try_fold()
        {
            return Ok(shader);
        }
        // Folding is off by default for what it costs in card time, but a program no
        // other form takes was left untranslated and its dispatches dropped (three
        // compute programs in v2026.11.29.02, and foliage flickered from an empty
        // shader cache). Those few are folded after all; `VICTORY_WAVE_FOLDED=0`
        // leaves them out.
        if !crate::fold::enabled() && crate::fold::last_resort() && fold_named(c) {
            let r = folded(c, native, why);
            if why {
                match &r {
                    Ok(_) => eprintln!("WAVE64-RETRY folded (last resort): wave Some(32)"),
                    Err(e) => eprintln!("WAVE64-RETRY folded (last resort): {e}"),
                }
            }
            if let Ok(shader) = r {
                return Ok(shader);
            }
        }
    }
    // SCC of a mask operation joined with a scalar test behind a per-lane skip (the 32-lane
    // trace programs): right once the wave takes that skip together ([`widen`]; the
    // lowering has named the skipped blocks).
    let original = match original {
        Err(ShaderError::Unsupported { what, .. })
            if native.stage == HwStage::Cs
                && what == lower::LANE_MASK
                && std::env::var_os("VICTORY_WAVE_WIDE").is_none_or(|v| v != "0") =>
        {
            let again = widen(c, native, p, std::env::var_os("VICTORY_WAVE_WHY").is_some(), WidenMode::All, false);
            match again {
                Ok(_) => again,
                Err(_) => emit_program(c, native, p, st, io, res),
            }
        }
        other => other,
    };
    let supported = |(shader, wave): (HostShader, Option<u32>)| {
        if too_wide(wave) {
            Err(ShaderError::Unsupported {
                offset: 0,
                what: NO_WAVE32_LOWERING,
            })
        } else {
            Ok(shader)
        }
    };
    let original = original.and_then(supported);
    // Retry unsupported programs only. Threading can separate an unknown
    // register value from its apparent use on a mutually exclusive path.
    if !matches!(original, Err(ShaderError::Unsupported { .. })) {
        return original;
    }
    let edges = threading::constant_edges(p, st);
    if edges.is_empty() {
        return original;
    }
    let p = ir::thread_edges(p, &edges)?;
    let st = structure::structure(&p)?;
    let io = io::raise(&p, native)?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
    emit_program(c, native, &p, &st, &io, &res).and_then(supported)
}

/// Checks whether widening `more` for exchanges in `needs` is deadlock-free for
/// a single-wave64 group (`threads == 64`):
/// 1. Every branch in `more` is strictly forward in RPO (never widens a loop latch).
/// 2. Every natural loop (defined by a back-edge `latch -> header` with
///    `rpo[header] <= rpo[latch]`) that contains any block in `needs` or `more`
///    is reducible and has ONLY strictly uniform exits and back-edges
///    (`Atom::Uniform` only, no `wave_any`, no `End`/`Indirect`).
pub(crate) fn safe_single_wave_widen(
    p: &ir::Program,
    st: &structure::Structured,
    rpo: &[usize],
    needs: &[usize],
    more: &[usize],
    why: bool,
) -> bool {
    let n = p.blocks.len();
    // 1. Reject any widened branch that is a back-edge.
    for &b in more {
        if matches!(
            p.blocks[b].exit,
            ir::Exit::Branch { taken, not_taken } if rpo[taken] <= rpo[b] || rpo[not_taken] <= rpo[b]
        ) {
            if why {
                eprintln!("WAVE64-WIDE stopped: back-edge branch B{b} in safe single-wave mode");
            }
            return false;
        }
    }

    // Build adjacency + reverse adjacency + collect back-edges.
    let mut succ = vec![Vec::new(); n];
    let mut pred = vec![Vec::new(); n];
    let mut back_edges = Vec::new();
    for (b, blk) in p.blocks.iter().enumerate() {
        if rpo[b] == usize::MAX {
            continue;
        }
        match blk.exit {
            ir::Exit::Jump(t) => {
                succ[b].push(t);
                pred[t].push(b);
                if rpo[t] <= rpo[b] {
                    back_edges.push((b, t));
                }
            }
            ir::Exit::Branch { taken, not_taken } => {
                succ[b].push(taken);
                succ[b].push(not_taken);
                pred[taken].push(b);
                pred[not_taken].push(b);
                if rpo[taken] <= rpo[b] {
                    back_edges.push((b, taken));
                }
                if rpo[not_taken] <= rpo[b] {
                    back_edges.push((b, not_taken));
                }
            }
            ir::Exit::End | ir::Exit::Indirect => {}
        }
    }

    if back_edges.is_empty() {
        return true;
    }

    let is_strictly_uniform = |u: usize| -> bool {
        match st.exits[u] {
            structure::LaneExit::Jump(_) => true,
            structure::LaneExit::Branch { when, .. } => {
                st.wave_any[u].is_none()
                    && st
                        .bools
                        .support(when)
                        .iter()
                        .all(|a| matches!(a, structure::Atom::Uniform(_)))
            }
            structure::LaneExit::End | structure::LaneExit::Indirect => false,
        }
    };

    // 2. For every back-edge `latch -> header`, compute its natural loop body.
    //    If it contains any block of `needs` or `more`, require reducibility
    //    and strictly uniform back-edges / exits.
    let mut in_loop = vec![false; n];
    let mut stack = Vec::new();
    for &(latch, header) in &back_edges {
        in_loop.fill(false);
        in_loop[header] = true;
        stack.clear();
        if !in_loop[latch] {
            in_loop[latch] = true;
            stack.push(latch);
        }
        while let Some(v) = stack.pop() {
            for &pr in &pred[v] {
                if !in_loop[pr] {
                    in_loop[pr] = true;
                    stack.push(pr);
                }
            }
        }
        let touches = needs.iter().chain(more.iter()).any(|&b| in_loop[b]);
        if !touches {
            continue;
        }
        // Check every block in this natural loop.
        for u in 0..n {
            if !in_loop[u] {
                continue;
            }
            // No irreducible entry from outside the loop into a non-header block.
            if u != header && pred[u].iter().any(|&pr| !in_loop[pr]) {
                if why {
                    eprintln!("WAVE64-WIDE stopped: irreducible loop H=B{header} entry at B{u}");
                }
                return false;
            }
            // No early program end / indirect exit inside the loop.
            if matches!(st.exits[u], structure::LaneExit::End | structure::LaneExit::Indirect) {
                if why {
                    eprintln!("WAVE64-WIDE stopped: end/indirect inside loop H=B{header} at B{u}");
                }
                return false;
            }
            // Any block exiting the loop or taking a back-edge must be strictly uniform.
            let exits_or_back = succ[u].iter().any(|&t| !in_loop[t] || rpo[t] <= rpo[u]);
            if exits_or_back && !is_strictly_uniform(u) {
                if why {
                    let nm = p.blocks[u].insts.last().map_or("?", |i| i.name());
                    eprintln!(
                        "WAVE64-WIDE stopped: non-uniform loop control at B{u}({nm}) in loop H=B{header}..B{latch}"
                    );
                }
                return false;
            }
        }
    }
    true
}
