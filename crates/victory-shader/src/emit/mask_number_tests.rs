//! A mask a scalar operation writes, read as a number where not every lane runs: the number
//! the operation computes, whatever lanes the mask holds outside EXEC (`Lower::mask_number`).
//! 32 threads in one console wave: the lanes a root constant names run a body that cuts a
//! scalar mask out of the saved EXEC and a compare mask and reads it as a number. Lowered,
//! validated by `dxil.dll` when present, and run on the host GPU when it takes waves of 32,
//! against the exact result for several sets of active lanes.

use super::host::{Dispatch, Host, Root, View};
use super::{HostShader, lower, validator};
use crate::gfx10::{self, Encoding};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

const S_ENDPGM: u32 = 0xBF81_0000;

fn op(encoding: Encoding, name: &str) -> u32 {
    gfx10::opcode(encoding, name).unwrap_or_else(|| panic!("no opcode for {name}")) as u32
}

/// A VGPR as a 9-bit source field.
fn v(reg: u32) -> u32 {
    256 + reg
}

/// An inline constant as a 9-bit source field.
fn k(n: u32) -> u32 {
    128 + n
}

fn vop1(name: &str, dst: u32, src0: u32) -> u32 {
    op(Encoding::Vop1, name) << 9 | 0x3F << 25 | dst << 17 | src0
}

fn vop2(name: &str, dst: u32, src1: u32, src0: u32) -> u32 {
    op(Encoding::Vop2, name) << 25 | dst << 17 | src1 << 9 | src0
}

fn vopc(name: &str, src1: u32, src0: u32) -> u32 {
    op(Encoding::Vopc, name) << 17 | 0x3E << 25 | src1 << 9 | src0
}

fn sop1(name: &str, dst: u32, src0: u32) -> u32 {
    op(Encoding::Sop1, name) << 8 | 0x17D << 23 | dst << 16 | src0
}

fn sop2(name: &str, dst: u32, src1: u32, src0: u32) -> u32 {
    op(Encoding::Sop2, name) << 23 | 2 << 30 | dst << 16 | src1 << 8 | src0
}

fn sopp(name: &str, imm: u32) -> u32 {
    op(Encoding::Sopp, name) << 16 | 0x17F << 23 | imm & 0xFFFF
}

/// `buffer_store_dword v<data>, v<addr>, s[8:11], <offset>`.
fn store(data: u32, addr: u32, offset: u32) -> [u32; 2] {
    let o = op(Encoding::Mubuf, "buffer_store_dword");
    [
        0x38 << 26 | (o & 0x7F) << 18 | (o >> 7 & 1) << 25 | 1 << 12 | offset & 0xFFF,
        0x80 << 24 | 2 << 16 | data << 8 | addr,
    ]
}

/// The program. `s0`: the lanes that run the body; `s1`: the compare's bound; `s3`: what the
/// scalar mask is cut with. Every lane holds its own bit `1 << v0` in v7, its dword's byte
/// offset `4 * v0` in v6 and the compare mask `s1 < v0` in vcc. The body, entered with EXEC
/// narrowed to `s0` (the old EXEC saved in s20), cuts `s21 = s20 & s3` and `s22 = s21 | vcc`,
/// reads `s22` as a number into v3, compares it with the lane's own bit, and stores both at
/// the lane's dword and 32 further. (The UAV's descriptor is s[8:11]: the scalars stay out of
/// it.)
fn program() -> NativeProgram {
    let mut words = vec![
        0xBE85_0380, // s_mov_b32 s5, 0
        0x3D << 26 | 0x02 << 18 | 8 << 6 | 2,
        125 << 25, // s_load_dwordx4 s[8:11], s[4:5], 0
        vop1("v_mov_b32", 5, k(1)),        // v5 = 1
        vop2("v_lshlrev_b32", 7, 5, v(0)), // v7 = 1 << v0
        vop2("v_lshlrev_b32", 6, 0, k(2)), // v6 = v0 << 2
        vopc("v_cmp_lt_u32", 0, 1),        // vcc = s1 < v0
        sop1("s_and_saveexec_b32", 20, 0), // s20 = EXEC; EXEC &= s0
    ];
    let branch = words.len();
    words.push(sopp("s_cbranch_execz", 0)); // (to the restore; set below)
    words.extend([
        sop2("s_and_b32", 21, 3, 20),      // s21 = s20 & s3
        sop2("s_or_b32", 22, 106, 21),     // s22 = s21 | vcc_lo
        vop1("v_mov_b32", 3, 22),          // v3 = s22
        vopc("v_cmp_ne_u32", 7, 22),       // vcc = s22 != v7
        vop1("v_mov_b32", 4, k(0)),        // v4 = 0
        vop2("v_cndmask_b32", 4, 5, v(4)), // v4 = vcc ? v5 : v4
    ]);
    words.extend(store(3, 6, 0)); // dword[v0] = v3
    words.extend(store(4, 6, 128)); // dword[32 + v0] = v4
    let restore = 4 * words.len() as u32;
    words.push(sop1("s_mov_b32", 126, 20)); // exec_lo = s20
    words.push(S_ENDPGM);
    // The branch over the body: from where it stands to the restore.
    words[branch] = sopp("s_cbranch_execz", (restore - (4 * branch as u32 + 4)) / 4);
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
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
            threads: [32, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// The encoders above give the program [`program`] documents.
#[test]
fn the_program_decodes_to_what_its_comments_say() {
    let text: Vec<String> = gfx10::decode(&program().code)
        .expect("decode")
        .iter()
        .map(|i| i.text(false))
        .collect();
    assert_eq!(
        text,
        [
            "s_mov_b32 s5, 0",
            "s_load_dwordx4 s[8:11], s[4:5], null",
            "v_mov_b32 v5, 1",
            "v_lshlrev_b32 v7, v0, v5",
            "v_lshlrev_b32 v6, 2, v0",
            "v_cmp_lt_u32 vcc_lo, s1, v0",
            "s_and_saveexec_b32 s20, s0",
            "s_cbranch_execz label_004C",
            "s_and_b32 s21, s20, s3",
            "s_or_b32 s22, s21, vcc_lo",
            "v_mov_b32 v3, s22",
            "v_cmp_ne_u32 vcc_lo, s22, v7",
            "v_mov_b32 v4, 0",
            "v_cndmask_b32 v4, v4, v5, vcc_lo",
            "buffer_store_dword v3, v6, s[8:11], 0 offen",
            "buffer_store_dword v4, v6, s[8:11], 0 offen offset:128",
            "s_mov_b32 exec_lo, s20",
            "s_endpgm",
        ]
    );
}

#[test]
fn a_mask_a_scalar_operation_writes_is_the_number_it_computes() {
    let native = program();
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    // The mask read as a number holds lanes outside EXEC where it is written: no ballot of
    // the lanes that run that block can give it.
    let written = |name: &str, reg: u8| {
        p.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find(|i| i.name() == name)
            .and_then(|i| i.write(ir::Reg::S(reg)))
            .unwrap_or_else(|| panic!("no {name} writing s{reg}"))
    };
    for (name, reg) in [("s_and_b32", 21), ("s_or_b32", 22)] {
        let value = written(name, reg);
        assert!(st.masks.contains_key(&value), "{name} s{reg} is a lane mask");
        assert!(!st.active.contains(&value), "and one no ballot at its block gives");
    }
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = io::raise(&p, &native).expect("io::raise");
    let was = lower::TEST_HOST_WAVE.replace(Some(32));
    let lowered = lower::lower_counted(
        &lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        },
        false,
    );
    lower::TEST_HOST_WAVE.set(was);
    let lowered = lowered.expect("the mask read as a number");
    let shader = HostShader {
        ray_queries: Default::default(),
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
        v.validate(&mut shader.dxil.clone()).expect("DXIL validation");
    }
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
    // (the lanes that run the body, the compare's bound, what the scalar mask is cut with,
    // the number the body reads: every lane's saved EXEC and the cut, and the lanes above
    // the bound)
    let cases = [
        (0xFFFF_FFFFu32, 5u32, 0xFFFF_0000u32, 0xFFFF_FFC0u32),
        (0x0000_FFFF, 5, 0xFFFF_0000, 0xFFFF_FFC0),
        (0xAAAA_AAAA, 20, 0xFFFF_0000, 0xFFFF_0000),
        (0x8000_0001, 31, 0x0000_00FF, 0x0000_00FF),
        (0x0000_0001, 0, 0x0000_0001, 0xFFFF_FFFF),
        (0x0000_0000, 5, 0xFFFF_0000, 0xFFFF_FFC0),
    ];
    for (active, bound, cut, number) in cases {
        let compare = if bound >= 31 { 0 } else { !0u32 << (bound + 1) };
        assert_eq!(cut | compare, number, "the number for bound {bound}, cut {cut:#010x}");
        let mut words = vec![0u32; shader.user_data_dwords().max(1) as usize];
        for u in &shader.user_data {
            if u.root == RootType::Constants {
                words[u.index as usize] = [active, bound, 0, cut][u.dword as usize];
            }
        }
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(words))],
                    views: &[View::RawUav(64)],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("dispatch failed: {e}"));
        let runs = |t: u32| active >> t & 1 != 0;
        let expected: Vec<u32> = (0..32)
            .map(|t| if runs(t) { number } else { 0 })
            .chain((0..32).map(|t| if runs(t) { u32::from(number != 1 << t) } else { 0 }))
            .collect();
        assert_eq!(
            out[0], expected,
            "active lanes {active:#010x}, bound {bound}, cut {cut:#010x}"
        );
    }
    eprintln!("ran on the hardware device: the mask's number for six sets of active lanes");
}
