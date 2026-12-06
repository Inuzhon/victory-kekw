//! Local DXIL replacements, using the original translation's bindings.
//! The file naming and the PSV resource check follow LARP (6ec5cf2,
//! GPL-3.0-or-later). VIctory also matches the exact original host DXIL,
//! since the bindless heap layout depends on the translation.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use victory_shader::{Container, DxilProgram, FourCC, ShaderKind};

const MAX_DXIL: u64 = 16 << 20;

type Index = HashMap<String, HashMap<String, PathBuf>>;
static INDEX: OnceLock<Option<Index>> = OnceLock::new();

fn index(dir: &Path) -> std::io::Result<Index> {
    let mut index = Index::new();
    for entry in dir.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((hash, stage)) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".dxil"))
            .and_then(|n| n.split_once('.'))
        else {
            continue;
        };
        if hash.len() == 16
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && matches!(stage, "compute" | "vertex" | "pixel" | "mesh")
        {
            index
                .entry(stage.to_owned())
                .or_default()
                .insert(hash.to_owned(), entry.path());
        }
    }
    Ok(index)
}

fn configured() -> Option<&'static Index> {
    INDEX.get_or_init(|| {
        let dir = PathBuf::from(std::env::var_os("VICTORY_SHADER_REPLACE").filter(|p| !p.is_empty() && p != "0")?);
        match index(&dir) {
            Ok(index) => {
                let count: usize = index.values().map(HashMap::len).sum();
                tracing::info!(folder = %dir.display(), count, "shader replacement folder indexed");
                Some(index)
            }
            Err(error) => {
                tracing::warn!(folder = %dir.display(), %error, "shader replacement folder unreadable; using translations");
                None
            }
        }
    }).as_ref()
}

pub(super) fn shader(hash: &str, stage: &str, original: &[u8]) -> Option<Vec<u8>> {
    let path = configured()?.get(stage)?.get(hash)?;
    match load(path, original) {
        Ok(bytes) => {
            tracing::info!(hash, stage, file = %path.display(), "shader replacement matched the VIctory translation");
            Some(bytes)
        }
        Err(reason) => {
            tracing::warn!(hash, stage, file = %path.display(), %reason, "shader replacement refused; using translation");
            None
        }
    }
}

fn load(path: &Path, original: &[u8]) -> Result<Vec<u8>, String> {
    let baseline = path.with_extension("base.dxil");
    if read(&baseline, (original.len() as u64).min(MAX_DXIL))? != original {
        return Err("the baseline differs from this VIctory translation".to_owned());
    }
    let replacement = read(path, MAX_DXIL)?;
    compatible(original, &replacement).map_err(str::to_owned)?;
    Ok(replacement)
}

fn read(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{}: more than {limit} bytes", path.display()));
    }
    Ok(bytes)
}

/// Checks a local candidate against a VIctory host translation without opening a device.
pub fn check_files(original: &Path, replacement: &Path) -> Result<(), String> {
    compatible(&read(original, MAX_DXIL)?, &read(replacement, MAX_DXIL)?).map_err(str::to_owned)
}

fn compatible(original: &[u8], replacement: &[u8]) -> Result<(), &'static str> {
    let candidate = Container::parse(replacement).map_err(|_| "invalid replacement container")?;
    let original = Container::parse(original).map_err(|_| "invalid original container")?;
    if word(replacement, 24) != Some(replacement.len() as u32) || candidate.digest == [0; 16] {
        return Err("expected a complete, signed DXIL container");
    }
    if candidate.part(FourCC::RTS0).is_some() {
        return Err("the replacement embeds a root signature");
    }
    let program = |c: &Container<'_>| {
        let program = DxilProgram::parse(c.part(FourCC::DXIL)?.data).ok()?;
        program
            .is_standard_layout()
            .then_some((program.kind, program.shader_model))
    };
    let (kind, model) = program(&original).ok_or("expected an original PC DXIL program")?;
    if program(&candidate) != Some((kind, model)) {
        return Err("the replacement's shader stage or model differs from the original");
    }
    let old = Psv::parse(&original).ok_or("invalid original PSV0")?;
    let new = Psv::parse(&candidate).ok_or("invalid replacement PSV0")?;
    let same_dispatch = old.info[36..48] == new.info[36..48];
    let same_layout = match kind {
        ShaderKind::Compute => same_dispatch,
        ShaderKind::Vertex => old.info[0] == new.info[0],
        ShaderKind::Pixel => old.info[..2] == new.info[..2],
        ShaderKind::Mesh => {
            same_dispatch
                && old.info[8..16] == new.info[8..16]
                && old.info[26..28] == new.info[26..28]
        }
        _ => return Err("this shader stage does not support replacement"),
    };
    if !same_layout {
        return Err("the replacement changes the dispatch or graphics layout");
    }
    if old.info[24..26] != new.info[24..26] {
        return Err("the replacement changes the shader stage or uses ViewID differently");
    }
    for binding in new.bindings.chunks_exact(new.binding_size) {
        let first = word(binding, 8);
        let last = word(binding, 12);
        let covers = |other: &[u8]| {
            binding[..8] == other[..8]
                && first <= last
                && word(other, 8) <= first
                && word(other, 12) >= last
                && binding[16..24] == other[16..24]
        };
        if !old.bindings.chunks_exact(old.binding_size).any(covers) {
            return Err("the replacement needs a resource binding absent from the original");
        }
    }
    if kind != ShaderKind::Compute && !old.same_signatures(&new) {
        return Err("the replacement changes the input, output or interpolation signature");
    }
    Ok(())
}

/// PSV runtime info v2 or newer and resource-bind info v1 or newer.
struct Psv<'a> {
    info: &'a [u8],
    bindings: &'a [u8],
    binding_size: usize,
    signatures: &'a [u8],
}

impl<'a> Psv<'a> {
    fn parse(container: &Container<'a>) -> Option<Self> {
        let mut data = container.part(FourCC::PSV0)?.data;
        let info_size = count(&mut data)?;
        let (info, mut data) = data.split_at_checked(info_size)?;
        let count = count(&mut data)?;
        let binding_size = if count == 0 {
            24
        } else {
            take_count(&mut data, 24)?
        };
        let (bindings, signatures) = data.split_at_checked(count.checked_mul(binding_size)?)?;
        (info.len() >= 48).then_some(Self {
            info,
            bindings,
            binding_size,
            signatures,
        })
    }

    fn same_signatures(&self, other: &Self) -> bool {
        let counts = &self.info[28..31];
        if counts != &other.info[28..31] {
            return false;
        }
        let count = counts.iter().map(|&n| usize::from(n)).sum();
        let Some(a) = Signatures::parse(self.signatures, count) else {
            return false;
        };
        let Some(b) = Signatures::parse(other.signatures, count) else {
            return false;
        };
        a.records
            .chunks_exact(a.stride)
            .zip(b.records.chunks_exact(b.stride))
            .all(|(left, right)| {
                // Same rows, registers, component type, interpolation and stream.
                // Dynamic indexing and dependency masks describe the implementation.
                left[8..14] == right[8..14]
                    && left[14] & 0x30 == right[14] & 0x30
                    && a.indices(left)
                        .is_some_and(|indices| Some(indices) == b.indices(right))
                    && (left[11] != 0
                        || a.name(left)
                            .zip(b.name(right))
                            .is_some_and(|(x, y)| x.eq_ignore_ascii_case(y)))
            })
    }
}

struct Signatures<'a> {
    strings: &'a [u8],
    indices: &'a [u8],
    records: &'a [u8],
    stride: usize,
}

impl<'a> Signatures<'a> {
    fn parse(mut data: &'a [u8], elements: usize) -> Option<Self> {
        let strings_len = count(&mut data)?;
        let (strings, mut data) = data.split_at_checked(strings_len)?;
        let indices_len = count(&mut data)?.checked_mul(4)?;
        let (indices, mut data) = data.split_at_checked(indices_len)?;
        let stride = if elements == 0 {
            16
        } else {
            take_count(&mut data, 16)?
        };
        let records = data.get(..elements.checked_mul(stride)?)?;
        Some(Self {
            strings,
            indices,
            records,
            stride,
        })
    }

    fn indices(&self, record: &[u8]) -> Option<&[u8]> {
        let start = (word(record, 4)? as usize).checked_mul(4)?;
        self.indices
            .get(start..start.checked_add(usize::from(record[8]) * 4)?)
    }

    fn name(&self, record: &[u8]) -> Option<&[u8]> {
        let tail = self.strings.get(word(record, 0)? as usize..)?;
        tail.get(..tail.iter().position(|&b| b == 0)?)
    }
}

fn word(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn count(data: &mut &[u8]) -> Option<usize> {
    let n = word(data, 0)? as usize;
    *data = &data[4..];
    Some(n)
}

fn take_count(data: &mut &[u8], minimum: usize) -> Option<usize> {
    count(data).filter(|&n| n >= minimum)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic container metadata for the compatibility checks.
    fn compute(threads: u32, registers: &[u32]) -> Vec<u8> {
        let dxil = [
            0x0005_0066u32,
            7,
            u32::from_le_bytes(*b"DXIL"),
            0x106,
            16,
            4,
            0xdec0_4342,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
        let mut info = [0u8; 48];
        info[24] = 5;
        info[36..40].copy_from_slice(&threads.to_le_bytes());
        info[40] = 1;
        info[44] = 1;
        let mut psv = Vec::from(48u32.to_le_bytes());
        psv.extend(info);
        psv.extend((registers.len() as u32).to_le_bytes());
        if !registers.is_empty() {
            psv.extend(24u32.to_le_bytes());
            for &r in registers {
                psv.extend(
                    [7u32, 1, r, r, 11, 0]
                        .into_iter()
                        .flat_map(u32::to_le_bytes),
                );
            }
        }
        let mut bytes = victory_shader::dxbc::build(&[(FourCC::DXIL, &dxil), (FourCC::PSV0, &psv)]);
        bytes[4] = 1;
        bytes
    }

    #[test]
    fn shader_replacement_keeps_the_dispatch_and_resource_bindings() {
        let original = compute(64, &[1, 2]);
        assert!(compatible(&original, &compute(64, &[2])).is_ok());
        assert!(compatible(&original, &compute(32, &[2])).is_err());
        assert!(compatible(&original, &compute(64, &[3])).is_err());
        let mut truncated = compute(64, &[1]);
        truncated.pop();
        assert!(compatible(&original, &truncated).is_err());
    }

    #[test]
    fn shader_replacement_needs_its_exact_local_baseline() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("1111111111111111.compute.dxil");
        let baseline = file.with_extension("base.dxil");
        let replacement = compute(64, &[2]);
        let original = compute(64, &[1, 2]);
        std::fs::write(&file, &replacement).unwrap();
        assert!(load(&file, &original).is_err());
        std::fs::write(&baseline, compute(64, &[2, 1])).unwrap();
        assert!(load(&file, &original).is_err());
        std::fs::write(&baseline, &original).unwrap();
        assert_eq!(load(&file, &original).unwrap(), replacement);
        assert_eq!(index(folder.path()).unwrap()["compute"].len(), 1);
    }
}
