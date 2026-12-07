//! A writer of the same bytes, for frames of our own making.

use super::*;

pub struct Enc(pub Vec<u8>);

impl Enc {
    pub fn u8(&mut self, v: u8) -> &mut Self { self.0.push(v); self }
    pub fn u16(&mut self, v: u16) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
    pub fn u32(&mut self, v: u32) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
    pub fn i32(&mut self, v: i32) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
    pub fn u64(&mut self, v: u64) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
    pub fn f32(&mut self, v: f32) -> &mut Self { self.0.extend_from_slice(&v.to_le_bytes()); self }
    pub fn bool(&mut self, v: bool) -> &mut Self { self.u8(u8::from(v)) }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self { self.0.extend_from_slice(v); self }
    pub fn string(&mut self, v: &str) -> &mut Self { self.u32(v.len() as u32).bytes(v.as_bytes()) }
    pub fn blob(&mut self, v: &[u8]) -> &mut Self { self.u64(v.len() as u64).bytes(v) }
    pub fn count(&mut self, n: usize) -> &mut Self { self.u32(n as u32) }
    pub fn slot(&mut self, s: &Slot) -> &mut Self {
        let n = s.desc.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        self.u8(s.kind).u8(s.described).u32(s.res).u32(s.counter).u8(n as u8).bytes(&s.desc[..n])
    }
    pub fn va(&mut self, v: Va) -> &mut Self {
        match v {
            Va::Null => self.u8(0),
            Va::At { res, offset } => self.u8(1).u32(res).u64(offset),
            Va::Unknown { address } => self.u8(2).u64(address),
        }
    }
    pub fn cmd(&mut self, c: &Cmd) -> &mut Self {
        match c {
            Cmd::Draw { vertices, instances, first, first_instance } => self.u8(1).u32(*vertices).u32(*instances).u32(*first).u32(*first_instance),
            Cmd::DrawIndexed { indices, instances, first, base, first_instance } => {
                self.u8(2).u32(*indices).u32(*instances).u32(*first).i32(*base).u32(*first_instance)
            }
            Cmd::Dispatch { groups } => self.u8(3).u32(groups[0]).u32(groups[1]).u32(groups[2]),
            Cmd::DispatchMesh { groups } => self.u8(4).u32(groups[0]).u32(groups[1]).u32(groups[2]),
            Cmd::CopyBuffer { dst, dst_at, src, src_at, len } => self.u8(5).u32(*dst).u64(*dst_at).u32(*src).u64(*src_at).u64(*len),
            Cmd::CopyTexture { dst, at, src, part } => {
                self.u8(6);
                self.loc(*dst).u32(at[0]).u32(at[1]).u32(at[2]);
                self.loc(*src);
                self.bool(part.is_some());
                if let Some(p) = part {
                    for v in p {
                        self.u32(*v);
                    }
                }
                self
            }
            Cmd::CopyResource { dst, src } => self.u8(7).u32(*dst).u32(*src),
            Cmd::Resolve { dst, dst_sub, src, src_sub, format } => self.u8(8).u32(*dst).u32(*dst_sub).u32(*src).u32(*src_sub).i32(*format),
            Cmd::ResolveRegion { dst, dst_sub, at, src, src_sub, part, format, mode } => {
                self.u8(9).u32(*dst).u32(*dst_sub).u32(at[0]).u32(at[1]).u32(*src).u32(*src_sub);
                self.bool(part.is_some());
                if let Some(p) = part {
                    for v in p {
                        self.i32(*v);
                    }
                }
                self.i32(*format).i32(*mode)
            }
            Cmd::Topology { kind } => self.u8(10).i32(*kind),
            Cmd::Viewports { all } => {
                self.u8(11).count(all.len());
                for v in all {
                    for x in v {
                        self.f32(*x);
                    }
                }
                self
            }
            Cmd::Scissors { all } => {
                self.u8(12).count(all.len());
                for v in all {
                    for x in v {
                        self.i32(*x);
                    }
                }
                self
            }
            Cmd::BlendFactor { factor } => {
                self.u8(13).bool(factor.is_some());
                if let Some(f) = factor {
                    for x in f {
                        self.f32(*x);
                    }
                }
                self
            }
            Cmd::StencilRef { value } => self.u8(14).u32(*value),
            Cmd::Pipeline { pso } => self.u8(15).u32(*pso),
            Cmd::Barriers { all } => {
                self.u8(16).count(all.len());
                for b in all {
                    match b {
                        Barrier::Transition { flags, res, sub, before, after } => self.u8(0).i32(*flags).u32(*res).u32(*sub).i32(*before).i32(*after),
                        Barrier::Alias { flags, before, after } => self.u8(1).i32(*flags).u32(*before).u32(*after),
                        Barrier::Uav { flags, res } => self.u8(2).i32(*flags).u32(*res),
                    };
                }
                self
            }
            Cmd::Heaps { heaps } => {
                self.u8(17).count(heaps.len());
                for h in heaps {
                    self.u32(*h);
                }
                self
            }
            Cmd::RootSignature { graphics, root } => self.u8(18).bool(*graphics).u32(*root),
            Cmd::Table { graphics, param, heap, slot } => self.u8(19).bool(*graphics).u32(*param).u32(*heap).u32(*slot),
            Cmd::Constants { graphics, param, offset, values } => {
                self.u8(20).bool(*graphics).u32(*param).u32(*offset).count(values.len());
                for v in values {
                    self.u32(*v);
                }
                self
            }
            Cmd::RootView { graphics, kind, param, va } => self.u8(21).bool(*graphics).u8(*kind).u32(*param).va(*va),
            Cmd::IndexBuffer { view } => {
                self.u8(22).bool(view.is_some());
                if let Some((va, size, format)) = view {
                    self.va(*va).u32(*size).i32(*format);
                }
                self
            }
            Cmd::VertexBuffers { start, count, views } => {
                self.u8(23).u32(*start).u32(*count).bool(views.is_some());
                if let Some(views) = views {
                    self.count(views.len());
                    for (va, size, stride) in views {
                        self.va(*va).u32(*size).u32(*stride);
                    }
                }
                self
            }
            Cmd::Targets { colors, depth } => {
                self.u8(24).count(colors.len());
                for s in colors {
                    self.slot(s);
                }
                self.bool(depth.is_some());
                if let Some(s) = depth {
                    self.slot(s);
                }
                self
            }
            Cmd::ClearDepth { view, flags, depth, stencil, rects } => {
                self.u8(25).slot(view).i32(*flags).f32(*depth).u8(*stencil).count(rects.len());
                for r in rects {
                    for x in r {
                        self.i32(*x);
                    }
                }
                self
            }
            Cmd::ClearTarget { view, color, rects } => {
                self.u8(26).slot(view);
                for x in color {
                    self.f32(*x);
                }
                self.count(rects.len());
                for r in rects {
                    for x in r {
                        self.i32(*x);
                    }
                }
                self
            }
            Cmd::Discard { res, rects, subs } => {
                self.u8(27).u32(*res).count(rects.len());
                for r in rects {
                    for x in r {
                        self.i32(*x);
                    }
                }
                self.bool(subs.is_some());
                if let Some(s) = subs {
                    for x in s {
                        self.u32(*x);
                    }
                }
                self
            }
            Cmd::BeginQuery { heap, kind, index } => self.u8(28).u32(*heap).i32(*kind).u32(*index),
            Cmd::EndQuery { heap, kind, index } => self.u8(29).u32(*heap).i32(*kind).u32(*index),
            Cmd::ResolveQuery { heap, kind, first, count, dst, at } => self.u8(30).u32(*heap).i32(*kind).u32(*first).u32(*count).u32(*dst).u64(*at),
            Cmd::Indirect { signature, most, args, at, count, count_at } => {
                self.u8(31).u32(*signature).u32(*most).u32(*args).u64(*at).u32(*count).u64(*count_at)
            }
            Cmd::WriteImmediate { all } => {
                self.u8(32).count(all.len());
                for (va, value, flags) in all {
                    self.va(*va).u32(*value).i32(*flags);
                }
                self
            }
            Cmd::DepthBounds { min, max } => self.u8(33).f32(*min).f32(*max),
            Cmd::GlobalSync => self.u8(34),
            Cmd::ClearUavFloat { heap, index, view, color, rects } => {
                self.u8(35).u32(*heap).u32(*index).slot(view);
                for x in color {
                    self.f32(*x);
                }
                self.count(rects.len());
                for r in rects {
                    for x in r {
                        self.i32(*x);
                    }
                }
                self
            }
        }
    }
    fn loc(&mut self, l: Loc) -> &mut Self {
        match l {
            Loc::Sub { res, sub } => self.u8(0).u32(res).u32(sub),
            Loc::Placed { res, offset, format, size, pitch } => {
                self.u8(1).u32(res).u64(offset).i32(format).u32(size[0]).u32(size[1]).u32(size[2]).u32(pitch)
            }
        }
    }
    pub fn resource(&mut self, r: &Resource) -> &mut Self {
        self.u32(r.id);
        match r.place {
            Place::Committed { props, flags } => self.u8(0).i32(props.kind).i32(props.cpu).i32(props.pool).i32(flags),
            Place::Placed { heap, offset } => self.u8(1).u32(heap).u64(offset),
            Place::BackBuffer => self.u8(2),
        };
        self.i32(r.desc.dimension).u64(r.desc.alignment).u64(r.desc.width).u32(r.desc.height).u16(r.desc.depth).u16(r.desc.mips);
        self.i32(r.desc.format).u32(r.desc.samples[0]).u32(r.desc.samples[1]).i32(r.desc.layout).i32(r.desc.flags);
        self.i32(r.made_in).bool(r.clear.is_some());
        if let Some(c) = r.clear {
            for v in c {
                self.u32(v);
            }
        }
        self.count(r.state.len());
        for v in &r.state {
            self.u32(*v);
        }
        self.bool(r.idle).bool(r.late).string(&r.name)
    }
    pub fn part(&mut self, p: &Part) -> &mut Self {
        match p {
            Part::Root { root } => self.u8(0).u32(*root),
            Part::Code { kind, blob } => self.u8(1).i32(*kind).u32(*blob),
            Part::Plain { kind, data } => self.u8(2).i32(*kind).blob(data),
            Part::Layout { elements } => {
                self.u8(3).count(elements.len());
                for (name, r) in elements {
                    self.string(name);
                    for v in r {
                        self.u32(*v);
                    }
                }
                self
            }
        }
    }
}

/// A buffer resource of `size` bytes, in the common state.
pub fn buffer(id: u32, size: u64, name: &str) -> Resource {
    Resource {
        id,
        place: Place::Committed { props: HeapProps { kind: 0, cpu: 0, pool: 0 }, flags: 0 },
        desc: Desc { dimension: DIMENSION_BUFFER, alignment: 0, width: size, height: 1, depth: 1, mips: 1, format: 0, samples: [1, 0], layout: 0, flags: 0 },
        made_in: 0,
        clear: None,
        state: Vec::new(),
        idle: false,
        late: false,
        name: name.to_owned(),
    }
}

/// A frame of the given resources, lists (commands), submits and start
/// contents; `shaders` are the code blobs.
pub fn write(
    dir: &Path,
    resources: &[Resource],
    lists: &[Vec<Cmd>],
    submits: &[Submit],
    contents: &[(u32, u64, Vec<u8>)],
    shaders: &[Vec<u8>],
    pipelines: &[Pipeline],
) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let mut enc = Enc(Vec::new());
    enc.bytes(MAGIC).u32(VERSION);
    enc.string("a test adapter").u32(0x10de).u32(0x1234);
    enc.count(0); // notes
    enc.count(0); // heaps
    enc.count(resources.len());
    for r in resources {
        enc.resource(r);
    }
    enc.count(0); // roots
    enc.count(shaders.len());
    let mut shader_file = Vec::new();
    for s in shaders {
        enc.u64(shader_file.len() as u64).u64(s.len() as u64);
        for b in blake3::hash(s).as_bytes() {
            enc.u8(*b);
        }
        shader_file.extend_from_slice(s);
    }
    enc.count(pipelines.len());
    for p in pipelines {
        enc.u32(p.id).count(p.parts.len());
        for part in &p.parts {
            enc.part(part);
        }
        enc.string(&p.name);
    }
    enc.count(0); // signatures
    enc.count(0); // descriptor heaps
    enc.count(0); // query heaps
    enc.count(lists.len());
    let mut list_bytes = Vec::new();
    for l in lists {
        enc.i32(0);
        let mut e = Enc(Vec::new());
        for c in l {
            e.cmd(c);
        }
        list_bytes.push(e.0);
        enc.blob(&list_bytes[list_bytes.len() - 1]);
    }
    enc.count(submits.len());
    for s in submits {
        enc.u32(s.frame).count(s.lists.len());
        for l in &s.lists {
            enc.u32(*l);
        }
        enc.count(s.deltas.len());
        for d in &s.deltas {
            enc.u32(d.res).u64(d.at).u64(d.len).u64(d.file);
        }
        enc.count(s.views.len());
        for (h, i, v) in &s.views {
            enc.u32(*h).u32(*i).slot(v);
        }
    }
    let mut content_file = Vec::new();
    enc.count(contents.len());
    for (res, first, bytes) in contents {
        enc.u32(*res).u64(*first).u32(1).u64(bytes.len() as u64).u64(content_file.len() as u64);
        content_file.extend_from_slice(bytes);
    }
    enc.count(0); // presents
    std::fs::write(dir.join("frame.bin"), &enc.0).unwrap();
    std::fs::write(dir.join("shaders.bin"), &shader_file).unwrap();
    std::fs::write(dir.join("contents.bin"), &content_file).unwrap();
    std::fs::write(dir.join("deltas.bin"), []).unwrap();
    dir.to_path_buf()
}

fn every_command() -> Vec<Cmd> {
    let view = Slot { kind: slot::SAMPLER, described: 1, res: 4, counter: 5, desc: [7; 52] };
    let at = Va::At { res: 3, offset: 1 << 40 };
    let placed = Loc::Placed { res: 5, offset: 512, format: 28, size: [4, 5, 6], pitch: 256 };
    let rects = vec![[1, 2, 3, 4]];
    vec![
        Cmd::Draw { vertices: 1, instances: 2, first: 3, first_instance: 4 },
        Cmd::DrawIndexed { indices: 1, instances: 2, first: 3, base: -4, first_instance: 5 },
        Cmd::Dispatch { groups: [1, 2, 3] },
        Cmd::DispatchMesh { groups: [4, 5, 6] },
        Cmd::CopyBuffer { dst: 1, dst_at: 2, src: 3, src_at: 4, len: 5 },
        Cmd::CopyTexture { dst: Loc::Sub { res: 1, sub: 2 }, at: [3, 4, 5], src: placed, part: Some([1, 2, 3, 4, 5, 6]) },
        Cmd::CopyResource { dst: 1, src: 2 },
        Cmd::Resolve { dst: 1, dst_sub: 2, src: 3, src_sub: 4, format: 28 },
        Cmd::ResolveRegion { dst: 1, dst_sub: 2, at: [3, 4], src: 5, src_sub: 5, part: Some([0, 1, 2, 3]), format: 28, mode: 1 },
        Cmd::Topology { kind: 4 },
        Cmd::Viewports { all: vec![[0.0, 1.0, 2.0, 3.0, 0.5, 1.0]; 2] },
        Cmd::Scissors { all: rects.clone() },
        Cmd::BlendFactor { factor: Some([0.1, 0.2, 0.3, 0.4]) },
        Cmd::BlendFactor { factor: None },
        Cmd::StencilRef { value: 255 },
        Cmd::Pipeline { pso: 9 },
        Cmd::Barriers {
            all: vec![
                Barrier::Transition { flags: 1, res: 2, sub: u32::MAX, before: 4, after: 8 },
                Barrier::Alias { flags: 0, before: 1, after: 2 },
                Barrier::Uav { flags: 0, res: 0 },
            ],
        },
        Cmd::Heaps { heaps: vec![1, 2] },
        Cmd::RootSignature { graphics: true, root: 3 },
        Cmd::Table { graphics: false, param: 1, heap: 2, slot: 1 << 20 },
        Cmd::Constants { graphics: true, param: 1, offset: 2, values: vec![3, 4, 5] },
        Cmd::RootView { graphics: true, kind: slot::CBV, param: 1, va: at },
        Cmd::IndexBuffer { view: Some((at, 5, 42)) },
        Cmd::IndexBuffer { view: None },
        Cmd::VertexBuffers { start: 1, count: 1, views: Some(vec![(Va::Unknown { address: 5 }, 6, 7)]) },
        Cmd::VertexBuffers { start: 1, count: 3, views: None },
        Cmd::Targets { colors: vec![view; 3], depth: Some(view) },
        Cmd::ClearDepth { view, flags: 3, depth: 0.5, stencil: 7, rects: rects.clone() },
        Cmd::ClearTarget { view, color: [1.0, 2.0, 3.0, 4.0], rects: Vec::new() },
        Cmd::Discard { res: 1, rects: rects.clone(), subs: Some([0, 2]) },
        Cmd::BeginQuery { heap: 1, kind: 0, index: 2 },
        Cmd::EndQuery { heap: 1, kind: 0, index: 2 },
        Cmd::ResolveQuery { heap: 1, kind: 2, first: 3, count: 4, dst: 5, at: 6 },
        Cmd::Indirect { signature: 1, most: 2, args: 3, at: 4, count: 0, count_at: 0 },
        Cmd::WriteImmediate { all: vec![(at, 1, 2), (Va::Null, 3, 4)] },
        Cmd::DepthBounds { min: 0.0, max: 1.0 },
        Cmd::GlobalSync,
        Cmd::ClearUavFloat { heap: 1, index: 2, view, color: [1.0, 2.0, 3.0, 4.0], rects },
        Cmd::ClearUavFloat { heap: 1, index: 3, view, color: [0.0; 4], rects: Vec::new() },
        Cmd::GlobalSync,
    ]
}

#[test]
fn every_command_reads_back_as_it_was_written() {
    let all = every_command();
    let mut enc = Enc(Vec::new());
    for c in &all {
        enc.cmd(c);
    }
    assert_eq!(Cmd::all(&enc.0).unwrap(), all);
    // Cut anywhere, it is refused or reads fewer commands, and does not panic.
    for n in 0..enc.0.len() {
        let cut = Cmd::all(&enc.0[..n]);
        assert!(cut.as_ref().map_or(true, |c| c.len() < all.len()), "{n}");
    }
}

#[test]
fn a_capture_of_another_version_or_kind_is_refused() {
    let dir = std::env::temp_dir().join(format!("victory-assets-capture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = write(&dir, &[], &[], &[], &[], &[], &[]);
    let capture = Capture::open(&path).unwrap();
    assert_eq!(capture.frame.adapter, "a test adapter");
    let bytes = std::fs::read(path.join("frame.bin")).unwrap();
    let mut other = bytes.clone();
    other[8] = 2;
    std::fs::write(path.join("frame.bin"), &other).unwrap();
    let refused = Capture::open(&path).err().expect("another version is refused");
    assert!(refused.to_string().contains("another version"), "{refused}");
    std::fs::write(path.join("frame.bin"), b"VICFRAMEnothing at all").unwrap();
    assert!(Capture::open(&path).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_buffer_holds_what_it_started_with_and_what_was_copied_into_it() {
    let dir = std::env::temp_dir().join(format!("victory-assets-buffer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // 1: the vertex buffer (filled by a copy), 2: the upload it comes from.
    let resources = [buffer(1, 64, "vertex"), buffer(2, 32, "upload")];
    let lists = [vec![
        Cmd::CopyBuffer { dst: 1, dst_at: 16, src: 2, src_at: 8, len: 12 },
        Cmd::Draw { vertices: 3, instances: 1, first: 0, first_instance: 0 },
    ]];
    let submits = [Submit { frame: 0, lists: vec![0], deltas: Vec::new(), views: Vec::new() }];
    let path = write(&dir, &resources, &lists, &submits, &[(2, 0, (0..32).collect())], &[], &[]);
    let capture = Capture::open(&path).unwrap();
    // Before the copy: only the zeros it started with.
    assert_eq!(capture.buffer(1, Some((0, 0))).unwrap(), vec![0; 64]);
    // After it: bytes 8..20 of the upload at 16..28.
    let after = capture.buffer(1, Some((0, 1))).unwrap();
    assert_eq!(&after[16..28], &(8..20).collect::<Vec<u8>>());
    assert_eq!(&after[..16], &[0; 16]);
    // The end of the frame is the same.
    assert_eq!(capture.buffer(1, None).unwrap(), after);
    assert_eq!(capture.buffer(2, None).unwrap(), (0..32).collect::<Vec<u8>>());
    let _ = std::fs::remove_dir_all(&dir);
}
