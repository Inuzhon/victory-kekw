//! End-to-end test of a descriptor picked from the view heap at an index
//! the program computes, whose address the code then reads as data: the
//! shadow rays of the title (`shadowmask:CS_TraceShadowRays`) read a picked
//! view's address to walk its ray-tracing structure. The synthetic GFX10
//! program picks one of two heap slots by a root constant, and the lowered
//! shader reads the host's table of view addresses (`shader.rs`
//! `view_address_base`) by that index; two dispatches over two slots with
//! different words must give each slot's own pair. The table itself the
//! test supplies as a root SRV, as the host's strides buffer holds it.

use windows::Win32::Graphics::Direct3D12::*;

use super::host::{Dispatch, Host, Root, View};
use super::{HostShader, SLOT_STRIDES, SLOT_STRIDES_COUNT, lower, validator, view_address_base};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, RootParam, ResourceType, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

/// s_load_dwordx4 s[dst:dst+3], s[base:base+1], soffset `soffset` (or none
/// when `soffset` is 125), byte offset `off`.
fn s_load_dwordx4(dst: u8, base: u8, soffset: u8, off: u32) -> [u32; 2] {
    [
        0x3D << 26 | 0x02 << 18 | u32::from(dst) << 6 | u32::from(base) >> 1,
        u32::from(soffset) << 25 | off,
    ]
}

/// buffer_store_dword v[data], off, s[rsrc:rsrc+3], 0 (offset `off` bytes).
fn buffer_store_dword(data: u8, rsrc: u8, off: u32) -> [u32; 2] {
    [
        0x38 << 26 | 0x1C << 18 | off & 0xFFF,
        0x80 << 24 | u32::from(rsrc) >> 2 << 16 | u32::from(data) << 8,
    ]
}

/// Builds the shader: the heap at s0 (its base 0), the slot selector at s1
/// (the byte address of the slot: `selector * 32`), the output raw UAV's
/// descriptor from the table at s5 (offset 64). The heap descriptor's
/// address dwords are stored to the UAV's first two dwords.
fn build() -> HostShader {
    let mut words = Vec::new();
    // The slot's byte address: the selector over 32 bytes a slot.
    words.push(0x8F02_FF01); // s_lshl_b32 s2, s1, 5
    words.push(5);
    words.push(0xBE84_0300); // s_mov_b32 s4, s0
    words.push(0xBE85_0380); // s_mov_b32 s5, 0
    // The heap-picked descriptor: soffset s2.
    words.extend_from_slice(&s_load_dwordx4(8, 4, 2, 0));
    words.push(0xBE87_0380); // s_mov_b32 s7, 0
    // The output UAV's descriptor from the table.
    words.extend_from_slice(&s_load_dwordx4(12, 6, 125, 64));
    words.push(0xBF8C_C07F); // s_waitcnt lgkmcnt(0)
    words.push(0x7E08_0208); // v_mov_b32 v4, s8
    words.push(0x7E0A_0209); // v_mov_b32 v5, s9
    words.extend_from_slice(&buffer_store_dword(4, 12, 0));
    words.extend_from_slice(&buffer_store_dword(5, 12, 4));
    words.push(0xBF81_0000); // s_endpgm
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 8,
        layout: vec![
            // The heap: its 32-bit base at user data 0 (s0).
            RootParam {
                root: RootType::ResourceHeap,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            // The slot selector: a 32-bit constant (s1).
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 1,
                slot: 1,
            },
            // The table with the output UAV (its 32-bit base at s6).
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 6,
                slot: 2,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 16,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 6,
            slot: 2,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2 << 1,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("track");
    let io = io::raise(&p, &native).expect("io::raise");
    let lowered = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .expect("lower");
    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: Vec::new(),
    };
    assert!(
        shader.root_srvs.contains(&SLOT_STRIDES),
        "a shader that takes a heap descriptor's address binds the strides table"
    );
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        let mut copy = shader.dxil.clone();
        v.validate(&mut copy).expect("DXIL validation failed");
    }
    shader
}

/// Runs `shader` over `slot` of the heap: the two address words it stored.
fn words_of(
    shader: &HostShader,
    host: &Host,
    root: &windows::Win32::Graphics::Direct3D12::ID3D12RootSignature,
    pso: &windows::Win32::Graphics::Direct3D12::ID3D12PipelineState,
    slot: u32,
    table: &[u32],
) -> Vec<u32> {
    let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
    for u in &shader.user_data {
        match (u.root, u.slot) {
            (RootType::Table, 2) => ud[u.index as usize] = 0,
            // The slot selector (the program shifts it into a byte address).
            (RootType::Constants, 1) => ud[u.index as usize] = slot,
            (RootType::Constants, 0) => ud[u.index as usize] = 0,
            other => panic!("unexpected user data {other:?}"),
        }
    }
    // The root signature's parameters: the user data first, then the root
    // views by slot.
    let mut slots: Vec<u8> = shader.root_srvs.clone();
    slots.sort_unstable();
    slots.dedup();
    let param = 1
        + slots
            .iter()
            .position(|&r| r == SLOT_STRIDES)
            .expect("the strides table") as u32;
    let roots = vec![
        (0u32, Root::Constants(ud)),
        (param, Root::View { srv: true, data: table.to_vec() }),
    ];
    let out = host
        .dispatch(
            root,
            pso,
            &Dispatch {
                roots,
                views: &[View::RawUav(1), View::RawUav(1), View::RawUav(8)],
                samplers: &[],
                groups: [1, 1, 1],
            },
        )
        .expect("dispatch");
    // The shader stores to the table's UAV (heap slot 2, the third view).
    out[2].clone()
}

#[test]
fn a_heap_picked_descriptor_gives_each_slot_its_own_address() {
    let shader = build();
    let base = view_address_base() as usize;
    assert_eq!(base, SLOT_STRIDES_COUNT as usize);
    // Two slots with different words, each the address of a view (the low
    // dword, then the bits from 32 up).
    let pairs = [[0x0800_1234u32, 0x0000_0021], [0x7234_5678, 0x0000_0043]];
    let mut table = vec![0u32; base + pairs.len() * 2];
    for (n, want) in pairs.iter().enumerate() {
        table[base + n * 2] = want[0];
        table[base + n * 2 + 1] = want[1];
    }
    // One GPU test at a time, with the other device tests.
    let _one = super::valu_tests::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for (backend, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else { continue };
        let (root, pso) = host
            .compute_pipeline(&shader)
            .unwrap_or_else(|e| panic!("{backend}: compute_pipeline failed: {e}"));
        for (slot, want) in pairs.iter().enumerate() {
            let got = words_of(&shader, &host, &root, &pso, slot as u32, &table);
            assert_eq!(&got[..2], want, "{backend}: slot {slot}");
        }
    }
}
