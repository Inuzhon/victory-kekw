use super::*;

pub(crate) fn view_addresses_offset(remapped: bool) -> u64 {
    VIEW_PLACES_OFFSET * if remapped { 2 } else { 1 }
}

/// Bound dynamic raw views to their host buffer. Set VICTORY_RAW_VIEW_CLAMP=0
/// to use the requested range without querying the host width. From
/// fxceless/victory-fork pull request 1266 by lichenlang89 (dd5e8c9e), as
/// carried in CuteBooty/victory-8gb.
pub(crate) fn raw_view_clamp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RAW_VIEW_CLAMP").is_none_or(|v| v != "0"))
}

/// Whether a slot's write of no placed texture view leaves `placed` alone
/// when the slot is not in it ([`HostHeap::spanned`]; `VICTORY_SPANS_QUICK=0`:
/// off; on by default). Ported from Belobug/VIctory-Belobug-AMD a284ca7
/// (on by default there). Saved 4 of the 16 ms the submitting thread waited
/// for the records pass with six recording threads (run city4, timeline 113).
pub(crate) fn spans_quick() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_SPANS_QUICK") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SPANS_QUICK").is_none_or(|v| v != "0"))
}

/// Where the next texture placed inside `[start, end)` starts, past the
/// first bytes of the one at `start` ([`HEAD`]): what is there of the
/// texture at `start` ends there, whatever its full size. `None`: no view
/// in a slot shaders pick by index describes memory in that range.
pub(crate) fn next_start(start: u64, end: u64) -> Option<u64> {
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter_map(|spans| spans.lock().unwrap_or_else(|e| e.into_inner()).next_start(start, end))
        .min()
}

/// The lowest level that a view of the placed texture at `start` shows,
/// over the slots shaders pick by index that hold one now. The title
/// views a texture from the first level it holds. `None`: no such slot.
pub(crate) fn first_viewed(start: u64) -> Option<u32> {
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter_map(|spans| spans.lock().unwrap_or_else(|e| e.into_inner()).first_viewed(start))
        .min()
}

/// The first visible mip or the aliased writer of the placed texture at
/// `start` changed. Its slots are made again at the next texture pass.
pub(crate) fn levels_changed(start: u64) {
    RESHOWN.lock().unwrap_or_else(|e| e.into_inner()).push(start);
}

/// [`levels_changed`] once the submissions begun so far (that of the list
/// whose step calls this among them) have run.
pub(crate) fn levels_changed_after(start: u64) {
    let after = crate::host::submissions().0;
    RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner()).push((after, start));
}

/// Whether a title slot shows a texture that is new to it only once the
/// submission with its upload has finished (`VICTORY_SHOW_AFTER=1`; off).
/// Shown at once, the lists already on the card read it by index while it is
/// made: all three losses whose report had the address book (n08, n11, n15)
/// were page faults in a texture made and shown in the last tenth of a
/// second.
pub(crate) fn show_after() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHOW_AFTER").is_some_and(|v| v != "0"))
}

/// Whether a title slot that would show a texture made while submissions
/// begun before it may still run shows it only once those have finished
/// (`VICTORY_SHOW_NEW_LATER=1`; off: at once, as before). Also an A/B switch
/// in diag builds (`VICTORY_AB`).
///
/// Ported from Belobug/VIctory-Belobug-AMD 4cd2d13 and 91018a5, where it is
/// on by default: [`show_after`] leaves out slots made "at once" from a
/// draw's table, the texture pass's paths that are no upload of theirs, and
/// the heap's own look at buffer views; that fork's device losses with the
/// texture pool (steps-ab2, start-3, a user's play-1125-2107 without ray
/// tracing) were all page faults at the first byte of a texture in a block
/// made that millisecond, its slot changed "at once" while lists sent before
/// read that slot by index. `HostHeap::mirror` then holds such a slot on what
/// it showed (or the neutral texture) and flips it when every submission
/// begun before the texture was made has finished.
pub(crate) fn show_new_later() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_SHOW_NEW_LATER") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHOW_NEW_LATER").is_some_and(|v| v == "1"))
}

/// The submissions begun when the host texture `view` shows was made, if
/// one begun before that may still run (`crate::pool::begun_before`). The
/// host texture is made here if it is not yet, as [`make`] would.
pub(crate) fn begun_before(view: &View) -> Option<u64> {
    // (Resolved first: the texture made here, a moment ago, is the case.)
    let shader = match view {
        View::Placed(false, resource, _) if resource[0] != 1 => placed_texture(view)?,
        View::Shader(..) => view.clone(),
        _ => return None,
    };
    let View::Shader(resource, _) = shader else {
        return None;
    };
    let texture = crate::resource::host_resource(resource as crate::object::This)?;
    crate::pool::begun_before(texture)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn note_before(index: u32, was: u64, by: &'static str) {
    if crate::book::on() {
        let entry = (was, crate::host::now_ms(), crate::host::submissions(), by);
        BEFORE.lock().unwrap_or_else(|e| e.into_inner()).insert(index, entry);
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn slot_guest_view(key: u64) -> slot_history::GuestView {
    let view = (key != 0).then(|| view_at(key as u32, (key >> 32) as u32)).flatten();
    let mut guest = slot_history::GuestView::default();
    let words = match &view {
        Some(View::Shader(object, desc)) => {
            guest.object = *object as u64;
            desc.as_ref().map(|words| &words[..])
        }
        Some(View::Placed(false, _, words)) => {
            guest.address = u64::from(words[10]) | u64::from(words[11]) << 32;
            Some(&words[..10])
        }
        _ => None,
    };
    if let Some(words) = words {
        guest.format = crate::resource::pc_format(words[0]) as i32;
        guest.dimension = words[1] as i32;
        if guest.dimension == D3D12_SRV_DIMENSION_TEXTURE2D.0 || guest.dimension == D3D12_SRV_DIMENSION_TEXTURE2DARRAY.0 {
            // Both Texture2D SRV layouts start with most-detailed mip and level count.
            guest.mip = words[4];
            guest.levels = words[5];
        }
    }
    guest
}

/// What the host copy behind the binding a slot was just given held at that
/// moment: which copy it is and from which title level it starts, which
/// level its last submitted upload began at, whether that covers the levels
/// the view samples, and whether the submission a flip waited for had
/// finished. `None` where the new binding is not a view of memory the host
/// copied (the neutral texture, a null descriptor, a buffer).
///
/// Why: a frame that turns white is not the gray stand-in (that one is
/// 1x1 RGBA 0x80), so the question is what a slot was handed instead and
/// whether the levels it samples had been submitted at all. `holds` records
/// staging bytes and can be set before the GPU copy completes, so this
/// says what was submitted, never what had landed.
#[cfg(feature = "diagnostics")]
pub(crate) fn new_upload_facts(
    key: u64, guest: &slot_history::GuestView, after: u64, finished: u64,
) -> Option<slot_history::NewUpload> {
    let view = (key != 0).then(|| view_at(key as u32, (key >> 32) as u32)).flatten()?;
    let View::Placed(false, resource, words) = view else { return None };
    let address = u64::from(words[10]) | u64::from(words[11]) << 32;
    let copy = crate::resource::try_placed_copy(address, &resource)?;
    let held = *copy.holds.try_lock().ok()?;
    let held_from = held.map(|(first, _)| first);
    Some(slot_history::NewUpload {
        copy_serial: copy.serial,
        copy_base: copy.base,
        held_from,
        visible_covered: held_from.map(|first| slot_history::covers_visible(copy.base, first, guest.mip)),
        ready: after == 0 || after <= finished,
    })
}

/// Whether 1D, 3D and cube views get a neutral stand-in of their kind
/// too, not a null view (`VICTORY_NEUTRAL_ALL_KINDS`, on unless `=0`: as
/// before, only 2D views and arrays). A null view reads as zeros, so a
/// cube or volume a material samples while its texture is not there yet
/// (waiting, unmade, let go) reads black where a 2D one already reads
/// gray. Defensive: which in-game black blotches (if any) this accounts
/// for is not yet attributed; [`NEUTRAL_KINDS`] counts the slots it covers.
pub(crate) fn neutral_all_kinds() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NEUTRAL_ALL_KINDS").is_none_or(|v| v != "0"))
}

/// The gray (0x80 in every channel) stand-in texture of `kind`, made once.
pub(crate) fn neutral_of(kind: Neutral) -> Option<&'static ID3D12Resource> {
    NEUTRAL_TEXTURES[kind as usize].get_or_init(|| make_neutral(kind)).as_ref()
}

/// Makes the gray stand-in of `kind` ([`neutral_of`]): one level of
/// R8G8B8A8 0x80, every face of a cube filled.
pub(crate) fn make_neutral(kind: Neutral) -> Option<ID3D12Resource> {
    let (dimension, depth_or_array) = match kind {
        Neutral::Flat => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1u16),
        Neutral::Line => (D3D12_RESOURCE_DIMENSION_TEXTURE1D, 1),
        Neutral::Volume => (D3D12_RESOURCE_DIMENSION_TEXTURE3D, 1),
        Neutral::Cube => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 6),
    };
    let host = host()?;
    let device = &host.device;
    let (from, data) = host.upload_buffer(256)?;
    // SAFETY: the buffer's mapping; plain creation and recording,
    // waited for before what it names goes.
    unsafe {
        std::ptr::write_bytes(data, 0x80, 256);
        let mut made: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: dimension,
                    Width: 1,
                    Height: 1,
                    DepthOrArraySize: depth_or_array,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut made,
            )
            .ok()?;
        let made = made?;
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() })
            .ok()?;
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).ok()?;
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None).ok()?;
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Width: 1,
                Height: 1,
                Depth: 1,
                RowPitch: 256,
            },
        };
        let source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&from),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        // Every face of a cube from the same gray texel (3D: one slice).
        let subresources = if dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(depth_or_array) };
        for sub in 0..subresources {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&made),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &source, None);
        }
        list.Close().ok()?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        crate::host::before_send(&queue);
        queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&list).ok()?)]);
        queue.Signal(&fence, 1).ok()?;
        // (Without an event: this waits.)
        fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).ok()?;
        if kind != Neutral::Flat {
            tracing::info!("textures: gray stand-in made for {kind:?} views (VICTORY_NEUTRAL_ALL_KINDS=0: a null view)");
        }
        Some(made)
    }
}

/// Makes the descriptor of a neutral stand-in ([`neutral_of`]) for a slot
/// of `view` at `at`, if the view is a 2D texture's or an array's (with
/// [`neutral_all_kinds`] also a 1D, 3D or cube texture's, of a stand-in of
/// that kind); else a null one of its kind.
pub(crate) fn neutral_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    const TEXTURE1D: u32 = 2;
    const TEXTURE1D_ARRAY: u32 = 3;
    const TEXTURE2D: u32 = 4;
    const TEXTURE2D_ARRAY: u32 = 5;
    const TEXTURE3D: u32 = 8;
    const TEXTURECUBE: u32 = 9;
    const TEXTURECUBE_ARRAY: u32 = 10;
    let dimension = match view {
        View::Shader(_, Some(desc)) => desc[1],
        View::Placed(false, resource, desc) if resource[0] != 1 => desc[1],
        _ => 0,
    };
    let all = neutral_all_kinds();
    let srv = |dimension, anonymous| D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: dimension,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: anonymous,
    };
    let (kind, desc) = match dimension {
        TEXTURE2D => (
            Neutral::Flat,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE2D,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
            ),
        ),
        TEXTURE2D_ARRAY => (
            Neutral::Flat,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV { MipLevels: 1, ArraySize: 1, ..Default::default() },
                },
            ),
        ),
        TEXTURE1D if all => (
            Neutral::Line,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE1D,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture1D: D3D12_TEX1D_SRV { MipLevels: 1, ..Default::default() } },
            ),
        ),
        TEXTURE1D_ARRAY if all => (
            Neutral::Line,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture1DArray: D3D12_TEX1D_ARRAY_SRV { MipLevels: 1, ArraySize: 1, ..Default::default() },
                },
            ),
        ),
        TEXTURE3D if all => (
            Neutral::Volume,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE3D,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture3D: D3D12_TEX3D_SRV { MipLevels: 1, ..Default::default() } },
            ),
        ),
        TEXTURECUBE if all => (
            Neutral::Cube,
            srv(
                D3D12_SRV_DIMENSION_TEXTURECUBE,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 { TextureCube: D3D12_TEXCUBE_SRV { MipLevels: 1, ..Default::default() } },
            ),
        ),
        TEXTURECUBE_ARRAY if all => (
            Neutral::Cube,
            srv(
                D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    TextureCubeArray: D3D12_TEXCUBE_ARRAY_SRV { MipLevels: 1, NumCubes: 1, ..Default::default() },
                },
            ),
        ),
        _ => {
            null_for(view, at);
            return None;
        }
    };
    let (Some(texture), Some(host)) = (neutral_of(kind), host()) else {
        null_for(view, at);
        return None;
    };
    // SAFETY: a slot of our heap, a live texture of the view's kind.
    unsafe { host.device.CreateShaderResourceView(texture, Some(&desc), at) };
    NEUTRAL_KINDS[kind as usize].fetch_add(1, Ordering::Relaxed);
    Some(texture.clone())
}

pub(crate) fn take_pending_list_flip(id: u64) -> Option<Flip> {
    if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return None;
    }
    let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
    let pos = pending.iter().position(|p| p.id == id)?;
    let entry = pending.swap_remove(pos);
    PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    Some(entry.flip)
}

pub(crate) fn remove_pending_list_flip(id: u64) {
    let _ = take_pending_list_flip(id);
}

/// Makes the slots whose new texture's upload has run
/// ([`HostHeap::texture_slots_flip`]); on any thread. Not if the heap is at
/// something else: the next texture pass does.
pub(crate) fn flip_now() {
    let _ = super::super::super::with_view_heap(HostHeap::texture_slots_flip);
}

/// The key of the record at `handle`, a view's descriptor slot; 0: none.
pub(crate) fn record_key(handle: u64) -> u64 {
    // SAFETY: the handle is a descriptor slot in title memory.
    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    if tag == VIEW_TAG { u64::from(generation) << 32 | u64::from(i) } else { 0 }
}

/// The last upload of the placed texture at `start` left a held level
/// without tiles. A texture picked by index is uploaded once and then
/// only when its memory is found changed, and its staging buffer goes
/// with the upload: without this the level stayed empty (the texture
/// blurred, or black if no level had tiles) for as long as the title left
/// its memory alone, where a texture refused for want of room is tried
/// again.
pub(crate) fn levels_waiting(start: u64) {
    WAITING.lock().unwrap_or_else(|e| e.into_inner()).insert(start, crate::host::moment());
}

/// The placed texture at `start` was filled with less than was mapped.
pub(crate) fn read_short(start: u64) {
    let mut short = SHORT.lock().unwrap_or_else(|e| e.into_inner());
    let times = short.1.entry(start).or_insert(0);
    *times += 1;
    if *times <= SHORT_IN_A_ROW {
        short.0.insert(start);
    }
}

/// The placed texture at `start` was filled with all that was mapped.
pub(crate) fn read_all(start: u64) {
    let mut short = SHORT.lock().unwrap_or_else(|e| e.into_inner());
    if !short.1.is_empty() {
        short.1.remove(&start);
    }
}

/// Whether one of two spans starts inside the other's head: its first
/// [`HEAD`] bytes, or all of it where it is shorter than that. The title
/// packs its smallest textures back to back (colour tables of 256 bytes,
/// sixteen to a 4 KiB block): they start well within [`HEAD`] of one
/// another and share no byte.
pub(crate) fn heads_meet(a: u64, a_end: u64, b: u64, b_end: u64) -> bool {
    let (low, low_end, high) = if a <= b { (a, a_end, b) } else { (b, b_end, a) };
    high < low.saturating_add(HEAD.min(low_end.saturating_sub(low)))
}

/// The bytes of a write the guards do not see are in title memory `[at,
/// at + len)`: the placed textures there changed with no descriptor
/// written and nothing mapped. Kept for the next texture pass
/// ([`HostHeap::texture_slots_page_written`]), as [`remapped`] keeps its
/// ranges; locks one mutex and calls nothing.
pub(crate) fn page_written(at: usize, len: usize) {
    // The hooked view heap's slots there changed with no hooked write.
    crate::heap_hooks::changed(at, len);
    use std::sync::atomic::Ordering::Relaxed;
    /// Ranges kept until a pass takes them.
    const MOST: usize = 1 << 15;
    let (start, end) = (at as u64, at.saturating_add(len) as u64);
    if end <= SPANNED[0].load(Relaxed) || start >= SPANNED[1].load(Relaxed) {
        return;
    }
    let mut ranges = PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    PAGE_WRITES[0].fetch_add(1, Relaxed);
    if let Some(last) = ranges.last_mut()
        && last.1 == start
    {
        last.1 = end;
        return;
    }
    if ranges.len() >= MOST {
        PAGE_WRITES[1].fetch_add(ranges.len() as u64, Relaxed);
        ranges.clear();
    }
    ranges.push((start, end));
}

/// Whether a slot given up as streamed out shows the neutral texture and goes
/// first in the queue when its memory comes back (`VICTORY_GONE_NEUTRAL=0`: a
/// null view, and its place among the others, as before). A null view reads
/// black: shirts, walls and faces the title streamed out for a moment stayed
/// black until the pass got to their slots again (runs f-a3 and f-b1, 539 and
/// 952 such slots).
pub(crate) fn gone_neutral_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GONE_NEUTRAL").is_none_or(|v| v != "0"))
}

/// When a view the title writes makes older views of other memory stale
/// ([`Rule`]): where it starts in the block of their smallest levels, by
/// default; `VICTORY_STALE_TEXTURES=0`: never, as before;
/// `VICTORY_STALE_TEXTURES=overlap`: wherever their spans overlap, the rule
/// until run 188.
pub(crate) fn stale_rule() -> Rule {
    static RULE: std::sync::OnceLock<Rule> = std::sync::OnceLock::new();
    *RULE.get_or_init(|| match std::env::var("VICTORY_STALE_TEXTURES").as_deref() {
        Ok("0") => Rule::Never,
        Ok("overlap") => Rule::Overlap,
        _ => Rule::Start,
    })
}

/// The runtime mapped or unmapped title memory `[at, at + len)`, or is
/// about to write it through the kernel (`crate::watch`): the placed
/// textures there may have arrived, gone, or changed with no descriptor
/// written. The range is kept for the next texture pass
/// ([`HostHeap::texture_slots_remapped`]). Called with the runtime's own
/// locks held: this locks one mutex of its own and calls nothing.
pub(crate) fn remapped(at: usize, len: usize) {
    // While this thread changes many mappings at once ([`remapped_gathered`])
    // the range waits for the queue until the end of them; the heap's slots
    // are noted now, as always.
    let kept = GATHERED.with_borrow_mut(|kept| match kept {
        Some(kept) => {
            kept.push((at, len));
            true
        }
        None => false,
    });
    if kept {
        crate::heap_hooks::changed(at, len);
        return;
    }
    remapped_ranges([(at, len)]);
}

/// Runs `f`, which changes many mappings of title memory on this thread
/// (`VICTORY_MAP_ONCE=1`, the GPU's page-mapping copies): the ranges it
/// tells [`remapped`] of go into the queue at its end, in order, under one
/// taking of the queue's lock rather than one a range. The lock is the one
/// DirectStorage's workers take for every request they write
/// (`crate::watch::writing`). Nothing reads the queue for what `f` changes
/// before the title has its call back: the texture pass that takes them
/// runs at a later submission, or takes them at its next. Inside another
/// such call: as that one.
pub(crate) fn remapped_gathered<R>(f: impl FnOnce() -> R) -> R {
    /// At the end (or a panic): what was kept, into the queue.
    struct Flush;
    impl Drop for Flush {
        fn drop(&mut self) {
            if let Some(kept) = GATHERED.with_borrow_mut(Option::take) {
                record_ranges(kept);
            }
        }
    }
    if GATHERED.with_borrow(Option::is_some) {
        return f();
    }
    GATHERED.with_borrow_mut(|kept| *kept = Some(Vec::new()));
    let _flush = Flush;
    f()
}

/// Notes ranges in order while holding the texture invalidation queue once.
pub(crate) fn remapped_ranges(spans: impl IntoIterator<Item = (usize, usize)>) {
    let spans = spans.into_iter().inspect(|&(at, len)| {
        // The hooked view heap's slots there changed with no hooked write, and
        // what shows them may have (lock-free: `heap_hooks::changed`).
        crate::heap_hooks::changed(at, len);
    });
    record_ranges(spans);
}

/// [`remapped_ranges`] but for the heap's slots, which the caller noted.
pub(crate) fn record_ranges(spans: impl IntoIterator<Item = (usize, usize)>) {
    use std::sync::atomic::Ordering::Relaxed;
    // The queue's lock is taken once, for the first range that touches made
    // memory; each range is recorded as `remapped` did.
    let mut ranges = None;
    for (at, len) in spans {
        let (start, end) = (at as u64, at.saturating_add(len) as u64);
        if end <= SPANNED[0].load(Relaxed) || start >= SPANNED[1].load(Relaxed) {
            continue;
        }
        let ranges = ranges.get_or_insert_with(|| REMAPPED.lock().unwrap_or_else(|e| e.into_inner()));
        STALE[1].fetch_add(1, Relaxed);
        if ranges.record(start, end, REMAP_LIMIT) {
            STALE[2].fetch_add(1, Relaxed);
        }
    }
}

/// Ranges of memory, those that touch made one (DexNom/VIctory 921d8d3b:
/// several threads map and write, some 5,000 ranges a frame, the same
/// textures' over and over, and each was looked up).
pub(crate) fn join(ranges: &mut Vec<(u64, u64)>) {
    ranges.sort_unstable();
    ranges.dedup_by(|next, last| {
        if next.0 > last.1 {
            return false;
        }
        last.1 = last.1.max(next.1);
        true
    });
}

/// Whether a slot's table stamp ([`HostHeap::tabled`]: the frame a draw's
/// table last showed it, plus one, in 31 bits; 0 never) is later than frame
/// `cutoff`, seen from frame `frame`. A stamp without [`TABLED_READ`] counts
/// too (a table showed the slot; whether the shader read it then is not
/// known): the answer errs toward "used". For slot eviction
/// (`crate::resource::slot_evict`; memory stack by skornuta,
/// skornuta/victory-memory-stack 57fb136, GPL-3.0).
pub(crate) fn seen_since(stamp: u32, cutoff: u64, frame: u64) -> bool {
    let stamp = stamp & !TABLED_READ;
    if stamp == 0 {
        return false;
    }
    let mask = !TABLED_READ;
    let now = (frame as u32).wrapping_add(1) & mask;
    let cut = (cutoff as u32).wrapping_add(1) & mask;
    // Ages back from now, in the stamps' 31 bits.
    let age = now.wrapping_sub(stamp) & mask;
    let limit = now.wrapping_sub(cut) & mask;
    age < limit
}

/// Whether slots draws read through tables leave the queue of textures
/// picked by index; `VICTORY_TABLED_TEXTURES=1` keeps them in it as
/// before.
pub(crate) fn tabled_out() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TABLED_TEXTURES").is_none_or(|v| v != "1"))
}

/// Whether a table read of a slot the queue holds leaves it out also when
/// the slot was read through a table before in the same frame
/// (`VICTORY_TABLED_REREAD=1`; off: once a frame, as before).
///
/// A slot leaves the queue at its first table read of a frame only. The
/// title rewrites tables' slots while it records (a table per draw), so a
/// slot written after that read waits in the queue `TABLED_GRACE` frames
/// for a draw, and the draws that read it in the same frame do not take it
/// out: the pass takes it 8 frames later and finds it uploaded by those
/// draws, or nothing to do (17,000-58,000 slots in 5 s of a cutscene,
/// coolfox-20261126-223059; analysis 6.6). On, such a read takes it out
/// (asked by the queue's marks: needs `VICTORY_QUEUE_MARKS` on), and the
/// draw's gate for records it told of already (`Listed::tabled`) lets a
/// slot the queue holds through. Off by default: what a shader that picks
/// such a slot by index sees then comes from the draw's making of it, not
/// the pass's 8 frames later (a candidate of the flicker at scene loads,
/// analysis 6.12).
pub(crate) fn tabled_reread() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TABLED_REREAD").is_some_and(|v| v == "1"))
}

/// Whether any descriptor heap currently holds texture slots back for lack of card room.
pub(crate) fn any_held_textures() -> bool {
    HELD_HEAPS.load(std::sync::atomic::Ordering::Acquire) > 0
}

pub(crate) fn toggle_held_counter(
    flag: &std::sync::atomic::AtomicBool,
    counter: &std::sync::atomic::AtomicUsize,
    held: bool,
) {
    let prev = flag.swap(held, std::sync::atomic::Ordering::AcqRel);
    if prev != held {
        if held {
            counter.fetch_add(1, std::sync::atomic::Ordering::Release);
        } else {
            counter.fetch_sub(1, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Whether the queue's marks ([`QueueMarks`]) spare its lock
/// (`VICTORY_QUEUE_MARKS=0`: not).
pub(crate) fn queue_marks() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUEUE_MARKS").is_none_or(|v| v != "0"))
}

/// The queue's lock was not taken at place `site` (`super::super::super::queue_site`), as
/// nothing would have changed: counted in `super::super::super::QUEUE_LOCK`, by the
/// thread in batches (these happen hundreds of thousands of times in five
/// seconds, on many threads at once).
pub(crate) fn not_taken(site: usize) {
    use super::super::super::queue_site::COUNT;
    const BATCH: u32 = 64;
    thread_local! {
        static NOT_TAKEN: std::cell::Cell<[u32; COUNT]> = const { std::cell::Cell::new([0; COUNT]) };
    }
    NOT_TAKEN.with(|n| {
        let mut counts = n.get();
        counts[site] += 1;
        if counts[site] >= BATCH {
            super::super::super::QUEUE_LOCK[3][site].fetch_add(u64::from(counts[site]), std::sync::atomic::Ordering::Relaxed);
            counts[site] = 0;
        }
        n.set(counts);
    });
}

/// Whether a slot's record of a texture object the host renders to or writes
/// (a target, depth or unordered access texture: not `resource::title_fills`)
/// is queued for the pass over textures picked by index, as any texture
/// (`VICTORY_QUEUE_HOST_TEXTURES=0`: it is not; the slot leaves the queue as
/// a buffer view's would).
///
/// The pass takes such a slot and finds nothing to bring up to date: it
/// neither makes nor uploads anything for it, and takes it out
/// (`draw.rs` `heap_textures`, the first of its "nothing to bring up to
/// date"). The title writes such views into its tables' slots every frame,
/// so they are queued again and again, take the queue's lock, and stand
/// among the slots due (58,978 of 90,699 slots the pass took in 5 s of a
/// cutscene found nothing to do, coolfox-20261126-233017 18:02:23; the line
/// of 18ff932 says how many of those were such views). Off by default: the
/// slots due are fewer, so a pass reaches others sooner, the catch-up budget
/// (`VICTORY_TEXTURE_CATCHUP`, by the count due) starts less often, and a
/// bake's pass is asked less often (the queue's write count).
pub(crate) fn queue_host_textures() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUEUE_HOST_TEXTURES").is_none_or(|v| v != "0"))
}

pub(crate) fn host_texture_left_out() {
    const BATCH: u32 = 64;
    thread_local! {
        static N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    N.with(|n| {
        let now = n.get() + 1;
        if now >= BATCH {
            HOST_TEXTURES_LEFT_OUT.fetch_add(u64::from(now), std::sync::atomic::Ordering::Relaxed);
            n.set(0);
        } else {
            n.set(now);
        }
    });
}
