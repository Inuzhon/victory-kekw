//! The title's shader containers, by the names their SGD5 records carry.
//!
//! The runtime names a shader by the first 16 hex digits of the BLAKE3 of its
//! container (`Vs 1a567ae8e69216cd`); the title's own name for it
//! (`PS_ClearMulti4_f05fef9c_Wrapped`) sits in the SGD5 record around it. This
//! module ties the two together: an index of every container in the title's
//! files, and the bytes, listing and DXIL of one of them.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use victory_game::sgd5;
use victory_shader::gfx10::{self, Instruction};
use victory_shader::native::StageIo;
use victory_shader::{Container, DxilProgram, FourCC, HwStage, NativeProgram, native_programs};

use crate::json;

/// Files above this size are not scanned (they are read whole).
pub const MAX_FILE: u64 = 2 << 30;

/// The first line of an index file.
pub const HEADER: &str = "# victory-assets shaders v1: hash16, stages, family, name, carrier, offset, size, kind, flags";

/// One native program of a container.
#[derive(Clone, Debug)]
pub struct Program {
    pub stage: &'static str,
    pub bytes: usize,
    pub wave64: bool,
    pub io: String,
}

/// A container found in a carrier.
#[derive(Clone, Debug)]
pub struct Entry {
    /// BLAKE3 of the container, 64 hex digits; the runtime names a shader by
    /// the first 16.
    pub hash: String,
    pub carrier: PathBuf,
    /// The SGD5 marker for a packed record, the `DXBC` for a raw one.
    pub offset: usize,
    pub packed: bool,
    /// The SGD5 record's kind byte, when packed.
    pub kind: Option<u8>,
    pub name: Option<String>,
    /// The container's size unpacked.
    pub size: usize,
    pub programs: Vec<Program>,
    pub dxil_part: bool,
    pub bitcode: Option<String>,
    pub native_error: Option<String>,
}

/// A line of the index: what a search works on.
#[derive(Clone, Debug)]
pub struct Row {
    pub hash16: String,
    pub stages: String,
    pub family: String,
    pub name: String,
    pub carrier: PathBuf,
    pub offset: usize,
    pub size: usize,
    pub kind: String,
    pub flags: String,
}

enum Source<'a> {
    Packed(sgd5::Record<'a>),
    Raw { offset: usize, data: &'a [u8] },
}

/// The packed records of SGD5 data and every container stored as it is,
/// found by its magic (as `victory shaders` finds them).
fn sources(data: &[u8]) -> Vec<Source<'_>> {
    let mut out = Vec::new();
    if sgd5::is_sgd5(data) {
        out.extend(sgd5::records(data).map(Source::Packed));
    }
    out.extend(memchr::memmem::find_iter(data, b"DXBC").filter_map(|offset| {
        let tail = &data[offset..];
        let size = u32::from_le_bytes(tail.get(0x18..0x1c)?.try_into().ok()?) as usize;
        let data = tail.get(..size)?;
        Container::parse(data).ok()?;
        Some(Source::Raw { offset, data })
    }));
    out
}

pub fn stage_name(stage: HwStage) -> &'static str {
    match stage {
        HwStage::Ls => "Ls",
        HwStage::Hs => "Hs",
        HwStage::Es => "Es",
        HwStage::Gs => "Gs",
        HwStage::Vs => "Vs",
        HwStage::Ps => "Ps",
        HwStage::Ms => "Ms",
        HwStage::Cs => "Cs",
    }
}

fn io_summary(io: &StageIo) -> String {
    match io {
        StageIo::None => String::new(),
        StageIo::Vs { inputs, outputs } => format!("{} in, {} out", inputs.len(), outputs.len()),
        StageIo::Ps { inputs, .. } => format!("{} in", inputs.len()),
        StageIo::Cs(c) => format!("threads {}x{}x{}", c.threads[0], c.threads[1], c.threads[2]),
        StageIo::Ms(m) => format!(
            "threads {}, {} vertices, {} primitives, topology {}",
            m.threads, m.max_vertices, m.max_primitives, m.topology
        ),
    }
}

fn program(n: &NativeProgram) -> Program {
    Program {
        stage: stage_name(n.stage),
        bytes: n.code.len(),
        wave64: n.wave64,
        io: io_summary(&n.io),
    }
}

/// What a container's parts say, as far as they are read.
struct Described {
    programs: Vec<Program>,
    dxil_part: bool,
    bitcode: Option<String>,
    native_error: Option<String>,
}

fn describe(bytes: &[u8]) -> Result<Described> {
    let container = Container::parse(bytes).map_err(|e| anyhow!("{e}"))?;
    let dxil = container.part(FourCC::DXIL).or(container.part(FourCC::ACCC));
    let bitcode = dxil
        .and_then(|p| DxilProgram::parse(p.data).ok())
        .map(|p| format!("sm{}.{} {} B", p.shader_model.0, p.shader_model.1, p.bitcode.len()));
    let (programs, native_error) = match dxil.map(|p| native_programs(p.data)) {
        Some(Ok(list)) => (list.iter().map(program).collect(), None),
        Some(Err(e)) => (Vec::new(), Some(e.to_string())),
        None => (Vec::new(), None),
    };
    Ok(Described { programs, dxil_part: dxil.is_some(), bitcode, native_error })
}

/// The files to scan: those given, and the title's executable and shader
/// archive beside each game folder (the `--game` one, else `VICTORY_GAME_DIR`).
pub fn carriers(game: Option<&Path>, extra: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = extra.to_vec();
    let dir = game
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("VICTORY_GAME_DIR").map(PathBuf::from));
    if let Some(dir) = dir {
        for name in ["game_scarlett_master.exe", "shaders.rpf"] {
            let path = dir.join(name);
            if path.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        bail!(
            "no files to scan: pass --game <the title's folder> or --carrier <file>, \
             or set VICTORY_GAME_DIR"
        );
    }
    Ok(out)
}

/// Every container in the carriers, by family, name and hash.
pub fn scan(carriers: &[PathBuf]) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    for carrier in carriers {
        let meta = std::fs::metadata(carrier).with_context(|| format!("reading {}", carrier.display()))?;
        if meta.len() > MAX_FILE {
            eprintln!("skipping {}: {} bytes", carrier.display(), meta.len());
            continue;
        }
        let data = std::fs::read(carrier).with_context(|| format!("reading {}", carrier.display()))?;
        for source in sources(&data) {
            let (offset, packed, kind, name, bytes) = match source {
                Source::Packed(r) => match r.unpack() {
                    Some(bytes) => (r.offset, true, Some(r.kind), r.name.map(str::to_owned), bytes),
                    None => {
                        eprintln!("corrupt record {}@{:#x}", carrier.display(), r.offset);
                        continue;
                    }
                },
                Source::Raw { offset, data } => (offset, false, None, None, data.to_vec()),
            };
            let Described { programs, dxil_part, bitcode, native_error } = describe(&bytes)
                .with_context(|| format!("container {}@{:#x}", carrier.display(), offset))?;
            out.push(Entry {
                hash: blake3::hash(&bytes).to_hex().to_string(),
                carrier: carrier.clone(),
                offset,
                packed,
                kind,
                name,
                size: bytes.len(),
                programs,
                dxil_part,
                bitcode,
                native_error,
            });
        }
    }
    out.sort_by(|a, b| {
        let (ra, rb) = (a.row(), b.row());
        (ra.family.to_ascii_lowercase(), ra.name.to_ascii_lowercase(), &a.hash)
            .cmp(&(rb.family.to_ascii_lowercase(), rb.name.to_ascii_lowercase(), &b.hash))
    });
    Ok(out)
}

/// What a name has in common with its variants: `PS_ClearMulti4_f05fef9c_Wrapped`
/// is of the family `PS_ClearMulti4`.
pub fn family(name: &str) -> String {
    let base = name.strip_suffix("_Wrapped").unwrap_or(name);
    if base.is_empty() {
        return name.to_owned();
    }
    match base.rsplit_once('_') {
        Some((head, tail))
            if !head.is_empty() && tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            head.to_owned()
        }
        _ => base.to_owned(),
    }
}

impl Entry {
    pub fn row(&self) -> Row {
        let mut flags = vec![if self.packed { "packed" } else { "raw" }];
        if self.bitcode.is_some() {
            flags.push("bitcode");
        }
        if !self.dxil_part {
            flags.push("no-dxil");
        }
        if self.native_error.is_some() {
            flags.push("native-error");
        }
        Row {
            hash16: self.hash[..16].to_owned(),
            stages: if self.programs.is_empty() {
                "-".into()
            } else {
                self.programs.iter().map(|p| p.stage).collect::<Vec<_>>().join("+")
            },
            family: self.name.as_deref().map_or_else(|| "?".into(), family),
            name: self.name.clone().unwrap_or_else(|| "-".into()),
            carrier: self.carrier.clone(),
            offset: self.offset,
            size: self.size,
            kind: self.kind.map_or_else(|| "-".into(), |k| format!("{k:#04x}")),
            flags: flags.join(","),
        }
    }

    fn json(&self) -> String {
        let programs = self
            .programs
            .iter()
            .map(|p| {
                format!(
                    "{{{}}}",
                    [
                        json::field("stage", &json::string(p.stage)),
                        json::field("bytes", &p.bytes.to_string()),
                        json::field("wave64", &p.wave64.to_string()),
                        json::field("io", &json::string(&p.io)),
                    ]
                    .join(",")
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        [
            json::field("hash", &json::string(&self.hash)),
            json::field("hash16", &json::string(&self.hash[..16])),
            json::field("name", &json::opt(&self.name)),
            json::field("family", &json::string(&self.row().family)),
            json::field("carrier", &json::string(&self.carrier.to_string_lossy())),
            json::field("offset", &self.offset.to_string()),
            json::field("size", &self.size.to_string()),
            json::field("packed", &self.packed.to_string()),
            json::field("kind", &self.kind.map_or("null".into(), |k| k.to_string())),
            json::field("dxil_part", &self.dxil_part.to_string()),
            json::field("bitcode", &json::opt(&self.bitcode)),
            json::field("programs", &format!("[{programs}]")),
            json::field("native_error", &json::opt(&self.native_error)),
        ]
        .join(",")
    }
}

/// Writes `shaders.tsv` (and `shaders.json` unless `no_json`) into `dir`.
pub fn write_index(entries: &[Entry], dir: &Path, no_json: bool) -> Result<(PathBuf, Option<PathBuf>)> {
    let tsv = dir.join("shaders.tsv");
    let mut text = String::from(HEADER);
    text.push('\n');
    for entry in entries {
        text.push_str(&entry.row().line());
        text.push('\n');
    }
    std::fs::write(&tsv, text).with_context(|| format!("writing {}", tsv.display()))?;
    let mut written = None;
    if !no_json {
        let path = dir.join("shaders.json");
        let mut text = String::from("[\n");
        for (i, entry) in entries.iter().enumerate() {
            text.push('{');
            text.push_str(&entry.json());
            text.push('}');
            text.push_str(if i + 1 < entries.len() { ",\n" } else { "\n" });
        }
        text.push_str("]\n");
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        written = Some(path);
    }
    Ok((tsv, written))
}

impl Row {
    /// The line of the index file, without its end.
    pub fn line(&self) -> String {
        [
            self.hash16.as_str(),
            self.stages.as_str(),
            self.family.as_str(),
            self.name.as_str(),
            &self.carrier.to_string_lossy(),
            &self.offset.to_string(),
            &self.size.to_string(),
            self.kind.as_str(),
            self.flags.as_str(),
        ]
        .join("\t")
    }

    /// The header of the columns, for output meant to be read.
    pub fn columns() -> &'static str {
        "hash16\tstages\tfamily\tname\tcarrier\toffset\tsize\tkind\tflags"
    }

    /// Whether `term` is part of the name, the family, the carrier or the
    /// hash (a prefix of the 16 digits, or the whole 64).
    pub fn matches(&self, term: &str) -> bool {
        let t = term.to_ascii_lowercase();
        let hash = if t.len() == 64 { &t[..16] } else { &t[..] };
        self.name.to_ascii_lowercase().contains(&t)
            || self.family.to_ascii_lowercase().contains(&t)
            || self.carrier.to_string_lossy().to_ascii_lowercase().contains(&t)
            || (hash.len() >= 4 && self.hash16.starts_with(hash))
            || self.stages.split('+').any(|s| s.eq_ignore_ascii_case(&t))
    }

    /// The container's bytes, read from where the index says they are.
    pub fn container(&self) -> Result<Vec<u8>> {
        let mut file = std::fs::File::open(&self.carrier)
            .with_context(|| format!("reading {}", self.carrier.display()))?;
        if self.packed() {
            let mut head = [0u8; 4];
            file.seek(SeekFrom::Start(self.offset as u64 - 4))?;
            file.read_exact(&mut head)?;
            let n = u32::from_le_bytes(head) as usize;
            let start = self.offset.saturating_sub(16);
            let mut window = vec![0u8; (self.offset - start) + n];
            file.seek(SeekFrom::Start(start as u64))?;
            file.read_exact(&mut window)?;
            let at = self.offset - start;
            let record = sgd5::records(&window)
                .find(|r| r.offset == at)
                .with_context(|| format!("no SGD5 record at {}@{:#x}", self.carrier.display(), self.offset))?;
            record
                .unpack()
                .with_context(|| format!("corrupt record at {}@{:#x}", self.carrier.display(), self.offset))
        } else {
            let mut bytes = vec![0u8; self.size];
            file.seek(SeekFrom::Start(self.offset as u64))?;
            file.read_exact(&mut bytes)?;
            Ok(bytes)
        }
    }

    pub fn packed(&self) -> bool {
        self.flags.split(',').any(|f| f == "packed")
    }

    /// The name a file of this container gets: its own, else `unnamed`.
    pub fn slug(&self) -> String {
        let base = if self.name == "-" { "unnamed".to_owned() } else { self.name.clone() };
        let mut out = String::with_capacity(base.len());
        for c in base.chars().take(96) {
            out.push(if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c } else { '_' });
        }
        out
    }
}

/// The rows of an index file written by [`write_index`].
pub fn load_index(path: &Path) -> Result<Vec<Row>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 9 {
            bail!("{}: line {} has {} columns, not 9", path.display(), n + 1, f.len());
        }
        let number = |column: usize, what: &str| -> Result<usize> {
            f[column]
                .parse::<usize>()
                .with_context(|| format!("{}: line {}: {what} is not a number", path.display(), n + 1))
        };
        out.push(Row {
            hash16: f[0].to_owned(),
            stages: f[1].to_owned(),
            family: f[2].to_owned(),
            name: f[3].to_owned(),
            carrier: PathBuf::from(f[4]),
            offset: number(5, "offset")?,
            size: number(6, "size")?,
            kind: f[7].to_owned(),
            flags: f[8].to_owned(),
        });
    }
    Ok(out)
}

/// The rows matching every term.
pub fn find<'a>(rows: &'a [Row], terms: &[String]) -> Vec<&'a Row> {
    rows.iter().filter(|r| terms.iter().all(|t| r.matches(t))).collect()
}

/// The one row `query` names: by hash, by name, or by the only match.
pub fn resolve<'a>(rows: &'a [Row], query: &str) -> Result<&'a Row> {
    let q = query.to_ascii_lowercase();
    let exact: Vec<&Row> = rows
        .iter()
        .filter(|r| r.hash16 == q || (q.len() == 64 && r.hash16 == q[..16]) || r.name.to_ascii_lowercase() == q)
        .collect();
    if let [one] = exact.as_slice() {
        return Ok(one);
    }
    let found = find(rows, std::slice::from_ref(&query.to_owned()));
    match found.as_slice() {
        [one] => Ok(one),
        [] => bail!("no shader matches {query:?}"),
        many => {
            let mut text = format!("{query:?} matches {} shaders; name one by its hash:\n", many.len());
            for r in many.iter().take(20) {
                text.push_str(&r.line());
                text.push('\n');
            }
            bail!(text)
        }
    }
}

fn format_instruction(i: &Instruction, wave64: bool) -> String {
    let words: Vec<_> = i.words.iter().map(|w| format!("{w:08X}")).collect();
    let text = match i.name() {
        Some(_) => i.text(wave64),
        None => format!("<{:?} {:#x}>", i.encoding, i.opcode),
    };
    format!("    {:06x}: {:<44} {text}", i.offset, words.join(" "))
}

/// The listing of a program, as `victory shaders --disasm` prints it.
pub fn listing(n: &NativeProgram) -> Result<String> {
    let insts = gfx10::decode(&n.code).map_err(|e| anyhow!("{e}"))?;
    let mut out = String::new();
    for i in &insts {
        out.push_str(&format_instruction(i, n.wave64));
        out.push('\n');
    }
    Ok(out)
}

/// Everything known of one container, as text. With `isa`, each program's
/// instructions follow.
pub fn show(row: &Row, isa: bool) -> Result<String> {
    let bytes = row.container()?;
    let container = Container::parse(&bytes).map_err(|e| anyhow!("{e}"))?;
    let mut out = String::new();
    out.push_str(&format!("hash      {} (the runtime names it by {})\n", row.hash16, row.hash16));
    out.push_str(&format!("name      {}\n", row.name));
    out.push_str(&format!("family    {}\n", row.family));
    out.push_str(&format!(
        "where     {} @ {:#x} ({}, {} bytes)\n",
        row.carrier.display(),
        row.offset,
        if row.packed() { "an SGD5 record" } else { "stored as it is" },
        row.size
    ));
    out.push_str(&format!("sgd5 kind {}\n", row.kind));
    out.push_str("parts\n");
    for part in &container.parts {
        out.push_str(&format!("  {:?}  {} bytes at {:#x}\n", part.fourcc, part.data.len(), part.offset));
    }
    let dxil = container.part(FourCC::DXIL).or(container.part(FourCC::ACCC));
    if let Some(p) = dxil.and_then(|p| DxilProgram::parse(p.data).ok()) {
        out.push_str(&format!(
            "bitcode   {:?} sm{}.{} {} bytes, standard layout {}\n",
            p.kind,
            p.shader_model.0,
            p.shader_model.1,
            p.bitcode.len(),
            p.is_standard_layout()
        ));
    }
    match dxil.map(|p| native_programs(p.data)) {
        Some(Ok(list)) => {
            for n in &list {
                out.push_str(&format!(
                    "\nprogram {}  {} bytes  wave{}  {}\n",
                    stage_name(n.stage),
                    n.code.len(),
                    if n.wave64 { 64 } else { 32 },
                    io_summary(&n.io)
                ));
                for u in &n.used {
                    out.push_str(&format!(
                        "  reads {:?} {:?} register {} (root parameter {}, user data {})\n",
                        u.kind, u.root, u.lower_bound, u.slot, u.user_data
                    ));
                }
                if isa {
                    out.push_str(&listing(n)?);
                }
            }
        }
        Some(Err(e)) => out.push_str(&format!("native programs unreadable: {e}\n")),
        None => out.push_str("no native programs\n"),
    }
    Ok(out)
}

/// Writes a container's bytes into `dir` as `<name>__<hash16>.bin` and, as
/// asked, its listing (`.isa.txt`) and translated DXIL (`.<Stage>.dxil`).
/// Returns the files written.
pub fn dump(row: &Row, dir: &Path, isa: bool, dxil: bool, bindings: bool) -> Result<Vec<PathBuf>> {
    let bytes = row.container()?;
    let stem = format!("{}__{}", row.slug(), row.hash16);
    let mut written = Vec::new();
    let path = dir.join(format!("{stem}.bin"));
    crate::out::check_file(&path)?;
    std::fs::write(&path, &bytes).with_context(|| format!("writing {}", path.display()))?;
    written.push(path);
    if isa || dxil {
        let container = Container::parse(&bytes).map_err(|e| anyhow!("{e}"))?;
        let part = container.part(FourCC::DXIL).or(container.part(FourCC::ACCC));
        let programs = part
            .map(|p| native_programs(p.data))
            .transpose()
            .map_err(|e| anyhow!("{e}"))?
            .unwrap_or_default();
        if isa {
            let mut text = String::new();
            for n in &programs {
                text.push_str(&format!("; program {} wave{}\n", stage_name(n.stage), if n.wave64 { 64 } else { 32 }));
                text.push_str(&listing(n)?);
            }
            let path = dir.join(format!("{stem}.isa.txt"));
            crate::out::check_file(&path)?;
            std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
            written.push(path);
        }
        if dxil {
            // Same offline host settings as `victory translate`. Use the
            // runtime translator here, including its per-container lowering.
            if let Ok(limit) = std::env::var("VICTORY_VIEW_LIMIT") {
                victory_shader::emit::set_view_heap_limit(limit.parse().context("VICTORY_VIEW_LIMIT")?);
            }
            if let Ok(lanes) = std::env::var("VICTORY_HOST_MAX_WAVE") {
                victory_shader::emit::set_host_max_wave(lanes.parse().context("VICTORY_HOST_MAX_WAVE")?);
            }
            victory_shader::emit::set_view_remap(std::env::var_os("VICTORY_VIEW_REMAP").is_some_and(|v| v == "1"));
            match victory_shader::emit::translate(&bytes) {
                Ok(host) => {
                    let path = dir.join(format!("{stem}.{}.dxil", stage_name(host.stage)));
                    crate::out::check_file(&path)?;
                    std::fs::write(&path, &host.dxil).with_context(|| format!("writing {}", path.display()))?;
                    if bindings {
                        let info = path.with_extension("bindings.txt");
                        crate::out::check_file(&info)?;
                        std::fs::write(&info, binding_summary(&host)).with_context(|| format!("writing {}", info.display()))?;
                        written.push(info);
                    }
                    written.push(path);
                }
                Err(e) => eprintln!("{}: no DXIL: {e}", row.hash16),
            }
        }
    }
    Ok(written)
}

fn binding_summary(host: &victory_shader::emit::HostShader) -> String {
    let mut text = format!("user-dwords\t{}\n", host.user_data_dwords());
    for data in &host.user_data {
        text.push_str(&format!("user\t{}\t{}\t{:?}\t{}\n", data.index, data.slot, data.root, data.dword));
    }
    for (index, [a, b, c, d]) in host.samplers.iter().enumerate() {
        text.push_str(&format!("sampler\t{index}\t{a:08x}\t{b:08x}\t{c:08x}\t{d:08x}\n"));
    }
    for &(register, table, dword) in &host.ray_queries.tlas_srvs {
        text.push_str(&format!("tlas\t{register}\t{table}\t{dword}\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_family_is_the_name_without_its_build_and_wrapper() {
        assert_eq!(family("PS_ClearMulti4_f05fef9c_Wrapped"), "PS_ClearMulti4");
        assert_eq!(family("VS_Passthrough_1ee0b30c_Wrapped"), "VS_Passthrough");
        assert_eq!(family("MS_VS_PedTransformD_PositionOnly_80bda104_Wrapped"), "MS_VS_PedTransformD_PositionOnly");
        // Not a build suffix: only the wrapper comes off.
        assert_eq!(family("PS_CompositeNMB"), "PS_CompositeNMB");
        assert_eq!(family("PS_x_1234567_Wrapped"), "PS_x_1234567");
        assert_eq!(family("_Wrapped"), "_Wrapped");
    }

    #[test]
    fn a_row_round_trips_through_the_index_file() {
        let row = Row {
            hash16: "0123456789abcdef".into(),
            stages: "Ms+Ps".into(),
            family: "MS_VS_Thing".into(),
            name: "MS_VS_Thing_80bda104_Wrapped".into(),
            carrier: PathBuf::from("C:\\game\\shaders.rpf"),
            offset: 0x1000,
            size: 4321,
            kind: "0x41".into(),
            flags: "packed,bitcode".into(),
        };
        let text = format!("{HEADER}\n{}\n", row.line());
        let dir = std::env::temp_dir().join(format!("victory-assets-index-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shaders.tsv");
        std::fs::write(&path, text).unwrap();
        let rows = load_index(&path).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].line(), row.line());
        // The columns are read by their place, not by what they are called.
        assert_eq!((rows[0].offset, rows[0].size), (0x1000, 4321));
        assert!(rows[0].packed());
        assert!(rows[0].matches("thing"));
        assert!(rows[0].matches("0123456789abcdef"));
        assert!(rows[0].matches("0123"));
        assert!(!rows[0].matches("012"));
        assert!(rows[0].matches("MS"));
        assert!(rows[0].matches("Vs"), "the family MS_VS_Thing has it");
        assert!(!rows[0].matches("gs"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_name_keeps_the_title_name_and_drops_what_is_not_a_name() {
        let mut row = Row {
            hash16: "0123456789abcdef".into(),
            stages: "-".into(),
            family: "?".into(),
            name: "VS_Blit/../x:1_Wrapped".into(),
            carrier: PathBuf::from("shaders.rpf"),
            offset: 0,
            size: 0,
            kind: "-".into(),
            flags: "raw".into(),
        };
        assert_eq!(row.slug(), "VS_Blit_.._x_1_Wrapped");
        row.name = "-".into();
        assert_eq!(row.slug(), "unnamed");
    }
}
