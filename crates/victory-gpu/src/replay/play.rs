//! The replayer: makes a captured frame's objects again, puts their
//! contents back, and runs the frame as often as asked, with its time on
//! the card and experiments on it (`super::edit`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

mod setup;
mod content;
mod memory;
mod build;
mod command;
mod picture;
mod dump;
mod harness;

pub(crate) use setup::*;
pub(crate) use content::*;
pub(crate) use memory::*;
pub(crate) use build::*;
pub(crate) use command::*;
pub(crate) use picture::*;
pub use dump::*;
pub(crate) use harness::*;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use super::edit::{self, Clamp, RESULTS};
use super::gpu::{self, Seen, Worker};
use super::snap::read_sub;
use super::states::{
    self, COMMON, COPY_DEST, COPY_SOURCE, DEPTH_WRITE, RENDER_TARGET, RESOLVE_DEST, States,
    UNORDERED_ACCESS,
};
use super::wire::{
    self, ALL, Barrier, Cmd, Content, Delta, Frame, Loc, MISSING, NONE, Place, Slot, Va, ZERO, slot,
};

pub mod diverge;
pub mod look;
mod merge;
pub mod pixel;
mod upcopies;

/// The name of the argument clamp's pipeline, by which its passes are
/// recognised.
pub const CLAMP: &str = "victory: argument clamp";
/// The name of the pipeline that compares and hashes card buffers.
pub const COMPARE: &str = "victory: card compare";
/// The name of the batched card compare/hash pipeline.
pub const COMPARE_BATCH: &str = "victory: card compare batch";

/// An upload buffer contents come back through.
const STAGING: u64 = 256 << 20;

/// Where buffers the CPU saw lie in a replay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Buffers {
    /// Where they lay.
    #[default]
    AsRecorded,
    /// All in the card's memory.
    Card,
    /// All in the PC's memory, the card's own buffers too.
    Pc,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub loops: u32,
    /// Put back, before each run, what the run before changed.
    pub restore: bool,
    /// Time every command, not only lists.
    pub detailed: bool,
    /// Shaders listed.
    pub top: usize,
    /// Where the picture goes (default: `replay.png` in the capture).
    pub image: Option<PathBuf>,
    pub buffers: Buffers,
    /// Of those, only the ones all of these match ([`chosen`]).
    pub only_buffers: Vec<String>,
    pub no_barriers: bool,
    pub merge_barriers: bool,
    pub skip_clamps: bool,
    /// The clamps in batches (`edit::batch_clamps`); 2: carefully.
    pub batch_clamps: u32,
    pub skip_hash_passes: bool,
    pub one_submit: bool,
    /// Copies of what the CPU wrote leave alone what the card wrote in this
    /// run (`merge`).
    pub merge: bool,
    /// A full wait after every command that works.
    pub wait_all: bool,
    /// Each list sent on its own, and waited for.
    pub wait_lists: bool,
    /// Milliseconds the sender waits after each submission, as a title does
    /// that prepares the next one meanwhile: the card stands idle.
    pub pace: f64,
    /// The card kept awake meanwhile (`crate::host::awake`).
    pub awake: bool,
    /// Run only these lists (by their place in the frame).
    pub only: Option<(u32, u32)>,
    /// The last command that runs (list, command); after it only barriers.
    pub until: Option<(u32, usize)>,
    /// Skip what runs a pipeline whose name or shader hash has one of
    /// these in it.
    pub skip_shaders: Vec<String>,
    /// Shaders taken from this folder where it has them: `<hash>.dxil`, by
    /// the hash the runtime names the title's shader by (ours: by their own).
    pub shaders: Option<PathBuf>,
    /// With `compare`: the folder the shaders of the second are from.
    pub shaders_b: Option<PathBuf>,
    /// Run the frame unchanged first, and compare.
    pub compare: bool,
    /// The debug layer, if it is installed.
    pub debug: bool,
    /// The system's breadcrumbs after every command, as
    /// `VICTORY_D3D12_DRED=light` has them.
    pub breadcrumbs: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            loops: 5,
            restore: true,
            detailed: false,
            top: 20,
            image: None,
            buffers: Buffers::AsRecorded,
            only_buffers: Vec::new(),
            no_barriers: false,
            merge_barriers: false,
            skip_clamps: false,
            batch_clamps: 0,
            skip_hash_passes: false,
            one_submit: false,
            merge: true,
            wait_all: false,
            wait_lists: false,
            pace: 0.0,
            awake: false,
            only: None,
            until: None,
            skip_shaders: Vec::new(),
            shaders: None,
            shaders_b: None,
            compare: false,
            debug: false,
            breadcrumbs: false,
        }
    }
}

impl Options {
    fn edited(&self) -> bool {
        self.no_barriers
            || self.merge_barriers
            || self.skip_clamps
            || self.batch_clamps > 0
            || self.skip_hash_passes
            || self.one_submit
            || self.wait_all
            || self.wait_lists
            || self.only.is_some()
            || !self.skip_shaders.is_empty()
    }

    /// The same without the experiments.
    fn plain(&self) -> Options {
        Options {
            no_barriers: false,
            merge_barriers: false,
            skip_clamps: false,
            batch_clamps: 0,
            skip_hash_passes: false,
            one_submit: false,
            wait_all: false,
            wait_lists: false,
            awake: false,
            only: None,
            skip_shaders: Vec::new(),
            ..self.clone()
        }
    }
}

/// How a run went.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// Per loop: from the first list's start to the last one's end, in ms.
    pub frame_ms: Vec<f64>,
    /// Per loop: how long the lists of submissions ran.
    pub busy_ms: Vec<f64>,
    /// Per loop: copies of ours that stand for what the CPU wrote.
    pub delta_ms: Vec<f64>,
    /// Of the last loop, by submission: lists, ms.
    pub submits: Vec<(usize, f64)>,
    /// With detailed timing: ms (median of the loops) and count by category.
    pub categories: Vec<(String, f64, u32)>,
    /// With detailed timing: ms, count and name of the costliest pipelines.
    pub shaders: Vec<(f64, u32, String)>,
    /// Against the presented picture: dB (infinite: the same), and whether
    /// its bytes are the same.
    pub picture: Option<(f64, bool)>,
    /// Of each loop's picture: dB against the presented one, and its hash.
    pub pictures: Vec<(f64, String)>,
    /// Things to know: from the capture and the replay.
    pub notes: Vec<String>,
}

impl Report {
    pub fn median_ms(&self) -> f64 {
        median(&self.frame_ms)
    }

    /// The report as text.
    pub fn text(&self, what: &str) -> String {
        let mut t = String::new();
        let ms = |v: &[f64]| {
            v.iter()
                .map(|x| format!("{x:.2}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let _ = writeln!(
            t,
            "{what}: {:.2} ms on the card (median of {})",
            self.median_ms(),
            self.frame_ms.len()
        );
        let _ = writeln!(t, "  loops, ms: {}", ms(&self.frame_ms));
        let (busy, delta) = (median(&self.busy_ms), median(&self.delta_ms));
        let idle = (self.median_ms() - busy - delta).max(0.0);
        let _ = writeln!(
            t,
            "  submissions busy {busy:.2} ms, copies standing for CPU writes {delta:.2} ms, between submissions {idle:.2} ms"
        );
        let _ = writeln!(t, "  by submission (lists: ms): {}", {
            self.submits
                .iter()
                .enumerate()
                .map(|(i, (n, ms))| format!("{i} ({n}): {ms:.2}"))
                .collect::<Vec<_>>()
                .join(", ")
        });
        if !self.categories.is_empty() {
            let _ = writeln!(t, "  by kind of command, ms (commands):");
            for (name, ms, n) in &self.categories {
                let _ = writeln!(t, "    {ms:8.2}  {n:6}  {name}");
            }
        }
        if !self.shaders.is_empty() {
            let _ = writeln!(t, "  costliest pipelines, ms (commands):");
            for (ms, n, name) in &self.shaders {
                let _ = writeln!(t, "    {ms:8.2}  {n:6}  {name}");
            }
        }
        match self.picture {
            Some((_, true)) => _ = writeln!(t, "  picture: the same bytes as presented"),
            Some((db, false)) => {
                _ = writeln!(
                    t,
                    "  picture: differs from the presented one, PSNR {db:.1} dB"
                )
            }
            None => {}
        }
        if self.pictures.len() > 1 {
            let all: Vec<String> = self
                .pictures
                .iter()
                .map(|(db, hash)| format!("{db:.1} dB {}", &hash[..8]))
                .collect();
            let kinds: HashSet<&String> = self.pictures.iter().map(|p| &p.1).collect();
            let _ = writeln!(
                t,
                "  pictures of the loops: {} different: {}",
                kinds.len(),
                all.join(", ")
            );
        }
        for n in &self.notes {
            let _ = writeln!(t, "  note: {n}");
        }
        t
    }
}

struct Object {
    res: ID3D12Resource,
    va: u64,
    /// In the capture's `resources`.
    index: usize,
    subs: u32,
}

/// One version of a shader-visible descriptor heap.
struct Version {
    heap: ID3D12DescriptorHeap,
    gpu: u64,
}

pub struct Player {
    pub folder: PathBuf,
    frame: Frame,
    device: ID3D12Device,
    worker: Worker,
    info: Option<ID3D12InfoQueue>,
    frequency: f64,
    objects: HashMap<u32, Object>,
    _heaps: HashMap<u32, ID3D12Heap>,
    roots: HashMap<u32, ID3D12RootSignature>,
    pipelines: HashMap<u32, ID3D12PipelineState>,
    signatures: HashMap<u32, ID3D12CommandSignature>,
    queries: HashMap<u32, ID3D12QueryHeap>,
    /// Descriptor heaps by id, in their versions; each submission's version.
    descriptors: HashMap<u32, (Vec<Version>, u64)>,
    version_of: Vec<usize>,
    /// Render target and depth views by what they are of.
    targets: HashMap<Slot, D3D12_CPU_DESCRIPTOR_HANDLE>,
    _target_heaps: Vec<ID3D12DescriptorHeap>,
    /// Copies of what the frame changes, as at its start.
    masters: Vec<(u32, ID3D12Resource)>,
    /// What the CPU wrote between submissions, and for each submission
    /// where in it.
    deltas: Option<ID3D12Resource>,
    delta_parts: Vec<Vec<(Delta, u64)>>,
    /// States at the start of the frame and after it.
    start: HashMap<u32, Vec<u32>>,
    end: HashMap<u32, Vec<u32>>,
    /// For `Options::merge`.
    merger: Option<merge::Merger>,
    merging: bool,
    /// Resources the card may write in the frame.
    card_writes: HashSet<u32>,
    /// The results of clamp passes ([`RESULTS`]).
    results: Option<ID3D12Resource>,
    /// Other buffers of ours that commands name.
    extra: HashMap<u32, ID3D12Resource>,
    commands: Vec<Vec<Cmd>>,
    /// Resources in the states of the start (not those of the end).
    fresh: bool,
    /// States as the last run left them (`diverge`).
    at: States,
    notes: Vec<String>,
}

/// What a command of a list is timed as.
type Stamp = (usize, &'static str, u32);

/// With a stamp of a copy to a texture: this bit and the texture's number
/// stand for the pipeline's.
const COPY_TO: u32 = 1 << 31;

/// A list made from commands, with what its timestamps are of.
struct Built {
    _allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The query of its start; its end is the one before the next list's.
    first: u32,
    last: u32,
    stamps: Vec<Stamp>,
}

impl Player {

}

/// Everything to send for a frame.
struct Sends {
    /// For each submission: the copies of what the CPU wrote, its lists.
    steps: Vec<(Option<Built>, Vec<Built>)>,
    joints: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)>,
    resolve: (ID3D12CommandAllocator, ID3D12GraphicsCommandList),
    _heap: ID3D12QueryHeap,
    _back: ID3D12Resource,
    data: usize,
    count: u32,
}

#[cfg(test)]
mod tests;
