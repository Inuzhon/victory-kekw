use std::path::Path;

use anyhow::{Context, Result};

use crate::{Console, Unimplemented};

#[path = "native_1440p.rs"]
mod native_1440p;

#[path = "heap_budget.rs"]
mod heap_budget;

mod checks;
mod start;
mod mcp;
mod prompts;
mod watch;
mod late;
mod loader;
mod patches;

pub(crate) use checks::*;
pub(crate) use start::*;
pub(crate) use mcp::*;
pub(crate) use prompts::*;
pub(crate) use watch::*;
pub(crate) use late::*;
pub(crate) use loader::*;
pub(crate) use patches::*;

#[cfg(test)]
mod package_tests;

#[cfg(test)]
mod absent_tests;

#[cfg(all(test, windows))]
mod tests;

#[cfg(all(test, windows))]
mod startup_archive_tests;

#[cfg(test)]
mod cpu_check_tests;
