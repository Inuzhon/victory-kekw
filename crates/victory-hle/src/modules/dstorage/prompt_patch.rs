//! PlayStation labels over the original UI archive's read buffer. The
//! replacement is built from the local installation and kept in this process.

use std::fs::File;
use std::os::windows::fs::FileExt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

static PROMPTS: OnceLock<Patch> = OnceLock::new();

pub(super) struct Patch {
    offset: u64,
    original: blake3::Hash,
    replacement: Vec<u8>,
    used: AtomicBool,
}

/// Install one same-length replacement before the title opens its files.
pub fn install(offset: u64, original: &[u8], replacement: Vec<u8>) -> bool {
    if original.is_empty() || original.len() != replacement.len()
        || offset.checked_add(original.len() as u64).is_none()
    {
        return false;
    }
    PROMPTS.set(Patch {
        offset,
        original: blake3::hash(original),
        replacement,
        used: AtomicBool::new(false),
    }).is_ok()
}

pub(super) fn for_file(path: &str, file: &File) -> Option<&'static Patch> {
    let patch = PROMPTS.get()?;
    let name = path.rsplit(['\\', '/']).next()?;
    if !name.eq_ignore_ascii_case("data.rpf") {
        return None;
    }
    if !patch.matches(file) {
        tracing::warn!(path, offset = patch.offset, "PlayStation prompt source differs from the original range");
        return None;
    }
    Some(patch)
}

impl Patch {
    fn matches(&self, file: &File) -> bool {
        let mut bytes = vec![0; self.replacement.len()];
        let mut done = 0;
        while done < bytes.len() {
            match file.seek_read(&mut bytes[done..], self.offset + done as u64) {
                Ok(0) | Err(_) => return false,
                Ok(n) => done += n,
            }
        }
        blake3::hash(&bytes) == self.original
    }

    pub(super) fn apply(&self, offset: u64, out: &mut [u8]) {
        let start = self.offset.max(offset);
        let end = (self.offset + self.replacement.len() as u64).min(offset.saturating_add(out.len() as u64));
        if start >= end {
            return;
        }
        out[(start - offset) as usize..(end - offset) as usize].copy_from_slice(
            &self.replacement[(start - self.offset) as usize..(end - self.offset) as usize],
        );
        if !self.used.swap(true, Ordering::Relaxed) {
            tracing::info!(offset = self.offset, read_at = offset, read_len = out.len(),
                "PlayStation prompt bytes served");
        }
    }
}

#[cfg(test)]
mod tests;
