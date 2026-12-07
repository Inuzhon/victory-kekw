use super::*;

/// `translate --warm <file>`: the containers whose hash the file names are
/// translated into the run's shader cache, on `jobs` threads; nothing is
/// made on the GPU. A run of the title then finds them there instead of
/// translating each at its first use.
pub fn warm(paths: Vec<PathBuf>, file: &Path, jobs: Option<usize>) -> Result<()> {
    // `--warm all`: every container found, whatever its hash.
    let all = file.as_os_str() == "all";
    let mut wanted: HashSet<String> = HashSet::new();
    if !all {
        let text = std::fs::read_to_string(file)?;
        for line in text.lines() {
            for word in line.split(|c: char| !c.is_ascii_hexdigit()) {
                if word.len() == 16 {
                    wanted.insert(word.to_ascii_lowercase());
                }
            }
        }
        anyhow::ensure!(!wanted.is_empty(), "no 16-digit shader hash in {}", file.display());
    }
    // `VICTORY_WARM_SECONDS=<n>`: stop taking new shaders after n seconds
    // (what is done stays in the cache; the next warm-up goes on from there).
    let limit = std::env::var("VICTORY_WARM_SECONDS").ok().and_then(|v| v.trim().parse::<u64>().ok());
    let cfg = victory_core::Config::load()?;
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    let paths = crate::default_paths(paths)?;
    let threads = jobs.unwrap_or(4).max(1);
    let began = std::time::Instant::now();
    // Resolve and validate the optional dump directory once. Doing this inside
    // every worker iteration performs an environment lookup and repository
    // policy check for every shader.
    let shader_save = std::env::var_os("VICTORY_SHADER_SAVE").and_then(|dir| {
        let path = PathBuf::from(dir);
        victory_core::ensure_outside_repo(&path).ok().map(|_| path)
    });
    let done = Mutex::new(HashSet::new());
    let counts = [const { AtomicUsize::new(0) }; 5];
    for root in &paths {
        for entry in walkdir::WalkDir::new(root).into_iter().filter_map(Result::ok) {
            // Avoid reading common texture, media, audio, and metadata packs.
            // They cannot contain shader containers and are frequent in title dumps.
            if !entry.file_type().is_file()
                || !may_hold_shaders(entry.path())
                || entry.metadata().map_or(0, |m| m.len()) > MAX_FILE
            {
                continue;
            }
            let Ok(data) = std::fs::read(entry.path()) else {
                continue;
            };
            let jobs = sources(&data);
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..threads.min(jobs.len()) {
                    s.spawn(|| {
                        while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                            let Some(bytes) = job.bytes() else {
                                continue;
                            };
                            let hash = blake3::hash(&bytes).to_hex()[..16].to_owned();
                            if limit.is_some_and(|n| began.elapsed().as_secs() >= n) {
                                counts[3].fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                            if (!all && !wanted.contains(&hash)) || !lock(&done).insert(hash.clone()) {
                                continue;
                            }
                            // `VICTORY_SHADER_SAVE=<dir>` (outside the repository): each container asked for,
                            // as `<hash>.cdxil`, for `shader-info --disasm` and `translate --list`.
                            if let Some(dir) = shader_save.as_deref() {
                                let _ = std::fs::write(dir.join(format!("{hash}.cdxil")), &bytes);
                            }
                            let n = counts[4].fetch_add(1, Ordering::Relaxed) + 1;
                            if n.is_multiple_of(1000) {
                                println!("warm-up      {n} shaders so far, {:.0} s", began.elapsed().as_secs_f64());
                            }
                            let which = match victory_hle::modules::d3d12x::warm_shader(&bytes) {
                                Ok(true) => 0,
                                Ok(false) => 1,
                                Err(_) => 2,
                            };
                            counts[which].fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
        }
    }
    let [translated, there, failed] = [0, 1, 2].map(|i| counts[i].load(Ordering::Relaxed));
    let asked = if all { "all".to_owned() } else { wanted.len().to_string() };
    let stopped = if counts[3].load(Ordering::Relaxed) > 0 { " (stopped at the time limit)" } else { "" };
    println!(
        "warm-up      {asked} hashes asked, {} found: {translated} translated now, {there} in the cache already, {failed} do not translate; {:.1} s on {threads} threads{stopped}",
        translated + there + failed,
        began.elapsed().as_secs_f64()
    );
    Ok(())
}

/// A dump requires an explicit directory. An empty environment value would
/// otherwise make `Path::join` write into the working directory.
pub(crate) fn dump_dir(variable: &str) -> Result<Option<PathBuf>> {
    let Some(value) = std::env::var_os(variable).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let dir = PathBuf::from(value);
    victory_core::ensure_outside_repo(&dir)?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating {variable} directory {}", dir.display()))?;
    Ok(Some(dir))
}

pub fn run(
    paths: Vec<PathBuf>,
    validate: bool,
    pipelines: bool,
    list: bool,
    resource_audit: bool,
    jobs: Option<usize>,
) -> Result<()> {
    let emit_out = dump_dir("VICTORY_EMIT_OUT")?;
    let emit_dump = dump_dir("VICTORY_EMIT_DUMP")?;
    let fail_dump = dump_dir("VICTORY_FAIL_DUMP")?;
    let paths = crate::default_paths(paths)?;
    // `VICTORY_HOST_MAX_WAVE=32`: translate as for a host whose waves have
    // at most 32 lanes (as the runtime does on such a card).
    if let Some(n) = std::env::var("VICTORY_HOST_MAX_WAVE").ok().and_then(|v| v.parse().ok()) {
        victory_shader::emit::set_host_max_wave(n);
    }
    // `VICTORY_HOST_RDNA=1`: as for an AMD RDNA card (`VICTORY_RDNA_FLOAT`).
    victory_shader::emit::set_host_rdna(std::env::var_os("VICTORY_HOST_RDNA").is_some_and(|v| v == "1"));
    let dll = validate.then(Validator::default_path).flatten();
    if validate {
        Validator::load(dll.as_deref()).map_err(anyhow::Error::msg)?;
        println!(
            "validator    {}",
            dll.as_ref()
                .map_or("dxil.dll".into(), |p| p.display().to_string())
        );
    }
    if pipelines {
        Host::new(false).map_err(anyhow::Error::msg)?;
    }
    let pairs: Vec<Vec<String>> = std::env::var("VICTORY_PAIRS")
        .unwrap_or_default()
        .split(',')
        .map(|p| p.split('+').map(str::trim).map(str::to_owned).collect::<Vec<_>>())
        .filter(|stages| matches!(stages.len(), 2 | 3) && stages.iter().all(|s| !s.is_empty()))
        .collect();
    let kept = std::sync::Arc::new(Mutex::new(Vec::new()));
    let threads =
        jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let seen = Mutex::new(HashSet::new());
    let total = Mutex::new(Tally::default());
    for root in &paths {
        for entry in walkdir::WalkDir::new(root)
            .into_iter()
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file()
                || !may_hold_shaders(entry.path())
                || entry.metadata().map_or(0, |m| m.len()) > MAX_FILE
            {
                continue;
            }
            let Ok(data) = std::fs::read(entry.path()) else {
                continue;
            };
            let jobs = sources(&data);
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..threads.min(jobs.len()) {
                    s.spawn(|| {
                        let mut t = Tally {
                            list,
                            resource_audit,
                            ..Tally::default()
                        };
                        let mut checks = Checks {
                            pairs: &pairs,
                            keep: (!pairs.is_empty()).then(|| kept.clone()),
                            validator: validate
                                .then(|| Validator::load(dll.as_deref()).ok())
                                .flatten(),
                            host: pipelines
                                .then(|| Host::new(false).ok().map(|h| (h, host::stub_ps())))
                                .flatten(),
                            emit_out: emit_out.as_deref(),
                            emit_dump: emit_dump.as_deref(),
                            fail_dump: fail_dump.as_deref(),
                        };
                        while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                            translate(job, entry.path(), &seen, &mut t, &mut checks);
                        }
                        lock(&total).merge(t);
                    });
                }
            });
        }
    }
    let t = total.into_inner().unwrap_or_else(|e| e.into_inner());
    println!(
        "containers   {} ({} duplicates skipped)",
        t.containers, t.duplicates
    );
    println!(
        "programs     {} translated of {} ({} IR instructions)",
        t.translated, t.programs, t.instructions
    );
    println!(
        "structured   {} of {} ({} vector instructions, {} guarded, {} on opaque masks; \
         branches {} per lane, {} uniform)",
        t.structured,
        t.translated,
        t.vector,
        t.guarded,
        t.opaque,
        t.lane_branches,
        t.uniform_branches
    );
    println!(
        "resources    {} of {} tracked (descriptors {} loaded, {} built, {} constant; \
         {} scalar accesses; {} with a computed term)",
        t.tracked, t.translated, t.loaded, t.built, t.constant, t.scalar, t.dynamic
    );
    println!(
        "  used-resource entries {}: {} not traced {:?}; {} traced parameters not listed",
        t.used,
        t.untraced_used.values().sum::<usize>(),
        t.untraced_used,
        t.unlisted
    );
    if resource_audit {
        println!("resource_audit\tshader\tstage\tresource\troot\tuser_data\troot_slot\tregister\ttable_offset_dwords");
        let mut rows = t.untraced_rows;
        rows.sort_unstable();
        for row in rows {
            println!("resource_audit\t{row}");
        }
    }
    println!(
        "I/O          {} of {} vertex and pixel programs raised ({} interpolations, \
         {} vertex values; exports {:?}, {} still f16 pairs)",
        t.io_raised, t.io_programs, t.interpolated, t.vertex_values, t.exports, t.compressed
    );
    println!(
        "DXIL         {} emitted of {} vertex and pixel programs; {} validated, {} pipelines",
        t.emitted, t.emit_programs, t.validated, t.pipelines
    );
    println!(
        "             {} emitted of {} compute programs; {} validated, {} pipelines",
        t.cs_emitted, t.cs_programs, t.cs_validated, t.cs_pipelines
    );
    println!(
        "             {} emitted of {} mesh programs; {} validated, {} pipelines",
        t.ms_emitted, t.ms_programs, t.ms_validated, t.ms_pipelines
    );
    println!(
        "             {} emitted of {} geometry programs; {} validated, {} pipelines",
        t.gs_emitted, t.gs_programs, t.gs_validated, t.gs_pipelines
    );
    if !t.skipped_stages.is_empty() {
        println!("             stages without an independent emitter: {:?}", t.skipped_stages);
    }
    if !pairs.is_empty() {
        let host = Host::new(false).map_err(anyhow::Error::msg)?;
        let kept = lock(&kept);
        let find = |name: &str| kept.iter().find(|(l, _, _)| l.contains(name));
        for stages in &pairs {
            let found: Option<Vec<_>> = stages.iter().map(|name| find(name)).collect();
            let made = match found.as_deref() {
                Some([(_, vs, source), (_, ps, pixel_source)]) => if vs.stage == HwStage::Ms
                    && emit::mesh_link_enabled()
                    && emit::mesh_requires_link(&vs.dxil).unwrap_or(false)
                {
                    emit::link_pixel(pixel_source).map_err(|e| e.to_string()).and_then(|mut ps| {
                        let mut ms = emit::link_mesh(source, Some(&ps.dxil)).map_err(|e| e.to_string())?;
                        if validate {
                            let mut validator = Validator::load(dll.as_deref())?;
                            validator.validate(&mut ps.dxil)?;
                            validator.validate(&mut ms.dxil)?;
                        }
                        host.mesh_pipeline(&ms, &ps)
                    })
                } else if vs.stage == HwStage::Ms {
                    host.mesh_pipeline(vs, ps)
                } else {
                    host.pipeline(vs, ps)
                },
                Some([(_, vs, _), (_, gs, _), (_, ps, _)])
                    if (vs.stage, gs.stage, ps.stage) == (HwStage::Vs, HwStage::Gs, HwStage::Ps) => {
                        host.geometry_pipeline(vs, gs, ps)
                    }
                _ => Err("not emitted".to_owned()),
            }
            .map(|_| "pipeline created".to_owned())
            .unwrap_or_else(|e| e);
            println!("pair {}: {made}", stages.join(" + "));
        }
    }
    let mut lines = t.lines;
    lines.sort();
    for l in lines {
        println!("{l}");
    }
    let mut failed: Vec<_> = t.failed.into_iter().collect();
    failed.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
    for (reason, (n, example)) in failed {
        println!("  {n:>7}  {reason}  (e.g. {example})");
    }
    Ok(())
}

/// Skip known texture, media, and metadata packs that cannot contain shader containers.
pub(crate) fn may_hold_shaders(path: &std::path::Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        None => true,
        Some(ext) => !matches!(
            ext.to_ascii_lowercase().as_str(),
            "ttpf"
                | "png"
                | "jpg"
                | "jpeg"
                | "dds"
                | "bik"
                | "bk2"
                | "wem"
                | "bnk"
                | "xml"
                | "pri"
                | "config"
                | "alignmentchunk"
        ),
    }
}

/// Runs one shader's precompile so a panic is recorded as that shader's
/// failure instead of escaping a scoped worker and stopping the whole batch.
pub(crate) fn contain_panic<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) => Err(format!("translation panicked: {}", panic_text(payload.as_ref()))),
    }
}

/// What a caught panic said, for the failure summary.
pub(crate) fn panic_text(payload: &(dyn Any + Send)) -> &str {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text
    } else {
        "non-string panic"
    }
}
