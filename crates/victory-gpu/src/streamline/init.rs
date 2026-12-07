use super::*;

pub fn calls() -> std::sync::MutexGuard<'static, Calls> {
    CALLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether DLSS is given up for the run (see [`NGX_FAILED`]).
pub fn dlss_failing(failed: u64, evaluated: u64) -> bool {
    failed >= NGX_FAILED_ENOUGH && failed * 10 >= evaluated * 9
}

pub fn ngx_evaluate_failed(text: &str) {
    let failed = NGX_FAILED.fetch_add(1, Relaxed) + 1;
    if !DLSS_GIVEN_UP.load(Relaxed)
        && dlss_failing(failed, EVALUATED_ALL.load(Relaxed))
        && !DLSS_GIVEN_UP.swap(true, Relaxed)
    {
        tracing::error!(
            failed,
            evaluated = EVALUATED_ALL.load(Relaxed),
            last = text,
            "DLSS: the driver refused nearly every upscaling, which leaves the picture black; DLSS and frame generation are off for this run and the game's own FSR upscales.              If the NVIDIA App has a DLSS override on for this game (Graphics > the program > DLSS Override), turn it off"
        );
        // Frame generation stops too (see `upscale`): with nothing noted it would show stale frames.
        FG_WANTED.store(0, Relaxed);
    }
}

/// Whether MFG Unlocker actually loaded here ([`load_mod`]).
pub fn mfg_loaded() -> bool {
    MFG_LOADED.load(Acquire)
}

/// Loads Streamline from `asked.dir` and asks for what `asked` names; call
/// once, before the host device is made (`crate::host::host`) and before the
/// title's imports are bound. Fails soft: what is not there is logged and
/// left off.
///
/// FSR 3 frame generation needs DLSS *upscaling*, not just DLSS loaded. DLAA
/// runs DLSS as anti-aliasing at scale 1.0, so it is not upscaling and leaves
/// the title on its own FidelityFX path, which breaks at victory-image+0x2219650
/// (issue #663). Count it as "no DLSS upscaling" for the frame-generation guard.
pub fn fsr_needs_dlss(fsr_framegen: bool, mode: Mode, available_dlss: bool) -> bool {
    fsr_framegen && (!available_dlss || mode == Mode::Dlaa)
}

pub fn init(asked: &Asked) -> Available {
    let mfg_loaded = mfg_loaded();
    let outcome = if !asked.any() {
        InitOutcome::default()
    } else {
        match load_and_init(asked, true, mfg_loaded) {
            Ok(outcome) => outcome,
            Err(why) => {
                tracing::warn!(
                    folder = %asked.dir.display(),
                    "Streamline: {why}; DLSS and frame generation stay off, the title's own upscaling and our present run"
                );
                InitOutcome {
                    available: Available::default(),
                    no_dlss: asked.dlss.then_some(NoDlss::FilesMissing),
                    no_dlss_fg: asked.framegen.then_some(NoDlssFg::FilesMissing),
                }
            }
        }
    };
    let available = outcome.available;
    let no_dlss = if available.dlss {
        None
    } else if !asked.dlss {
        Some(NoDlss::TurnedOff)
    } else {
        outcome.no_dlss.or(Some(NoDlss::Card))
    };
    let no_dlss_fg = if available.framegen || !asked.framegen {
        None
    } else {
        outcome.no_dlss_fg.or(Some(NoDlssFg::Card))
    };
    // FSR 3 frame generation needs DLSS for the upscaling, on either console. On Series X the
    // title's own FidelityFX takes the Series S sizes only and the title fails without DLSS; on
    // Series S, with its own FidelityFX upscaler running beside our frame generation, the title
    // stopped on a check (0x80000003 at +0x2219650) seconds into the start (2026-11-27: muted
    // runs here, issues #272, #308 and #331; with DLSS on, both consoles ran). Those Series S
    // starts had the scene at DLAA's scale (frame generation alone keeps it at the picture's
    // size, #308's logs: `images/upscaler-dlaa`), which stops that title with or without FSR 3:
    // `Asked::fit_console` keeps Series S at quality.
    let fsr_needs_dlss = fsr_needs_dlss(asked.fsr_framegen, asked.mode, available.dlss) && !fsr::ml_requested();
    if fsr_needs_dlss {
        tracing::warn!(
            "FSR 3 frame generation stays off: it needs DLSS for the upscaling, which is off, or this card or these files do not give; without it the title stops at the start"
        );
    }
    let fsr_framegen = asked.fsr_framegen && available.dlss && fsr::init(&asked.fidelityfx_dir);
    let _ = FACTS.set(Facts {
        adapter: default_adapter().map(|a| a.0).unwrap_or_default(),
        no_dlss,
        no_dlss_fg,
        dlss_fg_asked: asked.framegen,
        dlss_fg_supported: available.framegen,
        mfg_loaded,
        fsr_asked: asked.fsr_framegen,
        fsr_loaded: fsr_framegen,
        fsr_needs_dlss,
    });
    Available { fsr_framegen, ..available }
}

/// What this card does for frame generation, in a few lines of at most 52
/// characters: printed at the start and shown on the picture for its first
/// seconds. Nothing if no frame generation was asked or made ready.
pub fn notice() -> Vec<String> {
    let Some(f) = FACTS.get() else { return Vec::new() };
    notice_of(f, FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire), fsr::live_swap_chain())
}

/// [`notice`] as it is expected at the start, before the swap chain is made
/// (DLSS Frame Generation where it is supported, else FSR 3 if loaded).
pub fn notice_at_start() -> Vec<String> {
    let Some(f) = FACTS.get() else { return Vec::new() };
    notice_of(f, f.dlss_fg_supported, fsr::loaded() && !f.dlss_fg_supported)
}

/// Whether either frame-generation backend was actually made available.
pub fn framegen_available() -> bool {
    FACTS.get().is_some_and(|f| f.dlss_fg_supported || f.fsr_loaded)
}

pub fn notice_of(f: &Facts, dlss_live: bool, fsr_live: bool) -> Vec<String> {
    if !f.dlss_fg_asked && !f.fsr_asked {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if !f.adapter.is_empty() {
        // (Only what the picture's font draws: "Intel(R) Arc(TM)" and the like keep their letters.)
        let name: String = f.adapter.trim().chars().filter(|c| c.is_ascii_alphanumeric() || " .,:()/-+".contains(*c)).collect();
        let mut gpu = format!("GPU: {}", name.to_ascii_uppercase());
        gpu.truncate(52);
        lines.push(gpu);
    }
    // A card DLSS Frame Generation was asked of and did not run on.
    let no_dlss_fg = f.dlss_fg_asked && !f.dlss_fg_supported;
    // A card the driver names as having no DLSS Frame Generation (RTX 20 and 30) that runs it
    // anyway: a mod unlocked it — MFG Unlocker, loaded here ([`mfg_loaded`]) or beside
    // victory.exe under Windows' own name (`winmm.dll` and the like).
    let unlocked_by_mod = f.mfg_loaded || (!f.adapter.is_empty() && !dlss_framegen_card(&f.adapter));
    if no_dlss_fg && !f.mfg_loaded {
        match f.no_dlss_fg.unwrap_or(NoDlssFg::Card) {
            NoDlssFg::FilesMissing => lines.push("DLSS FRAME GEN: NVIDIA DLSS FILES NOT FOUND".into()),
            NoDlssFg::HardwareSchedulingOff => {
                lines.push("DLSS FRAME GEN: WINDOWS GPU SCHEDULING (HAGS) IS OFF".into());
                lines.push("TURN ON IN SETTINGS > DISPLAY > GRAPHICS, RESTART PC".into());
            }
            NoDlssFg::DriverOutOfDate => {
                lines.push("DLSS FRAME GEN: NVIDIA DRIVER IS OUT OF DATE".into());
                lines.push("UPDATE YOUR NVIDIA GRAPHICS DRIVER FOR DLSS FG".into());
            }
            NoDlssFg::OsOutOfDate => lines.push("DLSS FRAME GEN: WINDOWS VERSION IS OUT OF DATE".into()),
            NoDlssFg::NeedsSubmissionLine => lines.push("DLSS FRAME GEN: NEEDS VICTORY_THIN=1 (SEE THE LOG)".into()),
            // A card that has it can still be refused for an OS or driver reason not named.
            NoDlssFg::Card if dlss_framegen_card(&f.adapter) => lines.push("DLSS FRAME GEN: UNAVAILABLE (CHECK HAGS AND LOG)".into()),
            NoDlssFg::Card => lines.push("DLSS FRAME GEN: NOT ON THIS CARD (RTX 40 AND UP)".into()),
            NoDlssFg::Other(_) => lines.push("DLSS FRAME GEN: NOT AVAILABLE (SEE THE LOG)".into()),
        }
    }
    if dlss_live && unlocked_by_mod {
        // An RTX 20 or 30 with DLSS Frame Generation: a mod answers for the card; how many
        // frames it gives, Streamline says.
        lines.push("FRAME GEN: DLSS, UNLOCKED BY A MOD (F1 MENU: 2X-6X)".into());
        lines.push("NVIDIA DOES NOT SUPPORT IT: IF IT FAILS, REMOVE IT".into());
    } else if dlss_live {
        lines.push("FRAME GEN: DLSS, SUPPORTED HERE (F1 MENU: 2X-6X)".into());
        // FORCE 3X ON RTX 40 (F1): MFG Unlocker answers for the card past 2x.
        if std::env::var_os("VICTORY_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty()) {
            lines.push("MORE THAN 2X: UNLOCKED BY MFG UNLOCKER (A MOD)".into());
        } else {
            lines.push("MORE THAN 2X NEEDS AN RTX 50 CARD".into());
        }
    } else if f.fsr_asked && fsr::ml_requested() {
        lines.push(if fsr::ml_active() {
            "FRAME GEN: FSR 4 PROXY VERIFIED (EXPERIMENTAL)"
        } else if fsr_live {
            "FRAME GEN: FSR 4 REQUESTED (EXPERIMENTAL)"
        } else {
            "FRAME GEN: FSR 4 UNAVAILABLE (SEE THE LOG)"
        }.into());
    } else if fsr_live {
        lines.push(if no_dlss_fg {
            "USING AMD FSR 3 FRAME GEN INSTEAD: 2X AT MOST".into()
        } else {
            "FRAME GEN: AMD FSR 3 (CHOSEN IN F1), 2X AT MOST".into()
        });
        lines.push("FSR 3 FRAME GEN NEEDS DLSS UPSCALING (ON)".into());
    } else if f.fsr_needs_dlss {
        lines.push("FRAME GEN OFF: FSR 3 NEEDS DLSS UPSCALING ON".into());
        lines.push(match f.no_dlss {
            Some(NoDlss::FilesMissing) => "NVIDIA DLSS FILES NOT FOUND (VICTORY_STREAMLINE_DIR)",
            Some(NoDlss::DriverOutOfDate) => "NVIDIA DRIVER IS TOO OLD FOR DLSS: UPDATE IT",
            Some(NoDlss::OsOutOfDate) => "WINDOWS VERSION IS TOO OLD FOR DLSS",
            Some(NoDlss::Card) => "THIS CARD HAS NO DLSS UPSCALING",
            Some(NoDlss::Other(_)) => "DLSS UPSCALING DID NOT START (SEE THE LOG)",
            _ => "DLSS UPSCALING IS OFF: TURN IT ON IN F1 > DLSS",
        }.into());
    } else if f.fsr_asked && !f.fsr_loaded {
        lines.push("FRAME GEN OFF: AMD FSR 3 FILES NOT FOUND".into());
        lines.push("(AMD FIDELITYFX DLLS, VICTORY_FIDELITYFX_DIR)".into());
    } else if no_dlss_fg {
        lines.push("F1 > FRAME GEN TYPE > FSR 3 GIVES 2X ON THIS CARD".into());
    } else if f.dlss_fg_supported {
        lines.push("FRAME GEN: DLSS DID NOT START (SEE THE LOG)".into());
    } else {
        return Vec::new();
    }
    lines
}

pub fn load_and_init(asked: &Asked, require_line: bool, mfg_loaded: bool) -> Result<InitOutcome, String> {
    let path = std::path::absolute(asked.dir.join(INTERPOSER)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("no {INTERPOSER} in that folder (VICTORY_STREAMLINE_DIR)"));
    }
    verify_signature(&path)?;
    let sl = load(&path)?;
    let sl = SL.get_or_init(|| sl);
    let dir_wide: Vec<u16> = wide(&asked.dir);
    let paths = [dir_wide.as_ptr()];
    let log_wide = asked.log_dir.as_deref().map(wide);
    // Frame generation presents from the line's thread, in order with the
    // submissions: without the line it is not loaded at all.
    let framegen_asked = asked.framegen && (!require_line || line_asked());
    if asked.framegen && !framegen_asked {
        tracing::warn!(
            "DLSS Frame Generation needs the line of submissions (VICTORY_THIN=1 or VICTORY_ASYNC_SUBMIT=1): frame generation stays off"
        );
    }
    let mut features = Vec::new();
    if asked.dlss {
        features.push(abi::FEATURE_DLSS);
    }
    if framegen_asked {
        features.extend([abi::FEATURE_DLSS_G, abi::FEATURE_REFLEX, abi::FEATURE_PCL]);
    }
    let preferences = abi::Preferences {
        base: abi::BaseStructure::new(abi::PREFERENCES, 1),
        show_console: false,
        log_level: if asked.log_dir.is_some() { abi::LOG_VERBOSE } else { abi::LOG_DEFAULT },
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: 1,
        path_to_logs_and_data: log_wide.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(log_message),
        // No downloads (OTA): only what is in the folder runs.
        flags: abi::DISABLE_CL_STATE_TRACKING
            | abi::DISABLE_DEBUG_TEXT
            | abi::USE_MANUAL_HOOKING
            | abi::USE_DXGI_FACTORY_PROXY
            | abi::USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: abi::ENGINE_CUSTOM,
        engine_version: ENGINE_VERSION.as_ptr(),
        project_id: PROJECT_ID.as_ptr(),
        render_api: abi::RENDER_API_D3D12,
    };
    // SAFETY: a filled preferences structure; the library copies what it keeps.
    let code = unsafe { (sl.init)(&preferences, abi::SDK_VERSION) };
    if code != 0 {
        return Err(format!("slInit failed: {} ({code})", abi::result_name(code)));
    }
    let adapter = default_adapter();
    let luid = adapter.as_ref().map(|a| a.1);
    let supported = |feature: u32| -> Result<(), Option<i32>> {
        let Some(luid) = luid else { return Err(None) };
        let info = abi::AdapterInfo {
            base: abi::BaseStructure::new(abi::ADAPTER_INFO, 1),
            device_luid: std::ptr::from_ref(&luid).cast(),
            device_luid_size: size_of_val(&luid) as u32,
            vk_physical_device: std::ptr::null_mut(),
        };
        // SAFETY: an adapter description that lives through the call.
        let code = unsafe { (sl.is_feature_supported)(feature, &info) };
        if code == abi::RESULT_OK { Ok(()) } else { Err(Some(code)) }
    };
    let dlss_res = asked
        .dlss
        .then(|| report("DLSS Super Resolution", abi::FEATURE_DLSS, supported(abi::FEATURE_DLSS), sl));
    let dlss = matches!(dlss_res, Some(Ok(())));
    let no_dlss = match dlss_res {
        Some(Err(code)) => Some(NoDlss::from_code(code)),
        _ => None,
    };
    let (framegen, no_dlss_fg) = if !asked.framegen {
        (false, None)
    } else if !framegen_asked {
        (false, Some(NoDlssFg::NeedsSubmissionLine))
    } else if mfg_loaded {
        // MFG Unlocker is in: it answers for DLSS Frame Generation itself, so the card's own answer
        // for it is not the one to go by (an RTX 20 or 30 says no, and the mod makes it run anyway).
        // Reflex is still asked of the driver: frame generation needs its markers either way.
        let card = supported(abi::FEATURE_DLSS_G);
        tracing::info!(
            card_says = card.err().map_or("supported".to_owned(), |code| format!("{code:?}")),
            "MFG Unlocker is loaded: DLSS Frame Generation is asked for whatever the card answers"
        );
        match report("Reflex", abi::FEATURE_REFLEX, supported(abi::FEATURE_REFLEX), sl) {
            Ok(()) => (true, None),
            Err(code) => (false, Some(NoDlssFg::from_code(code))),
        }
    } else {
        match report("DLSS Frame Generation", abi::FEATURE_DLSS_G, supported(abi::FEATURE_DLSS_G), sl) {
            Err(code) => (false, Some(NoDlssFg::from_code(code))),
            Ok(()) => match report("Reflex", abi::FEATURE_REFLEX, supported(abi::FEATURE_REFLEX), sl) {
                Ok(()) => (true, None),
                Err(code) => (false, Some(NoDlssFg::from_code(code))),
            },
        }
    };
    tracing::info!(
        library = %path.display(),
        sdk = "2.14.16",
        adapter = adapter.as_ref().map_or("?", |a| a.0.as_str()),
        dlss,
        framegen,
        mfg_loaded,
        mode = asked.mode.name(),
        preset = plan::preset_name(asked.preset),
        "Streamline loaded (manual hooking, no downloads)"
    );
    let _ = PLAN.set(Plan { asked: asked.clone(), dlss, framegen });
    Ok(InitOutcome { available: Available { dlss, framegen, fsr_framegen: false }, no_dlss, no_dlss_fg })
}

/// Logs whether a feature is supported, with its requirements; passes through the result.
pub fn report(name: &str, feature: u32, supported: Result<(), Option<i32>>, sl: &Sl) -> Result<(), Option<i32>> {
    let mut requirements: abi::FeatureRequirements = unsafe_zeroed_requirements();
    // SAFETY: a structure to fill.
    let asked = unsafe { (sl.get_feature_requirements)(feature, &mut requirements) };
    let needs = (asked == 0).then(|| {
        format!(
            "OS {} (needs {}), driver {} (needs {}){}{}",
            requirements.os_version_detected,
            requirements.os_version_required,
            requirements.driver_version_detected,
            requirements.driver_version_required,
            if requirements.flags & abi::REQUIRES_HARDWARE_SCHEDULING != 0 { ", hardware GPU scheduling" } else { "" },
            if requirements.flags & abi::REQUIRES_VSYNC_OFF != 0 { ", v-sync off" } else { "" },
        )
    });
    match supported {
        Ok(()) => {
            tracing::info!(requirements = needs.as_deref().unwrap_or("?"), "Streamline: {name} is supported on this GPU");
            Ok(())
        }
        Err(code) => {
            let why = match code {
                Some(c) => format!("{} ({c})", abi::result_name(c)),
                None => "no adapter".into(),
            };
            tracing::warn!(requirements = needs.as_deref().unwrap_or("?"), "Streamline: {name} is not supported here: {why}");
            Err(code)
        }
    }
}

pub fn unsafe_zeroed_requirements() -> abi::FeatureRequirements {
    // SAFETY: plain data; pointers null, counts zero.
    let mut r: abi::FeatureRequirements = unsafe { std::mem::zeroed() };
    r.base = abi::BaseStructure::new(abi::FEATURE_REQUIREMENTS, 2);
    r
}

/// Whether the switches turn the line of submissions on (frame generation
/// presents from its thread, in order with the submissions).
pub fn line_asked() -> bool {
    let on = |name: &str| std::env::var_os(name).is_some_and(|v| v == "1");
    on("VICTORY_THIN") || on("VICTORY_ASYNC_SUBMIT")
}

pub(crate) unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: a NUL-terminated message for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    // (Every plugin in the folder that was not asked for says so.)
    let noise = text.contains("since it is was not requested by the host");
    match kind {
        abi::LOG_ERROR => {
            tracing::error!(target: "streamline", "{text}");
            if CHECKING.load(Relaxed) && text.contains("presentCommon() was not observed") {
                CHECK_PRESENT_MISSING.store(true, Relaxed);
            }
            if text.contains("NGX evaluate feature failed") {
                ngx_evaluate_failed(text);
            }
        }
        abi::LOG_WARN if !noise => tracing::warn!(target: "streamline", "{text}"),
        _ => tracing::debug!(target: "streamline", "{text}"),
    }
}

pub fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// The name of the card the title will run on (the launcher asks whether to
/// fetch AMD's FSR 3 files only where DLSS Frame Generation will not run).
pub fn adapter_name() -> Option<String> {
    default_adapter().map(|a| a.0)
}

/// An NVIDIA RTX card's generation, read from its name, as the GeForce
/// series of the same architecture (20 Turing, 30 Ampere, 40 Ada, 50
/// Blackwell), and whether it is a workstation card. `None`: no RTX name.
///
/// The workstation cards are named apart from the GeForce ones, and their
/// numbers say nothing of the generation: "Quadro RTX 5000" is Turing,
/// "NVIDIA RTX A4500" Ampere, "NVIDIA RTX 2000 Ada Generation" Ada and
/// "NVIDIA RTX PRO 4000 Blackwell SFF Edition" Blackwell (#312). A GeForce
/// card's number is read past marks in its name ([`rtx_model`], #1028).
pub fn rtx_generation(name: &str) -> Option<(u32, bool)> {
    let name = letters_and_digits(name);
    let words: Vec<&str> = name.split_whitespace().collect();
    let at = words.iter().position(|w| w.starts_with("RTX"))?;
    let has = |w: &str| words.contains(&w);
    if has("BLACKWELL") || words.get(at + 1) == Some(&"PRO") {
        return Some((50, true));
    }
    if has("ADA") {
        return Some((40, true));
    }
    if let Some(next) = words.get(at + 1)
        && let Some(digits) = next.strip_prefix('A')
        && digits.starts_with(|c: char| c.is_ascii_digit())
    {
        return Some((30, true));
    }
    let model = rtx_model(&name)?;
    if has("QUADRO") {
        return Some((20, true));
    }
    Some((model / 100, false))
}

/// Whether a card of this name runs DLSS Frame Generation: an RTX of the
/// Ada generation or later ("NVIDIA GeForce RTX 4070 SUPER", "... RTX 5090
/// Laptop GPU", "NVIDIA RTX 4000 Ada Generation", "NVIDIA RTX PRO 6000 Blackwell").
pub fn dlss_framegen_card(name: &str) -> bool {
    rtx_generation(name).is_some_and(|(series, _)| series >= 40)
}

/// A card name's ASCII letters (upper case) and digits, anything else a
/// space.
pub fn letters_and_digits(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { ' ' }).collect()
}

/// The model number of a GeForce RTX card in its name: the four digits after
/// "RTX" (4080 in "NVIDIA GeForce RTX 4080 SUPER"); `None` for another name.
/// It is read on the name's letters and digits alone, past a mark: a name can
/// carry signs the notice's font leaves out (a trademark sign, a zero-width
/// space), and the number stopped at them. #1028: "GPU: NVIDIA GEFORCE RTX
/// 5080" over "DLSS FRAME GEN: NOT ON THIS CARD (RTX 40 AND UP)".
pub fn rtx_model(name: &str) -> Option<u32> {
    let name = letters_and_digits(name);
    let at = name.find("RTX")?;
    let mut rest = name[at + 3..].trim_start();
    // "RTX(TM) 5080", "RTX(R) 5080": the mark's letters come before the number.
    for mark in ["TM ", "R "] {
        if let Some(after) = rest.strip_prefix(mark) {
            rest = after.trim_start();
        }
    }
    let model: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if model.len() == 4 { model.parse().ok() } else { None }
}

/// The card the host device is made on (`hardware_adapter`; else the first
/// adapter, where a device made with no adapter named is), and its name.
pub fn game_adapter() -> Option<(IDXGIAdapter1, String)> {
    if let Some((adapter, name, _)) = victory_shader::emit::host::hardware_adapter() {
        return Some((adapter, name));
    }
    // SAFETY: plain DXGI queries.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        Some((adapter, String::from_utf16_lossy(&desc.Description[..len])))
    }
}

/// [`game_adapter`]'s name and LUID.
pub fn default_adapter() -> Option<(String, windows::Win32::Foundation::LUID)> {
    let (adapter, name) = game_adapter()?;
    // SAFETY: a plain DXGI query.
    unsafe { adapter.GetDesc1() }.ok().map(|d| (name, d.AdapterLuid))
}

/// The highest shader model `device` runs, as (major, minor). Asked from 6.9
/// down: a runtime that does not know a model refuses the question.
pub fn device_shader_model(device: &ID3D12Device) -> Option<(u32, u32)> {
    (0x60..=0x69).rev().find_map(|v| {
        let mut model = D3D12_FEATURE_DATA_SHADER_MODEL { HighestShaderModel: D3D_SHADER_MODEL(v) };
        // SAFETY: writes `model` of the given size.
        let ok = unsafe {
            device.CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, (&raw mut model).cast(), size_of_val(&model) as u32)
        }
        .is_ok();
        let m = model.HighestShaderModel.0 as u32;
        ok.then_some((m >> 4, m & 0xF))
    })
    .or(Some((5, 1)))
}

/// The highest shader model of the card the title's device is made on
/// (`hardware_adapter`; else the first adapter), from a device made for the
/// question; `None` without one. Windows' first adapter can be an integrated GPU
/// (foxhound issue #14), whose answer is not the card's. Windows 10's own
/// Direct3D 12 stops at 6.5; Microsoft's newer runtime (`D3D12\D3D12Core.dll`
/// beside the program, which victory.exe asks for) runs 6.6. Made in a process of
/// its own (`victory shader-model`), since a process keeps the first runtime it loads.
pub fn highest_shader_model() -> Option<(u32, u32)> {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    // The card the title's device is made on ([`game_adapter`]), not Windows' first adapter:
    // on a laptop, or with the monitor on the board's outputs, that one is the integrated GPU,
    // and its answer stopped `victory play` before a card that runs 6.6 was ever asked (#1035:
    // 6.5 with Microsoft's runtime in place, on Windows 11 and an RTX 5060).
    let (adapter, _) = game_adapter()?;
    // SAFETY: a plain D3D12 call with an owned result.
    let device = unsafe {
        let mut device: Option<ID3D12Device> = None;
        // As the title's device (`host::create`): on the first adapter where
        // the card takes none.
        let _ = D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device);
        if device.is_none() {
            let fallback = CreateDXGIFactory1::<IDXGIFactory1>().ok()?.EnumAdapters1(0).ok()?;
            D3D12CreateDevice(&fallback, D3D_FEATURE_LEVEL_11_0, &mut device).ok()?;
        }
        device?
    };
    device_shader_model(&device)
}

/// The PC's RAM in bytes and its page files as Windows keeps them (`PagingFiles`
/// under Memory Management, one "path min max" a file, in MB), for the check
/// before a start; `None` where either cannot be read.
pub fn ram_and_page_files() -> Option<(u64, Vec<String>)> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let key = wide(Path::new(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management"));
    let name = wide(Path::new("PagingFiles"));
    // SAFETY: a structure of the size given, filled by the call; NUL-terminated
    // names, and the value read into a buffer of the size the first call gives.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) == 0 {
            return None;
        }
        let read = |buf: *mut u16, size: &mut u32| {
            RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), RRF_RT_REG_MULTI_SZ, std::ptr::null_mut(), buf.cast(), size)
        };
        let mut size = 0u32;
        if read(std::ptr::null_mut(), &mut size) != ERROR_SUCCESS {
            return None;
        }
        let mut value = vec![0u16; size as usize / 2 + 1];
        size = (value.len() * 2) as u32;
        if read(value.as_mut_ptr(), &mut size) != ERROR_SUCCESS {
            return None;
        }
        value.truncate(size as usize / 2);
        let files = String::from_utf16_lossy(&value).split('\0').map(str::trim).filter(|f| !f.is_empty()).map(str::to_owned).collect();
        Some((status.ullTotalPhys, files))
    }
}

/// The file of the Direct3D 12 runtime this process loaded (`D3D12Core.dll`:
/// Windows' own in System32, or Microsoft's newer one from `D3D12\` beside the
/// program); `None` before a device is made.
pub fn d3d12_core_path() -> Option<PathBuf> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
    let name = wide(Path::new("D3D12Core.dll"));
    // SAFETY: a module of this process by name, its file name into a buffer of the given size.
    unsafe {
        let module = GetModuleHandleW(name.as_ptr());
        if module.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let len = GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) as usize;
        (len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }
}

/// Loads a mod's DLL into this process for good, logged as `what` (MFG Unlocker: it wraps
/// NVIDIA's frame generation, so it is loaded before a device is made or Streamline loaded).
/// `Err`: Windows' error code.
pub fn load_mod(what: &str, path: &Path) -> Result<(), u32> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
    let name = wide(path);
    // SAFETY: a NUL-terminated path; the module stays loaded for the life of the process.
    let (module, code) = unsafe {
        let module = LoadLibraryW(name.as_ptr());
        (module, if module.is_null() { GetLastError() } else { 0 })
    };
    if module.is_null() {
        tracing::warn!(dll = %path.display(), code, "{what}: did not load");
        Err(code)
    } else {
        MFG_LOADED.store(true, Release);
        tracing::info!(dll = %path.display(), "{what}: loaded");
        Ok(())
    }
}

/// The Authenticode signature of `path` (NVIDIA signs its DLLs), checked
/// without going online.
pub fn verify_signature(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::Security::WinTrust::*;
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: filled structures that live through both calls.
    let code = unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closes the state the first call opened.
    unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{} is not validly signed ({:#x})", path.display(), code as u32))
    }
}

pub fn load(path: &Path) -> Result<Sl, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a NUL-terminated full path.
    let module =
        unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(format!("{INTERPOSER} did not load ({})", std::io::Error::last_os_error()));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{INTERPOSER} has no {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: the export of that name has the header's signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    Ok(Sl {
        init: get!(c"slInit", abi::SlInit),
        is_feature_supported: get!(c"slIsFeatureSupported", abi::SlIsFeatureSupported),
        evaluate_feature: get!(c"slEvaluateFeature", abi::SlEvaluateFeature),
        free_resources: get!(c"slFreeResources", abi::SlFreeResources),
        set_tag_for_frame: get!(c"slSetTagForFrame", abi::SlSetTagForFrame),
        get_feature_requirements: get!(c"slGetFeatureRequirements", abi::SlGetFeatureRequirements),
        get_feature_version: get!(c"slGetFeatureVersion", abi::SlGetFeatureVersion),
        upgrade_interface: get!(c"slUpgradeInterface", abi::SlUpgradeInterface),
        set_constants: get!(c"slSetConstants", abi::SlSetConstants),
        get_native_interface: get!(c"slGetNativeInterface", abi::SlGetNativeInterface),
        get_feature_function: get!(c"slGetFeatureFunction", abi::SlGetFeatureFunction),
        get_new_frame_token: get!(c"slGetNewFrameToken", abi::SlGetNewFrameToken),
        set_d3d_device: get!(c"slSetD3DDevice", abi::SlSetD3DDevice),
        shutdown: get!(c"slShutdown", abi::SlShutdown),
        _library: library,
    })
}

/// Whether the title's FidelityFX calls are to be served (DLSS or frame
/// generation is on): `victory_hle` then puts its own in front of them.
pub fn fsr4_requested() -> bool {
    fsr::ml_requested()
}

/// Prepares the AMD presentation path after the host FidelityFX upscaler
/// has been validated on the selected device.
pub fn enable_host_fsr4(dir: &Path) -> bool {
    fsr::ml_requested() && fsr::init(dir)
}

pub fn serving() -> bool {
    PLAN.get().is_some_and(|p| p.dlss || p.framegen) || fsr::noting()
}

/// What DLSS upscaled in the last two seconds: the mode's name, the scene's
/// size, the output's and the preset's letter (`None` for the default).
pub fn upscaled_lately() -> Option<(&'static str, [u32; 2], [u32; 2], Option<char>)> {
    let last = *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner());
    let (mode, render, output, preset, at) = last?;
    (at.elapsed() < std::time::Duration::from_secs(2)).then(|| {
        let letter = (preset > 0 && preset <= 26).then(|| char::from(b'A' + (preset - 1) as u8));
        (plan::sl_mode_name(mode), render, output, letter)
    })
}

pub fn upscaling() -> bool {
    PLAN.get().is_some_and(|p| p.dlss)
}

/// The host device is made: Streamline is given it (`slSetD3DDevice`), the
/// feature functions are fetched, and, for frame generation, the direct
/// queue is made through Streamline's device proxy. The native queue to use
/// for everything, if it was made here.
pub fn device_made(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let plan = PLAN.get()?;
    let sl = SL.get()?;
    // SAFETY: the native device.
    let code = unsafe { (sl.set_d3d_device)(device.as_raw()) };
    if code != 0 {
        tracing::warn!(
            "Streamline: slSetD3DDevice failed: {} ({code}); DLSS and frame generation stay off",
            abi::result_name(code)
        );
        return None;
    }
    let function = |feature: u32, name: &CStr| -> Option<*mut c_void> {
        let mut f = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name and an out pointer.
        let code = unsafe { (sl.get_feature_function)(feature, name.as_ptr(), &mut f) };
        if code != 0 || f.is_null() {
            tracing::warn!(
                "Streamline: no {} ({}, {code})",
                name.to_string_lossy(),
                abi::result_name(code)
            );
            return None;
        }
        Some(f)
    };
    macro_rules! f {
        ($feature:expr, $name:literal, $t:ty) => {
            // SAFETY: the function of that name has the header's signature.
            function($feature, $name).map(|f| unsafe { std::mem::transmute::<*mut c_void, $t>(f) })
        };
    }
    let mut functions = Functions::default();
    if plan.dlss {
        functions.dlss_optimal = f!(abi::FEATURE_DLSS, c"slDLSSGetOptimalSettings", abi::SlDlssGetOptimalSettings);
        functions.dlss_set_options = f!(abi::FEATURE_DLSS, c"slDLSSSetOptions", abi::SlDlssSetOptions);
        let ready = functions.dlss_optimal.is_some() && functions.dlss_set_options.is_some();
        log_version(sl, abi::FEATURE_DLSS, "DLSS Super Resolution");
        DLSS_READY.store(ready, Release);
    }
    let mut queue = None;
    if plan.framegen {
        functions.dlssg_set_options = f!(abi::FEATURE_DLSS_G, c"slDLSSGSetOptions", abi::SlDlssgSetOptions);
        functions.dlssg_get_state = f!(abi::FEATURE_DLSS_G, c"slDLSSGGetState", abi::SlDlssgGetState);
        functions.reflex_set_options = f!(abi::FEATURE_REFLEX, c"slReflexSetOptions", abi::SlReflexSetOptions);
        functions.pcl_set_marker = f!(abi::FEATURE_PCL, c"slPCLSetMarker", abi::SlPclSetMarker);
        log_version(sl, abi::FEATURE_DLSS_G, "DLSS Frame Generation");
        log_version(sl, abi::FEATURE_REFLEX, "Reflex");
        let have = functions.dlssg_set_options.is_some()
            && functions.dlssg_get_state.is_some()
            && functions.reflex_set_options.is_some()
            && functions.pcl_set_marker.is_some();
        if have {
            // Only while frame generation is on: ready but off, Reflex's
            // pacing put our submitting thread to sleep in the present
            // (about a sixth of its time), with the card idle behind it.
            if framegen_times() != 0 {
                set_reflex(&functions, true);
                calls().reflex_on = true;
            }
            queue = proxied_queue(sl, device);
        }
        FG_READY.store(have && queue.is_some(), Release);
        if !(have && queue.is_some()) {
            tracing::warn!("DLSS Frame Generation stays off: the device hand-over to Streamline did not complete");
        }
    }
    let _ = FUNCTIONS.set(functions);
    queue
}
