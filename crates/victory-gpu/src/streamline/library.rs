use super::*;

impl Asked {
/// The switches; an unknown mode or preset name is an error.
pub fn from_env() -> Result<Self, String> {
    let var = |name: &str| std::env::var(name).ok();
    let on = |name: &str| var(name).is_some_and(|v| v.trim() == "1");
    let framegen = on("VICTORY_FRAMEGEN");
    let fsr_framegen = fsr::asked_from_env();
    let mode = match var("VICTORY_DLSS_MODE") {
        Some(name) => Mode::from_name(&name).ok_or_else(|| {
            format!("VICTORY_DLSS_MODE={name}: not one of dlaa, quality, balanced, performance, ultraperformance")
        })?,
        // Frame generation alone keeps the scene at the output's size.
        None if (framegen || fsr_framegen) && !on("VICTORY_DLSS") => Mode::Dlaa,
        None => Mode::Quality,
    };
    let preset = match var("VICTORY_DLSS_PRESET") {
        Some(name) => plan::preset(&name)
            .ok_or_else(|| format!("VICTORY_DLSS_PRESET={name}: not one of default, auto, e, f, j, k, l, m"))?,
        // `auto` names the model per the mode the upscaling actually takes.
        None => 0,
    };
    Ok(Asked {
        dlss: on("VICTORY_DLSS"),
        framegen,
        mode,
        preset,
        dir: var("VICTORY_STREAMLINE_DIR").map_or_else(|| PathBuf::from(DEFAULT_DIR), PathBuf::from),
        jitter: plan::pair(var("VICTORY_DLSS_JITTER").as_deref()),
        mvec: plan::pair(var("VICTORY_DLSS_MV").as_deref()),
        reactive: var("VICTORY_DLSS_REACTIVE").is_none_or(|v| v.trim() != "0"),
        log_dir: var("VICTORY_STREAMLINE_LOG").filter(|v| !v.trim().is_empty() && v.trim() != "0").map(PathBuf::from),
        hudless: var("VICTORY_FRAMEGEN_HUDLESS").is_none_or(|v| v.trim() != "0"),
        present_hook: on("VICTORY_STREAMLINE_PRESENT"),
        fsr_framegen,
        fidelityfx_dir: fsr::dir_from_env(),
        series_s: var("VICTORY_MENU_CONSOLE").is_some_and(|c| c.trim() == "series-s"),
    })
}

pub fn any(&self) -> bool {
    self.dlss || self.framegen
}

/// The mode set to the one this console's title takes ([`Mode::on_console`]:
/// on Series S, quality for DLAA), said in the log; true if it changed. The
/// caller sets [`Asked::series_s`] first, and calls it before [`init`] and
/// before patching the title's renderer to the mode's scale.
pub fn fit_console(&mut self) -> bool {
    let mode = self.mode.on_console(self.series_s);
    if mode == self.mode {
        return false;
    }
    tracing::warn!(
        asked = self.mode.name(),
        mode = mode.name(),
        "Series S: no DLAA, its 1920x1080 scene stops the title during the boot screens (0x80000003 at +0x2219650); the scene stays at the title's own 1280x720"
    );
    self.mode = mode;
    true
}
}


impl NoDlss {
pub(super) fn from_code(code: Option<i32>) -> Self {
    match code {
        Some(abi::RESULT_DRIVER_OUT_OF_DATE) => Self::DriverOutOfDate,
        Some(abi::RESULT_OS_OUT_OF_DATE) => Self::OsOutOfDate,
        Some(abi::RESULT_NO_SUPPORTED_ADAPTER_FOUND | abi::RESULT_ADAPTER_NOT_SUPPORTED | abi::RESULT_FEATURE_NOT_SUPPORTED) | None => {
            Self::Card
        }
        Some(other) => Self::Other(other),
    }
}
}


impl NoDlssFg {
pub(super) fn from_code(code: Option<i32>) -> Self {
    match code {
        Some(abi::RESULT_OS_DISABLED_HWS) => Self::HardwareSchedulingOff,
        Some(abi::RESULT_DRIVER_OUT_OF_DATE) => Self::DriverOutOfDate,
        Some(abi::RESULT_OS_OUT_OF_DATE) => Self::OsOutOfDate,
        Some(abi::RESULT_NO_SUPPORTED_ADAPTER_FOUND | abi::RESULT_ADAPTER_NOT_SUPPORTED | abi::RESULT_FEATURE_NOT_SUPPORTED) | None => {
            Self::Card
        }
        Some(other) => Self::Other(other),
    }
}
}
