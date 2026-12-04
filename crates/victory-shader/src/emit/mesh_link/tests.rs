use super::super::{
    bitcode::{Attr, Term, pred},
    host::{Draw, Host},
    shader::Mesh,
    validator::Validator,
};
use super::*;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FEATURE_D3D12_OPTIONS7, D3D12_FEATURE_DATA_D3D12_OPTIONS7, D3D12_MESH_SHADER_TIER_NOT_SUPPORTED,
};

fn varying(index: u32) -> SigElement {
    SigElement {
        name: "TEXCOORD".to_owned(),
        index,
        kind: 0,
        comp: 9,
        interp: 2,
        row: Some(index + 1),
        col: 0,
        cols: 4,
        usage: 15,
        half: false,
    }
}

fn mesh() -> Shader {
    let mut shader = Shader::new(false);
    shader.threads = Some([128, 1, 1]);
    shader.mesh = Some(Mesh { max_vertices: 128, max_primitives: 1, topology: 2 });
    shader.outputs.push(SigElement {
        name: "SV_Position".to_owned(),
        kind: 3,
        interp: 4,
        row: Some(0),
        ..varying(0)
    });
    shader.outputs.extend((0..16).map(varying));

    let b = shader.entry;
    let zero = shader.m.i32(0);
    let one = shader.m.i32(1);
    let two = shader.m.i32(2);
    let three = shader.m.i32(3);
    shader.op(b, "setMeshOutputCounts", Attr::NoUnwind, shader.t.void, 168, &[three, one]);
    let thread = shader.op(b, "flattenedThreadIdInGroup.i32", Attr::ReadNone, shader.t.i32, 96, &[]);
    let first = shader.m.cmp(b, pred::EQ, thread, zero);
    let writes = shader.m.new_block();
    let done = shader.m.new_block();
    shader.m.terminate(b, Term::CondBr(first, writes, done));
    shader.op(writes, "emitIndices", Attr::NoUnwind, shader.t.void, 169, &[zero, zero, one, two]);
    let vertices = [[-1.0, 1.0], [3.0, 1.0], [-1.0, -3.0]];
    for (vertex, [x, y]) in vertices.into_iter().enumerate() {
        for id in 0..shader.outputs.len() {
            let values: [f32; 4] = match id {
                0 => [x, y, 0.5, 1.0],
                1 => [f32::from(u8::from(vertex == 1)), f32::from(u8::from(vertex == 2)), 0.0, 0.0],
                16 => [0.0, 0.0, 0.25, 1.0],
                _ => [0.0; 4],
            };
            for (col, value) in values.into_iter().enumerate() {
                let args = [
                    shader.m.i32(id as u32),
                    zero,
                    shader.m.i8(col as u8),
                    shader.m.f32(value.to_bits()),
                    shader.m.i32(vertex as u32),
                ];
                shader.op(writes, "storeVertexOutput.f32", Attr::NoUnwind, shader.t.void, 171, &args);
            }
        }
    }
    shader.m.terminate(writes, Term::Br(done));
    shader.m.terminate(done, Term::Ret);
    shader
}

fn pixel() -> Shader {
    let mut shader = Shader::new(true);
    shader.inputs = (0..16)
        .map(|id| SigElement {
            usage: match id {
                0 => 3,
                15 => 12,
                _ => 0,
            },
            ..varying(id)
        })
        .collect();
    shader.outputs.push(SigElement {
        name: "SV_Target".to_owned(),
        kind: 16,
        interp: 0,
        row: Some(0),
        ..varying(0)
    });
    let b = shader.entry;
    let zero = shader.m.i32(0);
    for (out, (input, col)) in [(0, 0), (0, 1), (15, 2), (15, 3)].into_iter().enumerate() {
        let args = [shader.m.i32(input), zero, shader.m.i8(col), shader.m.undef(shader.t.i32)];
        let value = shader.op(b, "loadInput.f32", Attr::ReadNone, shader.t.f32, 4, &args);
        let args = [zero, zero, shader.m.i8(out as u8), value];
        shader.op(b, "storeOutput.f32", Attr::NoUnwind, shader.t.void, 5, &args);
    }
    shader.m.terminate(b, Term::Ret);
    shader
}

#[test]
fn linking_an_oversized_mesh_preserves_pixel_interpolants() {
    let _one = super::super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    assert!(mesh_requires_link(&mesh().finish()).unwrap());
    let mut ps = pixel();
    with_inputs(vec![], || apply(&mut ps));
    assert_eq!(ps.inputs.iter().map(|input| input.cols).collect::<Vec<_>>(), [2, 4]);
    let mut ms = mesh();
    with_inputs(ps.inputs.clone(), || apply(&mut ms));
    let (mut ms, mut ps) = (ms.finish(), ps.finish());
    assert!(!mesh_requires_link(&ms).unwrap());
    if let Ok(mut validator) = Validator::load(Validator::default_path().as_deref()) {
        validator.validate(&mut ms).unwrap();
        validator.validate(&mut ps).unwrap();
    }

    for (label, warp) in [("hardware", false), ("WARP", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("{label}: no SM 6.6 device; skipped");
            continue;
        };
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        // SAFETY: the query writes one structure of the specified size.
        let checked = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS7,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
        };
        if checked.is_err() || options.MeshShaderTier == D3D12_MESH_SHADER_TIER_NOT_SUPPORTED {
            eprintln!("{label}: no mesh shader support; skipped");
            continue;
        }
        let root = host.root_signature_for(&[]).unwrap();
        let pipeline = host.mesh_pipeline_with(&root, &ms, &ps).unwrap_or_else(|e| panic!("{label}: {e}"));
        let texels = host
            .draw(&root, &pipeline, &Draw {
                roots: vec![],
                textures: &[],
                samplers: &[],
                vertices: &[],
                stride: 0,
                size: (16, 16),
                mesh_groups: 1,
            })
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(texels.len(), 256);
        for (i, texel) in texels.into_iter().enumerate() {
            let expected = [((i % 16) as f32 + 0.5) / 32.0, ((i / 16) as f32 + 0.5) / 32.0, 0.25, 1.0];
            assert!(texel.iter().zip(expected).all(|(value, expected)| (value - expected).abs() < 1e-5),
                "{label}: texel {i} is {texel:?} instead of {expected:?}");
        }
        eprintln!("{label}: linked triangle matched all 256 texels");
    }
}
