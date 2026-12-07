use super::*;

#[test]
fn packed_vertex_outputs_preserve_name_order_and_declared_interpolation() {
    let integer = SigElement {
        name: "TEXCOORD".into(),
        index: 1,
        kind: 0,
        comp: 5,
        interp: 1,
        row: Some(0),
        col: 2,
        cols: 2,
        usage: 3,
        half: false,
    };
    let flat_float = SigElement {
        name: "COLOR".into(),
        index: 0,
        comp: 9,
        col: 0,
        ..integer.clone()
    };
    let smooth_float = SigElement {
        index: 2,
        row: Some(1),
        interp: 2,
        comp: 9,
        ..integer.clone()
    };
    let outputs = [integer, flat_float, smooth_float];
    let mut recovered = super::super::signature(&signature(&outputs, false)).unwrap();
    // DXC orders the row by semantic-name offset even though TEXCOORD
    // occupies z/w and COLOR occupies x/y.
    assert_eq!(recovered[0].name, "TEXCOORD");
    assert_eq!(recovered[1].name, "COLOR");
    // PSV records can be in a different order again.
    let psv = psv(&Psv {
        stage: 1,
        flag: false,
        inputs: &[],
        outputs: &[outputs[2].clone(), outputs[1].clone(), outputs[0].clone()],
        prims: &[],
        mesh: None,
        geometry: None,
        bindings: &[],
        threads: [0; 3],
        wave_size: None,
    });
    recovered[1].interp = 2;
    super::super::vertex_output_interpolation(&psv, &mut recovered).unwrap();
    assert_eq!(recovered.iter().map(|e| e.interp).collect::<Vec<_>>(), [1, 1, 2]);
    assert!(super::super::vertex_output_interpolation(&psv[..psv.len() - 1], &mut recovered)
        .is_err());
}

#[test]
fn mesh_outputs_and_pixel_inputs_read_psv_interpolation() {
    let integer = SigElement {
        name: "TEXCOORD".into(),
        index: 1,
        kind: 0,
        comp: 5,
        interp: 1,
        row: Some(0),
        col: 2,
        cols: 2,
        usage: 3,
        half: false,
    };
    let flat_float = SigElement {
        name: "COLOR".into(),
        index: 0,
        comp: 9,
        col: 0,
        ..integer.clone()
    };
    let smooth_float = SigElement {
        index: 2,
        row: Some(1),
        interp: 2,
        comp: 9,
        ..integer.clone()
    };
    let prim = SigElement {
        name: "SV_PrimitiveID".into(),
        index: 0,
        kind: 10,
        comp: 5,
        interp: 1,
        row: Some(0),
        col: 0,
        cols: 1,
        usage: 1,
        half: false,
    };
    let outputs = [integer, flat_float, smooth_float];
    let mut recovered_out = super::super::signature(&signature(&outputs, false)).unwrap();
    let mesh_psv = psv(&Psv {
        stage: 13,
        flag: false,
        inputs: &[],
        outputs: &outputs,
        prims: &[prim],
        mesh: Some((
            super::super::shader::Mesh {
                max_vertices: 3,
                max_primitives: 1,
                topology: 2,
            },
            0,
        )),
        geometry: None,
        bindings: &[],
        threads: [32, 1, 1],
        wave_size: None,
    });
    recovered_out[1].interp = 2;
    super::super::vertex_output_interpolation(&mesh_psv, &mut recovered_out).unwrap();
    assert_eq!(recovered_out.iter().map(|e| e.interp).collect::<Vec<_>>(), [1, 1, 2]);

    let ps_flat = SigElement {
        name: "TEXCOORD".into(),
        index: 0,
        kind: 0,
        comp: 9,
        interp: 1,
        row: Some(0),
        col: 0,
        cols: 2,
        usage: 0,
        half: false,
    };
    let ps_front = SigElement {
        name: "SV_IsFrontFace".into(),
        index: 0,
        kind: 13,
        comp: 5,
        interp: 0,
        row: Some(0),
        col: 2,
        cols: 1,
        usage: 1,
        half: false,
    };
    let ps_pos = SigElement {
        name: "SV_Position".into(),
        index: 0,
        kind: 3,
        comp: 9,
        interp: 4,
        row: Some(1),
        col: 0,
        cols: 4,
        usage: 15,
        half: false,
    };
    let inputs = [ps_flat, ps_front, ps_pos];
    let mut recovered_in = super::super::signature(&signature(&inputs, true)).unwrap();
    for e in &mut recovered_in {
        e.interp = match e.kind {
            0 => 2,
            13 => 1,
            3 => 5,
            _ => 0,
        };
    }
    let ps_psv = psv(&Psv {
        stage: 0,
        flag: false,
        inputs: &inputs,
        outputs: &[],
        prims: &[],
        mesh: None,
        geometry: None,
        bindings: &[],
        threads: [0; 3],
        wave_size: None,
    });
    super::super::signature_interpolation(&ps_psv, &mut recovered_in, true).unwrap();
    let mode_of = |kind: u8| recovered_in.iter().find(|e| e.kind == kind).unwrap().interp;
    assert_eq!((mode_of(0), mode_of(13), mode_of(3)), (1, 1, 5));
}

#[test]
fn md5_core_matches_the_standard() {
    // Standard MD5 of "abc" with standard padding, through md5_block.
    let mut block = b"abc".to_vec();
    block.push(0x80);
    block.resize(56, 0);
    block.extend(24u64.to_le_bytes());
    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    md5_block(&mut state, block.as_slice().try_into().unwrap());
    let hex: String = state
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(hex, "900150983cd24fb0d6963f7d28e17f72");
}
