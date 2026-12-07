//! Repository maintenance. Run with `cargo xtask <command>`.

mod policy;
mod mods;
mod layout;

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Build the game and its Palmhook-compatible Lua DLL for Play-Optimized.
    Mods {
        /// Install the original Palmhook hello sample in the active player's mod folder.
        #[arg(long)]
        hello: bool,
    },
    /// Enforce the asset policy: the repository holds only small text files
    /// we wrote. Checks tracked and untracked-but-not-ignored files.
    Policy {
        /// Check only what is staged for commit (used by the pre-commit hook).
        #[arg(long)]
        staged: bool,
    },
    /// Point git at .githooks/ so every commit runs the policy check.
    InstallHooks,
    /// Report source files over the soft line target, or fail over the hard cap.
    Layout {
        /// Fail when a production file is over the hard cap.
        #[arg(long)]
        check: bool,
        /// Report files at or over this many lines.
        #[arg(long, default_value_t = layout::SOFT)]
        min: usize,
    },
}

fn main() -> Result<()> {
    let root = workspace_root();
    match Cli::parse().command {
        Cmd::Mods { hello } => mods::build(&root, hello),
        Cmd::Policy { staged } => policy::run(&root, staged),
        Cmd::Layout { check, min } => layout::run(&root, check, min),
        Cmd::InstallHooks => {
            let status = Command::new("git")
                .args(["config", "core.hooksPath", ".githooks"])
                .current_dir(&root)
                .status()
                .context("running git")?;
            anyhow::ensure!(
                status.success(),
                "git config failed (is this a git repository?)"
            );
            println!("hooks installed: commits now run `cargo xtask policy --staged`");
            Ok(())
        }
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .into()
}
