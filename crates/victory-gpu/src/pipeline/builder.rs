use super::*;

/// The compute pipelines of the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`; its programs are the ones with a spilled
/// user-data table) run **all or none**. Its stages feed each other
/// through memory: a stage that runs on what a dropped stage never wrote
/// computes its store offsets from garbage. The structures lie in plain
/// title memory, between the title's own objects, and a root view has no
/// size, so those stores land on the neighbours (run 98, with 14 of 35
/// stages translated: the title died within a second of the first builder
/// submission, on pointers that had become bounding-box bit patterns).
///
/// So a builder dispatch runs only while every builder pipeline the title
/// has created has a host pipeline; the first builder dispatch makes them
/// all on the spot instead of over the next frames (a stage "still being
/// made" would be a dropped stage). While one cannot be made the builder
/// is off; it is looked at again when the title creates another. A stage
/// that could not be bound stops the stages after it for the rest of that
/// frame and the next ([`builder_rests`]); it turned the builder off for the
/// rest of the run at first.
///
/// shortcut: and only with `VICTORY_BVH_BUILDER=1`, until a run has shown
/// the whole builder and the host side of title memory by address
/// (`memory.rs`) working on a card; nothing reads the structures before
/// the programs that walk them translate.
#[cfg(windows)]
pub(crate) struct Builder {
    pub(crate) pipelines: Vec<Arc<make::Pending>>,
    /// Every one of `pipelines` has a host pipeline.
    pub(crate) whole: bool,
    /// One could not be made, of so many (0: none).
    pub(crate) off: usize,
    /// No stage runs before this frame.
    pub(crate) rests: u64,
}

#[cfg(windows)]
pub(crate) static BUILDER: Mutex<Builder> = Mutex::new(Builder {
    pipelines: Vec::new(),
    whole: false,
    off: 0,
    rests: 0,
});

/// Whether `shaders` are a pipeline of the structure builder.
#[cfg(windows)]
pub(crate) fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use victory_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| victory_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(victory_shader::spill::is_spilled))
}

/// `VICTORY_BVH_QUARANTINE=1`: what the structure builder's stages store
/// stays in the host's copies and is not copied back into title memory. A
/// check for a first run of the whole builder: a stage that stores where
/// it should not can then not reach the title's own objects (run 98), and
/// the programs that walk the structures read the host's copies anyway.
/// shortcut: not a way to run: the title also reads results back (sizes,
/// counters) and gets none, and a copy's pages are overwritten from title
/// memory when the title writes them.
#[cfg(windows)]
pub(crate) fn builder_quarantined(this: This) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_builder(this) && *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_QUARANTINE").is_some_and(|v| v == "1"))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
#[cfg(windows)]
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// A stage of the builder was dropped after all: none runs for the rest of
/// this frame and the next (what it fed is not there).
#[cfg(windows)]
pub(crate) fn builder_rests(why: &'static str) {
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    b.rests = crate::frame::current() + 2;
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
        tracing::warn!(why, "the ray-tracing structure builder rests for this frame and the next: its stages run all or none");
    }
}

/// `VICTORY_BVH_BUILDER=1`.
#[cfg(windows)]
pub(crate) fn builder_allowed() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1"))
}

/// Whether the title's rays find what is there this frame: its structure
/// builder runs, or hardware ray tracing (`VICTORY_HW_RT=1`, [`crate::hwrt`])
/// builds the structures. The stand-ins for traced light
/// (`crate::ambient`, `crate::mirror`) stand aside then.
#[cfg(windows)]
pub(crate) fn rays_found() -> bool {
    builder_runs() || crate::hwrt::active()
}

/// At a dispatch of a builder pipeline: whether the builder runs (see
/// [`Builder`]).
#[cfg(windows)]
pub(crate) fn builder_runs() -> bool {
    if !builder_allowed() {
        return false;
    }
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    if b.off == b.pipelines.len() || crate::frame::current() < b.rests {
        return false;
    }
    if b.whole {
        return true;
    }
    let missing: Vec<String> = b.pipelines.iter().filter(|p| !make::now(p)).map(|p| make::hashes(p)).collect();
    if !missing.is_empty() {
        b.off = b.pipelines.len();
        tracing::warn!(
            missing = missing.len(),
            of = b.pipelines.len(),
            which = ?missing,
            "the ray-tracing structure builder stays off: not all of its programs have a host pipeline, and its stages run all or none"
        );
        return false;
    }
    b.off = 0;
    tracing::info!(
        pipelines = b.pipelines.len(),
        "the ray-tracing structure builder runs: all of its programs have host pipelines"
    );
    b.whole = true;
    true
}

/// Whether the programs can store to buffer memory and through raw addresses
/// (`crate::memory`). Empty programs are conservative for both answers.
#[cfg(windows)]
pub(crate) fn store_kinds(programs: &[victory_shader::NativeProgram]) -> (bool, bool) {
    if programs.is_empty() {
        return (true, true);
    }
    let mut out = (false, false);
    for program in programs {
        let (stores, stores_by_address) = classify_stores(program);
        out = (out.0 || stores, out.1 || stores_by_address);
        if out.0 && out.1 {
            break;
        }
    }
    out
}

/// Classifies a console program's store capabilities in a single decode
/// pass, returning `(stores, stores_by_address)`.
///
/// `stores`: the program can store to buffer memory (buffer, typed-buffer,
/// scalar-memory, flat or global store or atomic, or undecodable code).
/// Stores to textures and scratch do not count.
///
/// `stores_by_address`: the program can store through raw addresses (flat
/// or global store or atomic, or undecodable code).
#[cfg(windows)]
pub(crate) fn classify_stores(program: &victory_shader::NativeProgram) -> (bool, bool) {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return (true, true);
    };
    let mut out = (false, false);
    for instruction in code {
        let name = instruction.name();
        match instruction.encoding {
            Encoding::Mubuf
            | Encoding::Mtbuf
            | Encoding::Smem
            | Encoding::Flat
            | Encoding::Global => {
                if name.is_none_or(|n| {
                    (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
                }) {
                    out.0 = true;
                    if matches!(instruction.encoding, Encoding::Flat | Encoding::Global) {
                        out.1 = true;
                    }
                }
            }
            Encoding::Sop1 => {
                if name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")) {
                    out.0 = true;
                }
            }
            _ => {}
        }
        if out.0 && out.1 {
            break;
        }
    }
    out
}

/// Whether a console program can store to a texture (an image store or
/// atomic), or code that does not decode: with [`stores`], whether a later
/// command may read what it wrote.
#[cfg(windows)]
pub(crate) fn writes(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        i.encoding == Encoding::Mimg && i.name().is_none_or(|n| n.contains("store") || n.contains("atomic"))
    })
}
