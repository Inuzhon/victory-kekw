use super::*;

#[cfg(windows)]
pub(crate) fn start_mcp(build: &str, console: Console, cfg: &victory_core::Config) -> Option<victory_mcp::Bridge> {
    if std::env::var_os("VICTORY_MCP").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return None;
    }
    let instance = match std::env::var("VICTORY_MCP_INSTANCE") {
        Ok(instance) => instance,
        Err(std::env::VarError::NotPresent) => victory_mcp::DEFAULT_INSTANCE.to_owned(),
        Err(error) => {
            eprintln!("VIctory MCP: invalid VICTORY_MCP_INSTANCE: {error}");
            return None;
        }
    };
    let info = victory_mcp::GameInfo {
        build: build.to_owned(),
        console: match console { Console::SeriesS => "series-s", Console::SeriesX => "series-x" },
        diagnostics: cfg!(feature = "diagnostics"),
    };
    let capture_config = std::path::absolute(&cfg.data_dir)
        .map(|data_dir| victory_core::Config { data_dir, ..cfg.clone() });
    let screenshot = move || {
        let output_error = |error: &dyn std::fmt::Display| {
            victory_mcp::ToolError::new("screenshot_output", error.to_string())
        };
        let config = capture_config.as_ref().map_err(|error| output_error(error))?;
        let directory = config.data_subdir("mcp/screenshots").map_err(|error| output_error(&error))?;
        let saved = victory_gpu::screenshot::capture_next(directory, victory_mcp::SCREENSHOT_TIMEOUT)
            .map_err(|error| {
                let code = match error.kind() {
                    std::io::ErrorKind::TimedOut => "screenshot_timeout",
                    std::io::ErrorKind::WouldBlock => "screenshot_busy",
                    _ => "screenshot_failed",
                };
                victory_mcp::ToolError::new(code, error.to_string())
            })?;
        Ok(victory_mcp::GameScreenshot {
            path: saved.path.display().to_string(), frame: saved.frame,
            width: saved.width, height: saved.height,
        })
    };
    match victory_mcp::Bridge::start_with_screenshot(&instance, info, screenshot) {
        Ok(bridge) => {
            println!("MCP            local instance {instance}");
            Some(bridge)
        }
        Err(error) => {
            eprintln!("VIctory MCP: could not open the local bridge: {error}");
            None
        }
    }
}
