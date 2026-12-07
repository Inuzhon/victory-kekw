use super::*;

#[derive(Default)]
pub(crate) struct Tally {
    pub(crate) containers: usize,
    pub(crate) duplicates: usize,
    pub(crate) programs: usize,
    pub(crate) translated: usize,
    pub(crate) instructions: usize,
    pub(crate) structured: usize,
    pub(crate) vector: usize,
    pub(crate) guarded: usize,
    /// Guards that read a mask the pass cannot see into.
    pub(crate) opaque: usize,
    pub(crate) lane_branches: usize,
    pub(crate) uniform_branches: usize,
    pub(crate) tracked: usize,
    pub(crate) loaded: usize,
    pub(crate) built: usize,
    pub(crate) constant: usize,
    /// Descriptors and scalar accesses with a computed address term.
    pub(crate) dynamic: usize,
    pub(crate) scalar: usize,
    pub(crate) used: usize,
    /// Used-resource entries whose root parameter no descriptor traces
    /// to, by resource and root type.
    pub(crate) untraced_used: BTreeMap<String, usize>,
    pub(crate) resource_audit: bool,
    pub(crate) untraced_rows: Vec<String>,
    /// Root parameters descriptors trace to that no used entry names.
    pub(crate) unlisted: usize,
    /// Vertex and pixel programs, and those whose I/O was raised.
    pub(crate) io_programs: usize,
    pub(crate) io_raised: usize,
    pub(crate) interpolated: usize,
    pub(crate) vertex_values: usize,
    /// Exports by target kind.
    pub(crate) exports: BTreeMap<&'static str, usize>,
    /// Exports still packed as f16 pairs after the export patch.
    pub(crate) compressed: usize,
    /// Vertex and pixel programs every earlier stage handled, and how far
    /// emission got with them.
    pub(crate) emit_programs: usize,
    pub(crate) emitted: usize,
    pub(crate) validated: usize,
    pub(crate) pipelines: usize,
    /// The same for compute programs.
    pub(crate) cs_programs: usize,
    pub(crate) cs_emitted: usize,
    pub(crate) cs_validated: usize,
    pub(crate) cs_pipelines: usize,
    /// The same for mesh programs.
    pub(crate) ms_programs: usize,
    pub(crate) ms_emitted: usize,
    pub(crate) ms_validated: usize,
    pub(crate) ms_pipelines: usize,
    pub(crate) gs_programs: usize,
    pub(crate) gs_emitted: usize,
    pub(crate) gs_validated: usize,
    pub(crate) gs_pipelines: usize,
    /// Native stages without an independent DXIL emitter.
    pub(crate) skipped_stages: BTreeMap<HwStage, usize>,
    /// Reason → programs stopped by it, and the first one.
    pub(crate) failed: BTreeMap<String, (usize, String)>,
    /// With `--list`: one line per program and outcome.
    pub(crate) list: bool,
    pub(crate) lines: Vec<String>,
}

impl Tally {
    pub(crate) fn fail(&mut self, reason: String, example: impl FnOnce() -> String) {
        if self.list {
            let e = example();
            self.lines.push(format!("{e}  {reason}"));
            self.failed.entry(reason).or_insert((0, e)).0 += 1;
            return;
        }
        self.failed
            .entry(reason)
            .or_insert_with(|| (0, example()))
            .0 += 1;
    }

    pub(crate) fn merge(&mut self, other: Tally) {
        self.containers += other.containers;
        self.duplicates += other.duplicates;
        self.programs += other.programs;
        self.translated += other.translated;
        self.instructions += other.instructions;
        self.structured += other.structured;
        self.vector += other.vector;
        self.guarded += other.guarded;
        self.opaque += other.opaque;
        self.lane_branches += other.lane_branches;
        self.uniform_branches += other.uniform_branches;
        self.tracked += other.tracked;
        self.loaded += other.loaded;
        self.built += other.built;
        self.constant += other.constant;
        self.dynamic += other.dynamic;
        self.scalar += other.scalar;
        self.used += other.used;
        for (k, n) in other.untraced_used {
            *self.untraced_used.entry(k).or_default() += n;
        }
        self.untraced_rows.extend(other.untraced_rows);
        self.unlisted += other.unlisted;
        self.io_programs += other.io_programs;
        self.io_raised += other.io_raised;
        self.interpolated += other.interpolated;
        self.vertex_values += other.vertex_values;
        self.compressed += other.compressed;
        self.emit_programs += other.emit_programs;
        self.emitted += other.emitted;
        self.validated += other.validated;
        self.pipelines += other.pipelines;
        self.cs_programs += other.cs_programs;
        self.cs_emitted += other.cs_emitted;
        self.cs_validated += other.cs_validated;
        self.cs_pipelines += other.cs_pipelines;
        self.ms_programs += other.ms_programs;
        self.ms_emitted += other.ms_emitted;
        self.ms_validated += other.ms_validated;
        self.ms_pipelines += other.ms_pipelines;
        self.gs_programs += other.gs_programs;
        self.gs_emitted += other.gs_emitted;
        self.gs_validated += other.gs_validated;
        self.gs_pipelines += other.gs_pipelines;
        for (stage, count) in other.skipped_stages {
            *self.skipped_stages.entry(stage).or_default() += count;
        }
        for (k, n) in other.exports {
            *self.exports.entry(k).or_default() += n;
        }
        self.lines.extend(other.lines);
        for (reason, (n, example)) in other.failed {
            self.failed.entry(reason).or_insert((0, example)).0 += n;
        }
    }
}

/// Emitted shaders by label, shared between threads.
pub(crate) type Kept = std::sync::Arc<Mutex<Vec<(String, emit::HostShader, Vec<u8>)>>>;

/// The optional checks after emission, one set per thread.
pub(crate) struct Checks<'a> {
    pub(crate) pairs: &'a [Vec<String>],
    /// Shaders named in `VICTORY_PAIRS` (`vs+ps,vs+gs+ps,...`, label substrings),
    /// kept to build those pipelines after the walk.
    pub(crate) keep: Option<Kept>,
    pub(crate) validator: Option<Validator>,
    pub(crate) host: Option<(Host, emit::HostShader)>,
    pub(crate) emit_out: Option<&'a Path>,
    pub(crate) emit_dump: Option<&'a Path>,
    pub(crate) fail_dump: Option<&'a Path>,
}
