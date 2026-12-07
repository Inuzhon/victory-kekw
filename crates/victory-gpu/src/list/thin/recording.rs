use super::*;
use crate::object::This;
use super::super::{List, state};

/// Streams' memory to use again.
pub(crate) static WORDS: Mutex<Vec<Vec<u64>>> = Mutex::new(Vec::new());
/// Recordings with words to translate.
pub(crate) static READY: Mutex<VecDeque<Arc<Recording>>> = Mutex::new(VecDeque::new());
pub(crate) static WORK: Condvar = Condvar::new();
/// The recordings begun, for [`Front::bound`] (some are gone).
pub(crate) static LIVE: Mutex<Vec<std::sync::Weak<Recording>>> = Mutex::new(Vec::new());
/// Lists of ours nobody uses, closed.
pub(crate) static BACKS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// Since the last line of the log: streams handed over; calls translated and
/// the microseconds that took (all threads), recordings translated, and
/// recordings let go of in the middle; draws of the bake translated at the
/// call ([`in_order`]) and the microseconds the title waited before them.
pub(crate) static CHUNKS: AtomicU64 = AtomicU64::new(0);
pub(crate) static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub(crate) fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One recording of a title list: what was written of it and not translated
/// yet, and the list of ours it goes to.
pub(crate) struct Recording {
    pub(crate) kind: u32,
    pub(crate) inner: Mutex<Inner>,
    /// Translated to its end.
    pub(crate) done: AtomicBool,
    pub(crate) moved: Condvar,
    pub(crate) abandoned: AtomicBool,
}

#[derive(Default)]
pub(crate) struct Inner {
    pub(crate) chunks: VecDeque<Vec<u64>>,
    /// Streams translated (commands may name places in them until the end).
    pub(crate) kept: Vec<Vec<u64>>,
    pub(crate) query_objects: std::collections::HashMap<usize, crate::query::Reference>,
    /// It is among [`READY`] or being translated.
    pub(crate) scheduled: bool,
    /// The list of ours (0: none yet).
    pub(crate) back: usize,
    /// That list was closed by the stream.
    pub(crate) closed: bool,
    /// Streams handed over, and of them translated (in order).
    pub(crate) handed: u64,
    pub(crate) translated: u64,
    /// Threads waiting in [`Recording::caught_up`].
    pub(crate) waiters: u32,
    /// Microseconds of translation so far.
    #[cfg(feature = "diagnostics")]
    pub(crate) us: u64,
}

impl Recording {
    pub(crate) fn new(kind: u32) -> Self {
        Recording {
            kind,
            inner: Mutex::default(),
            done: AtomicBool::new(false),
            moved: Condvar::new(),
            abandoned: AtomicBool::new(false),
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.done.load(Acquire)
    }

    /// Waits until it is translated.
    pub(crate) fn wait(&self) {
        let mut inner = held(&self.inner);
        while !self.done() {
            inner = self.moved.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The list of ours it went to (null: it was never begun).
    pub(crate) fn back(&self) -> This {
        held(&self.inner).back as This
    }

    /// Translates what there is.
    pub(crate) fn run(&self) {
        loop {
            let (chunk, back) = {
                let mut inner = held(&self.inner);
                let Some(chunk) = inner.chunks.pop_front() else {
                    inner.scheduled = false;
                    return;
                };
                if inner.back == 0 {
                    inner.back = back_list(self.kind) as usize;
                }
                (chunk, inner.back as This)
            };
            let closed = self.translate_on(back, &chunk);
            self.translated(chunk, closed, true);
        }
    }

    /// Waits until all that was handed over of it by now is translated.
    pub(crate) fn caught_up(&self) {
        let mut inner = held(&self.inner);
        let target = inner.handed;
        inner.waiters += 1;
        while inner.translated < target {
            inner = self.moved.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
        inner.waiters -= 1;
    }

    /// Translates `words` here: nothing of it is handed over nor being
    /// translated elsewhere ([`Front::here`]).
    pub(crate) fn translate_one(&self, words: Vec<u64>) {
        let back = {
            let mut inner = held(&self.inner);
            if inner.back == 0 {
                inner.back = back_list(self.kind) as usize;
            }
            inner.back as This
        };
        let closed = self.translate_on(back, &words);
        self.translated(words, closed, false);
    }

    /// [`translate`] of a stream, counted; whether it closed the list.
    pub(crate) fn translate_on(&self, back: This, stream: &[u64]) -> bool {
        let began = std::time::Instant::now();
        let span = crate::timeline::span("translate list chunk");
        #[cfg(not(test))]
        let (calls, closed) = translate(back, stream, || self.abandoned.load(Acquire));
        #[cfg(test)]
        let (calls, closed) = tests::translate(back, stream);
        span.end();
        let us = began.elapsed().as_micros() as u64;
        STATS[0].fetch_add(calls, Relaxed);
        STATS[1].fetch_add(us, Relaxed);
        #[cfg(feature = "diagnostics")]
        if repeat::on() {
            held(&self.inner).us += us;
        }
        closed
    }

    /// A stream is translated (`handed`: one that was handed over).
    pub(crate) fn translated(&self, chunk: Vec<u64>, closed: bool, handed: bool) {
        let mut inner = held(&self.inner);
        inner.kept.push(chunk);
        if handed {
            inner.translated += 1;
            if inner.waiters > 0 {
                self.moved.notify_all();
            }
        }
        if closed {
            inner.closed = true;
            let kept = std::mem::take(&mut inner.kept);
            crate::timeline::point("recording closed", std::ptr::from_ref(self) as u64);
            #[cfg(feature = "diagnostics")]
            let us = std::mem::take(&mut inner.us);
            self.done.store(true, Release);
            self.moved.notify_all();
            drop(inner);
            #[cfg(feature = "diagnostics")]
            if repeat::on() {
                repeat::closed(&kept, us);
            }
            give_back(kept);
            STATS[2].fetch_add(1, Relaxed);
            // (Not in the tests, which have no line.)
            #[cfg(test)]
            let _ = crate::queue::line_moved;
            #[cfg(not(test))]
            crate::queue::line_moved();
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        give_back(inner.chunks.drain(..).chain(std::mem::take(&mut inner.kept)).collect());
        if inner.back != 0 {
            if !inner.closed {
                // Left in the middle.
                STATS[3].fetch_add(1, Relaxed);
                super::super::close(inner.back as This);
            }
            held(&BACKS).push(inner.back);
        }
    }
}

pub(crate) fn give_back(streams: Vec<Vec<u64>>) {
    let mut words = held(&WORDS);
    for mut s in streams {
        if words.len() < 1024 && s.capacity() <= 16 * CHUNK {
            s.clear();
            words.push(s);
        }
    }
}

/// A list of ours, closed (in the tests: none).
#[cfg(test)]
pub(crate) fn back_list(_kind: u32) -> This {
    std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast()
}

/// A list of ours, closed.
#[cfg(not(test))]
pub(crate) fn back_list(kind: u32) -> This {
    if let Some(back) = held(&BACKS).pop() {
        // SAFETY: a list of ours nobody uses.
        unsafe { (*(back as *mut List)).kind = kind };
        return back as This;
    }
    let list: This = Box::into_raw(super::super::boxed(kind, std::ptr::null(), false)).cast_const().cast();
    super::super::close(list);
    list
}

pub(crate) fn start() {
    // Cap default workers at half the logical processors (2..=8) so 8-vCPU
    // machines are not oversubscribed while 16+-vCPU rigs keep 8 workers.
    let default_threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(2, 8))
        .unwrap_or(4);
    let threads = std::env::var("VICTORY_THIN_THREADS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default_threads)
        .clamp(1, 32);
    for i in 0..threads {
        let worker = move || {
            crate::cores::keep_list_worker("victory-list");
            crate::queue::no_drain_here();
            loop {
                let recording = {
                    let mut ready = held(&READY);
                    loop {
                        match ready.pop_front() {
                            Some(r) => break r,
                            None => ready = WORK.wait(ready).unwrap_or_else(|e| e.into_inner()),
                        }
                    }
                };
                crate::timeline::point("recording dequeued", std::sync::Arc::as_ptr(&recording) as u64);
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| recording.run())).is_err() {
                    crate::host::fail(format_args!("a thread that translates lists panicked"));
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name(format!("victory-list-{i}")).spawn(worker) {
            tracing::warn!(error = %e, "a thread less to translate lists");
        }
    }
    tracing::info!(threads, "list calls are written down and translated by threads of ours (VICTORY_THIN=1)");
}

/// The recordings of submitted lists, in order (one that was not begun is left
/// out).
pub(crate) fn submitted(lists: &[This]) -> Arc<[Arc<Recording>]> {
    lists
        .iter()
        .filter(|l| !l.is_null())
        .filter_map(|&l| {
            // SAFETY: the title passes its lists, which nobody records into now.
            let front = unsafe { &mut (*l.cast_mut().cast::<List>()).thin };
            front.close();
            front.submitted = true;
            front.recording.clone()
        })
        .collect()
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    if !wanted() || !on() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64 / frames).collect();
    tracing::info!(
        "list calls translated by threads of ours per frame (VICTORY_THIN): {:.0} in {:.1} ms (all threads), {:.1} lists, {:.1} pieces; left in the middle {:.2}; bake draws translated at the call {:.2} ({:.0} since the last line), the title waited {:.2} ms a frame before them (VICTORY_THIN_BAKE={}); repeated state calls left out {:.0}",
        s[0],
        s[1] / 1000.0,
        s[2],
        CHUNKS.swap(0, Relaxed) as f64 / frames,
        s[3],
        s[4],
        s[4] * frames,
        s[5] / 1000.0,
        in_order(),
        REPEATS.swap(0, Relaxed) as f64 / frames
    );
    #[cfg(feature = "diagnostics")]
    if repeat::on() {
        repeat::line(frames);
    }
}

#[inline]
pub(crate) fn front<'a>(this: This) -> &'a mut Front {
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time.
    unsafe { &mut (*this.cast_mut().cast::<List>()).thin }
}

/// An argument as a word.
pub(crate) trait Word: Copy {
    fn word(self) -> u64;
    fn unword(w: u64) -> Self;
}
macro_rules! words {
    ($($t:ty),*) => { $(impl Word for $t {
        #[inline]
        fn word(self) -> u64 { self as u64 }
        #[inline]
        fn unword(w: u64) -> Self { w as $t }
    })* };
}
words!(u8, u32, i32, u64, This);
impl Word for f32 {
    #[inline]
    fn word(self) -> u64 {
        u64::from(self.to_bits())
    }
    #[inline]
    fn unword(w: u64) -> Self {
        f32::from_bits(w as u32)
    }
}

/// Whether a state call written again right after itself is left out of the
/// stream (`VICTORY_THIN_COALESCE=1`, off by default).
pub(crate) fn coalesce() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN_COALESCE").is_some_and(|v| v == "1"))
}

/// Calls left out as repeats since the last line of the log.
pub(crate) static REPEATS: AtomicU64 = AtomicU64::new(0);

/// Whether the call `op` with `args` is the one that begins at `last` in
/// `words` once more, with nothing written since, and run twice in a row it
/// does what it does run once: true of the plain ops up to `SET_PIPELINE`
/// (root arguments, the pipeline, topology, stencil reference, depth
/// bounds). Draws, dispatches, copies, writes and waits behind them do their
/// work each time and are never left out.
pub(crate) fn repeats(words: &[u64], last: Option<usize>, op: u64, args: &[u64]) -> bool {
    op <= Plain::SET_PIPELINE as u64
        && last.is_some_and(|at| {
            words.len() == at + 1 + args.len()
                && words[at] == op | (args.len() as u64) << 16
                && words[at + 1..] == *args
        })
}

/// The methods whose arguments are all plain values: the one the title calls,
/// and the call made of it later.
macro_rules! plain {
    ($($op:ident $name:ident = $was:path, ($($a:ident: $t:ty),*);)*) => {
        #[allow(clippy::upper_case_acronyms, non_camel_case_types)]
        #[repr(u64)]
        pub(crate) enum Plain { $($op),* , END }
        $(pub(crate) extern "system" fn $name(this: This $(, $a: $t)*) {
            front(this).put(Plain::$op as u64, &[$(Word::word($a)),*]);
        })*
        /// Whether `op` was one of them; done on `list`.
        #[inline]
        pub(crate) fn run_plain(op: u64, list: This, w: &[u64]) -> bool {
            match op {
                $(n if n == Plain::$op as u64 => {
                    let mut words = w.iter();
                    $(let $a: $t = Word::unword(words.next().copied().unwrap_or(0));)*
                    let _ = words;
                    $was(list $(, $a)*);
                })*
                _ => return false,
            }
            true
        }
    };
}

plain! {
    TOPOLOGY topology = state::topology, (v: u32);
    STENCIL_REF stencil_ref = state::stencil_ref, (v: u32);
    DEPTH_BOUNDS depth_bounds = state::depth_bounds, (min: f32, max: f32);
    COMPUTE_TABLE compute_table = state::compute_table, (slot: u32, handle: u64);
    GRAPHICS_TABLE graphics_table = state::graphics_table, (slot: u32, handle: u64);
    COMPUTE_CONSTANT compute_constant = state::compute_constant, (slot: u32, value: u32, offset: u32);
    GRAPHICS_CONSTANT graphics_constant = state::graphics_constant, (slot: u32, value: u32, offset: u32);
    COMPUTE_VIEW compute_view = state::compute_view, (slot: u32, address: u64);
    GRAPHICS_VIEW graphics_view = state::graphics_view, (slot: u32, address: u64);
    SET_PIPELINE put_pipeline = super::super::set_pipeline, (pipeline: This);
    CLEAR_STATE put_clear_state = super::super::clear_state, (pipeline: This);
    DRAW draw = state::draw, (vertices: u32, instances: u32, first: u32, first_instance: u32);
    DRAW_INDEXED draw_indexed = state::draw_indexed, (indices: u32, instances: u32, first: u32, base: i32, first_instance: u32);
    DISPATCH dispatch = state::dispatch, (x: u32, y: u32, z: u32);
    DISPATCH_X dispatch_x = super::super::dispatch_x, (x: u32, y: u32, z: u32, flags: u32);
    DISPATCH_MESH dispatch_mesh = state::dispatch_mesh, (x: u32, y: u32, z: u32);
    DISPATCH_MESH_X dispatch_mesh_x = state::dispatch_mesh_x, (x: u32, flags: u64, indirect: u64, payload: u64);
    COPY_BUFFER copy_buffer_region = super::super::copy_buffer_region, (dst: This, dst_offset: u64, src: This, src_offset: u64, len: u64);
    COPY_RESOURCE copy_resource = super::super::copy_resource, (dst: This, src: This);
    COPY_RESOURCE_X copy_resource_x = super::super::copy_resource_x, (dst: This, src: This, flags: u32);
    COPY_MEMORY copy_memory = super::super::copy_memory, (dst: u64, src: u64, len: u64, flags: u32);
    RESOLVE resolve = super::super::resolve, (dst: This, dst_sub: u32, src: This, src_sub: u32, format: u32);
    EXECUTE_INDIRECT execute_indirect = super::super::execute_indirect, (signature: This, max: u32, arguments: This, offset: u64, count: This, count_offset: u64);
    WRITE32 write32 = super::super::write32, (address: u64, value: u32, flush: u32, flags: u32);
    WRITE64 write64 = super::super::write64, (address: u64, value: u64, flush: u32, flags: u32);
    WAIT_VALUE wait_value = super::super::wait_value, (address: u64, comparison: u32, reference: u64);
    WAIT_VALUE64 wait_value64 = super::super::wait_value64, (address: u64, comparison: u32, reference: u64);
    SYNC sync = super::super::sync, (flags: u32, control: u32, address: u64, size: u64);
    SAMPLE_MASK sample_mask = super::super::sample_mask_x, (mask: u64);
    BEGIN_QUERY record_begin_query = super::super::begin_query, (heap: This, kind: u32, index: u32);
    END_QUERY record_end_query = super::super::end_query, (heap: This, kind: u32, index: u32);
    RESOLVE_QUERIES record_resolve_queries = super::super::resolve_queries, (heap: This, kind: u32, first: u32, count: u32, buffer: This, offset: u64);
}
