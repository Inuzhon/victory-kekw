use super::*;

/// Whether a folded program's instruction relies on the console wave's lanes running
/// together: an LDS access (not a lane swizzle or permute, which no memory carries) or a
/// group barrier.
pub(crate) fn shares_lanes(i: &ir::Inst) -> bool {
    let n = i.name();
    n == "s_barrier"
        || matches!(i.fields, crate::gfx10::Fields::Ds { .. }) && !(n.starts_with("ds_swizzle") || n.contains("permute"))
}

/// The branches a folded program takes wave-wide (see `folded`): every branch on a lane mask
/// when the program uses LDS or group barriers, else none.
pub(crate) fn wave_wide_branches(p: &ir::Program, st: &structure::Structured) -> std::collections::HashSet<usize> {
    if !p.blocks.iter().flat_map(|b| &b.insts).any(shares_lanes) {
        return std::collections::HashSet::new();
    }
    (0..p.blocks.len()).filter(|&b| st.wave_any.get(b).copied().flatten().is_some()).collect()
}

/// Whether the console code sets EXEC to every lane (`s_or_saveexec_b64 s[0:1], -1`,
/// `s_mov_b64 exec, -1`): lanes that left come back.
pub(crate) fn widens_exec(native: &NativeProgram) -> bool {
    use crate::gfx10::{Fields, Operand};
    let code = native.patched_code();
    let Ok(list) = crate::gfx10::decode(&code) else { return false };
    list.iter().any(|i| {
        let Some(name) = i.name() else { return false };
        let Fields::Sop { dst, src, .. } = i.fields(true) else { return false };
        // (-1 is the inline constant 193)
        src.iter().any(|s| matches!(s, Operand::Const(193)))
            && (name.contains("saveexec") || matches!(dst, Some(Operand::Scalar { code: 126, .. })))
    })
}

pub(crate) fn fold_named(c: &Container) -> bool {
    type Texts = std::sync::OnceLock<Option<Vec<String>>>;
    static ONLY: Texts = std::sync::OnceLock::new();
    static SKIP: Texts = std::sync::OnceLock::new();
    let texts = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| v.split(',').map(str::trim).filter(|t| !t.is_empty()).map(String::from).collect::<Vec<_>>())
    };
    let holds = |list: &Vec<String>| {
        list.iter().any(|t| {
            let t = t.as_bytes();
            c.parts.iter().any(|p| p.data.windows(t.len()).any(|w| w == t))
        })
    };
    let only = ONLY.get_or_init(|| texts("VICTORY_WAVE_FOLDED_ONLY"));
    let skip = SKIP.get_or_init(|| {
        texts("VICTORY_WAVE_FOLDED_SKIP").or_else(|| Some(UNFOLDED_BY_DEFAULT.iter().map(|t| t.to_string()).collect()))
    });
    only.as_ref().is_none_or(holds) && !skip.as_ref().is_some_and(holds)
}

/// `native` (a console wave64 compute program) folded for a host of 32-lane waves
/// ([`crate::fold`]): the wave32 program the rewrite makes, through every stage as any
/// wave32 program goes (its own retries included).
pub(crate) fn folded(c: &Container, native: &NativeProgram, why: bool) -> Result<HostShader, ShaderError> {
    let (f, info) = crate::fold::fold(native).map_err(|(offset, what)| ShaderError::Unsupported { offset, what })?;
    if why {
        eprintln!(
            "WAVE64-FOLD {} console VGPRs, {} host threads per group, {} bytes of code",
            info.console_vgprs,
            info.host_threads,
            f.code.len()
        );
    }
    // `VICTORY_FOLD_DUMP=<folder>` (with `VICTORY_WAVE_WHY`): the folded code as text
    if why && let Some(dir) = std::env::var_os("VICTORY_FOLD_DUMP") {
        let mut text = String::new();
        for i in crate::gfx10::decode(&f.code).unwrap_or_default() {
            let words: Vec<String> = i.words.iter().map(|w| format!("{w:08X}")).collect();
            text.push_str(&format!("{:06x}: {:<28} {}
", i.offset, words.join(" "), i.text(false)));
        }
        let name = c.digest.iter().take(8).map(|b| format!("{b:02x}")).collect::<String>();
        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{name}.fold.txt")), text);
    }
    let p = crate::spill::build(&f)?;
    // The folded code's EXEC branches (`s_cbranch_execz` / `_execnz` on the console wave's
    // EXEC), which the wave takes together where it must (`structure_wide`), as the console
    // does: one host wave is one console wave.
    let exec_branches: std::collections::HashSet<usize> = p
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            matches!(b.exit, ir::Exit::Branch { .. })
                && b.insts.last().is_some_and(|i| matches!(i.name(), "s_cbranch_execz" | "s_cbranch_execnz"))
        })
        .map(|(i, _)| i)
        .collect();
    // ... and, in a program with LDS or barriers, every other branch on a lane mask too (SCC
    // of a mask operation, VCC), which that structure names
    let wide_exec = |what: &str| {
        if why {
            eprintln!("WAVE64-FOLD {what}: {} EXEC branches taken wave-wide", exec_branches.len());
        }
        match structure::structure_wide(&p, &exec_branches) {
            Ok(st) => {
                let more = wave_wide_branches(&p, &st);
                if more.is_subset(&exec_branches) {
                    Ok(st)
                } else {
                    let all: std::collections::HashSet<usize> = exec_branches.union(&more).copied().collect();
                    if why {
                        eprintln!("WAVE64-FOLD LDS or barriers: {} lane-mask branches taken wave-wide", all.len());
                    }
                    structure::structure_wide(&p, &all)
                }
            }
            e => e,
        }
    };
    // A lane that an EXEC branch takes elsewhere per lane (`v_cmpx`, then `s_cbranch_execz` to
    // the end) is gone for the rest of the host's program; a console wave that sets EXEC to
    // every lane again (`s_or_saveexec_b64 s[0:1], -1` before a wave OR, `CS_HairTileClassify`)
    // runs it on and reads it (`v_readlane_b32 s4, v2, 0`): such a program takes its EXEC
    // branches wave-wide. So does one whose lanes would decide them on conditions over both
    // halves' compares too large to follow.
    let st = if widens_exec(native) {
        wide_exec("EXEC set to every lane again")
    } else {
        match structure::structure(&p) {
            Err(ShaderError::Isa { reason: "lane conditions too large", .. }) => wide_exec("lane conditions too large"),
            // Branches on lane masks are the wave's on the console: all 64 lanes write LDS before
            // any reads it, and every thread of the group reaches a group barrier. Taken per lane
            // the host may run divergent paths of one wave at different times (LDS exchanged
            // between them races) and keeps a barrier in a per-lane region as a fence only.
            // A program that uses LDS or barriers takes every branch on a lane mask wave-wide,
            // which one host wave per console wave makes exact. (Only the branches around
            // barriers: in game the opening cutscene's lights went dark.)
            Ok(st) => {
                let wide = wave_wide_branches(&p, &st);
                if wide.is_empty() {
                    Ok(st)
                } else {
                    if why {
                        eprintln!("WAVE64-FOLD LDS or barriers: {} lane-mask branches taken wave-wide", wide.len());
                    }
                    structure::structure_wide(&p, &wide)
                }
            }
            Err(e) => Err(e),
        }
    };
    let res = resource::track(&p, &f.layout, f.stage, st.as_ref().ok())?;
    let io = io::raise(&p, &f)?;
    let st = st?;
    lower::with_folded(|| emit(c, &f, &p, &st, &io, &res))
}

/// `p` (a console wave64 compute program on a host of 32-lane waves) with the per-lane
/// branches around its cross-lane code taken wave-wide ([`structure::structure_wide`]): the
/// lowering names the blocks where the two host waves must meet and could not
/// (`lower::take_needs`), the branches whose regions hold them are widened, and so on until
/// it translates or a branch cannot be widened. Where a thread group is several console
/// waves, those decide differently and a group barrier inside such a branch would wait for
/// threads that never come: the host waves of each console wave meet on their own there
/// ([`lower::with_pair_meetings`]; whole console waves only), when `groups` allows it.
pub(crate) fn widen(
    c: &Container,
    native: &NativeProgram,
    p: &ir::Program,
    why: bool,
    mode: WidenMode,
    groups: bool,
) -> Result<(HostShader, Option<u32>), ShaderError> {
    const NOT: ShaderError = ShaderError::Unsupported {
        offset: 0,
        what: "wave-wide branches in a thread group of several console waves",
    };
    match native.io {
        // (a program whose waves are the host's meets no one: no barrier, any group)
        crate::native::StageIo::Cs(_) if !(native.wave64 && lower::host_max_wave() == 32) => {}
        crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() == 64 => {}
        crate::native::StageIo::Cs(cs)
            if groups && lower::pair::pair_allowed() && cs.threads.iter().product::<u32>() % 64 == 0
                || lower::half_meets() && cs.threads.iter().product::<u32>() == 128 => {}
        crate::native::StageIo::Cs(cs) => {
            if why {
                eprintln!("WAVE64-WIDE not tried: thread groups of {:?}", cs.threads);
            }
            return Err(NOT);
        }
        _ => return Err(NOT),
    }
    // (several console waves to a group, each two host waves)
    let pairs = native.wave64
        && lower::host_max_wave() == 32
        && !lower::half_meets()
        && matches!(native.io, crate::native::StageIo::Cs(cs) if cs.threads.iter().product::<u32>() > 64);
    let rpo = (mode == WidenMode::SafeSingleWave).then(|| {
        let order = ir::reverse_postorder(&p.blocks);
        let mut idx = vec![usize::MAX; p.blocks.len()];
        for (i, &b) in order.iter().enumerate() {
            idx[b] = i;
        }
        idx
    });
    let mut wide: std::collections::HashSet<usize> = std::collections::HashSet::new();
    loop {
        let st = structure::structure_wide(p, &wide)?;
        let io = io::raise(p, native)?;
        let res = resource::track(p, &native.layout, native.stage, Some(&st))?;
        lower::take_needs();
        let r = if pairs {
            lower::with_pair_meetings(|| emit_program(c, native, p, &st, &io, &res))
        } else {
            emit_program(c, native, p, &st, &io, &res)
        };
        let needs = lower::take_needs();
        // (or translated for 64-lane waves still: shared memory read and written where not
        // every lane runs, whose blocks the lowering names too)
        let stuck = matches!(&r, Err(ShaderError::Unsupported { what, .. })
                if lower::needs_every_lane(what) || *what == lower::LANE_MASK && !needs.is_empty())
            || matches!(&r, Ok((_, Some(64)))) && !needs.is_empty();
        if !stuck {
            if why {
                let order = ir::reverse_postorder(&p.blocks);
                let mut rpo = vec![0usize; p.blocks.len()];
                for (i, &b) in order.iter().enumerate() {
                    rpo[b] = i;
                }
                let mut sorted: Vec<usize> = wide.iter().copied().collect();
                sorted.sort_unstable();
                let desc: Vec<String> = sorted
                    .iter()
                    .map(|&b| {
                        let back = matches!(p.blocks[b].exit, ir::Exit::Branch { taken, not_taken } if rpo[taken] <= rpo[b] || rpo[not_taken] <= rpo[b]);
                        let nm = p.blocks[b].insts.last().map_or("?", |i| i.name());
                        format!("B{b}({nm}{})", if back { ",BACK" } else { "" })
                    })
                    .collect();
                eprintln!("WAVE64-WIDE {} branches taken wave-wide: [{}]", wide.len(), desc.join(", "));
            }
            return r;
        }
        let around = || lower::branches_around(&st, &needs);
        let more: Vec<usize> = if pairs { lower::with_pair_meetings(around) } else { around() }
            .unwrap_or_default()
            .into_iter()
            .filter(|b| !wide.contains(b))
            .collect();
        if more.is_empty() {
            if why {
                eprintln!("WAVE64-WIDE stopped with {} branches wave-wide: a branch around it cannot be", wide.len());
            }
            return r;
        }
        if let Some(rpo) = &rpo
            && !safe_single_wave_widen(p, &st, rpo, &needs, &more, why)
        {
            return r;
        }
        if mode == WidenMode::DriverLoop {
            // Only a single backward branch on the SCC just set by
            // s_andn2_wrexec_b64. This instruction restricts EXEC to the
            // unfinished lanes. The guest repeats the loop if *either*
            // half still has work, while individual vector writes retain
            // their EXEC predicates.
            let [latch] = more.as_slice() else {
                return r;
            };
            let block = &p.blocks[*latch];
            let [.., update, branch] = block.insts.as_slice() else {
                return r;
            };
            if !wide.is_empty()
                || update.name() != "s_andn2_wrexec_b64"
                || branch.name() != "s_cbranch_scc1"
                || !matches!(
                    block.exit,
                    ir::Exit::Branch { taken, not_taken } if taken <= *latch && not_taken > *latch
                )
            {
                return r;
            }
        }
        wide.extend(more);
    }
}

/// Whether a translation asks for wider waves than the host's: 64 lanes on a host of
/// 32-lane waves, which [`emit_once`] refuses.
pub(crate) fn too_wide(wave: Option<u32>) -> bool {
    wave == Some(64) && lower::host_max_wave() == 32
}

/// The translated program, and the wave size it requires of the host.
/// Which programs get the branches that close or leave their loops taken by each host wave
/// together where cross-lane code depends on the wave ([`emit_program`]):
/// - unset or `1`: console wave64 compute programs on a host of 32-lane waves;
/// - `2`: every compute program;
/// - `0`: none, as before.
pub(crate) fn loops_wave(native: &NativeProgram) -> bool {
    if native.stage != HwStage::Cs || LOOPS_OFF.with(std::cell::Cell::get) {
        return false;
    }
    match std::env::var("VICTORY_LOOPS_WAVE").ok().as_deref().map(str::trim) {
        Some("0") => false,
        Some("2") => true,
        _ => native.wave64 && lower::host_max_wave() == 32,
    }
}
