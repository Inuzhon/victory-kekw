use super::*;
use crate::capture::tests::{buffer, write};
use crate::capture::{Pipeline, Submit};

#[test]
fn a_draw_sees_what_was_bound_before_it_and_the_pipeline_changes_do_not_unbind() {
    let dir = std::env::temp_dir().join(format!("victory-assets-draws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let pipeline = Pipeline {
        id: 7,
        parts: vec![Part::Code { kind: 25, blob: 0 }],
        name: "mesh e84f36c7f9c7b293, pixel 1a567ae8e69216cd".into(),
    };
    let lists = [vec![
        Cmd::RootSignature { graphics: true, root: 1 },
        Cmd::Constants { graphics: true, param: 2, offset: 0, values: vec![1, 2] },
        Cmd::Constants { graphics: true, param: 2, offset: 4, values: vec![3] },
        Cmd::Pipeline { pso: 7 },
        Cmd::VertexBuffers { start: 0, count: 1, views: Some(vec![(Va::At { res: 1, offset: 0 }, 48, 12)]) },
        Cmd::Draw { vertices: 3, instances: 1, first: 0, first_instance: 0 },
        Cmd::Pipeline { pso: 0 },
        Cmd::Draw { vertices: 3, instances: 1, first: 0, first_instance: 0 },
    ]];
    let submits = [Submit { frame: 0, lists: vec![0], deltas: Vec::new(), views: Vec::new() }];
    let path = write(&dir, &[buffer(1, 48, "vb")], &lists, &submits, &[], &[vec![1, 2, 3]], &[pipeline]);
    let capture = Capture::open(&path).unwrap();
    let all = draws(&capture);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].at(), "0:5");
    assert_eq!(all[0].state.pso, 7);
    assert_eq!(all[0].state.binds[&(true, 2)], Bind::Constants(vec![1, 2, 0, 0, 3]));
    assert_eq!(all[0].state.vertex_buffers[&0], (Va::At { res: 1, offset: 0 }, 48, 12));
    assert_eq!(all[0].shaders(&capture), vec![("mesh".into(), "e84f36c7f9c7b293".into()), ("pixel".into(), "1a567ae8e69216cd".into())]);
    assert!(!all[0].state.compute);
    // The second draw has another pipeline bound; the vertex buffers stay.
    assert_eq!(all[1].at(), "0:7");
    assert_eq!(all[1].state.pso, 0);
    assert_eq!(all[1].state.vertex_buffers[&0], (Va::At { res: 1, offset: 0 }, 48, 12));
    let _ = std::fs::remove_dir_all(&dir);
}
