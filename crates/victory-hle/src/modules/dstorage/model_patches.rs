//! Model packages supply a patched archive or replace the decoded results of
//! exact DirectStorage requests without changing their offsets or lengths.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};

use victory_mods::models::{Block, Codec, ModelPack, Replacement};
use victory_mods::{Catalog, Kind, Layout};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use super::{Request, ZLIB};

type ArchiveId = (u32, u32, u32);
static ARCHIVES: OnceLock<BTreeMap<ArchiveId, Arc<Archive>>> = OnceLock::new();
static REDIRECTS: OnceLock<BTreeMap<ArchiveId, ArchiveRedirect>> = OnceLock::new();

struct ArchiveRedirect {
    source: String,
    canonical_source: String,
    target: Vec<u16>,
    _target_file: File,
    reported: AtomicBool,
}

impl ArchiveRedirect {
    fn new(game_path: &Path, canonical_path: &Path, replacement: &Path, mut source: File) -> Result<Self, String> {
        let mut target = open_archive(replacement).map_err(|error| error.to_string())?;
        if archive_id(&target).filter(|id| Some(*id) != archive_id(&source)).is_none() {
            return Err("patched archive must be a separate identifiable file".into());
        }
        let len = |file: &File| file.metadata().map(|metadata| metadata.len()).map_err(|error| error.to_string());
        if len(&source)? != len(&target)? {
            return Err("patched archive must preserve the source length".into());
        }
        let mut source_header = [0; 64];
        let mut target_header = [0; 64];
        source.read_exact(&mut source_header).and_then(|_| target.read_exact(&mut target_header))
            .map_err(|error| format!("reading RPF9 headers: {error}"))?;
        if &source_header[..4] != b"9FPR" || source_header != target_header {
            return Err("patched archive must preserve the source RPF9 header".into());
        }
        Ok(Self {
            source: archive_path_key(&game_path.to_string_lossy()),
            canonical_source: archive_path_key(&canonical_path.to_string_lossy()),
            target: replacement.as_os_str().encode_wide().chain([0]).collect(),
            _target_file: target,
            reported: AtomicBool::new(false),
        })
    }
}

fn archive_path_key(path: &str) -> String {
    let path = path.replace('/', "\\").to_lowercase();
    if let Some(unc) = path.strip_prefix(r"\\?\unc\") {
        return format!(r"\\{unc}");
    }
    match path.strip_prefix(r"\\?\") {
        Some(plain) => plain.to_owned(),
        None => path,
    }
}

fn open_archive(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)
}

pub(super) struct Archive {
    // Keep write and delete sharing disabled after verifying the source ranges.
    original: File,
    blocks: BTreeMap<u64, Block>,
    reported: AtomicBool,
}

impl Archive {
    pub(super) fn new(path: &Path) -> std::io::Result<Self> {
        let original = open_archive(path)?;
        Ok(Self { original, blocks: BTreeMap::new(), reported: AtomicBool::new(false) })
    }

    pub(super) fn add(&mut self, blocks: Vec<Block>) -> Result<(), String> {
        for block in &blocks {
            let end = block.offset + u64::from(block.source_bytes);
            if self.blocks.range(..end).next_back().is_some_and(|(_, earlier)| {
                earlier.offset + u64::from(earlier.source_bytes) > block.offset
            }) {
                return Err(format!("conflicts with another model package at offset {}", block.offset));
            }
            self.verify(block)?;
        }
        self.blocks.extend(blocks.into_iter().map(|block| (block.offset, block)));
        Ok(())
    }

    fn verify(&mut self, block: &Block) -> Result<(), String> {
        let expected = blake3::Hash::from_hex(&block.original_blake3)
            .map_err(|error| format!("invalid source hash at offset {}: {error}", block.offset))?;
        let mut bytes = vec![0; block.source_bytes as usize];
        self.original.seek(SeekFrom::Start(block.offset))
            .and_then(|_| self.original.read_exact(&mut bytes))
            .map_err(|error| format!("reading source at offset {}: {error}", block.offset))?;
        if blake3::hash(&bytes) != expected {
            return Err(format!("source hash differs at offset {}", block.offset));
        }
        Ok(())
    }

    pub(super) fn replacement(&self, request: &Request) -> Option<&[u8]> {
        let block = self.blocks.get(&request.offset)?;
        let (codec, len) = if request.options & ZLIB != 0 {
            (Codec::Zlib, request.destination_size)
        } else {
            (Codec::Stored, request.source_size)
        };
        if block.codec != codec || request.source_size != block.source_bytes || len as usize != block.replacement.len() {
            return None;
        }
        if !self.reported.swap(true, Ordering::Relaxed) {
            tracing::info!(offset = request.offset, source_bytes = request.source_size, bytes = len,
                "dstorage: first model replacement served");
        }
        Some(&block.replacement)
    }
}

pub fn install(game_dir: &Path, game_blake3: &str) {
    let catalog = match Layout::current().and_then(Catalog::discover) {
        Ok(catalog) => catalog,
        Err(error) => {
            tracing::warn!(%error, "could not read model package profile");
            return;
        }
    };
    let mut enabled = catalog.packages.iter().filter(|pkg| pkg.kind == Kind::Model && pkg.enabled).peekable();
    if enabled.peek().is_none() {
        return;
    }
    let root = match game_dir.canonicalize() {
        Ok(root) => root,
        Err(error) => {
            tracing::warn!(%error, "could not locate the game directory for model packages");
            return;
        }
    };
    let mut archives = BTreeMap::new();
    let mut redirects = BTreeMap::new();
    for package in enabled {
        match ModelPack::load(&package.path, game_blake3)
            .map_err(|error| format!("{error:#}"))
            .and_then(|pack| add_pack(&mut archives, &mut redirects, game_dir, &root, pack))
        {
            Ok(()) => tracing::info!(model = %package.name, "model replacement ready"),
            Err(error) => tracing::warn!(model = %package.name, %error, "skipping model package"),
        }
    }
    let _ = ARCHIVES.set(archives.into_iter().map(|(path, archive)| (path, Arc::new(archive))).collect());
    let _ = REDIRECTS.set(redirects);
}

fn add_pack(
    archives: &mut BTreeMap<ArchiveId, Archive>,
    redirects: &mut BTreeMap<ArchiveId, ArchiveRedirect>,
    game_dir: &Path,
    root: &Path,
    pack: ModelPack,
) -> Result<(), String> {
    let path = root.join(&pack.archive).canonicalize().map_err(|error| error.to_string())?;
    if !path.starts_with(root) || !path.is_file() {
        return Err("source archive must stay inside the game directory".into());
    }
    let mut archive = Archive::new(&path).map_err(|error| error.to_string())?;
    let id = archive_id(&archive.original).ok_or("could not identify the source archive")?;
    if redirects.contains_key(&id) {
        return Err("another model package redirects this archive".into());
    }
    let blocks = match pack.replacement {
        Replacement::Blocks(blocks) => blocks,
        Replacement::Archive(replacement) => {
            if archives.contains_key(&id) {
                return Err("another model package replaces DirectStorage blocks in this archive".into());
            }
            let game_path = std::path::absolute(game_dir.join(pack.archive)).map_err(|error| error.to_string())?;
            let redirect = ArchiveRedirect::new(&game_path, &path, &replacement, archive.original)?;
            redirects.insert(id, redirect);
            return Ok(());
        }
    };
    if let Some(archive) = archives.get_mut(&id) {
        archive.add(blocks)?;
    } else {
        archive.add(blocks)?;
        archives.insert(id, archive);
    }
    Ok(())
}

pub(in crate::modules) fn redirect_archive(host_path: &[u16]) -> Option<Vec<u16>> {
    let redirects = REDIRECTS.get().filter(|redirects| !redirects.is_empty())?;
    let path = archive_path_key(&String::from_utf16_lossy(host_path.strip_suffix(&[0])?));
    let redirect = redirects.values().find(|item| item.source == path || item.canonical_source == path)?;
    if !redirect.reported.swap(true, Ordering::Relaxed) {
        tracing::info!(archive = %path, "model archive redirected");
    }
    Some(redirect.target.clone())
}

fn archive_id(file: &File) -> Option<ArchiveId> {
    let information = super::file_information(file)?;
    Some((information.dwVolumeSerialNumber, information.nFileIndexHigh, information.nFileIndexLow))
}

pub(super) fn for_file(path: &str, file: &File) -> Option<Arc<Archive>> {
    let archives = ARCHIVES.get().filter(|archives| !archives.is_empty())?;
    if !Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("rpf")) {
        return None;
    }
    archives.get(&archive_id(file)?).cloned()
}
