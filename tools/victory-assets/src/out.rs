//! Where derived data may go: never into a VIctory source tree (rule #1,
//! `docs/asset-policy.md` of the engine).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Checks `dir` and makes it. Refuses a folder inside the repository or any
/// other copy of it (the `.victory-root` marker).
pub fn prepare(dir: &Path) -> Result<PathBuf> {
    victory_core::ensure_outside_repo(dir)
        .with_context(|| format!("the output folder {}", dir.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    Ok(dir.to_path_buf())
}

/// The same check for a file to write into an existing folder.
pub fn check_file(path: &Path) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    victory_core::ensure_outside_repo(dir).with_context(|| format!("the output {}", path.display()))
}
