use super::super::*;

/// Wall times in microseconds for the existing submission phases. Keep
/// only phases of at least 1 ms and report submissions of at least 10 ms.
pub(crate) struct SubmissionTiming {
    pub(in crate::host) start: Instant,
    pub(in crate::host) phase_start: Instant,
    pub(in crate::host) phase: &'static str,
    pub(in crate::host) lists: usize,
    pub(in crate::host) parts: usize,
    pub(in crate::host) phases: Vec<(&'static str, u64)>,
}

/// Counts into [`SPLIT`], or [`SEND_SPLIT`].
pub(crate) struct Split(pub(crate) std::cell::Cell<std::time::Instant>, pub(crate) &'static [std::sync::atomic::AtomicU64; 16]);

impl Split {

}

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
#[derive(Default)]
pub(crate) struct Batch {
    pub(in crate::host) refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Where each copy (by address) is in `refreshes`: the list that makes
    /// the heap's buffers ready adds some 4,100 copies, and searching them
    /// for every refresh of a submission was tens of millions of
    /// comparisons a frame.
    pub(in crate::host) index: ByCopy<usize>,
    /// Staging buffers (by address) refreshed since the last title write,
    /// or due to be.
    pub(in crate::host) textures: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Those due ([`Batch::refresh_textures`]).
    pub(in crate::host) due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// What copies at their place in the submission's lists put into title
    /// memory ([`place`]): the host copy, the title address, the bytes.
    pub(in crate::host) placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    /// Fills not done yet (destination, source, bytes): [`wide_fills`].
    pub(in crate::host) fills: Vec<(usize, usize, usize)>,
    /// One CPU copy waiting for the next step, so adjacent copies in this
    /// and the next list can be made by one `copy_mapped` call.
    pub(in crate::host) copy: Option<(usize, usize, usize)>,
    /// Fills that take a copy's bytes ([`place::forwards`]), and the bytes
    /// of those copies, by their place.
    pub(in crate::host) forwards: Vec<place::Forward>,
    pub(in crate::host) kept: Vec<((usize, usize), Vec<u8>)>,
    /// Copies (by address) brought up to date ahead of the steps, and the
    /// range (from, to) ([`Batch::refresh_ahead`]).
    pub(in crate::host) ahead: ByCopy<(usize, usize)>,
    /// Reusable snapshot of `watch`'s `ahead` ranges across flushes (zero alloc).
    pub(in crate::host) ahead_snap: Vec<(usize, usize)>,
    /// `ahead` holds everything the submission refreshes
    /// ([`Batch::refresh_front`]).
    pub(in crate::host) front: bool,
    /// Per copy the submission refreshes, the span of all its refreshes, in
    /// the order the copies first come ([`Batch::copy_spans`]); where each
    /// copy (by address) is in it.
    pub(in crate::host) spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    pub(in crate::host) spans_at: ByCopy<usize>,
    /// Room for the submission's one asking's ranges, and for
    /// [`Batch::refresh_front`]'s walk over the steps.
    pub(in crate::host) ranges: Vec<(usize, usize)>,
    pub(in crate::host) touches: Vec<Touch>,
    pub(in crate::host) front_at: ByCopy<usize>,
    pub(in crate::host) front_spans: Vec<(usize, usize, usize)>,
    /// Reusable `(span_idx, from, to)` work list for [`Batch::refresh_front`]
    /// (indexes [`Batch::spans`] so no `Arc<Shadow>` is cloned or dropped).
    pub(in crate::host) front_dirty: Vec<(usize, usize, usize)>,
    pub(in crate::host) front_given: Vec<u32>,
    pub(in crate::host) gpu_writes_seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    pub(in crate::host) declared: Vec<Declared>,
    pub(in crate::host) declared_at: ByCopy<usize>,
}

/// The swap chain and whether making or resizing it may be tried now: a
/// desktop can become presentable again, and DXGI calls during an outage
/// are throttled to one a second.
#[derive(Default)]
pub(crate) struct Presentation {
    pub(in crate::host) presenter: Option<Presenter>,
    pub(in crate::host) retry: SwapChainRetry,
}

#[derive(Default)]
pub(crate) struct SwapChainRetry {
    pub(in crate::host) next_attempt: Option<Instant>,
}

pub(crate) struct Presenter {
    pub(in crate::host) swap_chain: IDXGISwapChain3,
    pub(in crate::host) width: u32,
    pub(in crate::host) height: u32,
    pub(in crate::host) format: DXGI_FORMAT,
    pub(in crate::host) copy: HostList,
    /// With presents sent ahead ([`late_free_present`]): a list for each
    /// present in the air, and the submission it last flew as (it is used
    /// again once that one has finished).
    pub(in crate::host) ahead: Vec<(HostList, u64)>,
    pub(in crate::host) hwnd: HWND,
    pub(in crate::host) meter: Meter,
    pub(in crate::host) composer: Option<crate::compose::Composer>,
    /// Draws a single packed-float plane into the FP16 swap chain
    /// (R11G11B10_FLOAT, R9G9B9E5); made at the first such present.
    pub(in crate::host) single: Option<crate::compose::Composer>,
    /// The numbers panel (F3), in every build.
    pub(in crate::host) panel: panel::Panel,
    pub(in crate::host) mods: victory_mods_hud::ModLayer,
    /// What the card does for frame generation, for the first seconds.
    pub(in crate::host) notice: panel::Notice,
    pub(in crate::host) advisor: panel::Advisor,
    /// The F1 settings menu.
    pub(in crate::host) menu: menu::Menu,
    /// The swap chain lets a frame be shown at once ([`tearing`]): its flags, kept for
    /// ResizeBuffers, which may not change them.
    pub(in crate::host) tearing: bool,
    /// Presents ask for that; off for the rest of the run once one such present is refused.
    pub(in crate::host) presents_tearing: bool,
    /// A refused present was logged.
    pub(in crate::host) present_refused: bool,
    /// The swap chain's own queue (`VICTORY_PRESENT_QUEUE=1`), if it was made on one.
    pub(in crate::host) own: Option<present_aside::Own>,
}

pub(crate) struct Meter {
    pub(in crate::host) frame_log: Option<frame_log::FrameLog>,
    pub(in crate::host) since: std::time::Instant,
    pub(in crate::host) frames: u32,
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) copy_stats_frames: u64,
    /// Every presented frame's length since the last long `frame times` line (diagnostics: for
    /// the percentiles of `scripts\bench.ps1`), taken from [`Meter::intervals`].
    #[cfg(feature = "diagnostics")]
    pub(in crate::host) each: FrameTimes,
    pub(in crate::host) drawn: u64,
    pub(in crate::host) logged: std::time::Instant,
    /// Presents counted over the same reporting window as failed table binds.
    pub(in crate::host) table_slot_frames: u64,
    /// The last present counted, and the intervals between presents since
    /// the last frame-rate line, in ms: what the average hides (stutter).
    pub(in crate::host) last: std::time::Instant,
    pub(in crate::host) seen_present: bool,
    pub(in crate::host) trace_cursor: victory_trace::FrameCursor,
    pub(in crate::host) window: u64,
    pub(in crate::host) budget: pacing::Window,
    pub(in crate::host) samples: Option<Vec<u128>>,
    pub(in crate::host) intervals: Vec<f32>,
    /// The caption the window had, once read.
    pub(in crate::host) caption: Option<Vec<u16>>,
}

/// The length of each presented frame, in tenths of a millisecond (diagnostics builds):
/// the 5-second line has one second's average, the percentiles need every frame. Frames
/// the title presents, so with frame generation these are the rendered ones. Filled from the
/// intervals the meter measures for [`frame_times_line`], not by a clock of its own.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
pub(crate) struct FrameTimes {
    pub(in crate::host) since: Option<std::time::Instant>,
    pub(in crate::host) each: Vec<u32>,
    /// Frames past [`FrameTimes::MAX`], not kept.
    pub(in crate::host) lost: u64,
}

/// A visible top-level window of this process, as [`title_window`] finds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Candidate {
    pub(in crate::host) hwnd: usize,
    /// Carries [`TITLE_HOOK`]: a window the title made.
    pub(in crate::host) hooked: bool,
    /// Its client area is not empty.
    pub(in crate::host) sized: bool,
}

pub(crate) struct DefragCounter {
    pub(in crate::host) gpu: ID3D12Resource,
    pub(in crate::host) upload: ID3D12Resource,
    pub(in crate::host) readback: ID3D12Resource,
    pub(in crate::host) va: u64,
    /// The zeroing copy has been recorded on some list.
    pub(in crate::host) armed: bool,
}


/// A retired object, dropped on whatever thread finishes the submission.
#[allow(dead_code)]
pub(crate) enum Retired {
    Any(Box<dyn std::any::Any>),
    /// What a descriptor slot showed: 20,000 a frame, without a box each.
    Resource(ID3D12Resource),
}

/// A host list's indirect-work budget in memory the CPU maps: a buffer of
/// its own (as without [`budget_pack`]), or a slot of a shared one.
pub(crate) enum Budget {
    Own(ID3D12Resource, usize),
    Packed(BudgetSlot),
}

/// One piece of submission-time work, in recorded order.
pub(crate) enum Step {
    /// A copy into title memory (destination, source, bytes): the title's
    /// buffer copies, which later refreshes must see.
    Copy(usize, usize, usize),
    /// A copy of title memory into the list's own upload memory, and how
    /// the card could bring the bytes instead.
    Fill(usize, usize, usize, Option<card_steps::FillTo>),
    /// Brings a range (address, bytes) of a buffer's host copy up to date:
    /// once per submission, whichever lists ask, until a `Copy` or `Run`
    /// intervenes.
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Work that may write title memory.
    Run(Box<dyn Fn() + Send>),
    /// Work that writes host memory only, and the title memory it reads
    /// (from, to; empty for none).
    Host(Box<dyn Fn() + Send>, (usize, usize)),
    /// Shaders write a range (address, bytes) of a buffer's host copy.
    GpuWrite(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Brings a texture's staging buffer up to date: once per submission,
    /// whichever lists sample it, until a `Copy` or `Run` intervenes.
    Texture(std::sync::Arc<crate::texture::Staging>),
    /// Reads a CPU-written linear movie plane into a per-list upload buffer.
    Plane((usize, usize), Box<dyn Fn() + Send>),
    /// A title buffer copy that the list does on the card ([`place`]): what
    /// is done on the CPU for it.
    Placed(place::Placed),
}

/// Declared ranges passed from [`Host::card_take`] to [`Host::card_record`].
/// When recording synchronously on the same thread ([`Host::card_before`]) and
/// no picked writes need merging, borrows directly from the caller's slice so
/// each submission avoids cloning every `(Arc<Shadow>, Vec<(usize, usize)>)`.
pub(crate) enum CardDeclared<'a> {
    Borrowed(&'a [Declared]),
    Owned(Vec<Declared>),
}

/// Look-only picked ranges passed from [`Host::card_take`] to
/// [`Host::card_record`].
pub(crate) enum CardLooked<'a> {
    Borrowed(&'a [crate::picked::Range]),
    Owned(Vec<crate::picked::Range>),
}

/// One thing in the line of what waits for the card, in order.
// A flight is far larger than the other variants; boxing it would add an
// allocation per flight on the submission path, so it stays inline.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what, bytes.
    Write(usize, crate::queue::Written, usize),
    /// A fence signalled behind the flights before it. The line holds a
    /// reference to the fence: the title may release it before the signal.
    Signal(crate::fence::FenceRef, u64),
}

/// What a step is to the copies' refreshes, for [`written_spans`].
pub(crate) enum Touch {
    /// A refresh of a copy (by address), from, to.
    Refresh(usize, usize, usize),
    /// The copy is given to shaders.
    Write(usize),
    /// Title memory is written. The callers stop their walk there instead
    /// (`refresh_ahead`); the tests of [`written_spans`] use it.
    #[cfg_attr(not(test), allow(dead_code))]
    Title,
    Nothing,
    /// Another part of the submission begins.
    Part,
}


/// A list's prelude: an allocator and a closed list.
pub(crate) type Prelude = (ID3D12CommandAllocator, ID3D12GraphicsCommandList);

/// A marker's text and the host range its command reads (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) type Note = (String, Option<(u64, u64)>);

pub(crate) type States = std::collections::HashMap<
    usize,
    (u32, u32, std::sync::Arc<crate::resource::HostTexture>),
>;

/// The pass's root signature and pipeline for one kind of twin and one
/// depth format.
pub(crate) type PlanePipeline = (ID3D12RootSignature, ID3D12PipelineState);

/// Per host copy, the ranges a submission's shaders may write, as declared
/// (address, end).
pub(crate) type Declared = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>);

pub(crate) type PreparedCardRange =
    (std::sync::Arc<crate::shadow::Shadow>, usize, usize, crate::shadow::CardSpan, bool, bool, bool);

/// Diagnostics: the waits for flights, by what waited, why it was not done
/// on the card ([`card_steps`]), its bytes, and the declared write it lies
/// in (start, bytes).
#[cfg(feature = "diagnostics")]
pub(crate) type Blamed = (&'static str, &'static str, usize, usize, usize);

/// Lists and the order they run in.
pub(crate) type Run<T> = (Vec<T>, Vec<usize>);

/// A table by a copy's address.
pub(crate) type ByCopy<T> = std::collections::HashMap<usize, T, std::hash::BuildHasherDefault<AddressHash>>;
