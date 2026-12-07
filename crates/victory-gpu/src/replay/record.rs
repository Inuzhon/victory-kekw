//! The recorder: what the host layer makes and records with D3D12, seen at
//! the D3D12 boundary (`super::hook`), and one frame of it written down
//! (`super::snap`). On with `VICTORY_RECORD=<folder>` only; without it
//! nothing is hooked.
//!
//! From the device's creation on it keeps what objects were made from and
//! what each descriptor slot holds, and follows the states of textures.
//! Lists are recorded only while it is armed: a few frames ahead of the one
//! captured, since the title records lists before they run.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

/// The object's own method.
macro_rules! own {
    ($this:ident, $vtbl:ident . $name:ident) => {
        orig::<$vtbl>($this).$name
    };
}

/// Sets a method of a table to a function of its type.
macro_rules! set {
    ($t:ident, $vtbl:ident . $name:ident = $f:expr) => {{
        // The compiler checks the function's type here.
        let _ = |v: &mut $vtbl| v.$name = $f;
        $t[method!($vtbl.$name)] = $f as *const () as usize;
    }};
}

/// Entries for methods that are not recorded: counted, and named in the
/// capture's notes if they were called.
macro_rules! not_recorded {
    ($t:ident, $class:ident, $names:ident: $($vtbl:ident . $name:ident),* $(,)?) => {
        const $names: &[(usize, &str)] = &[$((method!($vtbl.$name), stringify!($name))),*];
        $($t[method!($vtbl.$name)] = noted_entry::<{ hook::$class * hook::SLOTS + method!($vtbl.$name) }>();)*
    };
}

macro_rules! root_views {
    ($($name:ident, $method:ident, $graphics:literal, $kind:ident;)*) => {$(
        unsafe extern "system" fn $name(this: Ptr, param: u32, at: u64) {
            // SAFETY: as above.
            unsafe {
                own!(this, ID3D12GraphicsCommandList_Vtbl.$method)(this, param, at);
                note(this, |r| Cmd::RootView { graphics: $graphics, kind: slot::$kind, param, va: address(r, at) });
            }
        }
    )*};
}

mod state;
mod tables;
mod create;
mod commands;

pub(crate) use state::*;
pub(crate) use tables::*;
pub use state::on;
pub use tables::{finished, name, present, start, unhook};
pub(crate) use create::*;
pub(crate) use commands::*;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::{BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR};

use super::hook::{self, method, noted_entry, orig};
use super::states::{self, Change, States};
use super::wire::{self, ALL, Barrier, Cmd, Loc, NONE, Part, Place, Slot, Va, Wire, slot};
use super::{gpu, pso, snap};

pub(crate) type Ptr = *mut c_void;
pub(crate) type Out = *mut *mut c_void;

/// What to record.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Captures go to `capture-<n>` in it.
    pub folder: PathBuf,
    pub at: At,
    /// Frames to capture.
    pub frames: u32,
    /// Record lists from the start on, not only once a capture is near: for
    /// a title that submits lists it recorded long before.
    pub always: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum At {
    /// Seconds after the device was made.
    Seconds(f64),
    /// A number of presents.
    Frame(u64),
    /// When a file named `go` appears in the folder (this works in the
    /// other cases too).
    Trigger,
}

impl Settings {
    /// From `VICTORY_RECORD`, `VICTORY_RECORD_AT` (seconds, or `f<frame>`),
    /// `VICTORY_RECORD_FRAMES` and `VICTORY_RECORD_ALWAYS=1`.
    pub fn from_env() -> Option<Settings> {
        let folder = PathBuf::from(std::env::var_os("VICTORY_RECORD").filter(|v| !v.is_empty())?);
        let at = parse_at(&std::env::var("VICTORY_RECORD_AT").unwrap_or_default());
        let frames = std::env::var("VICTORY_RECORD_FRAMES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1);
        let always = std::env::var_os("VICTORY_RECORD_ALWAYS").is_some_and(|v| v == "1");
        Some(Settings {
            folder,
            at,
            frames: std::cmp::max(frames, 1),
            always,
        })
    }
}

/// A resource that lives.
pub(crate) struct Res {
    pub(super) id: u32,
    pub(super) ptr: usize,
    pub(super) place: Place,
    pub(super) desc: wire::Desc,
    pub(super) made_in: i32,
    pub(super) clear: Option<[u32; 5]>,
    pub(super) subs: u32,
    pub(super) seen: gpu::Seen,
    /// Made while a frame was being captured.
    pub(super) late: bool,
}

impl Res {
    pub(super) fn is_buffer(&self) -> bool {
        self.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0
    }

    /// The object, without a reference of its own.
    pub(super) fn object(&self) -> ManuallyDrop<ID3D12Resource> {
        borrow(self.ptr as Ptr)
    }
}

/// A descriptor heap: where it lies and what its slots hold.
pub(crate) struct Heap {
    pub(super) id: u32,
    pub(super) kind: i32,
    pub(super) count: u32,
    pub(super) flags: i32,
    cpu: usize,
    gpu: u64,
    step: usize,
    slots: *mut Slot,
}

// SAFETY: slots are written by the thread that writes the descriptor (the
// same rule as the descriptors': one writer at a time) and read as plain
// data.
unsafe impl Send for Heap {}
// SAFETY: as above.
unsafe impl Sync for Heap {}

impl Heap {
    fn new(id: u32, desc: &D3D12_DESCRIPTOR_HEAP_DESC, cpu: usize, gpu: u64, step: usize) -> Heap {
        let layout = Self::layout(desc.NumDescriptors);
        // SAFETY: a layout of at least one slot; a zeroed slot is an empty
        // one.
        let slots = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<Slot>();
        if slots.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Heap {
            id,
            kind: desc.Type.0,
            count: desc.NumDescriptors,
            flags: desc.Flags.0,
            cpu,
            gpu,
            step,
            slots,
        }
    }

    fn layout(count: u32) -> std::alloc::Layout {
        std::alloc::Layout::array::<Slot>(count.max(1) as usize)
            .unwrap_or(std::alloc::Layout::new::<Slot>())
    }

    pub(super) fn visible(&self) -> bool {
        self.flags & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 != 0
    }

    pub(super) fn get(&self, i: u32) -> Slot {
        if i >= self.count {
            return Slot::EMPTY;
        }
        // SAFETY: a slot of ours.
        unsafe { self.slots.add(i as usize).read_volatile() }
    }

    fn set(&self, i: u32, s: &Slot) {
        if i < self.count {
            // SAFETY: a slot of ours.
            unsafe { self.slots.add(i as usize).write_volatile(*s) };
        }
    }

    /// All slots, as they are now.
    pub(super) fn all(&self) -> Vec<Slot> {
        let mut out = Vec::with_capacity(self.count as usize);
        // SAFETY: `count` slots of ours.
        unsafe {
            std::ptr::copy_nonoverlapping(self.slots, out.as_mut_ptr(), self.count as usize);
            out.set_len(self.count as usize);
        }
        out
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        // SAFETY: as allocated.
        unsafe { std::alloc::dealloc(self.slots.cast(), Self::layout(self.count)) };
    }
}

#[derive(Default)]
pub(crate) struct Heaps {
    by_cpu: BTreeMap<usize, Arc<Heap>>,
    by_gpu: BTreeMap<u64, Arc<Heap>>,
}

impl Heaps {
    fn add(&mut self, heap: Arc<Heap>) {
        let end = heap.cpu + heap.count as usize * heap.step;
        let gone: Vec<usize> = self
            .by_cpu
            .range(..end)
            .rev()
            .take_while(|(_, h)| h.cpu + h.count as usize * h.step > heap.cpu)
            .map(|(&k, _)| k)
            .collect();
        for k in gone {
            self.by_cpu.remove(&k);
        }
        if heap.visible() {
            self.by_gpu.insert(heap.gpu, heap.clone());
        }
        self.by_cpu.insert(heap.cpu, heap);
    }

    fn remove(&mut self, id: u32) {
        self.by_cpu.retain(|_, h| h.id != id);
        self.by_gpu.retain(|_, h| h.id != id);
    }

    fn cpu(&self, at: usize) -> Option<(&Arc<Heap>, u32)> {
        let (_, h) = self.by_cpu.range(..=at).next_back()?;
        let i = (at - h.cpu) / h.step;
        (i < h.count as usize).then_some((h, i as u32))
    }

    fn gpu(&self, at: u64) -> Option<(&Arc<Heap>, u32)> {
        let (_, h) = self.by_gpu.range(..=at).next_back()?;
        let i = (at - h.gpu) / h.step as u64;
        (i < u64::from(h.count)).then_some((h, i as u32))
    }

    pub(super) fn visible(&self) -> impl Iterator<Item = &Arc<Heap>> {
        self.by_gpu.values()
    }
}

/// A command list's recording.
pub(crate) struct ListState {
    pub(super) kind: i32,
    inner: Mutex<ListInner>,
}

#[derive(Default)]
pub(crate) struct ListInner {
    /// Recorded from its reset on.
    whole: bool,
    bytes: Vec<u8>,
    changes: Vec<Change>,
    closed: Option<(Option<Arc<Vec<u8>>>, Arc<Vec<Change>>)>,
}

impl ListState {
    fn push(&self, cmd: &Cmd) {
        let mut inner = lock(&self.inner);
        if inner.whole {
            cmd.put(&mut inner.bytes);
        }
    }

    /// The recording closed last: its commands if it was recorded whole,
    /// and the states it changes. None if it was not seen closed since its
    /// reset.
    pub(super) fn closed(&self) -> Option<(Option<Arc<Vec<u8>>>, Arc<Vec<Change>>)> {
        lock(&self.inner).closed.clone()
    }
}

pub(crate) struct QueueState {
    kind: i32,
}

/// Shader code, written to `shaders.bin` as it is met, once each.
pub(crate) struct Codes {
    file: Option<std::fs::File>,
    at: u64,
    index: HashMap<[u8; 32], u32>,
    pub(super) all: Vec<wire::Code>,
}

/// Objects by their address: ids.
#[derive(Default)]
pub(crate) struct Ids([RwLock<HashMap<usize, u32>>; 32]);

impl Ids {
    fn shard(&self, p: usize) -> &RwLock<HashMap<usize, u32>> {
        &self.0[(p >> 5 ^ p >> 12) % 32]
    }
    fn get(&self, p: usize) -> Option<u32> {
        read(self.shard(p)).get(&p).copied()
    }
    fn set(&self, p: usize, id: u32) {
        write(self.shard(p)).insert(p, id);
    }
    fn remove(&self, p: usize, id: u32) {
        let mut map = write(self.shard(p));
        if map.get(&p) == Some(&id) {
            map.remove(&p);
        }
    }
}

pub(crate) struct Recorder {
    pub(super) settings: Settings,
    /// Where this process' capture goes.
    pub(super) folder: PathBuf,
    pub(super) began: std::time::Instant,
    next: AtomicU32,
    ids: Ids,
    pub(super) resources: RwLock<HashMap<u32, Arc<Res>>>,
    /// Buffers by their GPU address: size and id.
    addresses: RwLock<BTreeMap<u64, (u64, u32)>>,
    pub(super) descriptors: RwLock<Heaps>,
    lists: RwLock<HashMap<usize, Arc<ListState>>>,
    pub(super) heaps: Mutex<HashMap<u32, wire::Heap>>,
    pub(super) roots: Mutex<HashMap<u32, Arc<Vec<u8>>>>,
    pub(super) pipelines: Mutex<HashMap<u32, Arc<Vec<Part>>>>,
    pub(super) signatures: Mutex<HashMap<u32, wire::Signature>>,
    pub(super) queries: Mutex<HashMap<u32, wire::QueryHeap>>,
    pub(super) names: Mutex<HashMap<u32, String>>,
    pub(super) codes: Mutex<Codes>,
    pub(super) states: Mutex<States>,
    pub(super) queues: Mutex<Vec<(ID3D12CommandQueue, i32)>>,
    device: Mutex<Option<ID3D12Device>>,
    /// Lists are recorded.
    armed: AtomicBool,
    /// A frame is being captured: descriptor writes are noted, resources
    /// made are kept alive.
    pub(super) watching: AtomicBool,
    pub(super) writes: Mutex<Vec<(u32, u32, u32)>>,
    /// Resources kept alive for a capture, by id. One that dies all the same
    /// (its last reference was going when ours was taken) is taken out: see
    /// `Recorder::gone`.
    pub(super) held: Mutex<HashMap<u32, ID3D12Resource>>,
    /// What could not be recorded, with how often.
    problems: Mutex<BTreeMap<String, u64>>,
    /// Submissions and presents, one at a time.
    pub(super) submits: Mutex<snap::Phase>,
}

pub(crate) static RECORDER: OnceLock<Recorder> = OnceLock::new();

thread_local! {
    static OURS: Cell<u32> = const { Cell::new(0) };
}

/// While it lives, this thread's D3D12 calls are our own: not recorded.
pub(crate) struct Ours;

impl Ours {
    pub(super) fn new() -> Ours {
        OURS.with(|o| o.set(o.get() + 1));
        Ours
    }
}

impl Drop for Ours {
    fn drop(&mut self) {
        OURS.with(|o| o.set(o.get() - 1));
    }
}

impl Recorder {

}

pub(crate) struct Keeper<'a>(&'a Recorder);

impl pso::Keep for Keeper<'_> {
    fn root(&mut self, root: Ptr) -> u32 {
        self.0.object(root, "a root signature")
    }
    fn code(&mut self, code: &[u8]) -> u32 {
        self.0.code(code)
    }
    fn lost(&mut self, what: &str) {
        self.0.problem(what);
    }
}

/// Which object died.
pub(crate) enum Gone {
    Resource { id: u32, ptr: usize, va: u64 },
    List { ptr: usize },
    Heap { id: u32, ptr: usize },
}

/// A COM object an object of D3D12's holds and lets go of when it dies.
#[repr(C)]
pub(crate) struct Notice {
    methods: *const NoticeTable,
    references: AtomicU32,
    what: Gone,
}

#[repr(C)]
pub(crate) struct NoticeTable {
    query: unsafe extern "system" fn(Ptr, *const GUID, Out) -> HRESULT,
    add: unsafe extern "system" fn(Ptr) -> u32,
    release: unsafe extern "system" fn(Ptr) -> u32,
}
pub(crate) static NOTICE: NoticeTable = NoticeTable {
    query: notice_query,
    add: notice_add,
    release: notice_release,
};




root_views! {
    cbv_compute, SetComputeRootConstantBufferView, false, CBV;
    cbv_graphics, SetGraphicsRootConstantBufferView, true, CBV;
    srv_compute, SetComputeRootShaderResourceView, false, SRV;
    srv_graphics, SetGraphicsRootShaderResourceView, true, SRV;
    uav_compute, SetComputeRootUnorderedAccessView, false, UAV;
    uav_graphics, SetGraphicsRootUnorderedAccessView, true, UAV;
}

/// The first subresources of all: what [`ALL`] means in a barrier.
const _: () = assert!(ALL == D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES);

#[cfg(test)]
mod tests;
