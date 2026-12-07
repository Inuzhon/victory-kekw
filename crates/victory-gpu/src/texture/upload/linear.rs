use super::*;

/// The spare detile targets, all gone: every sibling spare pool trims when
/// the card's memory is under pressure, and this one did not — up to
/// `LINEAR_POOL_MOST` of idle device-local bytes stayed committed while
/// the texture queue refused uploads at the budget line. The buffers
/// re-make on demand ([`linear_buffer`]).
pub(crate) fn trim_spare_linear() {
    let mut all = SPARE_LINEAR.lock().unwrap_or_else(|e| e.into_inner());
    if all.1 == 0 {
        return;
    }
    let spare = std::mem::take(&mut all.0);
    all.1 = 0;
    drop(all);
    drop(spare); // The D3D12 objects go outside the lock.
}

/// A device-local buffer of `total` bytes shaders may write, in the common
/// state, and its pool size (0: not pooled). Its contents are whatever the
/// last texture left: the card writes every row's own bytes anew.
pub(crate) fn linear_buffer(host: &crate::host::Host, total: u64) -> Option<(ID3D12Resource, u64)> {
    let size = total.max(64 << 10).next_power_of_two();
    if size > LINEAR_ITEM_MOST {
        return host.uav_buffer(total).map(|b| (b, 0));
    }
    let spare = {
        let mut all = SPARE_LINEAR.lock().unwrap_or_else(|e| e.into_inner());
        let taken = all.0.get_mut(&size).and_then(Vec::pop);
        if taken.is_some() {
            all.1 -= size;
        }
        taken
    };
    match spare {
        Some(SpareLinear(buffer)) => Some((buffer, size)),
        None => host.uav_buffer(size).map(|b| (b, size)),
    }
}

/// Whether a linear plane the CPU writes is uploaded again only when its
/// memory changed (`VICTORY_PLANE_SAME=0`: by every list that uses it, every
/// frame, as before).
///
/// Ported from `readmet3xt-lab/foxhound` commit `4349ab56` (GPL-3.0-or-later).
/// Every single-level linear R8 texture counts as such a plane, and each list
/// that used one filled an upload buffer with all of it when submitted,
/// changed or not (`readmet3xt-lab/foxhound` opt3-prof2: `fill_plane` took
/// ~20% of submitting-thread samples and 19 ms / 25 MB per frame in a world
/// cutscene with no video).
pub(crate) fn plane_same() -> bool {
    crate::toggled!("VICTORY_PLANE_SAME")
}

/// Whether a partly mapped texture last read in frame `at` is read again in
/// `frame`: once a frame while the guards see writes to it, else every
/// [`PARTIAL_EVERY`]th frame. A texture streamed into pages mapped with
/// another's bytes was read with those, and kept them for up to 30 frames
/// after its own texels landed: blocks of noise on the shirt of a close-up.
pub(crate) fn partial_due(at: Option<u64>, frame: u64, written: bool) -> bool {
    at.is_none_or(|at| if written { frame != at } else { frame >= at + PARTIAL_EVERY })
}

/// Whether a write the guards see makes a partly mapped texture read again
/// the next frame (`VICTORY_PARTIAL_WRITTEN=1`; off by default: every 30th
/// frame only, as before).
pub(crate) fn partial_written() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PARTIAL_WRITTEN").is_some_and(|v| v == "1"))
}

/// Whether a guarded texture whose memory the hash found changed although
/// the guard saw no write is hashed at every check for a while
/// ([`HOT_FRAMES`]), not every eighth frame. A title that writes such a
/// texture through another view of its pages (the guard sees none of it)
/// every frame, a video's frames in a ring of three, showed each one up
/// to eight frames late and in turns: the boot logo video and the loading
/// animation flickered between old and new pictures (fx-flicker run 1441:
/// the presented picture cycled through three, a new one every eight
/// frames). A texture also starts hot, for the ones written that way from
/// the start (the six-star screen of the first seconds, which the hash
/// never caught changing). `VICTORY_TEXTURE_HOT=0`: every eighth frame
/// only, as before.
pub(crate) fn hot_textures() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_HOT").is_none_or(|v| v != "0"))
}

/// Where in the turn's frames a texture's turn falls. By its 64 KB block
/// alone, big textures at aligned addresses share one turn, so most of the
/// bytes are hashed on one frame and little on the others.
/// `VICTORY_TEXTURE_TURN_SPREAD=1` mixes the page number instead, so the
/// same bytes spread over all the frames.
pub(crate) fn turn_phase(start: usize) -> u64 {
    static SPREAD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *SPREAD.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_TURN_SPREAD").is_some_and(|v| v == "1")) {
        (start as u64 >> 12).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40
    } else {
        (start >> 16) as u64
    }
}

/// Levels times layers of a texture of `d` (a volume's slices are one part).
pub(crate) fn alias_parts(d: &D3D12_RESOURCE_DESC) -> u32 {
    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1
    } else {
        u32::from(d.DepthOrArraySize)
    };
    u32::from(d.MipLevels) * layers
}

/// Whether the layouts `parts` (and a buffer, `buffered`) that [`alias`] made
/// once for a view still hold for copies from a written texture of `written`
/// into the view's texture of `read`: as many parts on both sides, each
/// side's format the one its layouts name, and a buffer exactly when the two
/// formats do not copy straight across ([`direct`]).
///
/// They were kept by the view alone. The texture the view is read from is
/// the newest the host writes at its memory (`crate::resource::alias_of`):
/// one the title made there later, of the same size, may be of another
/// format of the same width, and its copy into layouts of the first one's
/// format is one the host refuses (the list then does not close,
/// E_INVALIDARG). A view's host copy that has fewer levels than when they
/// were made (kept as the host wrote it, `crate::resource::want_level`)
/// was copied into by parts it does not have, the same way.
pub(crate) fn through_fits(
    parts: &[AliasPart],
    buffered: bool,
    written: &D3D12_RESOURCE_DESC,
    read: &D3D12_RESOURCE_DESC,
) -> bool {
    let Some((w, r)) = parts.first() else { return false };
    parts.len() == alias_parts(written) as usize
        && parts.len() == alias_parts(read) as usize
        && w.Footprint.Format == written.Format
        && r.Footprint.Format == read.Format
        && buffered != direct(written.Format, read.Format)
}

/// Whether [`alias`] copies texture to texture, without the buffer, when
/// the host may copy the written format into the read one as it is
/// (`VICTORY_ALIAS_DIRECT=1`; off by default).
///
/// D3D12 copies the bits of R32_UINT and R32_SINT into R9G9B9E5_SHAREDEXP
/// and back, so those need no buffer. They are every alias copy of a
/// play run, 81 a frame for 8.4 ms of card time:
/// two copies and two buffer barriers each, where one copy does. The bits
/// land the same, so the picture should not change.
pub(crate) fn direct(
    written: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    read: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
) -> bool {
    use windows::Win32::Graphics::Dxgi::Common::*;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let on = *ON.get_or_init(|| std::env::var_os("VICTORY_ALIAS_DIRECT").is_some_and(|v| v == "1"));
    let word = |f| f == DXGI_FORMAT_R32_UINT || f == DXGI_FORMAT_R32_SINT;
    let shared = |f| f == DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
    on && (word(written) && shared(read) || shared(written) && word(read))
}
