use super::*;
use capture::tests::{buffer, write};
use capture::{Cmd, Part, Pipeline, Submit, Va};

/// The frames of a capture: the submissions and lists each one was made of.
#[test]
fn the_frames_of_a_capture_name_their_lists() {
    let dir = std::env::temp_dir().join(format!("victory-assets-frames-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let resources = [buffer(1, 64, "vertex")];
    let draw = Cmd::Draw { vertices: 3, instances: 1, first: 0, first_instance: 0 };
    let lists = [vec![draw.clone()], vec![draw]];
    let submits = [
        Submit { frame: 0, lists: vec![0], deltas: Vec::new(), views: Vec::new() },
        Submit { frame: 0, lists: vec![1, capture::MISSING], deltas: Vec::new(), views: Vec::new() },
        Submit { frame: 2, lists: vec![capture::MISSING], deltas: Vec::new(), views: Vec::new() },
    ];
    let path = write(&dir, &resources, &lists, &submits, &[], &[], &[]);
    let frames = frame_ranges(&Capture::open(&path).unwrap());
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[&0], (2, 2, 0, 1));
    assert_eq!(frames[&2], (1, 0, 0, 0));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A capture of one triangle, the commands run on it as the tool is run.
#[test]
fn a_capture_draw_is_listed_probed_and_written_as_gltf() {
    let dir = std::env::temp_dir().join(format!("victory-assets-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let capture_dir = dir.join("capture-1");
    let mut vb = Vec::new();
    for p in [[0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        for x in p {
            vb.extend_from_slice(&x.to_le_bytes());
        }
    }
    let pipeline = Pipeline {
        id: 7,
        parts: vec![Part::Layout { elements: vec![("POSITION".into(), [0, 6, 0, 0, 0, 0])] }],
        // As the runtime names it: its shaders' `Debug`.
        name: "[vertex 0123456789abcdef]".into(),
    };
    let lists = [vec![
        Cmd::Pipeline { pso: 7 },
        Cmd::VertexBuffers { start: 0, count: 1, views: Some(vec![(Va::At { res: 1, offset: 0 }, 36, 12)]) },
        Cmd::Topology { kind: 3 },
        Cmd::Draw { vertices: 3, instances: 1, first: 0, first_instance: 0 },
    ]];
    let submits = [Submit { frame: 0, lists: vec![0], deltas: Vec::new(), views: Vec::new() }];
    write(&capture_dir, &[buffer(1, 36, "vb")], &lists, &submits, &[(1, 0, vb)], &[], &[pipeline]);
    let index = dir.join("shaders.tsv");
    std::fs::write(
        &index,
        format!("{}\n0123456789abcdef\tVs\tVS_Thing\tVS_Thing_80bda104_Wrapped\tshaders.rpf\t0\t0\t-\traw\n", shaders::HEADER),
    )
    .unwrap();
    let naming = Naming { index: Some(index), game: None, carriers: Vec::new() };
    let out = dir.join("out");

    run(Cli {
        command: Command::Capture {
            command: CaptureCmd::Mesh { folder: capture_dir.clone(), draw: "0:3".into(), out: out.clone(), call: 0, naming: naming.clone() },
        },
    })
    .unwrap();
    // The file is named after the shader's family and the buffer it is read from.
    let glb = out.join("VS_Thing__b1__l0c3.glb");
    let sidecar = out.join("VS_Thing__b1__l0c3.json");
    assert!(glb.is_file() && sidecar.is_file());
    assert_eq!(&std::fs::read(&glb).unwrap()[..4], b"glTF");
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(text.contains("\"name\": \"VS_Thing_80bda104_Wrapped\""), "{text}");
    assert!(text.contains("\"vertices\": 3"), "{text}");
    assert!(text.contains("\"triangles\": 1"), "{text}");

    for command in [
        CaptureCmd::Probe { folder: capture_dir.clone(), draw: "0:3".into(), naming: naming.clone() },
        CaptureCmd::Draws {
            folder: capture_dir.clone(),
            naming: naming.clone(),
            shader: Some("Thing".into()),
            kind: None,
            list: None,
            all: false,
            json: true,
            limit: None,
        },
        CaptureCmd::Info { folder: capture_dir.clone(), naming: naming.clone() },
        CaptureCmd::Frames { folder: capture_dir.clone(), json: true },
        CaptureCmd::Contents { folder: capture_dir.clone(), resource: vec![1], out: out.clone() },
    ] {
        run(Cli { command: Command::Capture { command } }).unwrap();
    }
    assert_eq!(
        std::fs::read(out.join("1.0.bin")).unwrap(),
        std::fs::read(capture_dir.join("contents.bin")).unwrap(),
    );
    // A draw that is not there is an error, not a crash.
    let missing = run(Cli {
        command: Command::Capture { command: CaptureCmd::Probe { folder: capture_dir.clone(), draw: "0:9".into(), naming: naming.clone() } },
    });
    assert!(missing.unwrap_err().to_string().contains("no draw at 0:9"));

    // Rule #1: a folder inside the source tree is refused.
    let inside = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("out");
    let refused = run(Cli {
        command: Command::Capture {
            command: CaptureCmd::Mesh {
                folder: capture_dir,
                draw: "0:3".into(),
                out: inside.clone(),
                call: 0,
                naming: Naming { index: None, game: None, carriers: Vec::new() },
            },
        },
    });
    assert!(refused.is_err());
    assert!(!inside.exists());
    let _ = std::fs::remove_dir_all(&dir);
}
