use super::*;

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
pub(crate) static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and their bytes, translations
/// kept and the bytes of their host code. None of them is ever let go.
pub(crate) static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table and the pipeline library keep in memory:
/// containers and their bytes, translations and their bytes, the bytes of
/// the library's file (kept whole while the library lives) and what its
/// last save wrote.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 7] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
        library::BLOB.load(Relaxed),
        library::SAVED.load(Relaxed),
        library::TRIMMED_BYTES.load(Relaxed),
    ]
}

/// The shared container for `bytes`.
pub(crate) fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                container: bytes.to_vec(),
                #[cfg(windows)]
                ambient: (stage == "compute").then(|| crate::ambient::role(bytes)).flatten(),
                #[cfg(windows)]
                mirror: (stage == "pixel").then(|| crate::mirror::part(bytes)).flatten(),
                #[cfg(windows)]
                translated: OnceLock::new(),
                #[cfg(windows)]
                masked: false,
                #[cfg(windows)]
                masked_twin: OnceLock::new(),
            })
        })
        .clone()
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub(crate) struct Translated {
    pub(crate) host: victory_shader::emit::HostShader,
    /// An opted-in local replacement, with the original kept for PSO fallback.
    pub(crate) replacement: Option<Vec<u8>>,
    /// Oversized mesh templates are linked to a pixel signature at PSO creation.
    pub(crate) mesh_requires_link: bool,
    /// A compute program's threads in a group.
    pub(crate) threads: Option<[u32; 3]>,
    pub(crate) used: Vec<victory_shader::UsedResource>,
    pub(crate) tables: crate::draw::TablePlan,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]).
    pub(crate) stores_by_address: bool,
    /// Whether it can store anywhere a later command may read, textures
    /// included ([`writes`]).
    pub(crate) writes: bool,
    /// Whether it stores through a view it picks from the heap by an index,
    /// once asked (`crate::picked`).
    pub(crate) picks: std::sync::atomic::AtomicU8,
}

#[cfg(windows)]
impl Shader {
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        self.translated
            .get_or_init(|| {
                // Time spent here is part of a slow pipeline's time
                // (`slow-pipelines.txt`); this tells it from the driver's.
                let began = std::time::Instant::now();
                let mut done = translate(&self.container, self.masked);
                let elapsed = began.elapsed();
                let ms = elapsed.as_millis() as u64;
                if let Some(trace) = crate::run_trace::recorder() {
                    trace.preparation(self.stage, &self.hash, began, elapsed, done.is_ok());
                }
                // `VICTORY_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = std::env::var_os("VICTORY_SHADER_SAVE") {
                    let dir = std::path::PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let stem = format!("{}.{}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                    }
                }
                if let Ok(t) = &mut done {
                    if !self.masked && !t.mesh_requires_link {
                        t.replacement = replace::shader(&self.hash, self.stage, &t.host.dxil);
                    }
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let bytes = t.host.dxil.len() + t.replacement.as_ref().map_or(0, Vec::len);
                    KEPT[3].fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
                }
                if let Ok(t) = &done
                    && t.host.root_uavs.contains(&victory_shader::emit::SLOT_PAIR_MISSES)
                {
                    crate::pairmiss::name(&self.container, &self.hash);
                }
                match &done {
                    Ok(t) => tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        ms,
                        "shader translated"
                    ),
                    Err(e) => {
                        refused::untranslated(&self.hash);
                        tracing::warn!(
                            stage = self.stage,
                            hash = %self.hash,
                            error = %e,
                            ms,
                            "shader does not translate; its pipelines' draws are dropped"
                        )
                    }
                }
                done.ok()
            })
            .as_ref()
    }
}

#[cfg(windows)]
impl Shader {
    /// This pixel shader as translated for draws under the console's sample
    /// mask (`victory_shader::emit::with_pixel_mask`): another shader to
    /// pipelines and the pipeline library (its hash ends in "-mask").
    pub(crate) fn masked(&self) -> Arc<Shader> {
        self.masked_twin
            .get_or_init(|| {
                Arc::new(Shader {
                    stage: self.stage,
                    hash: format!("{}-mask", self.hash),
                    container: self.container.clone(),
                    ambient: None,
                    mirror: self.mirror,
                    translated: OnceLock::new(),
                    masked: true,
                    masked_twin: OnceLock::new(),
                })
            })
            .clone()
    }

    /// The console programs of the container; `None` if they are not known.
    pub(crate) fn programs(&self) -> Option<Vec<victory_shader::NativeProgram>> {
        use victory_shader::{Container, FourCC};
        let c = Container::parse(&self.container).ok()?;
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
        victory_shader::native_programs(part.data).ok()
    }
}

#[cfg(windows)]
pub(crate) fn translate(container: &[u8], masked: bool) -> Result<Translated, String> {
    let _zone = victory_trace::tracy_zone!("Translate GPU shader");
    use victory_shader::{Container, FourCC, HwStage};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => victory_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = if masked {
        crate::shader_cache::host_shader_masked(container)?
    } else {
        crate::shader_cache::host_shader(container)?
    };
    let (stores, stores_by_address) = store_kinds(&programs);
    let threads = programs.iter().find_map(|p| match &p.io {
        victory_shader::native::StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => Some(cs.threads),
        _ => None,
    });
    let writes = stores || programs.iter().any(writes);
    let used = programs
        .into_iter()
        .find(|p| p.stage == host.stage)
        .map(|p| p.used)
        .unwrap_or_default();
    let tables = crate::draw::TablePlan::new(&used, &host.root_indexed_views);
    crate::hwrt::note_program(container, &host.ray_queries);
    let mesh_requires_link = host.stage == HwStage::Ms
        && victory_shader::emit::mesh_link_enabled()
        && victory_shader::emit::mesh_requires_link(&host.dxil).map_err(|e| e.to_string())?;
    Ok(Translated {
        mesh_requires_link,
        host,
        replacement: None,
        threads,
        used,
        tables,
        stores,
        stores_by_address,
        writes,
        picks: Default::default(),
    })
}
