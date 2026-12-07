use super::super::*;
use super::*;

pub(crate) fn queue<'a>(this: This) -> &'a Queue {
    // SAFETY: called from queue methods only.
    unsafe { &*this.cast::<Queue>() }
}

pub(crate) extern "system" fn create(
    _: This,
    desc: *const QueueDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "command queue");
    #[cfg(windows)]
    let kind = desc.kind;
    let queue = Box::new(Queue {
        object: if crate::device::newer() {
            Object::new(&NEWER_FUNCTIONS)
        } else {
            Object::new(&FUNCTIONS)
        },
        kind: desc.kind,
        desc,
        #[cfg(windows)]
        held: Default::default(),
    });
    let made = object::hand_out(QUEUE, queue, iid, &QUEUE_IIDS, out);
    #[cfg(windows)]
    if made == S_OK
        // SAFETY: the out pointer was written.
        && let Some(&queue_at) = unsafe { out.as_ref() }
    {
        let mut kinds = lock(&KINDS);
        kinds.retain(|k| k.0 != queue_at as usize);
        kinds.push((queue_at as usize, kind));
    }
    made
}

/// The list type of the title's queue at `queue`, if it is one.
#[cfg(windows)]
pub(crate) fn kind_of(queue: usize) -> Option<u32> {
    lock(&KINDS).iter().find(|k| k.0 == queue).map(|k| k.1)
}

/// Device method `CreateCommandQueueX`. The host picks engines itself, so
/// the queue is created as on PC.
pub(crate) extern "system" fn create_x(
    this: This,
    desc: *const QueueDescX,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&x) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if census() {
        tracing::info!(kind = %kind_name(x.kind), engine_or_pipe = x.engine_or_pipe, queue = x.queue, flags = x.flags, "the title makes a queue (all run on our one direct queue)");
    } else {
        tracing::debug!(desc = ?x, "console command queue");
    }
    let desc = QueueDesc {
        kind: x.kind,
        priority: 0,
        flags: x.flags,
        nodes: 1,
    };
    create(this, &desc, iid, out)
}

pub(crate) extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUEUE,
        iid,
        object::is(iid, &QUEUE_IIDS).then_some(this),
        out,
    )
}

pub(crate) extern "system" fn release(this: This) -> u32 {
    // The last release drops the queue, and [`Queue`]'s drop retires its
    // line and takes it off the list.
    let left = object::release_boxed::<Queue>(this);
    #[cfg(windows)]
    if left == 0 {
        lock(&KINDS).retain(|k| k.0 != this as usize);
    }
    left
}

/// Runs the lists' host lists and waits for them (decision 0007). A queue
/// that waits for a fence keeps them until the fence is reached.
pub(crate) extern "system" fn execute(this: This, count: u32, lists: *const This) {
    if lists.is_null() {
        return;
    }
    let _called = crate::timeline::span("the title's ExecuteCommandLists");
    #[cfg(windows)]
    if census() && !this.is_null() {
        count_submission(this, count);
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    crate::timeline::title_thread();
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        // SAFETY: the title passes `count` lists.
        let lists = unsafe { std::slice::from_raw_parts(lists, count as usize) };
        crate::list::check_put(lists, "ExecuteCommandLists");
        if behind::on() && !this.is_null() {
            behind::submit(this, lists);
            return;
        }
        if cuts() && !this.is_null() {
            submit_cut(this, lists);
            return;
        }
        if waits() && split() && !this.is_null() {
            submit_split(this, lists);
            return;
        }
        // A list that waits for a memory value not there yet: the queue
        // holds the submission, as it does behind a fence.
        if waits() && !this.is_null() {
            let unmet = crate::list::unmet_waits(lists);
            if !unmet.is_empty() {
                static SEEN: AtomicU64 = AtomicU64::new(0);
                if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
                    tracing::info!(kind = queue(this).kind, ?unmet, "a submission is held for a memory value");
                }
                lock(&queue(this).held.commands).extend(unmet.into_iter().map(Held::Value));
                register(this);
            }
        }
        let kept = hold(this, || {
            let (taken, order) = crate::list::detach(lists);
            Held::Run(taken, order)
        });
        // Diagnostics: the order submissions are made in, next to the
        // commands of the frame's `ops` file (which are in recording order).
        #[cfg(feature = "diagnostics")]
        crate::capture::op(this as usize, || {
            let kind = (!this.is_null()).then(|| queue(this).kind);
            // The lists as the frame's other lines name them (their host sides).
            let named: Vec<String> = lists
                .iter()
                .map(|&l| match crate::list::host_list(l) {
                    Some(h) => format!("{:#x}", std::ptr::from_ref(h) as usize),
                    None => format!("title {l:?}"),
                })
                .collect();
            format!("SUBMIT queue kind {kind:?} held {kept} lists {named:?}")
        });
        if kept {
            return;
        }
        let host_lists: Vec<_> = lists
            .iter()
            .filter_map(|&l| crate::list::host_list(l))
            .collect();
        host.execute(&host_lists);
        crate::list::tables_done(lists);
        // What the lists wrote at the bottom of the pipe may be a fence
        // another queue waits for.
        release_held(false);
        return;
    }
    let _ = this;
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::warn!(count, "command lists submitted; no host GPU runs them");
    }
}

/// Where plane `index` of a retail PresentX is shown: its first source
/// rectangle (`pSrcViewRects`, a `D3D12_RECT` per resource) and its place
/// (`pDestPlacementBase`, fractions of the screen). Only values that make
/// sense are kept: a source inside the plane's texture, a place inside the
/// screen, each with an area; else that part is the whole (as before, and
/// what a caller passing only the prefix gets for what follows it).
#[cfg(windows)]
pub(crate) fn placement(parameters: *const Plane, index: usize, texture: This) -> crate::compose::Placement {
    let mut whole = crate::compose::Placement::WHOLE;
    let at = parameters.cast::<RetailPlane>().wrapping_add(index).cast::<u8>();
    let mut bytes = [0; size_of::<RetailPlane>()];
    if parameters.is_null() || !crate::host::read_into(at, &mut bytes) {
        return whole;
    }
    // SAFETY: the bytes of a `RetailPlane`, copied.
    let plane = unsafe { bytes.as_ptr().cast::<RetailPlane>().read_unaligned() };
    let size = crate::resource::host_resource(texture).map(|t| {
        // SAFETY: a live host resource.
        let d = unsafe { t.GetDesc() };
        (d.Width, d.Height)
    });
    if !plane.source_rects.is_null()
        && let Some((width, height)) = size
    {
        let mut rect = [0; 16];
        if crate::host::read_into(plane.source_rects.cast(), &mut rect) {
            let r: [i32; 4] = std::array::from_fn(|i| i32::from_ne_bytes(rect[i * 4..i * 4 + 4].try_into().unwrap()));
            whole.source = source_rect(r, width, height);
        }
    }
    if !plane.destination.is_null() {
        let mut rect = [0; 16];
        if crate::host::read_into(plane.destination.cast(), &mut rect) {
            let r: [f32; 4] = std::array::from_fn(|i| f32::from_ne_bytes(rect[i * 4..i * 4 + 4].try_into().unwrap()));
            whole.dest = dest_rect(r);
        }
    }
    whole
}

/// A source rectangle (left, top, right, bottom) inside a `width` by
/// `height` texture, with an area.
pub(crate) fn source_rect([l, t, r, b]: [i32; 4], width: u64, height: u32) -> Option<[i32; 4]> {
    let inside = 0 <= l && l < r && i64::from(r) <= width as i64 && 0 <= t && t < b && b as u32 <= height;
    inside.then_some([l, t, r, b])
}

/// A place on the screen (fractions: left, top, right, bottom) inside it,
/// with an area.
pub(crate) fn dest_rect([l, t, r, b]: [f32; 4]) -> Option<[f32; 4]> {
    let unit = |v: f32| (0.0..=1.0).contains(&v);
    let inside = [l, t, r, b].into_iter().all(unit) && l < r && t < b;
    inside.then_some([l, t, r, b])
}

#[cfg(windows)]
pub(crate) fn overlay_resource(parameters: *const Plane) -> Option<This> {
    // Read only the second prefix at the 72-byte retail PresentX stride. A
    // caller using a different layout can still present its base plane safely.
    let second = parameters.cast::<RetailPlane>().wrapping_add(1).cast::<u8>();
    let mut prefix = [0; size_of::<Plane>()];
    if !crate::host::read_into(second, &mut prefix) {
        return None;
    }
    // SAFETY: the prefix has the C layout above and its bytes were copied.
    let plane = unsafe { prefix.as_ptr().cast::<Plane>().read_unaligned() };
    let mut pointer = [0; size_of::<This>()];
    if plane.count == 0
        || plane.resources.is_null()
        || !crate::host::read_into(plane.resources.cast(), &mut pointer)
    {
        return None;
    }
    let resource = usize::from_ne_bytes(pointer) as This;
    crate::resource::is_resource(resource).then_some(resource)
}

/// Submission tagged with the frame it belongs to `(count, lists, frame
/// token, flags)`; frames are paced elsewhere, so it runs as a plain one.
pub(crate) extern "system" fn execute_x(this: This, count: u32, lists: *const This, _token: u64, _flags: u32) {
    execute(this, count, lists);
}

/// Signal with sync settings for the top and bottom of the pipe; our
/// submissions are complete when they return, so it signals at once.
pub(crate) extern "system" fn signal2_x(
    this: This,
    fence: This,
    value: u64,
    _bottom: *const u8,
    _top: *const u8,
) -> HRESULT {
    signal(this, fence, value)
}

/// Markers and events only matter to profilers.
pub(crate) extern "system" fn marker(_: This) {}

pub(crate) extern "system" fn signal(this: This, fence: This, value: u64) -> HRESULT {
    if fence.is_null() {
        return E_INVALIDARG;
    }
    let _called = crate::timeline::span("the title's queue Signal");
    #[cfg(windows)]
    if behind::on() && !this.is_null() {
        behind::signal(this, fence, value);
        return S_OK;
    }
    // A queue that waits signals after what it holds.
    #[cfg(windows)]
    if hold(this, || Held::Signal(crate::fence::FenceRef::retain(fence), value)) {
        return S_OK;
    }
    // Behind the submissions sent to the card and not waited for: the
    // fence is set when they are settled.
    #[cfg(windows)]
    if crate::host::late_signal(fence, value) {
        return S_OK;
    }
    let _ = this;
    crate::fence::signal(fence, value)
}

/// `WaitX(fence, value, top_of_pipe)` (0x128 in newer queues): [`wait`]
/// with sync parameters that only narrow what has to wait; waiting
/// for all of it is the stricter and still correct reading.
pub(crate) extern "system" fn wait_x(this: This, fence: This, value: u64, _top_of_pipe: *const ()) -> HRESULT {
    wait(this, fence, value)
}

/// From here on the queue runs nothing it is given until `fence` reaches
/// `value`: how the console orders work between queues (the title's
/// compute queue waits for the depth the graphics queue draws). Our
/// submissions run when they are made, so a wait for a value already
/// reached is nothing; otherwise what the queue is given next is held
/// ([`Held`]) until a signal or a list's bottom-of-pipe write gets the
/// fence there.
pub(crate) extern "system" fn wait(this: This, fence: This, value: u64) -> HRESULT {
    if fence.is_null() {
        return E_INVALIDARG;
    }
    let _called = crate::timeline::span("the title's queue Wait");
    #[cfg(windows)]
    if !this.is_null() {
        let now = crate::fence::completed(fence);
        // Whether the title uses this at all (the first calls).
        {
            static CALLS: AtomicU64 = AtomicU64::new(0);
            if CALLS.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::info!(kind = queue(this).kind, now, value, "a queue is told to wait for a fence");
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::capture::op(this as usize, || format!("WAIT queue kind {} for fence {fence:?} value {value} (now {now})", queue(this).kind));
        if behind::on() && waits() {
            behind::wait(this, fence, value);
            return S_OK;
        }
        let behind = {
            let mut held = lock(&queue(this).held.commands);
            let behind = !held.is_empty() || now < value;
            if behind && waits() {
                held.push(Held::Wait(crate::fence::FenceRef::retain(fence), value));
            }
            behind
        };
        if behind {
            static SEEN: AtomicU64 = AtomicU64::new(0);
            if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::info!(
                    kind = queue(this).kind,
                    now,
                    value,
                    held = waits(),
                    "a queue waits for a fence not reached yet"
                );
            }
        }
        if behind && waits() {
            register(this);
            // The fence may have got there meanwhile.
            release_held(false);
        }
    }
    let _ = (this, value);
    S_OK
}

/// Ticks per second of GPU timestamps (see [`Written::GpuTimestamp`]).
pub(crate) extern "system" fn timestamp_frequency(_: This, out: *mut u64) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(TIMESTAMP_FREQUENCY) };
    S_OK
}
