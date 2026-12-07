use super::*;

/// Whether accesses outside a program's own shared memory are done as the console does them
/// (reads give 0, writes are dropped; `VICTORY_LDS_BOUNDS=0`: taken as inside, as before).
pub(crate) fn lds_bounds() -> bool {
    !std::env::var("VICTORY_LDS_BOUNDS").is_ok_and(|v| v.trim() == "0")
        && !lds_bounds_exempt()
}

/// Mesh programs take every LDS dword as inside with `VICTORY_LDS_MESH_FREE=1`. The console gives
/// the group more than its header's size (the vertex and primitive rings come after it), so the
/// outputs they pass through there read 0 under the bounds and peds stand in their bind pose.
pub(crate) fn lds_mesh_free() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LDS_MESH_FREE").is_some_and(|v| v == "1"))
}

/// How many LDS accesses of the program being translated on this thread ([`with_program`]) were
/// held to the size its header gives, so far.
pub fn lds_clamped() -> u32 {
    CLAMPED.get()
}

/// Whether the program counted by [`lds_clamped`] is a mesh program.
pub fn lds_clamped_mesh() -> bool {
    CLAMPED_MESH.get()
}

/// Runs `f` (a translation) with `hash` (16 hex digits of the container's BLAKE3) as the program
/// being translated, for the settings that name programs ([`lds_bounds_exempt`]). What was on the
/// thread before (the outer program of a nested call, or none) is put back when `f` returns or
/// unwinds, so a panicking translation leaves no stale hash on a reused worker thread.
pub fn with_program<T>(hash: &str, f: impl FnOnce() -> T) -> T {
    /// The thread's program and its counts from before [`with_program`], put back on drop.
    struct Restore {
        program: String,
        clamped: u32,
        mesh: bool,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            PROGRAM.with_borrow_mut(|p| p.clone_from(&self.program));
            CLAMPED.set(self.clamped);
            CLAMPED_MESH.set(self.mesh);
        }
    }
    // (Cloning the outer program allocates only when there is one: a nested call.)
    let _restore = Restore {
        program: PROGRAM.with_borrow_mut(|p| {
            let outer = p.clone();
            hash.clone_into(p);
            outer
        }),
        clamped: CLAMPED.replace(0),
        mesh: CLAMPED_MESH.replace(false),
    };
    f()
}

/// The program [`with_program`] set on this thread (empty outside it).
#[cfg(test)]
pub(crate) fn current_program() -> String {
    PROGRAM.with_borrow(String::clone)
}

/// Whether the program being translated ([`with_program`]) is one of
/// `VICTORY_WAVE_WIDE_FALLBACK_SKIP=<hash prefix>,...` (or `+`): no wave-wide last resort for it.
/// Unset: [`WIDE_SKIP_DEFAULT`]; empty: none.
pub(crate) fn wide_fallback_skipped() -> bool {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let list = LIST.get_or_init(|| match std::env::var("VICTORY_WAVE_WIDE_FALLBACK_SKIP") {
        Err(_) => WIDE_SKIP_DEFAULT.iter().map(|h| (*h).to_owned()).collect(),
        Ok(v) => v
            .split([',', '+'])
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect(),
    });
    !list.is_empty() && PROGRAM.with(|p| {
        let p = p.borrow();
        !p.is_empty() && list.iter().any(|h| p.starts_with(h.as_str()))
    })
}

pub(crate) fn last_resort_wanted() -> bool {
    // `None`: every refused program.
    static LIST: std::sync::OnceLock<Option<Vec<String>>> = std::sync::OnceLock::new();
    let list = LIST.get_or_init(|| match std::env::var("VICTORY_LDS_LAST_RESORT") {
        Err(_) => Some(LAST_RESORT_DEFAULT.iter().map(|h| (*h).to_owned()).collect()),
        Ok(v) if v.trim() == "1" => None,
        Ok(v) => Some(
            v.split([',', '+'])
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty() && h != "0")
                .collect(),
        ),
    });
    match list {
        None => true,
        Some(list) => {
            !list.is_empty()
                && PROGRAM.with(|p| {
                    let p = p.borrow();
                    !p.is_empty() && list.iter().any(|h| p.starts_with(h.as_str()))
                })
        }
    }
}

pub(crate) fn lds_bounds_exempt() -> bool {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let list = LIST.get_or_init(|| {
        let value = std::env::var("VICTORY_LDS_BOUNDS_EXEMPT").ok();
        let (list, ignored) = exempt_list(value.as_deref());
        if !ignored.is_empty() {
            eprintln!(
                "VICTORY_LDS_BOUNDS_EXEMPT: ignored {ignored:?} (each entry is a program's 16 hex \
                 digits, `all` or `0`)"
            );
        }
        list
    });
    PROGRAM.with_borrow(|p| exempt(list, p))
}

/// The programs `VICTORY_LDS_BOUNDS_EXEMPT` names (`None`: unset, the face programs), in lower
/// case, and the entries left out. An entry is a whole program hash (16 hex digits), `all`, or
/// `0` (none); anything else is left out, so a short value cannot exempt every program whose
/// hash starts with it.
pub(crate) fn exempt_list(value: Option<&str>) -> (Vec<String>, Vec<String>) {
    let Some(value) = value else {
        return (FACE_PROGRAMS.map(String::from).into(), Vec::new());
    };
    value
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty() && h != "0")
        .partition(|h| h == "all" || (h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit())))
}

/// Whether `program` (16 hex digits; empty: none) is in an [`exempt_list`], hash for hash.
pub(crate) fn exempt(list: &[String], program: &str) -> bool {
    list.iter()
        .any(|h| h == "all" || program.eq_ignore_ascii_case(h))
}

/// Whether a refusal is of code that needs every lane of the wave where it stands (two host
/// waves meeting there), which the other forms of the program may give it.
pub(crate) fn needs_every_lane(what: &str) -> bool {
    what.ends_with("where not every lane runs") || what == MASK_ELSEWHERE
}

/// Whether a refusal is a wave reduction or a first-lane read that must see the other half
/// of a console wave where a per-lane branch has the two host waves apart. A thread group
/// that is one console wave can take the branch wave-wide instead (both host waves reach
/// the exchange's group barrier, and EXEC still guards what each lane does there).
pub(crate) fn masked_halves(what: &str) -> bool {
    what == "a wave reduction where not every lane runs"
        || what == "a first-lane read where not every lane runs"
}

/// Whether a refusal is the reservation idiom's count or sum read where the reservation is
/// not one [`wave_local`] knows ([`with_local_waves`]): a wave-wide result gone into
/// something but a first lane's `buffer_atomic_add` on a shared counter — as when the
/// reservation goes through the program's own shared memory (`ds_add_rtn_u32`, the two
/// trail-attachment programs `vfx_proj_decal_trail:CS_UpdateProjDecalTrailAttachment`),
/// which the console shares with its whole wave as the buffer counter. A thread group that
/// is one console wave can take the branches wave-wide instead: both host waves reach every
/// shared-memory barrier, and the count, the ballot and the prefix over it stay the
/// console's ([`super::widen`]).
pub(crate) fn wave_count_as_data(what: &str) -> bool {
    what == "a count or sum over the wave used as data"
}

/// The blocks where the last lowering on this thread wanted every lane and did not have it
/// (its "... where not every lane runs" refusals), which it forgets.
pub(crate) fn take_needs() -> Vec<usize> {
    NEEDS.take()
}

/// Puts back what [`take_needs`] gave (a lowering tried in between is forgotten).
pub(crate) fn set_needs(needs: Vec<usize>) {
    NEEDS.set(needs);
}

pub(crate) fn need(block: usize) {
    NEEDS.with_borrow_mut(|n| {
        if !n.contains(&block) {
            n.push(block);
        }
    });
}

/// `VICTORY_UNIFORM_LOADS=1`: [`lane_uniform`] also takes what a buffer load reads from an
/// address made of values every lane holds alike, so a `v_readfirstlane` of it needs no exchange
/// of the two host waves (an LDS store and load between two group barriers). Only where every
/// write of the program takes its descriptor from a known table slot, none the load's: two slots
/// holding one buffer would let another wave's write land between the halves. Off by default
/// until a game run has tried it.
pub(crate) fn uniform_loads_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UNIFORM_LOADS").is_some_and(|v| v == "1"))
}

/// Whether accumulator initialisations are also stored at the start of the program
/// ([`lds_init_hoists`]); `VICTORY_LDS_INIT_HOIST=0` turns it off.
pub(crate) fn lds_init_hoist_on() -> bool {
    std::env::var_os("VICTORY_LDS_INIT_HOIST").is_none_or(|v| v != "0")
}


/// Programs the bounds above are not applied to (`VICTORY_LDS_BOUNDS_EXEMPT=<16 hex digits>[,..]`,
/// the BLAKE3 of the title's container as run logs name shaders, matched whole and not as a prefix:
/// any other entry is ignored, with a warning; `all`: every program, for finding
/// the ones missing below, at about half the frame rate; `0` or empty: none; unset: the face
/// programs below). The face network's operations (`compute_graph_ops`: the matrix
/// products, dot products and reductions) and the two programs that rebuild the face's normals
/// from its blend shapes use shared memory past the size their headers give; held to that size,
/// their results were zeros and cutscene faces were not drawn but for the eyes and teeth (Series X,
/// 1.0.2.1, the interview and the store flashback). Every other program keeps the bounds:
/// without them anywhere, the submitting thread waited 71 ms a frame for the card (median, RTX
/// 5080; about 1 ms with them) and the frame rate halved.
pub(crate) const FACE_PROGRAMS: [&str; 25] = [
    "38a65783327c30b6", "60c4f9d76c3aed89", "3eed5349508763fb", "25c0eac2493ca478",
    "f8425d3c03df62a0", "44679bc29abcf17a", "d603b4c3b6505026", "3931481a3e2ff49f",
    "7031554d409c394f", "e72489e94f2e167a", "e52a6557e730c889", "c41ee78453b1eed8",
    "fcbb2e25040a325b", "24a83bd1f400880f", "6b1ec09dad51d662", "95efe597345a9e17",
    "e45172602f6280b6", "0709e8356abd9082", "e4576c6eca0f8ce3", "6831220e1ed5878f",
    "433e7b2c5496ceea", "7de0f9db96ddd295", "3d65925d7cd4a39a", "7ae4af7c4309b836",
    "e4a7e088c7780ce8",
];

/// The reflections' programs (`sr_tracing:CS_RayPrePass_Opaque_SSR`, `sr_denoising:CS_TemporalResolve*`):
/// in the wave-wide form they wrote garbage colour into every glossy surface (green floors, glitter in
/// windows, 2026-11-28); left without it, as before that form, reflections are right.
pub(crate) const WIDE_SKIP_DEFAULT: [&str; 20] = [
    "068786c4b7e04851", "0ffd3b911e35e7d0", "1069ceb574bc92ca", "34992f2b65a789a5", "3c9d23fa83d63d43",
    "4031c6c05fa7ec48", "441c0b3940ddfa2d", "6547aeeef562cc81", "7168dd781ca7efb9", "71883e40620a567a",
    "780546beec578f2c", "81c535cf85fd9fd5", "cdaa46da629ca631",
    // The indirect light's screen probes.
    "0f9382de73901605", "5964b734c70b91eb", "be1e7049f0bd75d0", "c44697c4f620d86e", "ca91c1392fd098a4",
    "d5f6125b52723fc9", "f76abe011ea678b3",
];

/// The programs given the LDS last resort (`lds::with_last_resort`) when the analysis refuses
/// them on a 32-lane host. By default only the ray-tracing structure builder's one refused
/// program: its 53 stages run all or none, so without it ray tracing stays off. Brought back
/// for every refused program (`VICTORY_LDS_LAST_RESORT=1`) they cost 3.6 fps and left garbage
/// in window reflections (play session 2026-11-28). A list of hashes picks others; `0`: none.
pub(crate) const LAST_RESORT_DEFAULT: [&str; 1] = ["e63d22c4def9ba6a"];
