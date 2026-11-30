//! A console wave64 compute program on a host of 32-lane waves: a wave reduction inside a
//! per-lane branch, with that branch taken wave-wide ([`crate::structure::structure_wide`])
//! so that the two host waves can exchange their halves inside it. Lowered, validated by
//! `dxil.dll` when present, and run on the host GPU when it takes waves of 32.

use std::collections::HashSet;

use super::host::{Dispatch, Host, Root, View};
use super::{HostShader, lower, validator};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{ShaderError, io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

/// 64 threads in one console wave. Each thread t holds the bit `1 << (t >> 1)`; the threads
/// below s0 (a root constant) OR theirs over the wave inside `if (t < s0) { ... }` and store
/// the result to dword 0 of the raw UAV.
/// `skip`: the branch past the body when no thread is below s0: `s_cbranch_execz`, or
/// `s_cbranch_scc0` on the SCC `s_and_saveexec` sets ("some lane is left").
fn program(skip: u32) -> NativeProgram {
    let mut words = vec![
        0x7E0A_0281, // v_mov_b32 v5, 1
        0x2C0C_0081, // v_lshrrev_b32 v6, 1, v0
        0x340E_0B06, // v_lshlrev_b32 v7, v6, v5
        0x7D88_0000, // v_cmp_gt_u32 vcc, s0, v0
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        skip | 23,   // the branch to the restore of EXEC
    ];
    words.extend_from_slice(&super::wave::WAVE_OR_V7_TO_S7);
    words.extend_from_slice(&[
        0x7E00_0207, // v_mov_b32 v0, s7
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16, // buffer_store_dword v0, off, s[8:11], 0
        0xBEFE_040C, // s_mov_b64 exec, s[12:13]
    ]);
    native(&words)
}

/// A wave64 compute program of 64 threads (one console wave; the thread index in v0) with 4
/// root constants in s0..s3 and a raw UAV's descriptor in s[8:11], then `body`.
fn native(body: &[u32]) -> NativeProgram {
    native_of(body, true, 64)
}

/// The same for a console of 32-lane waves when `wave64` is not set, with `threads` threads.
fn native_of(body: &[u32], wave64: bool, threads: u32) -> NativeProgram {
    let mut words = vec![
        0xBE85_0380, // s_mov_b32 s5, 0
        0x3D << 26 | 0x02 << 18 | 8 << 6 | 2,
        125 << 25, // s_load_dwordx4 s[8:11], s[4:5], 0
    ];
    words.extend_from_slice(body);
    words.push(S_ENDPGM);
    NativeProgram {
        stage: HwStage::Cs,
        wave64,
        vgprs: 16,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1, // 5 user SGPRs: s0..s4
            threads: [threads, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// `program()` for a host of 32-lane waves, with the branches closing `wide` taken wave-wide.
fn lowered(native: &NativeProgram, p: &ir::Program, wide: &HashSet<usize>) -> Result<HostShader, ShaderError> {
    lowered_on(native, p, wide, 32)
}

/// [`lowered`] for a host whose waves have at most `host_wave` lanes.
fn lowered_on(
    native: &NativeProgram,
    p: &ir::Program,
    wide: &HashSet<usize>,
    host_wave: u32,
) -> Result<HostShader, ShaderError> {
    lowered_counted(native, p, wide, host_wave, false)
}

fn lowered_counted(
    native: &NativeProgram,
    p: &ir::Program,
    wide: &HashSet<usize>,
    host_wave: u32,
    counted: bool,
) -> Result<HostShader, ShaderError> {
    let st = structure::structure_wide(p, wide).expect("structure");
    let res = resource::track(p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(p, native).expect("io::raise");
    let was = lower::TEST_HOST_WAVE.replace(Some(host_wave));
    let lowered = lower::lower_counted(&lower::Parts {
        native,
        p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    }, counted);
    lower::TEST_HOST_WAVE.set(was);
    let lowered = lowered?;
    Ok(HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: res.root_indexed_views,
    })
}

#[test]
fn a_sum_of_halves_over_the_wave_is_the_consoles_tree_bit_for_bit() {
    // thread t holds the 16-bit float with bits 0x3C00 + 37 t (1.0 and up, with odd
    // mantissas, so that additions round); all of them store the wave's sum
    let mut words = vec![
        0x340C_0085, // v_lshlrev_b32 v6, 5, v0
        0x340E_0082, // v_lshlrev_b32 v7, 2, v0
        0x4A0E_0F06, // v_add_nc_u32 v7, v6, v7
        0x4A0E_0F00, // v_add_nc_u32 v7, v0, v7
        0x4A0E_0EFF,
        0x0000_3C00, // v_add_nc_u32 v7, 0x3c00, v7
    ];
    // (the wave OR's words with v_add_f16 for v_or_b32: opcode 50 for 28)
    words.extend(super::wave::WAVE_OR_V7_TO_S7.iter().map(|&w| if w >> 25 == 28 { w & 0x01FF_FFFF | 50 << 25 } else { w }));
    words.extend_from_slice(&[
        0x7E00_0207, // v_mov_b32 v0, s7
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16, // buffer_store_dword v0, off, s[8:11], 0
    ]);
    let native = native(&words);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    assert_eq!(p.blocks.iter().flat_map(|b| &b.insts).filter(|i| i.name() == "v_add_f16").count(), 6);
    let shader = lowered(&native, &p, &HashSet::new()).expect("lower");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    // the console's sum: lanes 2k and 2k+1, then pairs, ... each addition rounded to 16 bits
    // (to nearest, ties to even); values here are normal numbers
    let wide = |h: u16| f32::from_bits((u32::from(h >> 10) + 112) << 23 | u32::from(h & 0x3FF) << 13);
    let narrow = |f: f32| {
        let b = f.to_bits();
        let h = ((b >> 23) - 112) << 10 | (b >> 13 & 0x3FF);
        let rest = b & 0x1FFF;
        (h + u32::from(rest > 0x1000 || rest == 0x1000 && h & 1 == 1)) as u16
    };
    let add = |a: u16, b: u16| narrow(wide(a) + wide(b));
    let terms: Vec<u16> = (0..64u16).map(|t| 0x3C00 + 37 * t).collect();
    let mut tree = terms.clone();
    while tree.len() > 1 {
        tree = tree.chunks(2).map(|c| add(c[0], c[1])).collect();
    }
    let in_a_row = terms.iter().copied().reduce(add).unwrap();
    assert_ne!(tree[0], in_a_row, "these terms tell the tree from another order");
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; not run");
        return;
    };
    let (root, pso) = match host.compute_pipeline(&shader) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("the hardware device does not take this program (waves of 32?): {e}; not run");
            return;
        }
    };
    let ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
    let out = host
        .dispatch(
            &root,
            &pso,
            &Dispatch {
                roots: vec![(0, Root::Constants(ud))],
                views: &[View::RawUav(1)],
                samplers: &[],
                groups: [1, 1, 1],
            },
        )
        .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
    // (the high half is lane 0's term's: zero)
    assert_eq!(out[0][0], u32::from(tree[0]), "tree {:#x}, in a row {in_a_row:#x}", tree[0]);
    eprintln!("ran on the hardware device: the sum {:#x} of the console's tree", tree[0]);
}

/// "Some lane is left" of a mask operation as a number: an upscaler's programs wait for
/// other groups in a loop that ends when every lane saw its flag, or after enough rounds:
/// both tests become -1 or 0 and SCC of `timeout | ~waiting` ends it.
#[test]
fn some_lane_of_a_mask_is_a_number_the_whole_wave_agrees_on() {
    let native = native(&[
        0xD765_0001,
        0x0001_00C1, // v_mbcnt_lo_u32_b32 v1, -1, 0
        0xD766_0001,
        0x0002_02C1, // v_mbcnt_hi_u32_b32 v1, -1, v1
        0x7D84_0200, // v_cmp_eq_u32 vcc, s0, v1
        0x8792_7E6A, // s_and_b64 s[18:19], vcc, exec
        0x8592_80C1, // s_cselect_b64 s[18:19], -1, 0
        0xBF09_8501, // s_cmp_ge_u32 s1, 5
        0x8594_80C1, // s_cselect_b64 s[20:21], -1, 0
        0x8B92_1214, // s_orn2_b64 s[18:19], s[20:21], s[18:19]
        0x8506_8081, // s_cselect_b32 s6, 1, 0
        0x7E04_0206, // v_mov_b32 v2, s6
        0xE070_0000,
        0x8002_0200, // buffer_store_dword v2, off, s[8:11], 0
    ]);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let shader = on_64_lanes(&native, &p);
    // (lane s0 waits, if there is one; s1 rounds)
    for (wait, rounds, done) in [(0, 0, 0), (37, 4, 0), (63, 4, 0), (64, 0, 1), (37, 5, 1), (64, 9, 1)] {
        let Some(out) = dispatched(&shader, &[wait, rounds]) else {
            return;
        };
        assert_eq!(out, done, "lane {wait} after {rounds} rounds");
    }
}

/// `native` for a host of 64-lane waves.
fn on_64_lanes(native: &NativeProgram, p: &ir::Program) -> HostShader {
    let st = structure::structure(p).expect("structure");
    let res = resource::track(p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(p, native).expect("io::raise");
    let was = lower::TEST_HOST_WAVE.replace(Some(64));
    let lowered = lower::lower(&lower::Parts {
        native,
        p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    });
    lower::TEST_HOST_WAVE.set(was);
    let lowered = lowered.expect("lower");
    assert_eq!(lowered.wave_size, Some(64));
    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: res.root_indexed_views,
    };
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    shader
}

/// Dword 0 of the UAV after `shader` ran with root constants `constants`; none without a
/// device that takes it.
fn dispatched(shader: &HostShader, constants: &[u32]) -> Option<u32> {
    dispatched_words(shader, constants, 1).map(|words| words[0])
}

/// The first `dwords` dwords of the UAV after `shader` ran with root constants `constants`;
/// none without a device that takes it.
fn dispatched_words(shader: &HostShader, constants: &[u32], dwords: u32) -> Option<Vec<u32>> {
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; not run");
        return None;
    };
    let (root, pso) = match host.compute_pipeline(shader) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("the hardware device does not take this program (waves of 64?): {e}; not run");
            return None;
        }
    };
    let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
    for u in &shader.user_data {
        if u.root == RootType::Constants {
            ud[u.index as usize] = constants.get(u.dword as usize).copied().unwrap_or(0);
        }
    }
    let out = host
        .dispatch(
            &root,
            &pso,
            &Dispatch {
                roots: vec![(0, Root::Constants(ud))],
                views: &[View::RawUav(dwords)],
                samplers: &[],
                groups: [1, 1, 1],
            },
        )
        .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
    Some(out[0][..dwords as usize].to_vec())
}

/// The same sum inside `if (t >= s0) { ... }` on a host of 64-lane waves: the lanes below s0
/// are elsewhere, and count as +0 in the console's tree.
#[test]
fn a_sum_of_halves_where_not_every_lane_runs_on_a_wave_of_64() {
    let mut words = vec![
        0x340C_0085, // v_lshlrev_b32 v6, 5, v0
        0x340E_0082, // v_lshlrev_b32 v7, 2, v0
        0x4A0E_0F06, // v_add_nc_u32 v7, v6, v7
        0x4A0E_0F00, // v_add_nc_u32 v7, v0, v7
        0x4A0E_0EFF,
        0x0000_3C00, // v_add_nc_u32 v7, 0x3c00, v7
        0x7D86_0000, // v_cmp_le_u32 vcc, s0, v0
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0000 | 23, // s_cbranch_execz to the restore of EXEC
    ];
    words.extend(super::wave::WAVE_OR_V7_TO_S7.iter().map(|&w| if w >> 25 == 28 { w & 0x01FF_FFFF | 50 << 25 } else { w }));
    words.extend_from_slice(&[
        0x7E00_0207, // v_mov_b32 v0, s7
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16, // buffer_store_dword v0, off, s[8:11], 0
        0xBEFE_040C, // s_mov_b64 exec, s[12:13]
    ]);
    let native = native(&words);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let shader = on_64_lanes(&native, &p);
    let wide = |h: u16| match h {
        0 => 0.0,
        h => f32::from_bits((u32::from(h >> 10) + 112) << 23 | u32::from(h & 0x3FF) << 13),
    };
    let narrow = |f: f32| {
        if f == 0.0 {
            return 0;
        }
        let b = f.to_bits();
        let h = ((b >> 23) - 112) << 10 | (b >> 13 & 0x3FF);
        let rest = b & 0x1FFF;
        (h + u32::from(rest > 0x1000 || rest == 0x1000 && h & 1 == 1)) as u16
    };
    for from in [0u32, 1, 5, 31, 32, 37, 63] {
        let mut tree: Vec<u16> = (0..64u16).map(|t| if u32::from(t) < from { 0 } else { 0x3C00 + 37 * t }).collect();
        while tree.len() > 1 {
            tree = tree.chunks(2).map(|c| narrow(wide(c[0]) + wide(c[1]))).collect();
        }
        let Some(out) = dispatched(&shader, &[from]) else {
            return;
        };
        assert_eq!(out, u32::from(tree[0]), "lanes from {from}");
    }
}

/// The console's 16-bit wave sum where the lanes at or past s0 have left the program (a
/// thread past the end of the data): on the console they add +0, and after each step of the
/// tree they hold their run's partial sum all the same. On a host of 64-lane waves (AMD) the
/// lanes that are here read each partner run's sum from a lane of it that is here.
#[test]
fn a_sum_of_halves_where_lanes_have_left_is_the_consoles_tree_bit_for_bit() {
    let mut words = vec![
        0x7DA8_0000, // v_cmpx_gt_u32 exec, s0, v0: the lanes below s0 stay
        0, // s_cbranch_execz to the end (filled in below)
        0x340C_0085, // v_lshlrev_b32 v6, 5, v0
        0x340E_0082, // v_lshlrev_b32 v7, 2, v0
        0x4A0E_0F06, // v_add_nc_u32 v7, v6, v7
        0x4A0E_0F00, // v_add_nc_u32 v7, v0, v7
        0x4A0E_0EFF,
        0x0000_3C00, // v_add_nc_u32 v7, 0x3c00, v7
    ];
    words.extend(super::wave::WAVE_OR_V7_TO_S7.iter().map(|&w| if w >> 25 == 28 { w & 0x01FF_FFFF | 50 << 25 } else { w }));
    words.extend_from_slice(&[
        0x7E00_0207, // v_mov_b32 v0, s7
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16, // buffer_store_dword v0, off, s[8:11], 0
    ]);
    // past every word after it, to the program's end
    words[1] = 0xBF88_0000 | (words.len() as u32 - 2);
    let native = native(&words);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let shader = lowered_on(&native, &p, &HashSet::new(), 64).expect("lower");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    let wide = |h: u16| {
        if h == 0 {
            0.0
        } else {
            f32::from_bits((u32::from(h >> 10) + 112) << 23 | u32::from(h & 0x3FF) << 13)
        }
    };
    let narrow = |f: f32| {
        if f == 0.0 {
            return 0;
        }
        let b = f.to_bits();
        let h = ((b >> 23) - 112) << 10 | (b >> 13 & 0x3FF);
        let rest = b & 0x1FFF;
        (h + u32::from(rest > 0x1000 || rest == 0x1000 && h & 1 == 1)) as u16
    };
    let add = |a: u16, b: u16| narrow(wide(a) + wide(b));
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut ran = false;
    for stay in [64u32, 63, 40, 33, 32, 17, 5, 1] {
        let terms: Vec<u16> = (0..64u32)
            .map(|t| if t < stay { (0x3C00 + 37 * t) as u16 } else { 0 })
            .collect();
        let mut tree = terms.clone();
        while tree.len() > 1 {
            tree = tree.chunks(2).map(|c| add(c[0], c[1])).collect();
        }
        let Some(got) = on_the_card(&shader, [stay, 0]) else {
            return;
        };
        ran = true;
        // (the high half is lane 0's term's: zero)
        assert_eq!(got, u32::from(tree[0]), "{stay} lanes stay: got {got:#x}, the console's tree {:#x}", tree[0]);
    }
    if ran {
        eprintln!("ran on the hardware device: the console's tree with lanes gone, in every case");
    }
}

/// One `v_add_f16` whose exact result lies between two halves: 1 + 3/1024 (0x3C03) plus 2
/// (0x4000) is 3 + 1.5 steps of that range, which the console rounds up to 0x4202. The
/// host's `f32tof16` may give 0x4201 (toward zero); with `VICTORY_F16_NEAREST=1` the
/// translation gives the console's whatever the host does.
#[test]
fn a_16_bit_sum_rounds_to_nearest_when_asked_to() {
    let words = [
        0x7E0E_02FF,
        0x0000_3C03, // v_mov_b32 v7, 0x3c03
        0x7E0C_02FF,
        0x0000_4000, // v_mov_b32 v6, 0x4000
        0x6400_0D07, // v_add_f16 v0, v7, v6
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16, // buffer_store_dword v0, off, s[8:11], 0
    ];
    let native = native(&words);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    assert!(p.blocks.iter().flat_map(|b| &b.insts).any(|i| i.name() == "v_add_f16"));
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for nearest in [false, true] {
        let was = lower::TEST_F16_NEAREST.replace(Some(nearest));
        let shader = lowered(&native, &p, &HashSet::new());
        lower::TEST_F16_NEAREST.set(was);
        let shader = shader.expect("lower");
        if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
            let mut copy = shader.dxil.clone();
            v.validate(&mut copy).expect("DXIL validation failed");
        }
        let Ok(host) = Host::new(false) else {
            eprintln!("no SM 6.6 hardware device; not run");
            return;
        };
        let Ok((root, pso)) = host.compute_pipeline(&shader) else {
            eprintln!("the hardware device does not take this program; not run");
            return;
        };
        let ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud))],
                    views: &[View::RawUav(1)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
        let got = out[0][0] & 0xFFFF;
        eprintln!("v_add_f16 0x3c03 + 0x4000 on the hardware device, nearest {nearest}: {got:#x}");
        if nearest {
            assert_eq!(got, 0x4202);
        } else {
            assert!(got == 0x4201 || got == 0x4202, "{got:#x}");
        }
    }
}

#[test]
fn a_wave_or_inside_a_lane_branch_needs_the_branch_wave_wide() {
    for (skip, name) in [(0xBF88_0000, "s_cbranch_execz"), (0xBF84_0000, "s_cbranch_scc0")] {
        a_wave_or_inside(skip, name);
    }
}

fn a_wave_or_inside(skip: u32, name: &str) {
    let native = program(skip);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let branch = (0..p.blocks.len())
        .find(|&b| p.blocks[b].insts.last().is_some_and(|i| i.name() == name))
        .expect("the branch");
    // per lane, the two host waves cannot meet inside the branch
    lower::take_needs();
    let per_lane = lowered(&native, &p, &HashSet::new());
    assert!(
        matches!(&per_lane, Err(ShaderError::Unsupported { what, .. }) if *what == "a wave reduction where not every lane runs"),
        "{:?}",
        per_lane.err()
    );
    // ... and the lowering names the block, around which that branch is the one to widen
    let needs = lower::take_needs();
    let st = structure::structure(&p).expect("structure");
    assert_eq!(lower::branches_around(&st, &needs), Some(vec![branch]));
    // (taken, past the body, when every lane's bit is clear)
    assert_eq!(st.wave_any[branch], Some(false));
    // wave-wide, every lane runs the reduction (EXEC stays a guard on what it does there)
    let wide = HashSet::from([branch]);
    let st = structure::structure_wide(&p, &wide).expect("structure");
    let inside = match p.blocks[branch].exit {
        ir::Exit::Branch { not_taken, .. } => not_taken,
        _ => unreachable!(),
    };
    assert!(st.guards[inside].iter().any(Option::is_some));
    let shader = lowered(&native, &p, &wide).expect("lower");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    // On a GPU that takes waves of 32 (two host waves for the console's one): the OR is of
    // both halves, whichever half's lanes take the branch.
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; not run");
        return;
    };
    let (root, pso) = match host.compute_pipeline(&shader) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("the hardware device does not take this program (waves of 32?): {e}; not run");
            return;
        }
    };
    // (threads below s0 take the branch; thread t gives bit t >> 1)
    for (below, expected) in [(64u32, u32::MAX), (40, 0x000F_FFFF), (33, 0x0001_FFFF), (10, 0x1F), (1, 1)] {
        let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
        for u in &shader.user_data {
            if let (RootType::Constants, 0, 0) = (u.root, u.slot, u.dword) {
                ud[u.index as usize] = below;
            }
        }
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud))],
                    views: &[View::RawUav(1)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
        assert_eq!(out[0][0], expected, "{name}: {below} threads in the branch");
    }
    eprintln!("ran on the hardware device ({name}): the OR of both halves in every case");
}

/// 1000 added to the thread number: the values of lanes 0..31 and 32..63 differ, so a value
/// says which half of the console wave it came from.
const BASE: u32 = 1000;

/// 64 threads of one console wave. Every lane sets `v7 = 1000 + t`, `v1 = 4t` (its UAV
/// dword) and `v3 = 4(t ^ 63)` (its partner in the other half); then `before`; then EXEC
/// keeps the lanes `t >= s0` (`keep_above`) or `t < s0`, and `body` runs under that mask. A
/// body stores through `v1`. `lds` reserves 512 bytes of shared memory.
fn masked_program(keep_above: bool, before: &[u32], body: &[u32], lds: bool) -> NativeProgram {
    let mut words = vec![
        0xD765_0007,
        0x0001_00C1, // v_mbcnt_lo_u32_b32 v7, -1, 0 (this console lane's low half)
        0xD766_0007,
        0x0002_0EC1, // v_mbcnt_hi_u32_b32 v7, -1, v7 (the whole 64-lane index)
        0x4A0E_0EFF,
        BASE,        // v_add_nc_u32 v7, 0x3e8, v7
        0x3402_0082, // v_lshlrev_b32 v1, 2, v0
        0x3A06_00BF, // v_xor_b32 v3, 63, v0
        0x3406_0682, // v_lshlrev_b32 v3, 2, v3
    ];
    words.extend_from_slice(before);
    words.push(
        // v_cmpx_le_u32 exec, s0, v0 (t >= s0), or v_cmpx_gt_u32 exec, s0, v0 (t < s0)
        if keep_above { 0x7DA6_0000 } else { 0x7DA8_0000 },
    );
    words.extend_from_slice(body);
    let mut native = native(&words);
    if lds {
        if let StageIo::Cs(cs) = &mut native.io {
            cs.rsrc2 |= 1 << 15; // 512 bytes of LDS
        }
    }
    native
}

/// `buffer_store_dword vN, v1, s[8:11], 0 offen`: lane `t`'s dword.
const STORE_V0: [u32; 2] = [0xE070_1000, 0x8002_0001];
const STORE_V4: [u32; 2] = [0xE070_1000, 0x8002_0401];

/// 64 threads of one console wave, `v7 = 1000 + t`, `v1 = 4t`. EXEC keeps the lanes
/// `t >= s0` (the root constant); a per-lane `s_cbranch_scc0` (SCC of a mask operation,
/// `s1 > t` and not in EXEC) holds a first-lane read. The strict forms stop there where not
/// every lane runs; only the branch taken wave-wide opens it to both host waves.
fn branchy_program() -> NativeProgram {
    let words = [
        0xD765_0007,
        0x0001_00C1, // v_mbcnt_lo_u32_b32 v7, -1, 0
        0xD766_0007,
        0x0002_0EC1, // v_mbcnt_hi_u32_b32 v7, -1, v7
        0x4A0E_0EFF,
        BASE,        // v_add_nc_u32 v7, 0x3e8, v7
        0x3402_0082, // v_lshlrev_b32 v1, 2, v0
        0x7D88_0001, // v_cmp_gt_u32 vcc, s1, v0 (a per-lane mask to seed SCC)
        0xBEDA_046A, // s_mov_b64 s[90:91], vcc
        0x7D86_0000, // v_cmp_le_u32 vcc, s0, v0 (t >= s0)
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0006, // s_cbranch_execz to the EXEC restore (a skip without_skips takes out)
        0x8ADA_7E5A, // s_andn2_b64 s[90:91], s[90:91], exec (SCC: some lane's bit)
        0xBF84_0004, // s_cbranch_scc0 past the body
        0x7E0E_0507, // v_readfirstlane_b32 s7, v7
        0x7E00_0207, // v_mov_b32 v0, s7
        STORE_V0[0], STORE_V0[1],
        0xBEFE_040C, // s_mov_b64 exec, s[12:13]
    ];
    native(&words)
}

/// The chooser in `emit_once` (not `lowered` directly) on the per-lane first-lane program:
/// only the branches taken wave-wide open it to both host waves. Unset, the program's own
/// forms choose that path; an explicit `VICTORY_WAVE_WIDE=0` keeps it out, `1` forces it.
/// `VICTORY_WAVE_LOCAL=0` keeps the exact local forms out so the choice seen is the new one.
#[test]
fn the_chooser_takes_the_wave_wide_branches_by_default_but_not_when_off() {
    let native = branchy_program();
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let c = crate::dxbc::Container { digest: [0; 16], version: (1, 0), parts: Vec::new() };
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let was = lower::TEST_HOST_WAVE.replace(Some(32));
    let choose = |wide: Option<&str>| {
        // SAFETY: the GPU tests hold ONE_AT_A_TIME while they read these switches.
        unsafe {
            std::env::set_var("VICTORY_WAVE_LOCAL", "0");
            match wide {
                Some(v) => std::env::set_var("VICTORY_WAVE_WIDE", v),
                None => std::env::remove_var("VICTORY_WAVE_WIDE"),
            }
        }
        let r = super::emit_once(&c, &native, &p, &st, &io, &res);
        unsafe {
            std::env::remove_var("VICTORY_WAVE_WIDE");
            std::env::remove_var("VICTORY_WAVE_LOCAL");
        }
        r
    };
    let by_default = choose(None).expect("the program's own choice");
    assert!(choose(Some("0")).is_err(), "an explicit 0 keeps the wave-wide branches out");
    let forced = choose(Some("1")).expect("forced wave-wide branches");
    assert_eq!(by_default.dxil, forced.dxil, "default and 1 take the same path");
    lower::TEST_HOST_WAVE.set(was);
    drop(_one);
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = by_default.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    for s0 in [0u32, 1, 32, 33, 40, 63, 64] {
        let Some(out) = dispatched_words(&by_default, &[s0, 64], 64) else {
            return;
        };
        for t in 0..64u32 {
            let want = if s0 < 64 && t >= s0 && s0 > 0 { BASE + s0 } else { 0 };
            assert_eq!(out[t as usize], want, "s0 = {s0}, lane {t}");
        }
    }
    eprintln!("ran on the hardware device: the chooser's wave-wide path, and its switches");
}

/// The console's first lane in EXEC may be in the upper half. With lanes 40..63 in and 0..39
/// out, `v_readfirstlane_b32` reads lane 40's value, which only the other host wave holds.
/// Both host waves run the exchange's barriers (EXEC only guards the store), so the value
/// crosses halves and every kept lane stores it.
#[test]
fn a_first_lane_read_with_the_lower_half_outside_reads_the_upper_half() {
    let body = [
        0x7E0E_0507, // v_readfirstlane_b32 s7, v7
        0x7E00_0207, // v_mov_b32 v0, s7
        STORE_V0[0],
        STORE_V0[1],
    ];
    // (the v_mbcnt value above forms the two host waves' exchange, as the water programs' lane reads do)
    let native = masked_program(true, &[], &body, false);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let shader = lowered(&native, &p, &HashSet::new()).expect("lower");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    for s0 in [0u32, 1, 32, 33, 40, 63, 64] {
        let Some(out) = dispatched_words(&shader, &[s0], 64) else {
            return;
        };
        for t in 0..64u32 {
            let want = if s0 < 64 && t >= s0 { BASE + s0 } else { 0 };
            assert_eq!(out[t as usize], want, "s0 = {s0}, lane {t}");
        }
    }
    eprintln!("ran on the hardware device: the first lane from whichever half holds it");
}

/// `v_readlane_b32` of lane 63 while only lanes below s0 are in EXEC: the value was made
/// before the mask, and the lane that holds it is in the other host wave. The halves
/// exchange it through LDS; the inactive lane's value is still written.
#[test]
fn a_lane_read_of_the_other_half_where_only_the_lower_half_runs() {
    let body = [
        0xD760_0007,
        0x0001_7F07, // v_readlane_b32 s7, v7, 63
        0x7E00_0207, // v_mov_b32 v0, s7
        STORE_V0[0],
        STORE_V0[1],
    ];
    let native = masked_program(false, &[], &body, false);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let shader = lowered(&native, &p, &HashSet::new()).expect("lower");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    for s0 in [0u32, 1, 10, 32, 40, 64] {
        let Some(out) = dispatched_words(&shader, &[s0], 64) else {
            return;
        };
        for t in 0..64u32 {
            let want = if t < s0 { BASE + 63 } else { 0 };
            assert_eq!(out[t as usize], want, "s0 = {s0}, lane {t}");
        }
    }
    eprintln!("ran on the hardware device: lane 63's value read while only the lower half runs");
}

/// Every lane writes its value to LDS before the mask; then only the lanes below s0 read
/// their partner's (t ^ 63), which for the lower half is the other host wave's. Both host
/// waves run the read's group barrier and get the other half's values.
#[test]
fn lds_between_the_halves_where_not_every_lane_runs() {
    let before = [
        0xD834_0000,
        0x0000_0701, // ds_write_b32 v1, v7 (every lane, before the mask)
    ];
    let body = [
        0xD8D8_0000,
        0x0400_0003, // ds_read_b32 v4, v3 (the partner's)
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        STORE_V4[0],
        STORE_V4[1],
    ];
    let native = masked_program(false, &before, &body, true);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let (wave, shader) = lowered_with_wave(&native, &p, &HashSet::new());
    assert_eq!(wave, Some(32), "the halves meet at the read's barrier");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    for s0 in [0u32, 1, 10, 32, 40, 64] {
        let Some(out) = dispatched_words(&shader, &[s0], 64) else {
            return;
        };
        for t in 0..64u32 {
            let want = if t < s0 { BASE + (t ^ 63) } else { 0 };
            assert_eq!(out[t as usize], want, "s0 = {s0}, lane {t}");
        }
    }
    eprintln!("ran on the hardware device: each half's values through LDS under a partial mask");
}

/// Runs `shader` on the hardware device with the root constants `s0`, `s1` and gives dword 0
/// of the UAV; None (and a line) without a device that takes it.
fn on_the_card(shader: &HostShader, constants: [u32; 2]) -> Option<u32> {
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; not run");
        return None;
    };
    let Ok((root, pso)) = host.compute_pipeline(shader) else {
        eprintln!("the hardware device does not take this program; not run");
        return None;
    };
    let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
    for u in &shader.user_data {
        if let (RootType::Constants, 0, d @ 0..=1) = (u.root, u.slot, u.dword) {
            ud[u.index as usize] = constants[d as usize];
        }
    }
    let out = host
        .dispatch(
            &root,
            &pso,
            &Dispatch {
                roots: vec![(0, Root::Constants(ud))],
                views: &[View::RawUav(1)],
                samplers: &[],
                groups: [1, 1, 1],
            },
        )
        .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
    Some(out[0][0])
}

/// A 64-bit mask the program does not track, read as a number by a select, in a console wave of
/// 64 that runs as two host waves of 32 (the DPP move makes it take the console's lanes, so the
/// halves form): `v_cndmask_b32` reads s[2:3] (root constants), so each lane takes its own bit of
/// it, lanes 32-63 the high dword's. Their host lane numbers are 0-31 in the second host wave, so
/// they must be numbered by their console lane, not by the host lane.
#[test]
fn lanes_past_32_take_the_high_dword_of_a_mask_held_as_a_number() {
    let words = [
        0x7E0E_02FA,
        0xFFFF_B100, // v_mov_b32_dpp v7, v0 quad_perm:[1,0,3,2] row_mask:0xf bank_mask:0xf
        0xD501_0005,
        0x0009_0280, // v_cndmask_b32 v5, 0, 1, s[2:3]
        0x340C_0082, // v_lshlrev_b32 v6, 2, v0
        0xE070_1000,
        0x8002_0506, // buffer_store_dword v5, v6, s[8:11], 0 offen
    ];
    let native = native(&words);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let shader = lowered_on(&native, &p, &HashSet::new(), 32).expect("lower");
    for (lo, hi) in [(0x5555_0F0F, 0xA0F0_1234), (u32::MAX, 0), (0, u32::MAX)] {
        let Some(out) = dispatched_words(&shader, &[0, 0, lo, hi], 64) else {
            return;
        };
        for lane in 0..64u32 {
            let bit = if lane < 32 {
                (lo >> lane) & 1
            } else {
                (hi >> (lane - 32)) & 1
            };
            assert_eq!(
                out[lane as usize], bit,
                "lane {lane} of the mask {hi:08x}{lo:08x}"
            );
        }
    }
}

/// A 32-lane console wave. A register holds a lane mask on one path (the lanes below s0)
/// and a number on the other, and is read as a number after the join, as the trace programs
/// keep their lanes' masks and their node numbers on one stack
/// (`deferred_tiled:CS_LaserLightShadowRaytracing`, s46 at 0x104, 0x75c and 0x188). The
/// mask arrives as the ballot of its lanes.
#[test]
fn a_lane_mask_joined_with_a_number_is_read_as_the_number_it_is() {
    let words = [
        0x7D88_0000, // v_cmp_gt_u32 vcc_lo, s0, v0
        0xBE94_036A, // s_mov_b32 s20, vcc_lo
        0xBF06_8001, // s_cmp_eq_u32 s1, 0
        0xBF85_0001, // s_cbranch_scc1 over the next
        0xBE94_0385, // s_mov_b32 s20, 5
        0x7E00_0214, // v_mov_b32 v0, s20
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16, // buffer_store_dword v0, off, s[8:11], 0
    ];
    let native = native_of(&words, false, 32);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let shader = lowered(&native, &p, &HashSet::new()).expect("lower");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for (below, other, expected) in [(32u32, 0u32, u32::MAX), (10, 0, 0x3FF), (0, 0, 0), (10, 1, 5)] {
        let Some(got) = on_the_card(&shader, [below, other]) else { return };
        assert_eq!(got, expected, "{below} lanes in the mask, s1 = {other}");
    }
    eprintln!("ran on the hardware device: the mask's bits, or the number");
}

/// A 32-lane console wave. `if (t < s0) { ... SCC = (s1 == 7) }` and a branch on SCC after
/// the join: the skip brings the SCC of `s_and_saveexec` ("some lane is left") along
/// (`rtdirectionalshadows:CS_RTShadowTrace32HQ_TiledFarOnly`, 0x360-0x39c). On the console
/// the skip is taken by the wave, so with some lane inside every lane sees the inner test.
/// A lane that skipped on its own would see "some lane is left" instead: refused per lane,
/// right with the branch taken wave-wide. Lane 31 stores what it saw.
#[test]
fn scc_of_a_mask_operation_joined_with_a_scalar_test_needs_the_skip_wave_wide() {
    let words = [
        0x7D88_0000, // v_cmp_gt_u32 vcc_lo, s0, v0
        0xBE8D_3C6A, // s_and_saveexec_b32 s13, vcc_lo
        0xBF88_0001, // s_cbranch_execz over the next
        0xBF06_8701, // s_cmp_eq_u32 s1, 7
        0xBEFE_030D, // s_mov_b32 exec_lo, s13
        0xBF85_0002, // s_cbranch_scc1 to "seven"
        0x7E0A_0281, // v_mov_b32 v5, 1
        0xBF82_0001, // s_branch over the next
        0x7E0A_0282, // seven: v_mov_b32 v5, 2
        0x7DA4_009F, // v_cmpx_eq_u32 exec_lo, 31, v0
        0x38 << 26 | 0x1C << 18,
        0x80 << 24 | 2 << 16 | 5 << 8, // buffer_store_dword v5, off, s[8:11], 0
    ];
    let native = native_of(&words, false, 32);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let branch = (0..p.blocks.len())
        .find(|&b| p.blocks[b].insts.last().is_some_and(|i| i.name() == "s_cbranch_execz"))
        .expect("the skip");
    lower::take_needs();
    let per_lane = lowered(&native, &p, &HashSet::new());
    assert!(
        matches!(&per_lane, Err(ShaderError::Unsupported { what, .. }) if *what == "a lane mask read as data"),
        "{:?}",
        per_lane.err()
    );
    let st = structure::structure(&p).expect("structure");
    assert_eq!(lower::branches_around(&st, &lower::take_needs()), Some(vec![branch]));
    let shader = lowered(&native, &p, &HashSet::from([branch])).expect("lower");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // (lanes below s0 inside, s1) -> what lane 31 stores: 2 if SCC was set at the branch
    for (below, s1, expected) in [(0u32, 7u32, 1u32), (10, 7, 2), (10, 3, 1), (32, 3, 1), (32, 7, 2)] {
        let Some(got) = on_the_card(&shader, [below, s1]) else { return };
        assert_eq!(got, expected, "{below} lanes inside, s1 = {s1}");
    }
    eprintln!("ran on the hardware device: the inner test's SCC for every lane once some lane is inside");
}

/// A dispatch counted in threads: of the last group only the lanes below the
/// count store (after DexNom/VIctory bc3cd4b0).
#[test]
fn the_lanes_past_a_count_of_threads_do_not_run() {
    // Each lane that runs adds 1 to counter[local x].
    let native = native(&[
        0x3402_0082, // v_lshlrev_b32 v1, 2, v0
        0x7e04_0281, // v_mov_b32 v2, 1
        0xe0c8_1000, 0x8002_0201, // buffer_atomic_add v2, v1, s[8:11], 0 offen
    ]);
    let p = ir::build(&native.code, native.wave64, native.vgprs).unwrap();
    let shader = lowered_counted(&native, &p, &HashSet::new(), 64, true).unwrap();
    let limit = shader
        .user_data
        .iter()
        .find(|u| u.root == RootType::Other(super::USER_DISPATCH_THREADS_X))
        .unwrap();
    assert_eq!((limit.slot, limit.dword), (0, 64));
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(true) else { return };
    let Ok((root, pso)) = host.compute_pipeline(&shader) else { return };
    for count in [0u32, 1, 7, 63, 64, 65, 74, 77, 127, 128] {
        let mut constants = vec![0; shader.user_data_dwords() as usize];
        constants[limit.index as usize] = count;
        let result = host
            .dispatch(&root, &pso, &Dispatch {
                roots: vec![(0, Root::Constants(constants))],
                views: &[View::RawUav(68)],
                samplers: &[],
                groups: [2, 1, 1],
            })
            .unwrap();
        let active = if count == 0 { 128 } else { count };
        for (i, &word) in result[0].iter().enumerate().take(64) {
            let i = i as u32;
            assert_eq!(word, u32::from(i < active) + u32::from(i + 64 < active), "count {count}, word {i}");
        }
    }
}

/// The trail-attachment idiom (`vfx_proj_decal_trail:CS_UpdateProjDecalTrailAttachment_8780f578`,
/// at 0x430-0x49c, and `_Nodes`, at 0x42c-0x484): inside a per-lane branch, the ballot of a
/// per-lane condition (`v_cndmask_b32` by `vcc`, then `v_cmp_eq_u32 s[24:25], -1, v11`) is
/// prefixed by `v_mbcnt_lo/hi` of the mask, counted by `s_bcnt1_i32_b64`, and the wave's first
/// lane (`s_ff1_i32_b64` of EXEC, `v_cmpx_eq_i32`) adds that count to the program's own
/// shared-memory counter (`ds_add_rtn_u32`). Every lane then takes `v_readfirstlane_b32` of the
/// atomic's old value plus its prefix. The branch's region also holds a plain shared-memory
/// write and read of the neighbouring lane, so the host waves cannot meet around it alone —
/// the program keeps 64-lane waves — and `wave_local` refuses the count as data (the
/// reservation is no buffer atomic). Both are what the chooser's wave-wide branches are for.
///
/// `s0` keeps the lanes `t >= s0` in the branch, `s1` the lanes `t < s1` in the condition.
/// Lane `t` stores at dword `t` the slot `base + rank(t)` (`base` is whatever the shared
/// counter held; the console's order is checked against the first condition lane's slot), at
/// dword `64 + t` the neighbouring lane's (`t ^ 1`) value read back through shared memory,
/// and at dword `128 + t` the counter's old value the join reads (`s26`, which the branch's
/// region writes: as in the original programs, the code after the region sees the region's
/// scalars, so its skip stays a branch). Even `s0` keeps every branch lane's neighbour in the
/// branch with it.
fn shared_counter_program() -> NativeProgram {
    let words = [
        0xD765_0007,
        0x0001_00C1, // v_mbcnt_lo_u32_b32 v7, -1, 0
        0xD766_0007,
        0x0002_0EC1, // v_mbcnt_hi_u32_b32 v7, -1, v7 (this console lane)
        0x4A0E_0EFF,
        BASE,        // v_add_nc_u32 v7, 1000, v7
        0x3402_0082, // v_lshlrev_b32 v1, 2, v0 (this lane's dword)
        0x3A06_0081, // v_xor_b32 v3, 1, v0 (the neighbour)
        0x3406_0682, // v_lshlrev_b32 v3, 2, v3
        0x7D86_0000, // v_cmp_le_u32 vcc, s0, v0 (t >= s0)
        0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
        0xBF88_0025, // s_cbranch_execz to the restore of EXEC (37 words of body)
        0x7D88_0001, // v_cmp_gt_u32 vcc, s1, v0 (t < s1)
        0xD501_000B,
        0x01A9_8280, // v_cndmask_b32 v11, 0, -1, vcc
        0xD4C2_0018,
        0x0002_16C1, // v_cmp_eq_u32 s[24:25], -1, v11 (the condition's ballot)
        0xBE9A_047E, // s_mov_b64 s[26:27], exec
        0xD765_000A,
        0x0001_00C1, // v_mbcnt_lo_u32_b32 v10, -1, 0
        0xD766_000D,
        0x0002_14C1, // v_mbcnt_hi_u32_b32 v13, -1, v10 (this console lane)
        0xD765_000C,
        0x0001_0018, // v_mbcnt_lo_u32_b32 v12, s24, 0
        0xD766_000A,
        0x0002_1819, // v_mbcnt_hi_u32_b32 v10, s25, v12 (the prefix of the ballot)
        0xBE9E_147E, // s_ff1_i32_b64 s30, exec (the wave's first lane)
        0x7D24_1A1E, // v_cmpx_eq_i32 exec, s30, v13 (that lane only)
        0xBE98_1018, // s_bcnt1_i32_b64 s24, s[24:25] (the condition's count)
        0x7E18_0280, // v_mov_b32 v12, 0
        0x7E1A_0218, // v_mov_b32 v13, s24
        0xD880_0000,
        0x0C00_0D0C, // ds_add_rtn_u32 v12, v12, v13 (the reservation on the shared counter)
        0xBEFE_041A, // s_mov_b64 exec, s[26:27]
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x7E34_050C, // v_readfirstlane_b32 s26, v12 (the counter's old value)
        0xD834_0004,
        0x0000_0701, // ds_write_b32 v1, v7 offset:4 (this lane's value, dword t + 1)
        0xD8D8_0004,
        0x0500_0003, // ds_read_b32 v5, v3 offset:4 (the neighbour's, dword t ^ 1 + 1)
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x4A10_02FF,
        0x0000_0100, // v_add_nc_u32 v8, 256, v1 (dword 64 + t)
        0xE070_1000,
        0x8002_0508, // buffer_store_dword v5, v8, s[8:11], 0 offen
        0x7DA4_16C1, // v_cmpx_eq_u32 exec, -1, v11 (the condition's lanes)
        0x4A14_141A, // v_add_nc_u32 v10, s26, v10 (the slot: base + prefix)
        0xE070_1000,
        0x8002_0A01, // buffer_store_dword v10, v1, s[8:11], 0 offen
        0xBEFE_040C, // the join: s_mov_b64 exec, s[12:13]
        0x4A0C_02FF,
        0x0000_0200, // v_add_nc_u32 v6, 512, v1 (dword 128 + t)
        0x7E12_021A, // v_mov_b32 v9, s26 (the counter's old value the region made)
        0xE070_1000,
        0x8002_0906, // buffer_store_dword v9, v6, s[8:11], 0 offen
    ];
    let mut native = native(&words);
    if let StageIo::Cs(cs) = &mut native.io {
        cs.rsrc2 |= 1 << 15; // 512 bytes of shared memory
    }
    native
}

/// The chooser in `emit_once` on the shared-counter idiom: the per-lane branch around the
/// reservation taken wave-wide by the program's own choice, not by `VICTORY_WAVE_WIDE=1`
/// (which gives the same DXIL) and not by local waves (which refuse the count as data). An
/// explicit `0` keeps the wave-wide branches out. The cases with one host wave's half out of
/// the branch (`s0` of 34 and 40) both halves run and meet at the branch's shared-memory
/// barriers: the dispatch would hang if a half stayed out.
#[test]
fn the_chooser_takes_the_shared_counter_idiom_wave_wide_by_default() {
    let native = shared_counter_program();
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    // (the reservation's count is in the ballot's mbcnt: the exchange's own pair, then the
    // ballot's prefix)
    assert_eq!(p.blocks.iter().flat_map(|b| &b.insts).filter(|i| i.name().starts_with("v_mbcnt")).count(), 6);
    assert!(p.blocks.iter().flat_map(|b| &b.insts).any(|i| i.name() == "ds_add_rtn_u32"));
    // the plain lowering keeps 64-lane waves: the shared memory sits where not every lane runs
    let (wave, _) = lowered_with_wave(&native, &p, &HashSet::new());
    assert_eq!(wave, Some(64), "the branch region holds a write and a read of shared memory");
    // the allocation idiom's count refuses the local waves as data (the reservation is no
    // buffer atomic), at the reservation's own offset as in the original programs
    let st = structure::structure(&p).expect("structure");
    let at = p
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find(|i| i.name() == "ds_add_rtn_u32")
        .map(|i| i.machine.offset)
        .expect("the reservation");
    let refused = lower::wave_local(&p, &st).expect_err("the local waves refuse the shared counter");
    assert_eq!(refused.1, "a count or sum over the wave used as data");
    assert_eq!(refused.0, at, "the refusal stands at the reservation");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let c = crate::dxbc::Container { digest: [0; 16], version: (1, 0), parts: Vec::new() };
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let was = lower::TEST_HOST_WAVE.replace(Some(32));
    let choose = |wide: Option<&str>| {
        // SAFETY: the GPU tests hold ONE_AT_A_TIME while they read these switches.
        unsafe {
            std::env::set_var("VICTORY_WAVE_LOCAL", "0");
            match wide {
                Some(v) => std::env::set_var("VICTORY_WAVE_WIDE", v),
                None => std::env::remove_var("VICTORY_WAVE_WIDE"),
            }
        }
        let r = super::emit_once(&c, &native, &p, &st, &io, &res);
        unsafe {
            std::env::remove_var("VICTORY_WAVE_WIDE");
            std::env::remove_var("VICTORY_WAVE_LOCAL");
        }
        r
    };
    let by_default = choose(None).expect("the program's own choice");
    assert!(choose(Some("0")).is_err(), "an explicit 0 keeps the wave-wide branches out");
    let forced = choose(Some("1")).expect("forced wave-wide branches");
    assert_eq!(by_default.dxil, forced.dxil, "default and 1 take the same path");
    lower::TEST_HOST_WAVE.set(was);
    drop(_one);
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = by_default.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    // the console's run: the ballot's lanes take consecutive slots in the console's order
    // (the first condition lane's slot is the counter's old value the join stored), and every
    // branch lane reads its neighbour's value (across the halves) through shared memory
    for (s0, s1) in [(0u32, 64u32), (10, 46), (34, 64), (40, 50), (0, 32), (0, 0), (64, 0)] {
        let Some(out) = dispatched_words(&by_default, &[s0, s1], 192) else {
            return;
        };
        eprintln!(
            "dispatched_words s0 = {s0}, s1 = {s1}: slots {:?}, base {}",
            &out[..64],
            out[128]
        );
        for t in 0..64u32 {
            let cond = s0 < 64 && t >= s0 && t < s1;
            let branch = s0 < 64 && t >= s0;
            if cond {
                assert_eq!(
                    out[t as usize],
                    out[s0 as usize].wrapping_add(t - s0),
                    "s0 = {s0}, s1 = {s1}: the slot of lane {t} after the first condition lane's"
                );
            } else {
                assert_eq!(out[t as usize], 0, "s0 = {s0}, s1 = {s1}: lane {t} takes no slot");
            }
            assert_eq!(
                out[64 + t as usize],
                if branch { BASE + (t ^ 1) } else { 0 },
                "s0 = {s0}, s1 = {s1}: the neighbour's value read back by lane {t}"
            );
            assert_eq!(
                out[128 + t as usize],
                out[128],
                "s0 = {s0}, s1 = {s1}: lane {t} holds the same counter value as the wave"
            );
            if cond && t == s0 {
                assert_eq!(
                    out[128],
                    out[t as usize],
                    "s0 = {s0}, s1 = {s1}: the first condition lane's slot is the counter's value"
                );
            }
        }
    }
    eprintln!("ran on the hardware device: the shared counter's slots and both halves' reads");
}

/// The wave size a lowering of `native` at a host of 32-lane waves asks for, and the shader.
fn lowered_with_wave(
    native: &NativeProgram,
    p: &ir::Program,
    wide: &HashSet<usize>,
) -> (Option<u32>, HostShader) {
    let st = structure::structure_wide(p, wide).expect("structure");
    let res = resource::track(p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(p, native).expect("io::raise");
    let was = lower::TEST_HOST_WAVE.replace(Some(32));
    let lowered = lower::lower(&lower::Parts {
        native,
        p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    });
    lower::TEST_HOST_WAVE.set(was);
    let lowered = lowered.expect("lower");
    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: res.root_indexed_views,
    };
    (lowered.wave_size, shader)
}

/// Two console waves in a group of 128 threads, each run as two host waves of 32. Lane t goes
/// round a per-lane loop (t >> 4) + 1 times: it writes its sum to LDS and adds that of lane
/// t ^ 63 (in the other host wave of its console wave) with no barrier between, as one console
/// wave may; after the loop every lane adds lane 63's sum (`v_readlane_b32`). The loop's back
/// edge is taken as the console takes it, by each console wave as a whole, and the two console
/// waves go round 4 and 8 times: their host waves meet per console wave
/// ([`lower::with_pair_meetings`]). A group barrier in the loop would wait for the threads of
/// the console wave that left it (`CS_DefragHeap_ComputeRelocations`, groups of 128, whose
/// console waves walk a heap each its own way).
#[test]
fn console_waves_of_one_group_meet_on_their_own_in_loops_of_their_own() {
    let words = [
        0x3402_0082, // v_lshlrev_b32 v1, 2, v0: this lane's LDS dword
        0x3A06_00BF, // v_xor_b32 v3, 63, v0
        0x3406_0682, // v_lshlrev_b32 v3, 2, v3: the partner lane's (other half, same wave)
        0x4A04_0000, // v_add_nc_u32 v2, s0, v0: the sum starts at s0 + t
        0x2C0E_0084, // v_lshrrev_b32 v7, 4, v0
        0x4A0E_0E81, // v_add_nc_u32 v7, 1, v7: rounds (t >> 4) + 1
        0x7E0A_0280, // v_mov_b32 v5, 0
        0xBE8E_047E, // s_mov_b64 s[14:15], exec
        0xD834_0000,
        0x0000_0201, // loop: ds_write_b32 v1, v2
        0xD8D8_0000,
        0x0400_0003, // ds_read_b32 v4, v3
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x4A04_0902, // v_add_nc_u32 v2, v2, v4
        0x4A0A_0A81, // v_add_nc_u32 v5, 1, v5
        0x7DA8_0B07, // v_cmpx_gt_u32 exec, v7, v5: the lanes with rounds left
        0xBF89_FFF7, // s_cbranch_execnz loop
        0xBEFE_040E, // s_mov_b64 exec, s[14:15]
        0xD760_0007,
        0x0001_7F02, // v_readlane_b32 s7, v2, 63
        0x4A04_0407, // v_add_nc_u32 v2, s7, v2
        0xE070_1000,
        0x8002_0201, // buffer_store_dword v2, v1, s[8:11], 0 offen
    ];
    let mut native = native_of(&words, true, 128);
    if let StageIo::Cs(cs) = &mut native.io {
        cs.rsrc2 |= 1 << 15; // 512 bytes of LDS
    }
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let back = (0..p.blocks.len())
        .find(|&b| p.blocks[b].insts.last().is_some_and(|i| i.name() == "s_cbranch_execnz"))
        .expect("the back edge");
    // per lane, the loop's LDS write and read stand where not every lane runs: still 64 lanes,
    // and the lowering names the loop
    lower::take_needs();
    let (wave, _) = lower::with_pair_meetings(|| lowered_with_wave(&native, &p, &HashSet::new()));
    assert_eq!(wave, Some(64));
    let needs = lower::take_needs();
    let st = structure::structure(&p).expect("structure");
    assert_eq!(lower::with_pair_meetings(|| lower::branches_around(&st, &needs)), Some(vec![back]));
    // the back edge taken per console wave: waves of 32, meeting per console wave
    let wide = HashSet::from([back]);
    let (wave, shader) = lower::with_pair_meetings(|| lowered_with_wave(&native, &p, &wide));
    assert_eq!(wave, Some(32));
    assert!(lower::take_needs().is_empty());
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    // the console: each wave's lanes in step, writes before reads
    let console = |s0: u32| {
        let mut out = [0u32; 128];
        let mut lds = [0u32; 128];
        for w in 0..2u32 {
            let lanes = 64 * w..64 * w + 64;
            let mut sum: Vec<u32> = lanes.clone().map(|t| s0.wrapping_add(t)).collect();
            for round in 0..8 {
                let on: Vec<u32> = lanes.clone().filter(|t| round < (t >> 4) + 1).collect();
                if on.is_empty() {
                    break;
                }
                for &t in &on {
                    lds[t as usize] = sum[(t - 64 * w) as usize];
                }
                for &t in &on {
                    let k = (t - 64 * w) as usize;
                    sum[k] = sum[k].wrapping_add(lds[(t ^ 63) as usize]);
                }
            }
            let last = sum[63];
            for t in lanes {
                out[t as usize] = sum[(t - 64 * w) as usize].wrapping_add(last);
            }
        }
        out
    };
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; not run");
        return;
    };
    let (root, pso) = match host.compute_pipeline(&shader) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("the hardware device does not take this program: {e}; not run");
            return;
        }
    };
    for s0 in [0u32, 1000, 0xFFFF_FF00] {
        let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
        for u in &shader.user_data {
            if let (RootType::Constants, 0, 0) = (u.root, u.slot, u.dword) {
                ud[u.index as usize] = s0;
            }
        }
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud))],
                    views: &[View::RawUav(128)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
        let want = console(s0);
        assert_eq!(&out[0][..128], &want[..], "s0 = {s0:#x}");
    }
    eprintln!("ran on the hardware device: both console waves' loops, as the console runs them");
}

/// Which LDS accesses need the host waves of their console wave to meet
/// ([`lower::LdsOrder`]): before a barrier a lane writes its dword and reads it back (the
/// order counts); after it the lanes read and add with atomics only (it does not: a read
/// there may see another lane's atomic, so it is not taken as alike in every lane).
#[test]
fn lds_accesses_after_the_last_plain_write_need_no_meeting() {
    let words = [
        0x3402_0082, // v_lshlrev_b32 v1, 2, v0
        0xD834_0000,
        0x0000_0001, // ds_write_b32 v1, v0
        0xD8D8_0000,
        0x0400_0001, // ds_read_b32 v4, v1
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0xBF8A_0000, // s_barrier
        0xD8D8_0000,
        0x0500_0001, // ds_read_b32 v5, v1
        0xD800_0000,
        0x0000_0001, // ds_add_u32 v1, v0
    ];
    let mut native = native_of(&words, true, 128);
    if let StageIo::Cs(cs) = &mut native.io {
        cs.rsrc2 |= 1 << 15;
    }
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let order = lower::lds_order(&p, &st);
    let name = |&(b, i): &(usize, usize)| (p.blocks[b].insts[i].name(), p.blocks[b].insts[i].machine.offset);
    let mut unordered: Vec<_> = order.unordered.iter().map(name).collect();
    unordered.sort_unstable_by_key(|x| x.1);
    let unstable: Vec<_> = order.unstable.iter().map(name).collect();
    assert_eq!(unordered.iter().map(|x| x.0).collect::<Vec<_>>(), ["ds_read_b32", "ds_add_u32"]);
    assert_eq!(unstable.iter().map(|x| x.0).collect::<Vec<_>>(), ["ds_read_b32"]);
    assert!(unordered[0].1 > 0x10, "the read after the barrier");
}

/// A console wave32 program with console lanes (`v_mbcnt`) in a 32 x 2 group: thread (x, y)
/// stores 1 at dword 32y + x. Every dword must be written once: the host's relabelled thread
/// ids are a bijection of the group. A 32-lane host need not give a host wave a 32-aligned run
/// of flat ids (2-D groups are filled from 16 x 2 tiles on NVIDIA and RDNA), so the first flat
/// id of a wave rounded down gave two waves the same ids (issue #1243); the waves now take
/// their threads from a group counter. With `VICTORY_THREAD_TICKET=0` (the old rounding) the
/// count of dwords written is printed, not checked: it depends on the card.
#[test]
fn the_console_threads_of_a_two_dimensional_group_are_each_given_once() {
    let words = [
        0xD765_0003, // v_mbcnt_lo_u32_b32 v3, exec_lo, 0
        0x0001_007E,
        0x3408_0285, // v_lshlrev_b32 v4, 5, v1
        0x4A08_0104, // v_add_nc_u32 v4, v4, v0
        0x3408_0882, // v_lshlrev_b32 v4, 2, v4
        0x7E0A_0281, // v_mov_b32 v5, 1
        0x38 << 26 | 0x1C << 18 | 1 << 12,
        0x80 << 24 | 2 << 16 | 5 << 8 | 4, // buffer_store_dword v5, v4, s[8:11], 0 offen
    ];
    let mut native = native_of(&words, false, 64);
    native.io = StageIo::Cs(ComputeIo {
        rsrc2: 5 << 1 | 1 << 11, // 5 user SGPRs, thread ids x and y in v0, v1
        threads: [32, 2, 1],
    });
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let lower_with = |ticket: bool| {
        // SAFETY: tests that read this switch hold ONE_AT_A_TIME
        unsafe { std::env::set_var("VICTORY_THREAD_TICKET", if ticket { "1" } else { "0" }) };
        let shader = lowered_on(&native, &p, &HashSet::new(), 32);
        unsafe { std::env::remove_var("VICTORY_THREAD_TICKET") };
        shader.expect("lower")
    };
    let shader = lower_with(true);
    let old = lower_with(false);
    assert_ne!(shader.dxil, old.dxil, "the counter is used for a group of two host waves");
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    let Ok(host) = Host::new(false) else {
        eprintln!("no SM 6.6 hardware device; not run");
        return;
    };
    let run = |shader: &HostShader| -> Option<Vec<u32>> {
        let (root, pso) = match host.compute_pipeline(shader) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("the hardware device does not take this program: {e}; not run");
                return None;
            }
        };
        let ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(ud))],
                    views: &[View::RawUav(64)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
        Some(out[0][..64].to_vec())
    };
    let Some(got) = run(&shader) else { return };
    let missing: Vec<usize> = (0..64).filter(|&i| got[i] != 1).collect();
    assert!(missing.is_empty(), "dwords not written once: {missing:?}");
    if let Some(before) = run(&old) {
        let written = before.iter().filter(|&&d| d == 1).count();
        eprintln!("the old rounding on this device: {written} of 64 dwords written");
    }
    eprintln!("ran on the hardware device: 64 of 64 console threads, each once");
}
