//! A captured frame: what `victory replay` reads, read here without the engine.
//!
//! The bytes are those of the engine's `replay::wire` (version 1): plain
//! little-endian fields in order, an enum as its kind byte then its fields.
//! The layout is not kept compatible between versions beyond that number, so
//! a capture of another version is refused rather than misread.

use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

pub const VERSION: u32 = 1;
pub const MAGIC: &[u8; 8] = b"VICFRAME";
/// No object.
pub const NONE: u32 = 0;
/// In `Submit::lists`: a list that was not recorded.
pub const MISSING: u32 = u32::MAX;
/// In `Content::file`: all bytes are zero.
pub const ZERO: u64 = u64::MAX;
/// `D3D12_RESOURCE_DIMENSION_BUFFER`.
pub const DIMENSION_BUFFER: i32 = 1;

/// Kinds of a descriptor slot, as the engine numbers them. Some are only read
/// as a view's kind.
#[allow(dead_code)]
pub mod slot {
    pub const EMPTY: u8 = 0;
    pub const CBV: u8 = 1;
    pub const SRV: u8 = 2;
    pub const UAV: u8 = 3;
    pub const SAMPLER: u8 = 4;
    pub const RTV: u8 = 5;
    pub const DSV: u8 = 6;
}

/// What a descriptor slot holds: the view last made in it. `desc` is the
/// view's description as D3D12 lays it out; a constant buffer view's buffer
/// is in `res` and, in place of the address, the offset in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub kind: u8,
    pub described: u8,
    pub res: u32,
    pub counter: u32,
    pub desc: [u8; 52],
}

impl Slot {
    pub const EMPTY: Slot = Slot { kind: slot::EMPTY, described: 0, res: NONE, counter: NONE, desc: [0; 52] };

    /// The offset in the buffer of a constant buffer view (in a capture file
    /// the address's place).
    pub fn address(&self) -> u64 {
        u64::from_le_bytes(self.desc[..8].try_into().expect("8 bytes"))
    }

    /// A word of the description.
    pub fn word(&self, i: usize) -> u32 {
        u32::from_le_bytes(self.desc[i * 4..i * 4 + 4].try_into().expect("4 bytes"))
    }
}

/// A GPU address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Va {
    Null,
    At { res: u32, offset: u64 },
    /// In no buffer the recorder knows.
    Unknown { address: u64 },
}

/// One side of a texture copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loc {
    Sub { res: u32, sub: u32 },
    Placed { res: u32, offset: u64, format: i32, size: [u32; 3], pitch: u32 },
}

/// One barrier of a `ResourceBarrier` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Barrier {
    Transition { flags: i32, res: u32, sub: u32, before: i32, after: i32 },
    Alias { flags: i32, before: u32, after: u32 },
    Uav { flags: i32, res: u32 },
}

/// A command of a list, objects by id, views by what they hold.
#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    Draw { vertices: u32, instances: u32, first: u32, first_instance: u32 },
    DrawIndexed { indices: u32, instances: u32, first: u32, base: i32, first_instance: u32 },
    Dispatch { groups: [u32; 3] },
    DispatchMesh { groups: [u32; 3] },
    CopyBuffer { dst: u32, dst_at: u64, src: u32, src_at: u64, len: u64 },
    CopyTexture { dst: Loc, at: [u32; 3], src: Loc, part: Option<[u32; 6]> },
    CopyResource { dst: u32, src: u32 },
    Resolve { dst: u32, dst_sub: u32, src: u32, src_sub: u32, format: i32 },
    ResolveRegion { dst: u32, dst_sub: u32, at: [u32; 2], src: u32, src_sub: u32, part: Option<[i32; 4]>, format: i32, mode: i32 },
    Topology { kind: i32 },
    Viewports { all: Vec<[f32; 6]> },
    Scissors { all: Vec<[i32; 4]> },
    BlendFactor { factor: Option<[f32; 4]> },
    StencilRef { value: u32 },
    Pipeline { pso: u32 },
    Barriers { all: Vec<Barrier> },
    Heaps { heaps: Vec<u32> },
    RootSignature { graphics: bool, root: u32 },
    Table { graphics: bool, param: u32, heap: u32, slot: u32 },
    Constants { graphics: bool, param: u32, offset: u32, values: Vec<u32> },
    RootView { graphics: bool, kind: u8, param: u32, va: Va },
    IndexBuffer { view: Option<(Va, u32, i32)> },
    VertexBuffers { start: u32, count: u32, views: Option<Vec<(Va, u32, u32)>> },
    Targets { colors: Vec<Slot>, depth: Option<Slot> },
    ClearDepth { view: Slot, flags: i32, depth: f32, stencil: u8, rects: Vec<[i32; 4]> },
    ClearTarget { view: Slot, color: [f32; 4], rects: Vec<[i32; 4]> },
    Discard { res: u32, rects: Vec<[i32; 4]>, subs: Option<[u32; 2]> },
    BeginQuery { heap: u32, kind: i32, index: u32 },
    EndQuery { heap: u32, kind: i32, index: u32 },
    ResolveQuery { heap: u32, kind: i32, first: u32, count: u32, dst: u32, at: u64 },
    Indirect { signature: u32, most: u32, args: u32, at: u64, count: u32, count_at: u64 },
    WriteImmediate { all: Vec<(Va, u32, i32)> },
    DepthBounds { min: f32, max: f32 },
    GlobalSync,
    ClearUavFloat { heap: u32, index: u32, view: Slot, color: [f32; 4] },
}

impl Cmd {
    /// The commands of a list's bytes.
    pub fn all(bytes: &[u8]) -> Result<Vec<Cmd>> {
        let mut from = Dec::new(bytes);
        let mut all = Vec::new();
        while from.left() != 0 {
            all.push(cmd(&mut from)?);
        }
        Ok(all)
    }

    /// Whether it runs the pipeline bound.
    pub fn runs_shaders(&self) -> bool {
        matches!(
            self,
            Cmd::Draw { .. } | Cmd::DrawIndexed { .. } | Cmd::Dispatch { .. } | Cmd::DispatchMesh { .. } | Cmd::Indirect { .. }
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapProps {
    pub kind: i32,
    pub cpu: i32,
    pub pool: i32,
}

/// A resource description (`D3D12_RESOURCE_DESC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Desc {
    pub dimension: i32,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth: u16,
    pub mips: u16,
    pub format: i32,
    pub samples: [u32; 2],
    pub layout: i32,
    pub flags: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heap {
    pub id: u32,
    pub size: u64,
    pub props: HeapProps,
    pub alignment: u64,
    pub flags: i32,
}

/// How a resource got its memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Committed { props: HeapProps, flags: i32 },
    Placed { heap: u32, offset: u64 },
    /// A swap chain's buffer.
    BackBuffer,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Resource {
    pub id: u32,
    pub place: Place,
    pub desc: Desc,
    pub made_in: i32,
    pub clear: Option<[u32; 5]>,
    pub state: Vec<u32>,
    /// Not the one in use where placed resources overlap.
    pub idle: bool,
    /// Made after the frame started.
    pub late: bool,
    pub name: String,
}

impl Resource {
    pub fn is_buffer(&self) -> bool {
        self.desc.dimension == DIMENSION_BUFFER
    }
}

/// A part of a pipeline description.
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Root { root: u32 },
    /// Shader code: the number of its blob (`Frame::codes`).
    Code { kind: i32, blob: u32 },
    Plain { kind: i32, data: Vec<u8> },
    /// Each element: its semantic name, then semantic index, format, input
    /// slot, aligned byte offset, input slot class, instance data step rate.
    Layout { elements: Vec<(String, [u32; 6])> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pipeline {
    pub id: u32,
    pub parts: Vec<Part>,
    pub name: String,
}

/// Bytes in `shaders.bin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Code {
    pub at: u64,
    pub len: u64,
    pub hash: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub id: u32,
    pub stride: u32,
    /// Each argument: its type, then what its type adds.
    pub args: Vec<[u32; 4]>,
    pub root: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DescriptorHeap {
    pub id: u32,
    pub kind: i32,
    pub count: u32,
    pub flags: i32,
    pub runs: Vec<(u32, u32, Slot)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryHeap {
    pub id: u32,
    pub kind: i32,
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct List {
    pub kind: i32,
    pub commands: Vec<u8>,
}

/// Bytes the CPU (or an earlier submission) put into a buffer the CPU sees,
/// by the time a submission went to the card (in `deltas.bin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delta {
    pub res: u32,
    pub at: u64,
    pub len: u64,
    pub file: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Submit {
    pub frame: u32,
    /// Lists by number; [`MISSING`] for one that was not recorded.
    pub lists: Vec<u32>,
    pub deltas: Vec<Delta>,
    /// Descriptor slots written since the submission before: heap, slot, view.
    pub views: Vec<(u32, u32, Slot)>,
}

/// Contents at the start of the frame, in `contents.bin`: of a buffer, `len`
/// bytes from `first`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Content {
    pub res: u32,
    pub first: u64,
    pub count: u32,
    pub len: u64,
    pub file: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Present {
    pub submits: u32,
    pub res: u32,
    pub width: u32,
    pub height: u32,
    pub format: i32,
    pub pitch: u32,
    pub file: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub adapter: String,
    pub vendor: u32,
    pub device: u32,
    /// What the recorder could not record, and how it went.
    pub notes: Vec<String>,
    pub heaps: Vec<Heap>,
    pub resources: Vec<Resource>,
    /// Root signatures by id: their serialised bytes.
    pub roots: Vec<(u32, Vec<u8>)>,
    pub codes: Vec<Code>,
    pub pipelines: Vec<Pipeline>,
    pub signatures: Vec<Signature>,
    pub descriptor_heaps: Vec<DescriptorHeap>,
    pub query_heaps: Vec<QueryHeap>,
    pub lists: Vec<List>,
    pub submits: Vec<Submit>,
    pub contents: Vec<Content>,
    pub presents: Vec<Present>,
}

/// Bytes being read.
pub struct Dec<'a> {
    bytes: &'a [u8],
}

impl<'a> Dec<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Dec { bytes }
    }

    pub fn left(&self) -> usize {
        self.bytes.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.bytes.len() < n {
            bail!("the capture ends too early");
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().expect("2 bytes")))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }

    fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }

    fn array<T: Default + Copy, const N: usize>(&mut self, mut f: impl FnMut(&mut Dec<'a>) -> Result<T>) -> Result<[T; N]> {
        let mut out = [T::default(); N];
        for x in &mut out {
            *x = f(self)?;
        }
        Ok(out)
    }

    fn vec<T>(&mut self, mut f: impl FnMut(&mut Dec<'a>) -> Result<T>) -> Result<Vec<T>> {
        let n = self.u32()? as usize;
        // At least a byte each: a wild count is refused, not allocated.
        if n > self.left() {
            bail!("a list longer than the capture");
        }
        (0..n).map(|_| f(self)).collect()
    }

    fn opt<T>(&mut self, f: impl FnOnce(&mut Dec<'a>) -> Result<T>) -> Result<Option<T>> {
        Ok(if self.bool()? { Some(f(self)?) } else { None })
    }

    fn string(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| anyhow!("a name that is not text"))
    }

    fn blob(&mut self) -> Result<Vec<u8>> {
        let n = self.u64()? as usize;
        Ok(self.take(n)?.to_vec())
    }
}

fn slot(d: &mut Dec) -> Result<Slot> {
    let (kind, described) = (d.u8()?, d.u8()?);
    let (res, counter) = (d.u32()?, d.u32()?);
    let n = d.u8()? as usize;
    if n > 52 {
        bail!("a view's description");
    }
    let mut desc = [0; 52];
    desc[..n].copy_from_slice(d.take(n)?);
    Ok(Slot { kind, described, res, counter, desc })
}

fn va(d: &mut Dec) -> Result<Va> {
    Ok(match d.u8()? {
        0 => Va::Null,
        1 => Va::At { res: d.u32()?, offset: d.u64()? },
        2 => Va::Unknown { address: d.u64()? },
        _ => bail!("an address of a kind that does not exist"),
    })
}

fn loc(d: &mut Dec) -> Result<Loc> {
    Ok(match d.u8()? {
        0 => Loc::Sub { res: d.u32()?, sub: d.u32()? },
        1 => Loc::Placed { res: d.u32()?, offset: d.u64()?, format: d.i32()?, size: d.array(|d| d.u32())?, pitch: d.u32()? },
        _ => bail!("a copy's place of a kind that does not exist"),
    })
}

fn barrier(d: &mut Dec) -> Result<Barrier> {
    Ok(match d.u8()? {
        0 => Barrier::Transition { flags: d.i32()?, res: d.u32()?, sub: d.u32()?, before: d.i32()?, after: d.i32()? },
        1 => Barrier::Alias { flags: d.i32()?, before: d.u32()?, after: d.u32()? },
        2 => Barrier::Uav { flags: d.i32()?, res: d.u32()? },
        _ => bail!("a barrier of a kind that does not exist"),
    })
}

fn cmd(d: &mut Dec) -> Result<Cmd> {
    Ok(match d.u8()? {
        1 => Cmd::Draw { vertices: d.u32()?, instances: d.u32()?, first: d.u32()?, first_instance: d.u32()? },
        2 => Cmd::DrawIndexed { indices: d.u32()?, instances: d.u32()?, first: d.u32()?, base: d.i32()?, first_instance: d.u32()? },
        3 => Cmd::Dispatch { groups: d.array(|d| d.u32())? },
        4 => Cmd::DispatchMesh { groups: d.array(|d| d.u32())? },
        5 => Cmd::CopyBuffer { dst: d.u32()?, dst_at: d.u64()?, src: d.u32()?, src_at: d.u64()?, len: d.u64()? },
        6 => Cmd::CopyTexture { dst: loc(d)?, at: d.array(|d| d.u32())?, src: loc(d)?, part: d.opt(|d| d.array(|d| d.u32()))? },
        7 => Cmd::CopyResource { dst: d.u32()?, src: d.u32()? },
        8 => Cmd::Resolve { dst: d.u32()?, dst_sub: d.u32()?, src: d.u32()?, src_sub: d.u32()?, format: d.i32()? },
        9 => Cmd::ResolveRegion {
            dst: d.u32()?,
            dst_sub: d.u32()?,
            at: d.array(|d| d.u32())?,
            src: d.u32()?,
            src_sub: d.u32()?,
            part: d.opt(|d| d.array(|d| d.i32()))?,
            format: d.i32()?,
            mode: d.i32()?,
        },
        10 => Cmd::Topology { kind: d.i32()? },
        11 => Cmd::Viewports { all: d.vec(|d| d.array(|d| d.f32()))? },
        12 => Cmd::Scissors { all: d.vec(|d| d.array(|d| d.i32()))? },
        13 => Cmd::BlendFactor { factor: d.opt(|d| d.array(|d| d.f32()))? },
        14 => Cmd::StencilRef { value: d.u32()? },
        15 => Cmd::Pipeline { pso: d.u32()? },
        16 => Cmd::Barriers { all: d.vec(barrier)? },
        17 => Cmd::Heaps { heaps: d.vec(|d| d.u32())? },
        18 => Cmd::RootSignature { graphics: d.bool()?, root: d.u32()? },
        19 => Cmd::Table { graphics: d.bool()?, param: d.u32()?, heap: d.u32()?, slot: d.u32()? },
        20 => Cmd::Constants { graphics: d.bool()?, param: d.u32()?, offset: d.u32()?, values: d.vec(|d| d.u32())? },
        21 => Cmd::RootView { graphics: d.bool()?, kind: d.u8()?, param: d.u32()?, va: va(d)? },
        22 => Cmd::IndexBuffer { view: d.opt(|d| Ok((va(d)?, d.u32()?, d.i32()?)))? },
        23 => Cmd::VertexBuffers {
            start: d.u32()?,
            count: d.u32()?,
            views: d.opt(|d| d.vec(|d| Ok((va(d)?, d.u32()?, d.u32()?))))?,
        },
        24 => Cmd::Targets { colors: d.vec(slot)?, depth: d.opt(slot)? },
        25 => Cmd::ClearDepth { view: slot(d)?, flags: d.i32()?, depth: d.f32()?, stencil: d.u8()?, rects: d.vec(|d| d.array(|d| d.i32()))? },
        26 => Cmd::ClearTarget { view: slot(d)?, color: d.array(|d| d.f32())?, rects: d.vec(|d| d.array(|d| d.i32()))? },
        27 => Cmd::Discard { res: d.u32()?, rects: d.vec(|d| d.array(|d| d.i32()))?, subs: d.opt(|d| d.array(|d| d.u32()))? },
        28 => Cmd::BeginQuery { heap: d.u32()?, kind: d.i32()?, index: d.u32()? },
        29 => Cmd::EndQuery { heap: d.u32()?, kind: d.i32()?, index: d.u32()? },
        30 => Cmd::ResolveQuery { heap: d.u32()?, kind: d.i32()?, first: d.u32()?, count: d.u32()?, dst: d.u32()?, at: d.u64()? },
        31 => Cmd::Indirect { signature: d.u32()?, most: d.u32()?, args: d.u32()?, at: d.u64()?, count: d.u32()?, count_at: d.u64()? },
        32 => Cmd::WriteImmediate { all: d.vec(|d| Ok((va(d)?, d.u32()?, d.i32()?)))? },
        33 => Cmd::DepthBounds { min: d.f32()?, max: d.f32()? },
        34 => Cmd::GlobalSync,
        35 => Cmd::ClearUavFloat { heap: d.u32()?, index: d.u32()?, view: slot(d)?, color: d.array(|d| d.f32())? },
        _ => bail!("a command of a kind that does not exist"),
    })
}

fn heap_props(d: &mut Dec) -> Result<HeapProps> {
    Ok(HeapProps { kind: d.i32()?, cpu: d.i32()?, pool: d.i32()? })
}

fn desc(d: &mut Dec) -> Result<Desc> {
    Ok(Desc {
        dimension: d.i32()?,
        alignment: d.u64()?,
        width: d.u64()?,
        height: d.u32()?,
        depth: d.u16()?,
        mips: d.u16()?,
        format: d.i32()?,
        samples: d.array(|d| d.u32())?,
        layout: d.i32()?,
        flags: d.i32()?,
    })
}

fn resource(d: &mut Dec) -> Result<Resource> {
    Ok(Resource {
        id: d.u32()?,
        place: match d.u8()? {
            0 => Place::Committed { props: heap_props(d)?, flags: d.i32()? },
            1 => Place::Placed { heap: d.u32()?, offset: d.u64()? },
            2 => Place::BackBuffer,
            _ => bail!("a resource's place of a kind that does not exist"),
        },
        desc: desc(d)?,
        made_in: d.i32()?,
        clear: d.opt(|d| d.array(|d| d.u32()))?,
        state: d.vec(|d| d.u32())?,
        idle: d.bool()?,
        late: d.bool()?,
        name: d.string()?,
    })
}

fn part(d: &mut Dec) -> Result<Part> {
    Ok(match d.u8()? {
        0 => Part::Root { root: d.u32()? },
        1 => Part::Code { kind: d.i32()?, blob: d.u32()? },
        2 => Part::Plain { kind: d.i32()?, data: d.blob()? },
        3 => Part::Layout { elements: d.vec(|d| Ok((d.string()?, d.array(|d| d.u32())?)))? },
        _ => bail!("a pipeline part of a kind that does not exist"),
    })
}

fn frame(d: &mut Dec) -> Result<Frame> {
    Ok(Frame {
        adapter: d.string()?,
        vendor: d.u32()?,
        device: d.u32()?,
        notes: d.vec(|d| d.string())?,
        heaps: d.vec(|d| Ok(Heap { id: d.u32()?, size: d.u64()?, props: heap_props(d)?, alignment: d.u64()?, flags: d.i32()? }))?,
        resources: d.vec(resource)?,
        roots: d.vec(|d| Ok((d.u32()?, d.blob()?)))?,
        codes: d.vec(|d| Ok(Code { at: d.u64()?, len: d.u64()?, hash: d.array(|d| d.u8())? }))?,
        pipelines: d.vec(|d| Ok(Pipeline { id: d.u32()?, parts: d.vec(part)?, name: d.string()? }))?,
        signatures: d.vec(|d| Ok(Signature { id: d.u32()?, stride: d.u32()?, args: d.vec(|d| d.array(|d| d.u32()))?, root: d.u32()? }))?,
        descriptor_heaps: d.vec(|d| {
            Ok(DescriptorHeap {
                id: d.u32()?,
                kind: d.i32()?,
                count: d.u32()?,
                flags: d.i32()?,
                runs: d.vec(|d| Ok((d.u32()?, d.u32()?, slot(d)?)))?,
            })
        })?,
        query_heaps: d.vec(|d| Ok(QueryHeap { id: d.u32()?, kind: d.i32()?, count: d.u32()? }))?,
        lists: d.vec(|d| Ok(List { kind: d.i32()?, commands: d.blob()? }))?,
        submits: d.vec(|d| {
            Ok(Submit {
                frame: d.u32()?,
                lists: d.vec(|d| d.u32())?,
                deltas: d.vec(|d| Ok(Delta { res: d.u32()?, at: d.u64()?, len: d.u64()?, file: d.u64()? }))?,
                views: d.vec(|d| Ok((d.u32()?, d.u32()?, slot(d)?)))?,
            })
        })?,
        contents: d.vec(|d| Ok(Content { res: d.u32()?, first: d.u64()?, count: d.u32()?, len: d.u64()?, file: d.u64()? }))?,
        presents: d.vec(|d| {
            Ok(Present { submits: d.u32()?, res: d.u32()?, width: d.u32()?, height: d.u32()?, format: d.i32()?, pitch: d.u32()?, file: d.u64()? })
        })?,
    })
}

/// The folder of a capture: `folder`, or the last `capture-<n>` in it that is
/// complete (as `victory replay` takes it).
pub fn find(folder: &Path) -> Result<PathBuf> {
    if folder.join("frame.bin").exists() {
        return Ok(folder.to_path_buf());
    }
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in std::fs::read_dir(folder).with_context(|| format!("reading {}", folder.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(n) = name.strip_prefix("capture-").and_then(|n| n.parse::<u32>().ok()) else { continue };
        if entry.path().join("frame.bin").exists() && best.as_ref().is_none_or(|b| b.0 < n) {
            best = Some((n, entry.path()));
        }
    }
    best.map(|b| b.1).ok_or_else(|| anyhow!("no capture (frame.bin) in {}", folder.display()))
}

fn read_at(path: &Path, at: u64, len: u64) -> Result<Vec<u8>> {
    let mut file = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    file.seek(SeekFrom::Start(at))?;
    let mut bytes = vec![0u8; len as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A capture, read.
pub struct Capture {
    pub folder: PathBuf,
    pub frame: Frame,
    /// The commands of each list, by its place in `frame.lists`.
    pub commands: Vec<Vec<Cmd>>,
    /// Every list in the order the frame runs it: its submission and its
    /// place in `frame.lists`. Commands are numbered `<place>:<command>`, as
    /// `victory replay --listing` numbers them.
    pub places: Vec<(usize, usize)>,
}

impl Capture {
    pub fn open(folder: &Path) -> Result<Capture> {
        let folder = find(folder)?;
        let bytes = std::fs::read(folder.join("frame.bin")).with_context(|| format!("reading {}", folder.display()))?;
        let mut d = Dec::new(&bytes);
        if d.take(8)? != MAGIC {
            bail!("{} is not a frame capture", folder.display());
        }
        if d.u32()? != VERSION {
            bail!(
                "{} was made by another version of the recorder (this tool reads version {VERSION})",
                folder.display()
            );
        }
        let frame = frame(&mut d)?;
        if d.left() != 0 {
            bail!("bytes after the end of the frame");
        }
        let mut commands = Vec::with_capacity(frame.lists.len());
        for (n, list) in frame.lists.iter().enumerate() {
            commands.push(Cmd::all(&list.commands).with_context(|| format!("list {n} of {}", folder.display()))?);
        }
        let mut places = Vec::new();
        for (s, submit) in frame.submits.iter().enumerate() {
            for &l in submit.lists.iter().filter(|&&l| l != MISSING) {
                places.push((s, l as usize));
            }
        }
        Ok(Capture { folder, frame, commands, places })
    }

    pub fn resource(&self, id: u32) -> Option<&Resource> {
        self.frame.resources.iter().find(|r| r.id == id)
    }

    pub fn pipeline(&self, id: u32) -> Option<&Pipeline> {
        self.frame.pipelines.iter().find(|p| p.id == id)
    }

    pub fn signature(&self, id: u32) -> Option<&Signature> {
        self.frame.signatures.iter().find(|s| s.id == id)
    }

    pub fn root(&self, id: u32) -> Option<&[u8]> {
        self.frame.roots.iter().find(|(r, _)| *r == id).map(|(_, b)| b.as_slice())
    }

    /// The view in a descriptor heap slot as it was for a submission.
    pub fn slot_at(&self, heap: u32, at: u32, submit: usize) -> Slot {
        let late = self.frame.submits[..=submit].iter().rev().find_map(|s| {
            s.views.iter().rev().find(|(h, i, _)| *h == heap && *i == at).map(|v| v.2)
        });
        late.or_else(|| {
            let h = self.frame.descriptor_heaps.iter().find(|h| h.id == heap)?;
            let after = h.runs.partition_point(|r| r.0 <= at);
            match after.checked_sub(1).map(|n| &h.runs[n]) {
                Some((first, count, s)) if at - first < *count => Some(*s),
                _ => None,
            }
        })
        .unwrap_or(Slot::EMPTY)
    }

    /// The shader bytes of a pipeline's code blob (`shaders.bin`): the host's
    /// translated code, not the title's container.
    #[allow(dead_code)]
    pub fn code(&self, blob: u32) -> Result<Vec<u8>> {
        let code = self.frame.codes.get(blob as usize).with_context(|| format!("code blob {blob} is not in the capture"))?;
        read_at(&self.folder.join("shaders.bin"), code.at, code.len)
    }

    /// A buffer's bytes as they were for the command `at` (`<place>:<command>`;
    /// the end of the frame when not given): what it held at the start of the
    /// frame, what the CPU put into it before each submission up to that one,
    /// and what earlier commands of the frame copied into it. What the card
    /// itself wrote into a buffer by other means is not in a capture.
    pub fn buffer(&self, res: u32, at: Option<(usize, usize)>) -> Result<Vec<u8>> {
        let size_of = |id: u32| -> Result<usize> {
            let r = self.resource(id).with_context(|| format!("resource {id} is not in the capture"))?;
            if !r.is_buffer() {
                bail!("resource {id} is not a buffer");
            }
            Ok(r.desc.width as usize)
        };
        let (last_place, last_command) = at.unwrap_or((self.places.len(), 0));
        let submit = self.places.get(last_place).map_or(self.frame.submits.len().saturating_sub(1), |p| p.0);

        // The copies and writes the frame makes before that command, and the
        // buffers they need: this one and what is copied into it.
        enum Change {
            Copy { dst: u32, dst_at: u64, src: u32, src_at: u64, len: u64 },
            Write { res: u32, at: u64, value: u32 },
        }
        let mut changes: Vec<(usize, usize, Change)> = Vec::new();
        let mut wanted: BTreeSet<u32> = BTreeSet::from([res]);
        for (place, (s, l)) in self.places.iter().enumerate() {
            if place > last_place || *s > submit {
                break;
            }
            for (n, c) in self.commands[*l].iter().enumerate() {
                if place == last_place && n >= last_command {
                    break;
                }
                match c {
                    Cmd::CopyBuffer { dst, dst_at, src, src_at, len } => {
                        changes.push((place, n, Change::Copy { dst: *dst, dst_at: *dst_at, src: *src, src_at: *src_at, len: *len }));
                        if wanted.contains(dst) {
                            wanted.insert(*src);
                        }
                    }
                    Cmd::CopyResource { dst, src } => {
                        changes.push((place, n, Change::Copy { dst: *dst, dst_at: 0, src: *src, src_at: 0, len: u64::MAX }));
                        if wanted.contains(dst) {
                            wanted.insert(*src);
                        }
                    }
                    Cmd::WriteImmediate { all } => {
                        for (va, value, _) in all {
                            if let Va::At { res, offset } = va {
                                changes.push((place, n, Change::Write { res: *res, at: *offset, value: *value }));
                                wanted.insert(*res);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // A copy's source may itself be filled by a copy.
        loop {
            let before = wanted.len();
            for (_, _, c) in &changes {
                if let Change::Copy { dst, src, .. } = c
                    && wanted.contains(dst)
                {
                    wanted.insert(*src);
                }
            }
            if wanted.len() == before {
                break;
            }
        }

        let mut state: HashMap<u32, Vec<u8>> = HashMap::new();
        for id in &wanted {
            state.insert(*id, vec![0u8; size_of(*id)?]);
        }
        let contents = self.folder.join("contents.bin");
        for c in self.frame.contents.iter().filter(|c| wanted.contains(&c.res) && c.file != ZERO) {
            let bytes = read_at(&contents, c.file, c.len)?;
            put(&mut state, c.res, c.first, &bytes);
        }
        let deltas = self.folder.join("deltas.bin");
        let mut next = 0;
        for (s, submission) in self.frame.submits.iter().enumerate().take(submit + 1) {
            for d in submission.deltas.iter().filter(|d| wanted.contains(&d.res) && d.file != ZERO) {
                let bytes = read_at(&deltas, d.file, d.len)?;
                put(&mut state, d.res, d.at, &bytes);
            }
            let here = self.places.iter().enumerate().filter(|(_, (ps, _))| *ps == s).map(|(p, _)| p);
            for place in here {
                while let Some((p, _, change)) = changes.get(next) {
                    if *p != place {
                        break;
                    }
                    match change {
                        Change::Copy { dst, dst_at, src, src_at, len } => {
                            let from = state.get(src).cloned().unwrap_or_default();
                            let len = (*len).min(from.len() as u64) as usize;
                            let (src_at, dst_at) = (*src_at as usize, *dst_at as usize);
                            if src_at + len <= from.len() {
                                put(&mut state, *dst, dst_at as u64, &from[src_at..src_at + len]);
                            }
                        }
                        Change::Write { res, at, value } => put(&mut state, *res, *at, &value.to_le_bytes()),
                    }
                    next += 1;
                }
            }
        }
        state.remove(&res).with_context(|| format!("resource {res} is not in the capture"))
    }
}

/// Puts `bytes` into a buffer's state at `at`, as far as it goes.
fn put(state: &mut HashMap<u32, Vec<u8>>, res: u32, at: u64, bytes: &[u8]) {
    if let Some(buffer) = state.get_mut(&res) {
        let at = at as usize;
        if at < buffer.len() {
            let n = bytes.len().min(buffer.len() - at);
            buffer[at..at + n].copy_from_slice(&bytes[..n]);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
                Cmd::ClearUavFloat { heap, index, view, color } => {
                    self.u8(35).u32(*heap).u32(*index).slot(view);
                    for x in color {
                        self.f32(*x);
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
            Cmd::ClearUavFloat { heap: 1, index: 2, view, color: [1.0, 2.0, 3.0, 4.0] },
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
}
