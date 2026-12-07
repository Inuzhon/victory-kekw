use super::*;

/// Whether [`TextureQueue`] indexes queued entries by their `due` frame in a
/// `BTreeMap<u64, Vec<Entry>>` with O(1)-maintained census counters
/// (`VICTORY_DUE_INDEX=1`; off by default: linear scan over `entries`).
///
/// Even with dense 32-byte [`Entry`] records, `collect_due_and_census` scans
/// every queued slot (25,000-33,000 entries, 800-1,060 KiB) under the queue
/// mutex on every pass, even when only a small subset has `due <= frame`.
/// Grouping the same 32-byte entries per `due` frame keeps each bucket
/// contiguous in cache while visiting only `due <= frame`.
///
/// A/B on RTX 3060 12 GB (1440p, release, same binary, warm cache, logs
/// 20261128-214143 vs 20261128-214522): `held taking the slots due` per 5 s
/// dropped from 75.0 ms median (72.8 mean, 100 max; 27-48 ms steady state) to
/// 41.0 ms median (38.2 mean, 60 max; 3-9 ms steady state); total queue-lock
/// wait dropped from 721.9 ms mean (1,120 max) to 593.3 ms (915 max); 3D
/// median/p95/longest frame times improved from 82.9/125.3/640.7 ms to
/// 77.8/108.9/268.7 ms (0 spikes >= 300 ms vs 2).
pub(crate) fn due_index() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_DUE_INDEX"))
}

/// Which global census bucket (`c[2]`, `c[3]`, `c[5]`) an [`Entry`] contributes
/// to, independent of the query frame:
/// - `Some(0)` -> `c[2]` (waiting for memory: `!mapped && !again && looks > 0`)
/// - `Some(1)` -> `c[3]` (uploaded in part: `mapped`)
/// - `Some(2)` -> `c[5]` (uploaded whole, waiting for recheck: `!mapped && again`)
#[inline]
pub(crate) fn entry_census_kind(e: &Entry) -> Option<usize> {
    if e.flags & FLAG_MAPPED != 0 {
        Some(1)
    } else if e.flags & FLAG_CHECKED != 0 {
        Some(2)
    } else if e.looks > 0 {
        Some(0)
    } else {
        None
    }
}

/// The batch size for [QueueBatch]: ops accumulated before the texture
/// queue's lock is taken. `VICTORY_QUEUE_BATCH_MAX=N` (1-4096; default 64)
/// raises it to reduce lock acquisitions in descriptor-mirror loops.
pub(crate) fn queue_batch_max() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_QUEUE_BATCH_MAX")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|n| (1..=4096).contains(n))
            .unwrap_or(64)
    })
}

/// Whether `view` is of a texture the title may fill itself: a texture it
/// placed in memory, or a texture object.
pub(crate) fn is_texture_view(view: &View) -> bool {
    match view {
        View::Placed(false, resource, _) => resource[0] != 1,
        View::Shader(r, _) => crate::resource::buffer_bytes(*r as crate::object::This).is_none(),
        _ => false,
    }
}

pub(crate) fn raw_range(size: u64, offset: u64, len: u64) -> (Option<RawRange>, Option<Cut>) {
    let words = size / 4;
    if !offset.is_multiple_of(16) {
        return (None, Some(Cut::Unaligned));
    }
    let asked = offset / 4;
    if asked >= words {
        return (None, Some(Cut::Past));
    }
    let avail = words - asked;
    // A length under a dword made one element before this guard. The floor is
    // kept because nothing was gathered about why the title would ask for less
    // than a dword; the buffer's end still caps it.
    let want = (len / 4).max(1);
    let elements = want.min(avail).min(u64::from(u32::MAX));
    let cut = if elements < want {
        Some(Cut::Length)
    } else if len < 4 {
        Some(Cut::Short)
    } else {
        None
    };
    (
        Some(RawRange {
            first: asked,
            elements: elements as u32,
        }),
        cut,
    )
}

pub(crate) fn raw_view_counts() -> [[u64; 4]; 2] {
    [&RAW_SRV_CUTS, &RAW_UAV_CUTS].map(|cuts| cuts.each_ref().map(|n| n.load(Ordering::Relaxed)))
}

pub(crate) fn raw_view_range(
    buffer: &ID3D12Resource,
    offset: u64,
    len: u64,
    counts: &[AtomicU64; 4],
) -> Option<RawRange> {
    if !raw_view_clamp() {
        return Some(RawRange {
            first: offset / 4,
            elements: (len / 4).clamp(1, u64::from(u32::MAX)) as u32,
        });
    }
    // SAFETY: buffer is a live resource.
    let size = unsafe { buffer.GetDesc() }.Width;
    let (range, cut) = raw_range(size, offset, len);
    if let Some(cut) = cut {
        counts[cut as usize].fetch_add(1, Ordering::Relaxed);
    }
    range
}

/// Whether the host device is gone, and why (the first time it is asked
/// after that): for passes that make many views, to name the one that did
/// it.
pub(crate) fn device_removed() -> Option<String> {
    let host = host()?;
    // SAFETY: a plain query.
    let reason = unsafe { host.device.GetDeviceRemovedReason() };
    reason.err().map(|e| e.to_string())
}

/// Bytes per element and typed integer format bits of a buffer view, decoded
/// in a single pass over the view descriptor; `(None, 0)` if not a buffer view.
pub(crate) fn view_stride_and_kind(view: &View) -> (Option<u32>, u32) {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    let Some((stride, raw, format)) = view_elements(view) else {
        return (None, 0);
    };
    let bytes = if stride > 0 {
        stride
    } else if raw {
        1
    } else {
        crate::resource::element(format).map_or(0, |(bytes, _)| bytes as u32)
    };
    let kind = if stride == 0 && !raw {
        match format {
            3 | 7 | 12 | 17 | 25 | 30 | 36 | 42 | 50 | 57 | 62 => VIEW_INTEGER,
            4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64 => VIEW_INTEGER | VIEW_SIGNED,
            _ => 0,
        }
    } else {
        0
    };
    (Some(bytes), kind)
}

/// Packed [`victory_shader::emit::SLOT_STRIDES`] word for `view`.
pub(crate) fn view_stride_word(view: &View) -> u32 {
    let (stride, kind) = view_stride_and_kind(view);
    stride.unwrap_or(0) | kind
}

#[cfg(test)]
pub(crate) fn view_stride(view: &View) -> Option<u32> {
    view_stride_and_kind(view).0
}

#[cfg(test)]
pub(crate) fn view_kind(view: &View) -> u32 {
    view_stride_and_kind(view).1
}

/// A buffer view's structure stride, whether it is raw, and its format;
/// `None` if `view` is not a buffer view.
pub(crate) fn view_elements(view: &View) -> Option<(u32, bool, u32)> {
    const BUFFER: u32 = 1;
    let (words, unordered): (&[u32; 10], bool) = match view {
        View::Shader(_, Some(d)) if d[1] == BUFFER => (d, false),
        View::Unordered(_, _, Some(d)) if d[1] == BUFFER => (d, true),
        View::Placed(unordered, resource, d) if resource[0] == BUFFER => {
            (d[..10].try_into().ok()?, *unordered)
        }
        _ => return None,
    };
    // SAFETY: buffer views' union members.
    Some(unsafe {
        if unordered {
            let d = uav_desc(words);
            let b = d.Anonymous.Buffer;
            (b.StructureByteStride, b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0, d.Format.0 as u32)
        } else {
            let d = srv_desc(words);
            let b = d.Anonymous.Buffer;
            (b.StructureByteStride, b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0, d.Format.0 as u32)
        }
    })
}

/// Whether a buffer view that begins `offset` bytes into its host copy begins
/// where no host view can: raw views begin on 16 bytes, others on a multiple
/// of their elements (`stride` of a structured one, which is made raw where it
/// can be, `element` of a typed one). The console's begin on any dword, and
/// the title puts parameter blocks at ring positions: a raw view of 128 bytes
/// at 8 (the colour table bakes'), structured ones of elements that are no
/// divisor of their place (the culling's 456-byte constants). Such a view gets
/// a copy of its own bytes ([`crate::shadow::exact`]). (A typed view of
/// 12-byte elements at a multiple of 16 that is none of 12 is one of them: it
/// was passed over, and stayed null.)
pub(crate) fn off_elements(offset: u64, stride: u32, raw: bool, element: u64) -> bool {
    if raw {
        !offset.is_multiple_of(16)
    } else if stride > 0 {
        !offset.is_multiple_of(16) && !offset.is_multiple_of(u64::from(stride))
    } else {
        element > 0 && !offset.is_multiple_of(element)
    }
}

/// Whether `view` has a raw twin when its host slot is made ([`raw_twins`]):
/// a buffer view or a constant buffer's.
pub(crate) fn twinned(view: &View) -> bool {
    matches!(view, View::Constant(..)) || view_elements(view).is_some()
}

/// Whether views off their copy's elements get a copy of their own bytes. On by
/// default; `VICTORY_VIEW_BYTES=0` leaves them null, as before.
pub(crate) fn view_bytes() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_BYTES").is_none_or(|v| v != "0"))
}

/// The copy the buffer view of `[start, start + len)` is made on: `shadow`, the one
/// its buffer has, or one of the view's own bytes ([`off_elements`]).
pub(crate) fn view_home(
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    start: u64,
    len: u64,
    (stride, raw, format): (u32, bool, u32),
) -> std::sync::Arc<crate::shadow::Shadow> {
    let Some(offset) = shadow.offset_in(start).map(|_| shadow.offset(start)) else {
        return shadow;
    };
    if !view_bytes() {
        return shadow;
    }
    let element = crate::resource::element(format).map_or(0, |(bytes, _)| bytes);
    if !off_elements(offset, stride, raw, element) {
        return shadow;
    }
    crate::shadow::exact(start, len).unwrap_or(shadow)
}

/// For device-removed reports: what the slots of the title's view heap that
/// the words of user data may name hold now ([`crate::host::indirects`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn describe_slots(words: &[u32]) -> Vec<(usize, u32, String)> {
    super::super::super::with_view_heap(|host| {
        crate::host::indirects::slots(words, host.count, 6)
            .into_iter()
            .take(24)
            .map(|(word, slot)| (word, slot, host.describe_slot(slot).unwrap_or_default()))
            .collect()
    })
    .unwrap_or_default()
}

/// For `crate::book`: the bytes of up to `n` descriptors of the view heap from
/// slot `at` on (from the first twin on, where `at` lies before it and past
/// the others), as the card's heap has them: the first slot, the bytes, and
/// the slot behind the last one worth reading.
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_bytes(at: u32, n: u32) -> Option<(u32, Vec<u8>, u32)> {
    super::super::super::with_view_heap(|host| {
        let own = host.count + host.dynamic;
        let end = if host.raw == 0 { own } else { host.raw + own };
        let at = if at >= own && at < host.raw { host.raw } else { at };
        let stop = if at < own { own } else { end };
        let n = n.min(stop.saturating_sub(at));
        if n == 0 || host.step != 32 {
            return None;
        }
        let mut bytes = vec![0u8; n as usize * 32];
        if host.places.is_some() {
            for (offset, out) in bytes.chunks_exact_mut(32).enumerate() {
                if !crate::host::read_into(host.cpu_at(host.view_place(at + offset as u32)).ptr as *const u8, out) {
                    return None;
                }
            }
        } else if !crate::host::read_into(host.cpu_at(at).ptr as *const u8, &mut bytes) {
            return None;
        }
        Some((at, bytes, end))
    })?
}

/// For `crate::book`: what our books say of a slot of the view heap.
#[cfg(feature = "diagnostics")]
pub(crate) fn slot_story(slot: u32) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::core::Interface;
    super::super::super::with_view_heap(|host| {
        let (index, twin) = if host.raw != 0 && slot >= host.raw { (slot - host.raw, true) } else { (slot, false) };
        let mut text = if index < host.count {
            format!("title slot {index}, made from {}", host.describe_slot(index).unwrap_or_default())
        } else {
            let taken = host.next.lock().unwrap_or_else(|e| e.into_inner()).is_taken(index - host.count);
            format!("dynamic slot {} (taken {taken:?})", index - host.count)
        };
        if twin {
            let made = host.twins.get(index as usize).map(|t| t.load(Relaxed));
            text.push_str(&format!(", its raw twin (made {made:?})"));
        }
        if let Some(at) = host.written.get(slot as usize) {
            text.push_str(&format!(", written last at {:.1} s", f64::from(at.load(Relaxed)) / 1e3));
        }
        let before = BEFORE.lock().unwrap_or_else(|e| e.into_inner()).get(&index).copied();
        if let Some((was, at, (started, finished), by)) = before {
            let what = match view_at(was as u32, (was >> 32) as u32) {
                _ if was == 0 => "nothing (or the neutral texture)".into(),
                None => "a view that is gone".into(),
                Some(view) => format!("{view:?}").chars().take(160).collect::<String>(),
            };
            text.push_str(&format!(
                ", changed ({by}) at {:.3} s with submissions {started} begun and {finished} finished, showed before: {what}",
                at as f64 / 1e3
            ));
        }
        let kept = host.kept_in(index);
        match kept {
            None => text.push_str(", holds nothing"),
            Some(resource) => {
                // SAFETY: a resource the slot holds.
                let d = unsafe { resource.GetDesc() };
                let gpu = if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                    // SAFETY: as above.
                    unsafe { resource.GetGPUVirtualAddress() }
                } else {
                    0
                };
                text.push_str(&format!(
                    ", holds {:#x}: dimension {} {}x{}x{} levels {} f{} at {gpu:#x}, {} references",
                    resource.as_raw() as usize,
                    d.Dimension.0,
                    d.Width,
                    d.Height,
                    d.DepthOrArraySize,
                    d.MipLevels,
                    d.Format.0,
                    crate::host::references(&resource)
                ));
            }
        }
        text
    })
    .unwrap_or_default()
}

/// For device-removed reports: where host GPU address `va` lies against
/// the host descriptor heaps.
pub(crate) fn near_heaps(va: u64) -> String {
    let ranges = GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for &(start, bytes, step, sampler) in ranges.iter() {
        let kind = if sampler { "sampler" } else { "view" };
        let place = if va < start {
            format!("{:#x} below", start - va)
        } else if va < start + bytes {
            format!("inside, slot {}", (va - start) / step)
        } else {
            format!("{:#x} past its end (slot {})", va - start - bytes, (va - start) / step)
        };
        text.push_str(&format!("; {kind} heap {start:#x}+{bytes:#x}: {place}"));
    }
    text
}

/// Whether view heaps keep a raw twin of every buffer view of the title's
/// slots, which shaders read that pick buffers by an index they compute
/// (`victory_shader::emit::raw_views` says why; `VICTORY_RAW_VIEWS=0`: they
/// read the title's slots themselves, as before). Needs a host that takes
/// heaps of 2^22 views.
pub(crate) fn raw_twins() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RAW_VIEWS").is_none_or(|v| v != "0"))
}

/// Maximum shader-visible CBV/SRV/UAV descriptor heap size reported by `device`
/// (`OPTIONS19.MaxViewDescriptorHeapSize`, or `PORTABLE_VIEWS` below binding
/// tier 3); `None` when the runtime predates `OPTIONS19` on a tier 3 device.
pub(crate) fn max_shader_visible_views(device: &ID3D12Device) -> Option<u32> {
    let mut o19 = D3D12_FEATURE_DATA_D3D12_OPTIONS19::default();
    // SAFETY: writes `o19` of the given size; older runtimes return Err.
    if unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS19,
            (&raw mut o19).cast(),
            size_of_val(&o19) as u32,
        )
    }
    .is_ok()
        && o19.MaxViewDescriptorHeapSize > 0
    {
        return Some(o19.MaxViewDescriptorHeapSize);
    }
    let mut o0 = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: writes `o0` of the given size.
    if unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut o0).cast(),
            size_of_val(&o0) as u32,
        )
    }
    .is_ok()
        && o0.ResourceBindingTier.0 < D3D12_RESOURCE_BINDING_TIER_3.0
    {
        return Some(PORTABLE_VIEWS);
    }
    None
}

/// Picks, once, the null slot at the end of every host view heap and tells
/// the translator now (`set_view_heap_limit`) instead of when the title's
/// heap is made: a shader keeps the limit it was translated with, and the
/// title makes 25 pipelines (their shaders translated at once) before it
/// makes its view heap. Called before a shader is translated and before a
/// view heap is made.
///
/// Every host clamps. A host that caps view heaps at [`PORTABLE_VIEWS`]
/// (NVIDIA) hung on a view index past the heap; one that does not (AMD
/// RDNA3, RX 7900 XT) took a page fault and removed the device on entering
/// the world: a compute program read view slot 16,777,088 (0xffff80) of a
/// heap of 1,507,328, past its end. Unclamped, that index is undefined on
/// any host.
pub(crate) fn probe_view_limit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(host) = host() else { return };
        let max_views = max_shader_visible_views(&host.device);
        let fits = |count: u32| {
            if max_views.is_some_and(|max| count > max) {
                return false;
            }
            // SAFETY: plain heap creation within the reported limit; released at once.
            let made: windows::core::Result<ID3D12DescriptorHeap> = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            };
            made.is_ok()
        };
        let twins = raw_twins() && fits(2 * RAW_TWINS);
        if twins {
            victory_shader::emit::set_raw_views(RAW_TWINS);
        }
        // (The twins lie past the null slot.)
        let views = if twins {
            RAW_TWINS
        } else if fits(UNCAPPED_VIEWS) {
            UNCAPPED_VIEWS
        } else {
            PORTABLE_VIEWS
        };
        if views == PORTABLE_VIEWS && !twins && std::env::var_os("VICTORY_VIEW_REMAP").is_some_and(|v| v == "1") {
            tracing::info!(views, "host view indices are placed through a table");
            victory_shader::emit::set_view_remap(true);
            victory_shader::emit::set_view_heap_limit(victory_shader::emit::SLOT_STRIDES_COUNT - 1);
            return;
        }
        tracing::info!(
            views,
            raw_twins = twins,
            "host view heaps hold {views} views; view indices are clamped to the null slot at the end from the first shader on"
        );
        victory_shader::emit::set_view_heap_limit(views - 1);
    });
}

pub(crate) fn dynamic_slots_override() -> Option<u32> {
    static OVERRIDE: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("VICTORY_DYNAMIC_SLOTS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    })
}

/// Pure dynamic-slot sizing for a heap of `count` title slots whose null
/// sentinel is `null` (`0`: unprobed) and optional explicit
/// `VICTORY_DYNAMIC_SLOTS` override (`requested`).
///
/// Returns `(extra, clamped_override)` where `clamped_override` is true if an
/// explicit override exceeded the safe cap within [`PORTABLE_VIEWS`].
pub(crate) fn dynamic_slots_for(count: u32, null: u32, requested: Option<u32>) -> (u32, bool) {
    if null == 0 {
        let extra = requested.map_or(DYNAMIC, |req| req.clamp(DYNAMIC, DYNAMIC << 2));
        return (extra, false);
    }
    if null < PORTABLE_VIEWS {
        // On NVIDIA (`probe_view_limit` -> `PORTABLE_VIEWS = 1_000_000`),
        // `null == PORTABLE_VIEWS - 1 == 999_999 < PORTABLE_VIEWS`. Honoring
        // explicit `VICTORY_DYNAMIC_SLOTS` within `PORTABLE_DYNAMIC_CAP`
        // avoids hard-capping dynamic slots at 262,144.
        let ceiling = PORTABLE_DYNAMIC_CAP.min(null.saturating_sub(1));
        let floor = DYNAMIC.min(ceiling);
        return match requested {
            Some(req) => (req.clamp(floor, ceiling), req > ceiling),
            None => {
                // Without an explicit override, never shrink title slots below
                // `count`, while still granting unused headroom up to `ceiling`
                // (even count so dynamic pairs stay aligned).
                let spare = (null.saturating_sub(count) & !1).min(ceiling);
                (spare.max(PORTABLE_DYNAMIC_DEFAULT.min(ceiling)).max(floor), false)
            }
        };
    }
    let most = requested.unwrap_or(DYNAMIC << 2);
    let ceiling = null.saturating_sub(1);
    let extra = null.saturating_sub(count).min(most).max(DYNAMIC).min(ceiling);
    (extra, false)
}

/// [`DYNAMIC`] for a heap of `count` title slots whose null slot is `null`
/// (0: none): up to four times as many on uncapped hosts, and up to
/// [`PORTABLE_DYNAMIC_CAP`] on [`PORTABLE_VIEWS`]-capped hosts when requested
/// via `VICTORY_DYNAMIC_SLOTS` or when `count` leaves headroom.
pub(crate) fn dynamic_slots(count: u32, null: u32, requested: Option<u32>) -> u32 {
    let (extra, clamped) = dynamic_slots_for(count, null, requested);
    if clamped {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                requested = requested.unwrap_or(0),
                capped = extra,
                null,
                "VICTORY_DYNAMIC_SLOTS capped within PORTABLE_VIEWS to preserve title descriptor slots"
            );
        });
    }
    extra
}
