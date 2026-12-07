use super::*;

/// With a capture folder, for the frames [`listed`]: `what` is added to
/// the frame's `frame-<n>-ops.txt`, one line per draw, dispatch, copy or
/// drop in the order recorded (the title records on several threads, so
/// lines of different lists interleave; each names its list). The file
/// says which pass writes which target, to find the pass whose output
/// stays empty.
#[cfg(feature = "diagnostics")]
pub(crate) fn op(list: usize, what: impl FnOnce() -> String) {
    let frame = crate::queue::presented() + 1;
    if !listed(frame) {
        // Before the world: the last lines are kept, and written out when
        // it starts (`before-world-ops.txt`): what the title drew just
        // before (the title shows a title card there, whose text
        // did not show).
        if world_on() && WORLD.load(std::sync::atomic::Ordering::Relaxed) == u64::MAX {
            // At most 300 lines of a frame: the world's first frame alone
            // (thousands of operations, recorded before it is known to be
            // the world's) pushed everything before it out.
            static IN_FRAME: std::sync::Mutex<(u64, u32)> = std::sync::Mutex::new((0, 0));
            {
                let mut in_frame = IN_FRAME.lock().unwrap_or_else(|e| e.into_inner());
                if in_frame.0 != frame {
                    *in_frame = (frame, 0);
                }
                in_frame.1 += 1;
                if in_frame.1 > 300 {
                    return;
                }
            }
            let what = what();
            let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
            if ring.len() >= RING_LINES {
                ring.pop_front();
            }
            ring.push_back(format!("frame {frame} list {list:#x} {what}"));
        }
        return;
    }
    let Some(folder) = folder() else {
        return;
    };
    static LOGS: OnceLock<Mutex<OperationLogs>> = OnceLock::new();
    let what = what();
    let mut logs = LOGS.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
    let _ = logs.append(folder, frame, list, &what);
}

/// The last lines of [`op`] before the world.
#[cfg(feature = "diagnostics")]
pub(crate) static RING: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
#[cfg(feature = "diagnostics")]
pub(crate) const RING_LINES: usize = 6000;

/// Whether `VICTORY_CAPTURE_WORLD` is set.
pub(crate) fn world_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CAPTURE_WORLD").is_some())
}

/// The first frame that ran 500 draws or more (`VICTORY_CAPTURE_WORLD`).
pub(crate) static WORLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
/// When that frame was presented.
pub(crate) static WORLD_AT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// `VICTORY_CAPTURE_WORLD_SECONDS=<from>,<to>[,<every>]` (with
/// `VICTORY_CAPTURE_WORLD`): also every `every`th frame (1) presented from
/// `from` to `to` seconds after the first frame of 500 draws or more. A
/// cutscene's shot comes at the same time in every run, not at the same
/// frame (the frame count follows the frame rate): the phone in the
/// prologue's cafe, 332 to 334 s after it in runs f-pb and f-m2, at frames
/// 27845 and 25174.
pub(crate) fn by_time(n: u64) -> bool {
    static SPEC: std::sync::OnceLock<Option<(f64, f64, u64)>> = std::sync::OnceLock::new();
    let spec = *SPEC.get_or_init(|| parse_seconds(&std::env::var("VICTORY_CAPTURE_WORLD_SECONDS").ok()?));
    let (Some(spec), Some(at)) = (spec, WORLD_AT.get()) else {
        return false;
    };
    in_window(at.elapsed().as_secs_f64(), n, spec)
}

pub(crate) fn parse_seconds(v: &str) -> Option<(f64, f64, u64)> {
    let mut it = v.split(',');
    let from = it.next()?.trim().parse().ok()?;
    let to = it.next()?.trim().parse().ok()?;
    let every = it.next().and_then(|e| e.trim().parse().ok()).unwrap_or(1u64).max(1);
    Some((from, to, every))
}

pub(crate) fn in_window(seconds: f64, n: u64, (from, to, every): (f64, f64, u64)) -> bool {
    (from..=to).contains(&seconds) && n.is_multiple_of(every)
}

/// At the present of `frame`: the draws run on the host so far.
pub(crate) fn frame_drew(frame: u64, drawn: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    poll_f9(frame);
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let before = LAST.swap(drawn, Relaxed);
    if world_on()
        && drawn.saturating_sub(before) >= 500
        && WORLD.compare_exchange(u64::MAX, frame, Relaxed, Relaxed).is_ok()
    {
        let _ = WORLD_AT.set(std::time::Instant::now());
        tracing::info!(frame, "the first frame of 500 draws or more: frames {} and {} are captured", frame + 2, frame + 6);
        #[cfg(feature = "diagnostics")]
        if let Some(folder) = folder() {
            let lines: Vec<String> = std::mem::take(&mut *RING.lock().unwrap_or_else(|e| e.into_inner())).into();
            let _ = std::fs::write(folder.join("before-world-ops.txt"), lines.join("
"));
        }
    }
}

/// Whether frame `n` is saved.
pub(crate) fn wanted(n: u64) -> bool {
    let Some(folder) = folder() else {
        return false;
    };
    // Before the world, with `VICTORY_CAPTURE_WORLD`: every 16th frame too
    // (small pictures of menus, loading screens and title cards).
    let before_world = world_on() && n.is_multiple_of(16) && WORLD.load(std::sync::atomic::Ordering::Relaxed) == u64::MAX;
    // In the world: every 8th frame's picture, a timeline of the opening
    // cutscene (its shots do not fall on the same frame numbers from run to
    // run, so single frames cannot be compared between runs).
    let first = WORLD.load(std::sync::atomic::Ordering::Relaxed);
    let in_world = world_on() && first != u64::MAX && n > first && (n - first).is_multiple_of(8);
    // Every present of a slot-history window, so that the frame an event
    // belongs to can be compared with the two around it.
    let in_journal = dlss::slots::frames() && dlss::slots::covers(n);
    n.is_power_of_two() || listed(n) || before_world || in_world || asked(folder, n) || in_journal
}

/// A file named `now` in the capture folder asks for the next frame (and
/// is removed), so a tool (`scripts\bench.ps1`) can look at the screen of a
/// title running in the background whenever it wants. The frame asked for
/// stays wanted for every check of it.
pub(crate) fn asked(folder: &std::path::Path, n: u64) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static ASKED: AtomicU64 = AtomicU64::new(u64::MAX);
    if ASKED.load(Relaxed) == n {
        return true;
    }
    let now = folder.join("now");
    if now.exists() && std::fs::remove_file(&now).is_ok() {
        ASKED.store(n, Relaxed);
        return true;
    }
    false
}

/// Saves 8-bit RGBA or BGRA rows (`pitch` bytes apart) as frame `n`.
pub(crate) fn save(n: u64, width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) {
    save_as(&format!("frame-{n}"), width, height, pitch, bgra, rows);
}

/// Saves 8-bit RGBA or BGRA rows as `<name>.png`, at half size.
pub(crate) fn save_as(name: &str, width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) {
    let Some(folder) = folder() else { return };
    let (w, h) = ((width / 2).max(1), (height / 2).max(1));
    // Filter byte 0 per row, then RGB of every other pixel of every other row.
    let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        let row = &rows[(2 * y).min(height as usize - 1) * pitch..];
        for x in 0..w as usize {
            let p = &row[(2 * x).min(width as usize - 1) * 4..][..3];
            if bgra {
                raw.extend([p[2], p[1], p[0]]);
            } else {
                raw.extend_from_slice(p);
            }
        }
    }
    let png = encode(w, h, &raw);
    let path = folder.join(format!("{name}.png"));
    match std::fs::write(&path, png) {
        Ok(()) => tracing::info!(path = %path.display(), "frame saved"),
        Err(e) => tracing::warn!(error = %e, path = %path.display(), "frame not saved"),
    }
}

/// A PNG of `width * height` pixels of 8-bit RGB.
pub(crate) fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let row = width as usize * 3;
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for line in rgb.chunks_exact(row.max(1)) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    encode(width, height, &raw)
}

/// A PNG of rows of RGB, each behind its filter byte ([`crate::screenshot`]
/// writes them).
pub(crate) fn encode(w: u32, h: u32, raw: &[u8]) -> Vec<u8> {
    crate::screenshot::encode_png(w, h, raw)
}

/// Records a copy of `texture` (in the copy-source state) into a
/// readback buffer.
pub(crate) fn read_back(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    read_back_of(device, list, texture, 0)
}

/// As [`read_back`], of subresource `sub` (the stencil plane of a
/// one-level, one-slice depth-stencil texture is subresource 1).
pub(crate) fn read_back_of(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    sub: u32,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    crate::screenshot::read_back(device, list, texture, sub)
}

pub(crate) fn rgba8_readback_pitch(width: u32) -> u32 {
    (4 * width).next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT)
}

/// Copies a checked box in a single-sample RGBA8 subresource in COPY_SOURCE.
pub(crate) fn read_back_rgba8_region(
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    [left, top, right, bottom]: [u32; 4],
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    let (width, height) = (right - left, bottom - top);
    let pitch = rgba8_readback_pitch(width);
    let host = crate::host::host_made()?;
    let buffer = host.read_back_buffer(u64::from(pitch) * u64::from(height))?;
    let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Width: width,
            Height: height,
            Depth: 1,
            RowPitch: pitch,
        },
    };
    let area = D3D12_BOX { left, top, front: 0, right, bottom, back: 1 };
    // SAFETY: the caller checked that the source box is in the single-sample
    // RGBA8 surface. Formats in this family are copied as bytes. Destination
    // offset zero and the aligned pitch fit the live COPY_DEST buffer.
    unsafe {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, Some(&area));
    }
    Some((buffer, footprint))
}

/// Saves a frame read back by [`read_back`] (8-bit color only).
pub(crate) fn save_read_back(
    frame: u64,
    buffer: &ID3D12Resource,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) {
    let f = footprint.Footprint;
    let bgra = match f.Format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => false,
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => true,
        other => {
            tracing::warn!(format = other.0, "frame not saved: not 8-bit color");
            return;
        }
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished (every submission is waited for); the
    // mapping spans the footprint's rows.
    unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let len = f.RowPitch as usize * f.Height as usize;
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), len);
        save(frame, f.Width, f.Height, f.RowPitch as usize, bgra, rows);
        buffer.Unmap(0, None);
    }
}

/// Saved frames go ahead with their present (`VICTORY_CAPTURE_AHEAD=1`, off
/// until it wins an A/B; unset: the present thread sends a list of its own,
/// waits for the card and writes the PNG, a drain every saved frame). A
/// thread of ours writes the picture once the present's submission finished.
pub(crate) fn ahead() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CAPTURE_AHEAD").is_some_and(|v| v == "1"))
}

/// Saves frame `frame`, read back into `buffer`, once submission `flown` has
/// finished (0: it has).
pub(crate) fn save_after(frame: u64, buffer: ID3D12Resource, footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT, flown: u64) {
    type Job = (u64, ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u64);
    static THREAD: std::sync::OnceLock<Option<std::sync::mpsc::Sender<Job>>> = std::sync::OnceLock::new();
    let to = THREAD.get_or_init(|| {
        let (to, from) = std::sync::mpsc::channel::<Job>();
        let saver = move || {
            while let Ok((frame, buffer, footprint, flown)) = from.recv() {
                while crate::host::submissions().1 < flown {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                save_read_back(frame, &buffer, &footprint);
            }
        };
        std::thread::Builder::new().name("frame saver".into()).spawn(saver).ok().map(|_| to)
    });
    match to {
        Some(to) => {
            let _ = to.send((frame, buffer, footprint, flown));
        }
        None => {
            while crate::host::submissions().1 < flown {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            save_read_back(frame, &buffer, &footprint);
        }
    }
}

/// With `VICTORY_DUMP_TARGETS` set: title textures the frames listed in
/// `VICTORY_CAPTURE_FRAMES` render to or write, in first-use order, saved
/// at that frame's present as `frame-<n>-<i>-<resource>-<w>x<h>-f<format>.png`
/// (what each holds at the end of the frame; formats normalized to show
/// structure: floats scaled by their largest value, depth by its range).
/// The host copies are held: the title may release a target before the
/// frame is presented.
pub(crate) static TARGETS: std::sync::Mutex<Vec<(usize, std::sync::Arc<crate::resource::HostTexture>)>> =
    std::sync::Mutex::new(Vec::new());

pub(crate) fn dump_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| folder().is_some() && crate::switch::on("VICTORY_DUMP_TARGETS"))
}

/// Notes a title texture the frame being built renders to or writes.
pub(crate) fn note_target(resource: crate::object::This) {
    if resource.is_null() || !dump_on() || !listed(crate::queue::presented() + 1) {
        return;
    }
    let mut targets = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    if !targets.iter().any(|&(r, _)| r == resource as usize)
        && let Some(copy) = crate::resource::host_copy(resource)
    {
        targets.push((resource as usize, copy));
    }
}

/// At the present of frame `frame`: saves the noted targets.
pub(crate) fn dump_targets(frame: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let targets = std::mem::take(&mut *TARGETS.lock().unwrap_or_else(|e| e.into_inner()));
    let Some(host) = crate::host::host() else { return };
    for (i, (resource, copy)) in targets.iter().enumerate() {
        let texture = &copy.texture;
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        if d.SampleDesc.Count > 1 || d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D {
            continue;
        }
        // Every submission has run; the dump's list moves it there and back.
        let state = copy.state.load(Relaxed);
        dump_one(host, texture, state, frame, i, *resource as crate::object::This, &d);
    }
}
