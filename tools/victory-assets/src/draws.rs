//! What a captured frame draws: every draw with the pipeline, shaders and
//! buffers it has bound. Commands are numbered `<list>:<command>`, as
//! `victory replay --listing` numbers them.

use std::collections::BTreeMap;

use anyhow::{Context, Result};

use crate::capture::{Capture, Cmd, Part, Slot, Va};

/// A root argument bound for a draw.
#[derive(Clone, Debug, PartialEq)]
pub enum Bind {
    Constants(Vec<u32>),
    View { kind: u8, va: Va },
    Table { heap: u32, slot: u32 },
}

/// What is bound when a command runs.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub pso: u32,
    /// The last root signature bound, of either kind.
    pub root: u32,
    /// The first descriptor heap set.
    pub heap: u32,
    pub compute: bool,
    /// By (graphics, root parameter).
    pub binds: BTreeMap<(bool, u32), Bind>,
    /// By input slot: address, size, stride.
    pub vertex_buffers: BTreeMap<u32, (Va, u32, u32)>,
    /// Address, size, format.
    pub index_buffer: Option<(Va, u32, i32)>,
    pub topology: i32,
    pub targets: Vec<Slot>,
    pub depth: Option<Slot>,
}

impl State {
    fn apply(&mut self, capture: &Capture, c: &Cmd) {
        match c {
            Cmd::Pipeline { pso } => {
                self.pso = *pso;
                self.compute = capture.pipeline(*pso).is_some_and(|p| {
                    let named = shaders_of(p).iter().any(|(stage, _)| stage == "compute");
                    let coded = p.parts.iter().any(|part| matches!(part, Part::Code { kind: 6, .. }));
                    named || coded
                });
            }
            Cmd::RootSignature { graphics, root } => {
                self.binds.retain(|k, _| k.0 != *graphics);
                self.root = *root;
            }
            Cmd::Heaps { heaps } => self.heap = heaps.first().copied().unwrap_or(0),
            Cmd::Table { graphics, param, heap, slot } => {
                self.binds.insert((*graphics, *param), Bind::Table { heap: *heap, slot: *slot });
            }
            Cmd::Constants { graphics, param, offset, values } => {
                let Bind::Constants(all) = self.binds.entry((*graphics, *param)).or_insert_with(|| Bind::Constants(Vec::new())) else {
                    return;
                };
                let end = *offset as usize + values.len();
                if all.len() < end {
                    all.resize(end, 0);
                }
                all[*offset as usize..end].copy_from_slice(values);
            }
            Cmd::RootView { graphics, kind, param, va } => {
                self.binds.insert((*graphics, *param), Bind::View { kind: *kind, va: *va });
            }
            Cmd::IndexBuffer { view } => self.index_buffer = *view,
            Cmd::VertexBuffers { start, count, views } => {
                for slot in *start..*start + *count {
                    self.vertex_buffers.remove(&slot);
                }
                for (i, view) in views.iter().flatten().enumerate() {
                    self.vertex_buffers.insert(*start + i as u32, *view);
                }
            }
            Cmd::Topology { kind } => self.topology = *kind,
            Cmd::Targets { colors, depth } => {
                self.targets = colors.clone();
                self.depth = *depth;
            }
            _ => {}
        }
    }
}

/// One command that runs the pipeline bound.
#[derive(Clone, Debug)]
pub struct Draw {
    /// The list's place in the frame.
    pub place: usize,
    /// Its place in the list.
    pub command: usize,
    pub submit: usize,
    pub cmd: Cmd,
    pub state: State,
}

/// What kind of work a draw is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Draw,
    DrawIndexed,
    Mesh,
    Dispatch,
    Indirect,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Draw => "draw",
            Kind::DrawIndexed => "drawindexed",
            Kind::Mesh => "mesh",
            Kind::Dispatch => "dispatch",
            Kind::Indirect => "indirect",
        }
    }

    /// Whether it draws geometry (as against a compute dispatch).
    pub fn draws(self) -> bool {
        self != Kind::Dispatch
    }
}

impl Draw {
    pub fn kind(&self) -> Kind {
        match self.cmd {
            Cmd::Draw { .. } => Kind::Draw,
            Cmd::DrawIndexed { .. } => Kind::DrawIndexed,
            Cmd::DispatchMesh { .. } => Kind::Mesh,
            Cmd::Dispatch { .. } => Kind::Dispatch,
            Cmd::Indirect { .. } => Kind::Indirect,
            _ => Kind::Dispatch,
        }
    }

    /// `<list>:<command>`.
    pub fn at(&self) -> String {
        format!("{}:{}", self.place, self.command)
    }

    pub fn shaders(&self, capture: &Capture) -> Vec<(String, String)> {
        capture.pipeline(self.state.pso).map(shaders_of).unwrap_or_default()
    }

    /// How many vertices or indices the command itself names.
    pub fn counts(&self) -> String {
        match self.cmd {
            Cmd::Draw { vertices, instances, first, .. } => format!("vertices {vertices}, instances {instances}, first {first}"),
            Cmd::DrawIndexed { indices, instances, first, base, .. } => {
                format!("indices {indices}, instances {instances}, first {first}, base {base}")
            }
            Cmd::Dispatch { groups } | Cmd::DispatchMesh { groups } => format!("groups {}x{}x{}", groups[0], groups[1], groups[2]),
            Cmd::Indirect { most, .. } => format!("most {most}"),
            _ => String::new(),
        }
    }
}

/// The shaders of a pipeline as the runtime named it: `(stage, hash16)` each.
/// A pipeline without such a name is told by its code blobs, by hash.
pub fn shaders_of(pipeline: &crate::capture::Pipeline) -> Vec<(String, String)> {
    let mut out = Vec::new();
    // The runtime names a pipeline after its shaders' `Debug`: `[mesh <hash>, pixel <hash>]`.
    for part in pipeline.name.split(',') {
        let mut words = part.trim_matches(|c: char| c == '[' || c == ']' || c.is_whitespace()).split_whitespace();
        if let (Some(stage), Some(hash)) = (words.next(), words.next())
            && hash.len() == 16
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            out.push((stage.to_owned(), hash.to_ascii_lowercase()));
        }
    }
    if out.is_empty() {
        for part in &pipeline.parts {
            if let Part::Code { kind, .. } = part {
                out.push((format!("kind{kind}"), String::new()));
            }
        }
    }
    out
}

/// The shaders of a pipeline with the hashes of its code blobs filled in
/// where the name has none.
pub fn shader_hashes(capture: &Capture, pipeline: &crate::capture::Pipeline) -> Vec<(String, String)> {
    let blobs: Vec<String> = pipeline
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Code { blob, .. } => capture.frame.codes.get(*blob as usize).map(|c| c.hash[..8].iter().map(|b| format!("{b:02x}")).collect()),
            _ => None,
        })
        .collect();
    let mut out = shaders_of(pipeline);
    if out.iter().any(|(_, h)| h.is_empty()) {
        // Without names, the blobs in their order are all there is to go by.
        out = blobs.iter().enumerate().map(|(i, h)| (format!("shader{i}"), h.clone())).collect();
    }
    out
}

/// What an indirect call runs: its signature's arguments and how many calls.
#[derive(Clone, Debug)]
pub struct Indirect {
    pub stride: u32,
    /// The kind of each argument (`D3D12_INDIRECT_ARGUMENT_TYPE`).
    pub args: Vec<u32>,
    /// The most calls the command allows.
    pub most: u32,
    pub count: u32,
}

impl Indirect {
    pub fn arg_names(&self) -> String {
        self.args
            .iter()
            .map(|a| match a {
                0 => "draw",
                1 => "drawindexed",
                2 => "dispatch",
                3 => "vertexbuffer",
                4 => "indexbuffer",
                5 => "cbv",
                6 => "cbv-srv",
                7 => "uav",
                8 => "rays",
                9 => "mesh",
                10 => "raster",
                _ => "?",
            })
            .collect::<Vec<_>>()
            .join("+")
    }
}

/// Every command of the frame that runs the pipeline bound, in order.
pub fn draws(capture: &Capture) -> Vec<Draw> {
    let mut out = Vec::new();
    let mut state = State::default();
    for (place, (submit, list)) in capture.places.iter().enumerate() {
        for (command, c) in capture.commands[*list].iter().enumerate() {
            if c.runs_shaders() {
                out.push(Draw { place, command, submit: *submit, cmd: c.clone(), state: state.clone() });
            }
            state.apply(capture, c);
        }
    }
    out
}

/// The one draw at `<list>:<command>`.
pub fn draw_at(capture: &Capture, at: &str) -> Result<Draw> {
    let (place, command) = at
        .split_once(':')
        .and_then(|(l, c)| Some((l.parse::<usize>().ok()?, c.parse::<usize>().ok()?)))
        .with_context(|| format!("{at:?} is not <list>:<command>"))?;
    draws(capture)
        .into_iter()
        .find(|d| d.place == place && d.command == command)
        .with_context(|| format!("no draw at {at}"))
}

/// What an indirect call's arguments say, read from the capture.
pub fn indirect(capture: &Capture, draw: &Draw) -> Result<Indirect> {
    let Cmd::Indirect { signature, most, args, at, count, count_at } = draw.cmd else {
        anyhow::bail!("{} is not an indirect call", draw.at());
    };
    let sig = capture.signature(signature).with_context(|| format!("command signature {signature} is not in the capture"))?;
    let count = if count != 0 {
        let bytes = capture.buffer(count, Some((draw.place, draw.command)))?;
        let at = count_at as usize;
        u32::from_le_bytes(bytes.get(at..at + 4).context("the count is outside its buffer")?.try_into().expect("4 bytes"))
    } else {
        most
    };
    let _ = (args, at, signature);
    Ok(Indirect { stride: sig.stride, args: sig.args.iter().map(|a| a[0]).collect(), most, count })
}

/// The arguments of one call of an indirect draw, as the words they are.
pub fn indirect_args(capture: &Capture, draw: &Draw, call: u32) -> Result<Vec<u32>> {
    let Cmd::Indirect { args, at, .. } = draw.cmd else {
        anyhow::bail!("{} is not an indirect call", draw.at());
    };
    let sig = capture.signature(match draw.cmd { Cmd::Indirect { signature, .. } => signature, _ => 0 }).context("no signature")?;
    let bytes = capture.buffer(args, Some((draw.place, draw.command)))?;
    let start = at as usize + call as usize * sig.stride as usize;
    let words = bytes.get(start..start + sig.stride as usize).context("the arguments are outside their buffer")?;
    Ok(words.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect())
}

#[cfg(test)]
mod tests {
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
}
