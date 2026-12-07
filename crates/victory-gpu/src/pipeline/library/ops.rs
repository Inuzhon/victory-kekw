use super::*;

/// The pipeline named `name`: loaded from the library by `load` if it is
/// there with the same description, else made by `create` and stored.
pub(crate) fn pipeline(
    name: &str,
    load: impl Fn(&ID3D12PipelineLibrary1, PCWSTR) -> windows::core::Result<ID3D12PipelineState>,
    create: impl FnOnce() -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    let named = NAME_ONLY.with(|n| match n.borrow_mut().as_mut() {
        Some(first) => {
            first.get_or_insert_with(|| name.to_owned());
            true
        }
        None => false,
    });
    if named {
        return Err(windows::core::Error::new(windows::Win32::Foundation::E_ABORT, "named only"));
    }
    let wide = HSTRING::from(name);
    let Some(library) = library().filter(|_| !STATIC_SAMPLERS.get()) else {
        // The driver's compiler takes gigabytes for a big program, and where
        // it finds no memory it ends the process: not started while the PC is
        // short (`crate::compilemem`); the maker is told, and makes the
        // pipeline again later.
        let Some(_permit) = crate::compilemem::begin(name) else {
            return Err(crate::memguard::refusal());
        };
        MADE.fetch_add(1, Ordering::Relaxed);
        return create();
    };
    let began = std::time::Instant::now();
    let (loaded, named, held, during_save) = if never_load() {
        let none = std::time::Duration::ZERO;
        (Err(windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, "VICTORY_LIBRARY_LOADS=never")), none, none, false)
    } else {
        let loaded = {
            let _turn = load_turn();
            let _all = one_call();
            let _one = same_name(name);
            let named = began.elapsed();
            let _save = hold_for_save().then(|| library.saving.read().unwrap_or_else(|e| e.into_inner()));
            let held = began.elapsed();
            let during_save = SAVING.load(Ordering::Relaxed);
            let _call = call("load", name);
            let loaded = if shard_count() > 1 {
                load_sharded(library, PCWSTR(wide.as_ptr()), name, load)
            } else {
                load(&library.library, PCWSTR(wide.as_ptr()))
            };
            (loaded, named, held, during_save)
        };
        // The load read the library's file (see `trim`).
        LOADED_AT.store(crate::host::now_ms(), Ordering::Relaxed);
        TRIMMED.store(false, Ordering::Relaxed);
        loaded
    };
    let load_took = began.elapsed();
    if load_took >= std::time::Duration::from_secs(2) {
        // Splits a slow load into the wait for a turn and the same name,
        // the wait for a save, and the driver's own call.
        tracing::info!(
            name,
            ms = load_took.as_millis() as u64,
            name_wait_ms = named.as_millis() as u64,
            save_wait_ms = (held - named).as_millis() as u64,
            call_ms = (load_took - held).as_millis() as u64,
            during_save = during_save || SAVING.load(Ordering::Relaxed),
            loaded = loaded.is_ok(),
            "pipeline library: slow load"
        );
    }
    let refused = match loaded {
        Ok(pso) => {
            LOADED.fetch_add(1, Ordering::Relaxed);
            note_live(&wide, &pso);
            LOAD_US.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
            crate::host::trail(|| {
                let label = LABEL.with(|l| l.borrow().clone());
                format!("pipeline library: loaded {label} in {:.1} ms", began.elapsed().as_secs_f64() * 1e3)
            });
            return Ok(pso);
        }
        Err(e) => e,
    };
    // Compiled outside any lock: compiles take up to seconds.
    let pso = {
        let Some(_permit) = crate::compilemem::begin(name) else {
            return Err(crate::memguard::refusal());
        };
        let _call = call("make", name);
        create()?
    };
    MADE.fetch_add(1, Ordering::Relaxed);
    MAKE_US.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    crate::host::trail(|| {
        let label = LABEL.with(|l| l.borrow().clone());
        format!(
            "pipeline library: made {label} in {:.1} ms (the library did not load it: {refused})",
            began.elapsed().as_secs_f64() * 1e3
        )
    });
    note_live(&wide, &pso);
    let _all = one_call();
    match library.saving.try_read() {
        Ok(_stores) => store(library, &wide, &pso),
        // A save is writing the library out: stored after it ([`store_later`]).
        Err(std::sync::TryLockError::WouldBlock) if store_later() => {
            LATER.lock().unwrap_or_else(|e| e.into_inner()).push((wide, Later(pso.clone())));
        }
        Err(_) => {
            let _stores = library.saving.read().unwrap_or_else(|e| e.into_inner());
            store(library, &wide, &pso);
        }
    }
    Ok(pso)
}

/// Whether a load from the library is running on any thread.
pub(crate) fn loads_running() -> bool {
    CALLS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|c| c.1 == "load")
}

/// `VICTORY_LIBRARY_SAVE_AFTER_LOADS=1`: [`save_while_busy`] waits for a
/// moment no load runs. Off by default.
pub(crate) fn save_after_loads() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_SAVE_AFTER_LOADS").is_some_and(|v| v == "1"))
}

/// As [`save`], from a worker while more pipelines are still queued.
///
/// Every save serialises the whole library (over a gigabyte once it is warm)
/// and, while it does, holds off every store; in the middle of a burst of new
/// pipelines (a new area, a cutscene) that is exactly when the title is
/// waiting on them, and the write competes with texture streaming for the
/// disk. Saves in a burst are kept to one every `VICTORY_LIBRARY_SAVE_BUSY_S`
/// seconds (default 180; 20 as before); the save when the queue runs dry and
/// the one at exit are as they were.
pub(crate) fn save_while_busy() {
    // Not while a load is in the driver: the serialise waits for it and every
    // load after waits behind the serialise. One run's second save held 20.8 s
    // for 26 MB and the title froze 15 s; its first, between loads, took
    // 35 ms. The save is left for a later pipeline, still due.
    if save_after_loads() && loads_running() {
        return;
    }
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    static EVERY: OnceLock<std::time::Duration> = OnceLock::new();
    let every = *EVERY.get_or_init(|| {
        let secs = std::env::var("VICTORY_LIBRARY_SAVE_BUSY_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(180);
        std::time::Duration::from_secs(secs)
    });
    // A cold run is one burst from start to end, so it saved nothing until
    // its first 180 s: one made 708 pipelines, died 43 s into the game and
    // left the library as it was at launch (8,262 bytes), and the next run
    // was cold again. With VICTORY_LIBRARY_SAVE_MADE=N a library that was
    // under 64 MB at launch is saved in a burst too, once N pipelines were
    // added (at most every 20 s).
    static MADE_EVERY: OnceLock<u64> = OnceLock::new();
    let made_every = *MADE_EVERY.get_or_init(|| {
        let n = std::env::var("VICTORY_LIBRARY_SAVE_MADE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if n == 0 {
            return 0;
        }
        let at_launch = library().map_or(0, |library| library._blob.bytes().len() as u64);
        if at_launch < 64 << 20 { n } else { 0 }
    });
    if made_every > 0 && library().is_some_and(|l| l.added.load(Ordering::Relaxed) >= made_every) {
        save(false);
        return;
    }
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        match *last {
            // The first busy save of the run waits a full interval too.
            None => {
                *last = Some(std::time::Instant::now());
                return;
            }
            Some(t) if t.elapsed() < every => return,
            _ => *last = Some(std::time::Instant::now()),
        }
    }
    save(false);
}

/// Stores `pso` as `name`; the caller holds `library.saving` for reading.
pub(crate) fn store(library: &Library, name: &HSTRING, pso: &ID3D12PipelineState) {
    let _call = call("store", &name.to_string());
    // SAFETY: a live pipeline; a name already stored (a description that
    // differs) is refused, which leaves the library as it was.
    if unsafe { library.library.StorePipeline(PCWSTR(name.as_ptr()), pso) }.is_ok() {
        library.added.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether a pipeline made while a save writes the library out is stored
/// after the save, and handed to the draws that wait for it at once (on by
/// default; `VICTORY_LIBRARY_STORE_LATER=0`: its worker waits for the save,
/// as before). A save of a library of 4.78 GB (an RTX run of 2026-11-28)
/// takes seconds, and every pipeline made meanwhile, one a frame waits for
/// among them, waited for it before it was used.
pub(crate) fn store_later() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_STORE_LATER").is_none_or(|v| v != "0"))
}

/// A pipeline made during a save, for [`LATER`].
pub(crate) struct Later(pub(crate) ID3D12PipelineState);
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Later {}

/// Pipelines made while a save wrote the library out, stored after it.
pub(crate) static LATER: Mutex<Vec<(HSTRING, Later)>> = Mutex::new(Vec::new());

/// Stores the pipelines made during a save ([`LATER`]).
pub(crate) fn store_waiting(library: &Library) {
    let waiting = std::mem::take(&mut *LATER.lock().unwrap_or_else(|e| e.into_inner()));
    if waiting.is_empty() {
        return;
    }
    let _stores = library.saving.read().unwrap_or_else(|e| e.into_inner());
    for (name, Later(pso)) in &waiting {
        store(library, name, pso);
    }
}

/// Saves the adapter's library and shared scheduling lists when they change,
/// at most once per save interval unless `now` is set.
///
/// Under host memory pressure ([`crate::residency::pressured`]) the interval
/// is `SAVE_EVERY_PRESSURED` instead: the serialised library (over a gigabyte
/// once warm) is written through the PC's memory, and on a 32 GB PC that ran
/// pressured for a whole session (log of 2026-11-27, commit headroom 3.4 GB)
/// those pages pushed the title's own out, and its threads stalled on page
/// faults. The save at exit (`now`) is unchanged, so nothing made is lost
/// unless the process ends without one.
pub(crate) fn save(now: bool) -> bool {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    const SAVE_EVERY_PRESSURED: std::time::Duration = std::time::Duration::from_secs(600);
    let Some(dir) = DIR.get() else { return false };
    // Keep periodic and shutdown saves in order through publication.
    let mut last = if now {
        LAST.lock().unwrap_or_else(|e| e.into_inner())
    } else {
        match LAST.try_lock() {
            Ok(last) => last,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        }
    };
    let every = if crate::residency::pressured() {
        SAVE_EVERY_PRESSURED
    } else {
        save_every(SAVED.load(Ordering::Relaxed).max(BLOB.load(Ordering::Relaxed)))
    };
    let quiet = save_quiet_ms();
    if !now && (last.is_some_and(|t| t.elapsed() < every)
        || quiet > 0 && crate::host::now_ms() < LOADED_AT.load(Ordering::Relaxed) + quiet)
    {
        return false;
    }
    *last = Some(std::time::Instant::now());
    let library = library();
    if let Some(library) = library {
        store_waiting(library);
    }
    let saved = library.map_or(Ok(0), |library| save_library(library, now));
    if let Some(library) = library {
        store_waiting(library);
    }
    let mut failed = false;
    let bytes = match saved {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, "host pipeline library not saved");
            failed = true;
            0
        }
    };
    if !USED_CHANGED.swap(false, Ordering::Relaxed) && bytes == 0 {
        return !failed;
    }
    // Both lists describe title pipelines and stay shared across adapters.
    let used: Vec<String> = used().iter().flatten().cloned().collect();
    let slow: Vec<String> = slow_ones().iter().flatten().map(|(key, ms)| format!("{key} {ms}")).collect();
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| write_atomically(&dir.join(SLOW_FILE), slow.join("\n").as_bytes()))
        .and_then(|()| write_atomically(&dir.join(EARLY_FILE), used.join("\n").as_bytes()));
    match written {
        Ok(()) => {
            tracing::info!(
                bytes,
                early = used.len(),
                made = MADE.load(Ordering::Relaxed),
                loaded = LOADED.load(Ordering::Relaxed),
                started_early = EARLY.load(Ordering::Relaxed),
                load_ms_each = LOAD_US.load(Ordering::Relaxed) / LOADED.load(Ordering::Relaxed).max(1) / 1000,
                make_ms_each = MAKE_US.load(Ordering::Relaxed) / MADE.load(Ordering::Relaxed).max(1) / 1000,
                "host pipeline library saved"
            );
            !failed
        }
        Err(error) => {
            USED_CHANGED.store(true, Ordering::Relaxed);
            tracing::warn!(%error, "shared pipeline lists not saved");
            false
        }
    }
}

pub(crate) fn save_library(library: &Library, now: bool) -> std::io::Result<usize> {
    let Some(dir) = library.cache.as_deref() else { return Ok(0) };
    let _all = one_call();
    // No store between asking the size and writing; loads go on.
    let _alone = library.saving.write().unwrap_or_else(|e| e.into_inner());
    if COMPACTED.load(Ordering::Relaxed) || library.added.load(Ordering::Relaxed) == 0 {
        return Ok(0);
    }
    std::fs::create_dir_all(dir)?;
    let wait = std::time::Duration::from_secs(if now { 30 } else { 0 });
    let Some(_writer) = writer(dir, wait) else {
        tracing::warn!("host pipeline library not saved this time: could not acquire the writer lock");
        return Ok(0);
    };
    let tmp = dir.join(format!("host-pipelines.tmp-{}", std::process::id()));
    // SAFETY: a plain query.
    let size = unsafe { library.library.GetSerializedSize() };
    let serialised = {
        let _call = call("serialise", "the whole library");
        SAVING.store(true, Ordering::Relaxed);
        let result = serialise(&library.library, &tmp, size);
        SAVING.store(false, Ordering::Relaxed);
        result
    };
    let in_place = match serialised.and_then(|()| replace_library(dir, &tmp)) {
        Ok(in_place) => in_place,
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
    };
    library.added.store(0, Ordering::Relaxed);
    SAVED.store(size as u64, Ordering::Relaxed);
    if in_place && library.mapped_scoped {
        REPLACED[1].store(crate::host::now_ms(), Ordering::Relaxed);
        REPLACED[0].fetch_add(1, Ordering::Relaxed);
    }
    crate::host::trail(|| {
        format!(
            "pipeline library: saved {size} bytes, {}",
            if in_place { "renamed over the library's file" } else { "left beside the library's file for the next start" }
        )
    });
    Ok(size)
}
