//! A model package supplies cooked blocks or a patched copy of one installed archive.
//! It has no executable entry point and uses the same restart-bound profile as Lua.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

pub(crate) const MANIFEST: &str = "model.json";
const MAX_MANIFEST: u64 = 1 << 20;
const MAX_BLOCK: u32 = 16 << 20;
const MAX_PACKAGE: u64 = 128 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    game_blake3: String,
    archive: PathBuf,
    #[serde(default)]
    blocks: Vec<BlockSpec>,
    patched_archive: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockSpec {
    offset: u64,
    source_bytes: u32,
    codec: Codec,
    original_blake3: String,
    file: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    Stored,
    Zlib,
}

pub struct ModelPack {
    pub archive: PathBuf,
    pub replacement: Replacement,
}

pub enum Replacement {
    Blocks(Vec<Block>),
    Archive(PathBuf),
}

pub struct Block {
    pub offset: u64,
    pub source_bytes: u32,
    pub codec: Codec,
    pub original_blake3: String,
    pub replacement: Vec<u8>,
}

impl ModelPack {
    pub fn load(folder: &Path, game_blake3: &str) -> Result<Self> {
        let root = folder.canonicalize()?;
        let manifest = read_member(&root, Path::new(MANIFEST), MAX_MANIFEST)?;
        let manifest: Manifest = serde_json::from_slice(&manifest).context("reading model.json")?;
        ensure!(manifest.game_blake3.eq_ignore_ascii_case(game_blake3), "model package targets another game build");
        ensure!(relative(&manifest.archive), "archive must be a relative path inside the game directory");
        ensure!(manifest.archive.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("rpf")), "model package must target an RPF archive");
        let replacement = match (manifest.version, manifest.patched_archive) {
            (1, None) => Replacement::Blocks(load_blocks(&root, manifest.blocks)?),
            (2, Some(path)) if manifest.blocks.is_empty() => {
                let path = checked_member(&root, &path)?;
                ensure!(path.file_name().zip(manifest.archive.file_name())
                    .is_some_and(|(patched, source)| patched.eq_ignore_ascii_case(source)),
                    "patched archive must have the same file name as the source");
                Replacement::Archive(path)
            }
            (1 | 2, _) => anyhow::bail!("invalid replacement for model package version {}", manifest.version),
            (version, _) => anyhow::bail!("unsupported model package version {version}"),
        };
        Ok(Self { archive: manifest.archive, replacement })
    }
}

fn load_blocks(root: &Path, mut specs: Vec<BlockSpec>) -> Result<Vec<Block>> {
    ensure!(!specs.is_empty(), "model package has no replacement blocks");
    specs.sort_unstable_by_key(|block| block.offset);
    let mut end = 0;
    let mut remaining = MAX_PACKAGE;
    let mut blocks = Vec::with_capacity(specs.len());
    for spec in specs {
        ensure!((1..=MAX_BLOCK).contains(&spec.source_bytes), "invalid source size at offset {}", spec.offset);
        ensure!(spec.offset >= end, "overlapping blocks at offset {}", spec.offset);
        end = spec.offset.checked_add(u64::from(spec.source_bytes)).context("source range overflow")?;
        let replacement = read_member(root, &spec.file, remaining.min(u64::from(MAX_BLOCK)))?;
        ensure!(!replacement.is_empty(), "empty model block at offset {}", spec.offset);
        ensure!(spec.codec != Codec::Stored || replacement.len() == spec.source_bytes as usize,
            "stored model block at offset {} must preserve its length", spec.offset);
        remaining -= replacement.len() as u64;
        blocks.push(Block {
            offset: spec.offset,
            source_bytes: spec.source_bytes,
            codec: spec.codec,
            original_blake3: spec.original_blake3,
            replacement,
        });
    }
    Ok(blocks)
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| matches!(part, Component::Normal(name) if !name.to_string_lossy().contains(':')))
}

fn checked_member(root: &Path, relative_path: &Path) -> Result<PathBuf> {
    ensure!(relative(relative_path), "model package paths must stay inside the package");
    let path = root.join(relative_path).canonicalize().with_context(|| format!("locating {}", relative_path.display()))?;
    ensure!(path.starts_with(root) && path.is_file(), "invalid model package file {}", relative_path.display());
    Ok(path)
}

fn read_member(root: &Path, relative_path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(checked_member(root, relative_path)?)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "{} exceeds the model package size limit", relative_path.display());
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_packages_check_the_build_and_resolve_members_inside_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("package");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("mesh.bin"), [1, 2, 3]).unwrap();
        std::fs::write(dir.path().join("outside.bin"), [4, 5, 6]).unwrap();
        let manifest = r#"{"version":1,"game_blake3":"target","archive":"pack/a.rpf","blocks":[
            {"offset":42,"source_bytes":3,"codec":"stored","original_blake3":"hash","file":"mesh.bin"}]}"#;
        std::fs::write(folder.join(MANIFEST), manifest).unwrap();
        let pack = ModelPack::load(&folder, "target").unwrap();
        assert_eq!(pack.archive, Path::new("pack/a.rpf"));
        let Replacement::Blocks(blocks) = pack.replacement else { panic!("expected a block package"); };
        assert_eq!(blocks[0].replacement, [1, 2, 3]);
        assert!(ModelPack::load(&folder, "another-build").is_err());
        std::fs::write(folder.join(MANIFEST), manifest.replace("mesh.bin", "../outside.bin")).unwrap();
        assert!(ModelPack::load(&folder, "target").is_err());
    }

    #[test]
    fn archive_replacement_requires_a_local_copy_with_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("levels.rpf"), b"replacement").unwrap();
        let manifest = r#"{"version":2,"game_blake3":"target","archive":"pack/levels.rpf","patched_archive":"levels.rpf"}"#;
        let path = dir.path().join(MANIFEST);
        std::fs::write(&path, manifest).unwrap();
        let pack = ModelPack::load(dir.path(), "target").unwrap();
        let Replacement::Archive(archive) = pack.replacement else { panic!("expected an archive package"); };
        assert_eq!(archive, dir.path().join("levels.rpf").canonicalize().unwrap());
        std::fs::write(&path, manifest.replace("\"patched_archive\":\"levels.rpf\"", "\"patched_archive\":\"../levels.rpf\"")).unwrap();
        assert!(ModelPack::load(dir.path(), "target").is_err());
        std::fs::write(&path, manifest.replace("pack/levels.rpf", "pack/other.rpf")).unwrap();
        assert!(ModelPack::load(dir.path(), "target").is_err());
    }
}
