use super::super::tests::{S_ENDPGM, lower_with, texture_and_uav_tables, texture_tables};
use super::super::{Parts, lower};
use crate::native::{HwStage, NativeProgram, StageIo};
use crate::{io, ir, resource, structure};

#[test]
fn cube_array_encodings_and_linked_resinfo_lower() {
    // Common prologue: SRV at s[8:15] (table 0 offset 0), sampler at
    // s[16:19] (table 1 offset 0), raw UAV at s[20:23] (table 0 offset 64).
    let head = [
        0xBE84_0300u32, // s_mov_b32 s4, s0
        0xBE85_0380,    // s_mov_b32 s5, 0
        0xBE86_0301,    // s_mov_b32 s6, s1
        0xBE87_0380,    // s_mov_b32 s7, 0
        0xF40C_0202,
        0xFA00_0000, // s_load_dwordx8 s[8:15], s[4:5], 0
        0xF408_0403,
        0xFA00_0000, // s_load_dwordx4 s[16:19], s[6:7], 0
        0xF408_0502,
        0xFA00_0040, // s_load_dwordx4 s[20:23], s[4:5], 64
        0x7E02_02FF,
        0x3FC0_0000, // v_mov_b32 v1, 1.5
        0x7E04_02FF,
        0x3FC0_0000, // v_mov_b32 v2, 1.5
    ];
    let store_v4 = [
        0xE070_0000u32,
        0x8005_0400, // buffer_store_dword v4, off, s[20:23], 0
        S_ENDPGM,
    ];
    let cases: &[&[u32]] = &[
        // Constant face >= 8.0 (layer 1, face 2 = 10.0).
        &[
            0x7E06_02FF,
            0x4120_0000, // v_mov_b32 v3, 10.0
            0xF09C_0118,
            0x0082_0401, // image_sample_lz v4, v[1:3], s[8:15], s[16:19] dmask:1 dim:CUBE
        ],
        // SGPR 8.0 multiplier in v_fma_f32, followed by image_get_resinfo
        // on a second load of the same table slot.
        &[
            0xBE98_03FF,
            0x4100_0000, // s_mov_b32 s24, 8.0
            0x7E06_0282, // v_mov_b32 v3, 2
            0xD54B_0003,
            0x04CE_3000, // v_fma_f32 v3, v0, s24, v3
            0xF09C_0118,
            0x0082_0401, // image_sample_lz v4, v[1:3], s[8:15], s[16:19] dmask:1 dim:CUBE
            0xF40C_0702,
            0xFA00_0000, // s_load_dwordx8 s[28:35], s[4:5], 0
            0x7E0A_0280, // v_mov_b32 v5, 0
            0xF038_0418,
            0x0007_0605, // image_get_resinfo v6, v5, s[28:35] dmask:4 dim:CUBE
            0x1008_0C04, // v_add_f32 v4, v4, v6
        ],
        // v_fmamk_f32 by 8.0, then image_sample_l with explicit LOD in v4.
        &[
            0x7E06_02F2, // v_mov_b32 v3, 1.0
            0x5806_0700,
            0x4100_0000, // v_fmamk_f32 v3, v0, 8.0, v3
            0x7E08_0280, // v_mov_b32 v4, 0
            0xF090_0118,
            0x0082_0401, // image_sample_l v4, v[1:4], s[8:15], s[16:19] dmask:1 dim:CUBE
        ],
        // v_fmac_f32 by 8.0 with comparison reference before coordinates
        // (image_sample_c_lz).
        &[
            0x7E08_02F2, // v_mov_b32 v4, 1.0
            0x5608_00FF,
            0x4100_0000, // v_fmac_f32 v4, 8.0, v0
            0x7E06_02FF,
            0x3FC0_0000, // v_mov_b32 v3, 1.5 (ref=v1, s=v2, t=v3, face=v4)
            0xF0BC_0118,
            0x0082_0401, // image_sample_c_lz v4, v[1:4], s[8:15], s[16:19] dmask:1 dim:CUBE
        ],
        // v_mul_f32 with omod *2 (4.0 * 2 = 8.0) + v_add_f32.
        &[
            0xD508_0003,
            0x0801_EC00, // v_mul_f32 v3, v0, 4.0 mul:2
            0x0606_06F4, // v_add_f32 v3, 2.0, v3
            0xF09C_0118,
            0x0082_0401, // image_sample_lz v4, v[1:3], s[8:15], s[16:19] dmask:1 dim:CUBE
        ],
        // a16 coordinates: v_cvt_pkrtz_f16_f32 + v_cvt_f16_f32 of 8.0 * slice + face.
        &[
            0x5E02_0501, // v_cvt_pkrtz_f16_f32 v1, v1, v2
            0x7E06_02F4, // v_mov_b32 v3, 2.0
            0x5606_00FF,
            0x4100_0000, // v_fmac_f32 v3, 8.0, v0
            0x7E04_1503, // v_cvt_f16_f32 v2, v3
            0xF09C_0118,
            0x4082_0401, // image_sample_lz v4, v[1:2], s[8:15], s[16:19] dmask:1 dim:CUBE a16
        ],
    ];
    for body in cases {
        let words: Vec<u32> = head.iter().chain(*body).chain(&store_v4).copied().collect();
        let (layout, used) = texture_and_uav_tables();
        let l = lower_with(&words, layout, used).unwrap();
        #[cfg(windows)]
        if let Ok(mut v) = crate::emit::validator::Validator::load(
            crate::emit::validator::Validator::default_path().as_deref(),
        ) {
            let mut dxil = l.dxil.clone();
            v.validate(&mut dxil).expect("DXIL validation failed");
        }
        let _ = l;
    }

    // Pixel-stage `image_sample_b` (implicit LOD + bias before coordinates)
    // with `v_madak_f32` by 8.0.
    let ps_words = [
        0xBE84_0300u32, // s_mov_b32 s4, s0
        0xBE85_0380,    // s_mov_b32 s5, 0
        0xBE86_0301,    // s_mov_b32 s6, s1
        0xBE87_0380,    // s_mov_b32 s7, 0
        0xF40C_0202,
        0xFA00_0000, // s_load_dwordx8 s[8:15], s[4:5], 0
        0xF408_0403,
        0xFA00_0000, // s_load_dwordx4 s[16:19], s[6:7], 0
        0xBE98_03FF,
        0x4100_0000, // s_mov_b32 s24, 8.0
        0x7E00_02F2, // v_mov_b32 v0, 1.0 (slice)
        0x7E02_0280, // v_mov_b32 v1, 0.0 (bias)
        0x7E04_02FF,
        0x3FC0_0000, // v_mov_b32 v2, 1.5 (s)
        0x7E06_02FF,
        0x3FC0_0000, // v_mov_b32 v3, 1.5 (t)
        0x4208_0018,
        0x4000_0000, // v_madak_f32 v4, s24, v0, 2.0
        0xF094_0118,
        0x0082_0401, // image_sample_b v4, v[1:4], s[8:15], s[16:19] dmask:1 dim:CUBE
        0xF800_1801,
        0x0000_0004, // exp mrt0 v4, off, off, off done vm
        S_ENDPGM,
    ];
    let (layout, used) = texture_tables();
    let ps_native = NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 16,
        layout,
        used,
        io: StageIo::Ps {
            inputs: vec![],
            input_addr: 0,
            db_shader_control: 0,
            patches: vec![],
        },
        code: ps_words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&ps_native.code, false, 16).unwrap();
    let st = structure::structure(&p).unwrap();
    let res = resource::track(&p, &ps_native.layout, HwStage::Ps, Some(&st)).unwrap();
    let io = io::raise(&p, &ps_native).unwrap();
    let ps_l = lower(&Parts {
        native: &ps_native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: vec![],
        outputs: vec![super::super::SigElement {
            name: "SV_Target".into(),
            index: 0,
            kind: 16,
            comp: 9,
            interp: 0,
            row: Some(0),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        }],
        prims: vec![],
        mesh_stride: 0,
    })
    .unwrap();
    #[cfg(windows)]
    if let Ok(mut v) = crate::emit::validator::Validator::load(
        crate::emit::validator::Validator::default_path().as_deref(),
    ) {
        let mut dxil = ps_l.dxil.clone();
        v.validate(&mut dxil).expect("PS DXIL validation failed");
    }
    let _ = ps_l;
}
