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
pub(crate) mod tests;
