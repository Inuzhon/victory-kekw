//! `victory-assets`: the title's shaders and frame geometry, with readable
//! names. Nothing it writes goes into a VIctory source tree (rule #1).

mod capture;
mod draws;
mod gltf;
mod json;
mod mesh;
mod names;
mod out;
mod probe;
mod shaders;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use capture::{Capture, Va};
use clap::{Parser, Subcommand};
use draws::{Draw, Kind};
use names::Names;

#[derive(Parser)]
#[command(
    name = "victory-assets",
    version,
    about = "Inspect and export the title's shaders and frame geometry, with readable names"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The title's shader containers: index them, search them, show one, write it out.
    Shaders {
        #[command(subcommand)]
        command: Shaders,
    },
    /// A frame captured by the engine's recorder (`docs/replay.md`): what it draws, and its geometry.
    Capture {
        #[command(subcommand)]
        command: CaptureCmd,
    },
}

/// Where the names of shaders come from.
#[derive(clap::Args, Clone)]
struct Naming {
    /// An index written by `shaders index` (default: VICTORY_ASSETS_INDEX,
    /// else the title's files are scanned).
    #[arg(long)]
    index: Option<PathBuf>,
    /// The title's folder (default: VICTORY_GAME_DIR).
    #[arg(long)]
    game: Option<PathBuf>,
    /// A file to scan instead of an index (repeatable).
    #[arg(long = "carrier")]
    carriers: Vec<PathBuf>,
}

#[derive(Subcommand)]
enum Shaders {
    /// Scan the title's files and write an index of every shader container.
    Index {
        /// The title's folder (default: VICTORY_GAME_DIR).
        #[arg(long)]
        game: Option<PathBuf>,
        /// A file to scan as well (repeatable).
        #[arg(long = "carrier")]
        carriers: Vec<PathBuf>,
        /// A folder outside the repository for `shaders.tsv` and `shaders.json`.
        #[arg(long)]
        out: PathBuf,
        /// Write only `shaders.tsv`.
        #[arg(long)]
        no_json: bool,
    },
    /// Containers whose name, family, carrier, stage or hash matches every term.
    Find {
        terms: Vec<String>,
        #[command(flatten)]
        naming: Naming,
        /// One JSON object a line instead of tab-separated columns.
        #[arg(long)]
        json: bool,
        /// At most this many rows (default: all).
        #[arg(long)]
        limit: Option<usize>,
    },
    /// One container in full; with --isa, its instructions.
    Show {
        /// Its hash, its name, or what only matches it.
        query: String,
        #[command(flatten)]
        naming: Naming,
        /// List the instructions of each program.
        #[arg(long)]
        isa: bool,
    },
    /// Write containers as `<name>__<hash16>.bin`, with their listing and DXIL as asked.
    Dump {
        /// Hashes, names, or what only matches each.
        queries: Vec<String>,
        /// A folder outside the repository.
        #[arg(long)]
        out: PathBuf,
        #[command(flatten)]
        naming: Naming,
        /// Also write the instructions as `<name>__<hash16>.isa.txt`.
        #[arg(long)]
        isa: bool,
        /// Also write the translated shader as `<name>__<hash16>.<Stage>.dxil`.
        #[arg(long)]
        dxil: bool,
        /// Write the translated shader's user data, samplers and acceleration structure bindings.
        #[arg(long, requires = "dxil")]
        bindings: bool,
    },
}

#[derive(Subcommand)]
enum CaptureCmd {
    /// What a capture holds: its adapter, notes, resources, lists, pipelines and shaders.
    Info {
        /// The capture, or the folder of captures.
        folder: PathBuf,
        #[command(flatten)]
        naming: Naming,
    },
    /// The frames of a capture: the submissions and lists each one is made of.
    Frames {
        /// The capture, or the folder of captures.
        folder: PathBuf,
        /// One JSON object a line instead of tab-separated columns.
        #[arg(long)]
        json: bool,
    },
    /// Every draw of the frame with the shaders and buffers it has bound.
    Draws {
        /// The capture, or the folder of captures.
        folder: PathBuf,
        #[command(flatten)]
        naming: Naming,
        /// Only draws whose shaders' names or hashes contain this.
        #[arg(long)]
        shader: Option<String>,
        /// Only this kind: draw, drawindexed, mesh, indirect or dispatch.
        #[arg(long)]
        kind: Option<String>,
        /// Only lists `a..b` (by their place in the frame).
        #[arg(long)]
        list: Option<String>,
        /// Include compute dispatches (left out by default).
        #[arg(long)]
        all: bool,
        /// One JSON object a line instead of tab-separated columns.
        #[arg(long)]
        json: bool,
        /// At most this many rows (default: all).
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Write the geometry of a draw with an input layout as glTF, and what it was read from as JSON.
    Mesh {
        /// The capture, or the folder of captures.
        folder: PathBuf,
        /// The draw, as `<list>:<command>` (as `capture draws` numbers them).
        #[arg(long)]
        draw: String,
        /// A folder outside the repository.
        #[arg(long)]
        out: PathBuf,
        /// Which call of an indirect draw (default: the first).
        #[arg(long, default_value_t = 0)]
        call: u32,
        #[command(flatten)]
        naming: Naming,
    },
    /// What a draw has bound and what its shaders read: for draws whose shaders fetch their own vertices.
    Probe {
        /// The capture, or the folder of captures.
        folder: PathBuf,
        /// The draw, as `<list>:<command>`.
        #[arg(long)]
        draw: String,
        #[command(flatten)]
        naming: Naming,
    },
}

fn main() -> std::process::ExitCode {
    match run(Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // The message and its causes, without a backtrace: these are
            // answers to the user, not crashes.
            eprintln!("error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Shaders { command } => match command {
            Shaders::Index { game, carriers, out, no_json } => {
                let dir = out::prepare(&out)?;
                let entries = shaders::scan(&shaders::carriers(game.as_deref(), &carriers)?)?;
                let (tsv, json) = shaders::write_index(&entries, &dir, no_json)?;
                let named = entries.iter().filter(|e| e.name.is_some()).count();
                let families = entries.iter().map(|e| e.row().family).collect::<BTreeSet<_>>().len();
                println!("{} containers, {} named, in {} families", entries.len(), named, families);
                println!("{}", tsv.display());
                if let Some(json) = json {
                    println!("{}", json.display());
                }
            }
            Shaders::Find { terms, naming, json, limit } => {
                let rows = rows(&naming)?;
                let found = shaders::find(&rows, &terms);
                let shown = limit.map_or(found.len(), |n| found.len().min(n));
                if !json {
                    println!("{}", shaders::Row::columns());
                }
                for row in found.iter().take(shown) {
                    println!("{}", if json { row_json(row) } else { row.line() });
                }
                if shown < found.len() {
                    eprintln!("{} of {} rows shown (--limit)", shown, found.len());
                }
            }
            Shaders::Show { query, naming, isa } => {
                let rows = rows(&naming)?;
                print!("{}", shaders::show(shaders::resolve(&rows, &query)?, isa)?);
            }
            Shaders::Dump { queries, out, naming, isa, dxil, bindings } => {
                let dir = out::prepare(&out)?;
                let rows = rows(&naming)?;
                for query in &queries {
                    let row = shaders::resolve(&rows, query)?;
                    for path in shaders::dump(row, &dir, isa, dxil, bindings)? {
                        println!("{}", path.display());
                    }
                }
            }
        },
        Command::Capture { command } => match command {
            CaptureCmd::Info { folder, naming } => {
                let capture = Capture::open(&folder)?;
                let names = names_of(&naming);
                let f = &capture.frame;
                let buffers: Vec<_> = f.resources.iter().filter(|r| r.is_buffer()).collect();
                let bytes: u64 = buffers.iter().map(|r| r.desc.width).sum();
                println!("capture   {}", capture.folder.display());
                println!("adapter   {} (vendor {:#x}, device {:#x})", f.adapter, f.vendor, f.device);
                println!("resources {} ({} buffers, {} bytes; {} textures)", f.resources.len(), buffers.len(), bytes, f.resources.len() - buffers.len());
                println!("lists     {} in {} submissions", capture.places.len(), f.submits.len());
                println!("pipelines {} with {} code blobs, {} root signatures, {} command signatures", f.pipelines.len(), f.codes.len(), f.roots.len(), f.signatures.len());
                let all = draws::draws(&capture);
                let mut kinds = std::collections::BTreeMap::new();
                for d in &all {
                    *kinds.entry(d.kind().name()).or_insert(0usize) += 1;
                }
                println!("draws     {}", kinds.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", "));
                let mut hashes = BTreeSet::new();
                for p in &f.pipelines {
                    for (_, h) in draws::shader_hashes(&capture, p) {
                        hashes.insert(h);
                    }
                }
                let named = hashes.iter().filter(|h| names.get(h).is_some()).count();
                println!("shaders   {} distinct, {} named by the index", hashes.len(), named);
                if f.notes.is_empty() {
                    println!("notes     none");
                } else {
                    println!("notes     {}", f.notes.len());
                    for n in &f.notes {
                        println!("  {n}");
                    }
                }
            }
            CaptureCmd::Frames { folder, json } => {
                let capture = Capture::open(&folder)?;
                let f = &capture.frame;
                let frames = frame_ranges(&capture);
                if f.presents.is_empty() {
                    println!("no presents: {} submissions in {} frames", f.submits.len(), frames.len());
                }
                if !json {
                    println!("frame\tsubmits\tlists\tfirst\tlast\tpresent\tsize");
                }
                for (n, p) in f.presents.iter().enumerate() {
                    let frame = n as u32;
                    let (submits, lists, first, last) = frames.get(&frame).copied().unwrap_or((0, 0, 0, 0));
                    if json {
                        let fields = [
                            json::field("frame", &frame.to_string()),
                            json::field("picture", &json::string(&format!("frame-{n}.png"))),
                            json::field("submits", &submits.to_string()),
                            json::field("lists", &lists.to_string()),
                            json::field("first_list", &first.to_string()),
                            json::field("last_list", &last.to_string()),
                            json::field("present", &p.res.to_string()),
                            json::field("width", &p.width.to_string()),
                            json::field("height", &p.height.to_string()),
                        ];
                        println!("{{{}}}", fields.join(","));
                    } else {
                        println!("{frame}\t{submits}\t{lists}\t{first}\t{last}\t#{}\t{}x{}", p.res, p.width, p.height);
                    }
                }
            }
            CaptureCmd::Draws { folder, naming, shader, kind, list, all, json, limit } => {
                let capture = Capture::open(&folder)?;
                let names = names_of(&naming);
                let range = list.as_deref().map(parse_range).transpose()?;
                let wanted: Option<Kind> = match kind.as_deref() {
                    None => None,
                    Some("draw") => Some(Kind::Draw),
                    Some("drawindexed") => Some(Kind::DrawIndexed),
                    Some("mesh") => Some(Kind::Mesh),
                    Some("indirect") => Some(Kind::Indirect),
                    Some("dispatch") => Some(Kind::Dispatch),
                    Some(other) => bail!("no draw kind {other:?}: draw, drawindexed, mesh, indirect or dispatch"),
                };
                let needle = shader.as_deref().map(str::to_ascii_lowercase);
                let mut shown = 0;
                if !json {
                    println!("at\tkind\tpso\tshaders\tcounts\tvb\tib\ttargets");
                }
                for d in draws::draws(&capture) {
                    if !all && !d.kind().draws() {
                        continue;
                    }
                    if let Some(k) = wanted
                        && d.kind() != k
                    {
                        continue;
                    }
                    if let Some((a, b)) = range
                        && (d.place < a || d.place > b)
                    {
                        continue;
                    }
                    if let Some(needle) = &needle
                        && !shader_text(&capture, &d, &names).to_ascii_lowercase().contains(needle)
                        && !d.shaders(&capture).iter().any(|(s, h)| h.contains(needle) || s.contains(needle))
                    {
                        continue;
                    }
                    if let Some(limit) = limit
                        && shown == limit
                    {
                        eprintln!("more draws follow (--limit {limit})");
                        break;
                    }
                    shown += 1;
                    println!("{}", if json { draw_json(&capture, &d, &names) } else { draw_line(&capture, &d, &names) });
                }
            }
            CaptureCmd::Mesh { folder, draw, out, call, naming } => {
                let dir = out::prepare(&out)?;
                let capture = Capture::open(&folder)?;
                let names = names_of(&naming);
                let d = draws::draw_at(&capture, &draw)?;
                let geometry = mesh::export(&capture, &d, call)?;
                let shaders = d.shaders(&capture);
                let family = shaders.first().map_or_else(|| "pso".to_owned(), |(_, h)| names.family(h));
                let position = geometry.elements.iter().find(|e| e.semantic.eq_ignore_ascii_case("POSITION"));
                let buffer = position.and_then(|e| e.buffer).map_or(0, |b| b.0);
                let stem = format!("{family}__b{buffer}__l{}c{}", d.place, d.command);
                let stem: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c } else { '_' }).collect();
                let path = dir.join(format!("{stem}.glb"));
                out::check_file(&path)?;
                let file = gltf::Mesh {
                    name: stem.clone(),
                    positions: geometry.positions.clone(),
                    normals: geometry.normals.clone(),
                    tangents: geometry.tangents.clone(),
                    uvs: geometry.uvs.iter().map(|(_, v)| v.clone()).collect(),
                    colors: geometry.colors.clone(),
                    indices: geometry.indices.clone(),
                    mode: geometry.mode,
                    extras: geometry.notes.join("; "),
                };
                gltf::write(&path, &file)?;
                println!("{}", path.display());
                let sidecar = dir.join(format!("{stem}.json"));
                std::fs::write(&sidecar, mesh_json(&capture, &d, &names, &geometry, call)).with_context(|| format!("writing {}", sidecar.display()))?;
                println!("{}", sidecar.display());
            }
            CaptureCmd::Probe { folder, draw, naming } => {
                let capture = Capture::open(&folder)?;
                let names = names_of(&naming);
                let d = draws::draw_at(&capture, &draw)?;
                print!("{}", probe::report(&capture, &d, &names)?);
            }
        },
    }
    Ok(())
}

/// The index to work on: the file given or named by `VICTORY_ASSETS_INDEX`,
/// else a fresh scan of the title's files.
fn rows(naming: &Naming) -> Result<Vec<shaders::Row>> {
    let index = naming
        .index
        .clone()
        .or_else(|| std::env::var_os("VICTORY_ASSETS_INDEX").map(PathBuf::from));
    match index {
        Some(path) => shaders::load_index(&path),
        None => Ok(shaders::scan(&shaders::carriers(naming.game.as_deref(), &naming.carriers)?)?
            .iter()
            .map(shaders::Entry::row)
            .collect()),
    }
}

/// The names of shaders, when the title's files are there to give them.
fn names_of(naming: &Naming) -> Names {
    match rows(naming) {
        Ok(rows) => Names::new(&rows),
        Err(e) => {
            eprintln!("note: shaders are named by hash: {e:#}");
            Names::default()
        }
    }
}

/// Every frame of a capture by its number: its submissions, its lists, and the
/// first and last list (by their place in the capture). A list that was not
/// recorded does not count.
fn frame_ranges(capture: &Capture) -> BTreeMap<u32, (usize, usize, usize, usize)> {
    let mut frames: BTreeMap<u32, (usize, usize, usize, usize)> = BTreeMap::new();
    for s in &capture.frame.submits {
        let e = frames.entry(s.frame).or_insert((0, 0, usize::MAX, 0));
        e.0 += 1;
        for &l in s.lists.iter().filter(|&&l| l != capture::MISSING) {
            e.1 += 1;
            e.2 = e.2.min(l as usize);
            e.3 = e.3.max(l as usize);
        }
    }
    for e in frames.values_mut() {
        if e.1 == 0 {
            *e = (e.0, 0, 0, 0);
        }
    }
    frames
}

fn parse_range(text: &str) -> Result<(usize, usize)> {
    let (a, b) = text.split_once("..").with_context(|| format!("{text:?} is not <from>..<to>"))?;
    let number = |s: &str| s.trim().parse::<usize>().with_context(|| format!("{s:?} is not a list number"));
    Ok((number(a)?, number(b.trim_start_matches('='))?))
}

fn row_json(row: &shaders::Row) -> String {
    [
        json::field("hash16", &json::string(&row.hash16)),
        json::field("stages", &json::string(&row.stages)),
        json::field("family", &json::string(&row.family)),
        json::field("name", &json::string(&row.name)),
        json::field("carrier", &json::string(&row.carrier.to_string_lossy())),
        json::field("offset", &row.offset.to_string()),
        json::field("size", &row.size.to_string()),
        json::field("kind", &json::string(&row.kind)),
        json::field("flags", &json::string(&row.flags)),
    ]
    .join(",")
}

/// A draw's shaders as `stage:name`, the stages joined by `;`.
fn shader_text(capture: &Capture, d: &Draw, names: &Names) -> String {
    d.shaders(capture)
        .iter()
        .map(|(stage, hash)| format!("{stage}:{}", names.label(hash)))
        .collect::<Vec<_>>()
        .join(";")
}

fn va_short(va: Va) -> String {
    match va {
        Va::Null => "null".to_owned(),
        Va::At { res, offset } => format!("#{res}+{offset:#x}"),
        Va::Unknown { address } => format!("?{address:#x}"),
    }
}

fn draw_line(capture: &Capture, d: &Draw, names: &Names) -> String {
    let vb = d
        .state
        .vertex_buffers
        .iter()
        .map(|(slot, (va, size, stride))| format!("{slot}:{} {size}/{stride}", va_short(*va)))
        .collect::<Vec<_>>()
        .join(",");
    let ib = d.state.index_buffer.map_or_else(String::new, |(va, size, format)| format!("{} {size}/{format}", va_short(va)));
    let mut targets: Vec<String> = d.state.targets.iter().filter(|s| s.res != 0).map(|s| format!("#{}", s.res)).collect();
    if let Some(depth) = d.state.depth.filter(|s| s.res != 0) {
        targets.push(format!("d#{}", depth.res));
    }
    let counts = match d.cmd {
        capture::Cmd::Indirect { .. } => match draws::indirect(capture, d) {
            Ok(i) => format!("{} x{} of {} stride {}", i.arg_names(), i.count, i.most, i.stride),
            Err(e) => format!("indirect: {e}"),
        },
        _ => d.counts(),
    };
    [d.at(), d.kind().name().to_owned(), d.state.pso.to_string(), shader_text(capture, d, names), counts, vb, ib, targets.join(",")].join("\t")
}

fn draw_json(capture: &Capture, d: &Draw, names: &Names) -> String {
    let shaders = d
        .shaders(capture)
        .iter()
        .map(|(stage, hash)| {
            format!(
                "{{{}}}",
                [json::field("stage", &json::string(stage)), json::field("hash", &json::string(hash)), json::field("name", &json::string(&names.label(hash)))]
                    .join(",")
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let vb = d
        .state
        .vertex_buffers
        .iter()
        .map(|(slot, (va, size, stride))| {
            let (res, offset) = match va {
                Va::At { res, offset } => (*res, *offset),
                _ => (0, 0),
            };
            format!(
                "{{{}}}",
                [
                    json::field("slot", &slot.to_string()),
                    json::field("res", &res.to_string()),
                    json::field("offset", &offset.to_string()),
                    json::field("size", &size.to_string()),
                    json::field("stride", &stride.to_string()),
                ]
                .join(",")
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    [
        json::field("at", &json::string(&d.at())),
        json::field("kind", &json::string(d.kind().name())),
        json::field("pso", &d.state.pso.to_string()),
        json::field("shaders", &format!("[{shaders}]")),
        json::field("counts", &json::string(&d.counts())),
        json::field("vertex_buffers", &format!("[{vb}]")),
        json::field("index_buffer", &d.state.index_buffer.map_or("null".into(), |(va, size, format)| format!("{{{},{},{}}}", json::field("va", &json::string(&va_short(va))), json::field("size", &size.to_string()), json::field("format", &format.to_string())))),
        json::field("targets", &format!("[{}]", d.state.targets.iter().map(|s| s.res.to_string()).collect::<Vec<_>>().join(","))),
    ]
    .join(",")
}

/// What a mesh file was made from, as one JSON object.
fn mesh_json(capture: &Capture, d: &Draw, names: &Names, g: &mesh::Geometry, call: u32) -> String {
    let shaders = d
        .shaders(capture)
        .iter()
        .map(|(stage, hash)| format!("{{{}}}", [json::field("stage", &json::string(stage)), json::field("hash", &json::string(hash)), json::field("name", &json::string(&names.label(hash)))].join(",")))
        .collect::<Vec<_>>()
        .join(",");
    let elements = g
        .elements
        .iter()
        .map(|e| {
            format!(
                "{{{}}}",
                [
                    json::field("semantic", &json::string(&format!("{}{}", e.semantic, e.index))),
                    json::field("format", &json::string(&mesh::format_name(e.format))),
                    json::field("slot", &e.slot.to_string()),
                    json::field("offset", &e.offset.to_string()),
                    json::field("per_instance", &e.per_instance.to_string()),
                    json::field("buffer", &e.buffer.map_or("null".into(), |(res, offset, size, stride)| {
                        format!("{{{},{},{},{}}}", json::field("res", &res.to_string()), json::field("offset", &offset.to_string()), json::field("size", &size.to_string()), json::field("stride", &stride.to_string()))
                    })),
                ]
                .join(",")
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for p in &g.positions {
        for i in 0..3 {
            min[i] = min[i].min(p[i]);
            max[i] = max[i].max(p[i]);
        }
    }
    if g.positions.is_empty() {
        min = [0.0; 3];
        max = [0.0; 3];
    }
    let numbers = |values: &[f32]| format!("[{}]", values.iter().map(|v| if v.is_finite() { format!("{v}") } else { "0".into() }).collect::<Vec<_>>().join(","));
    let fields = [
        json::field("draw", &json::string(&d.at())),
        json::field("kind", &json::string(d.kind().name())),
        json::field("call", &call.to_string()),
        json::field("pso", &d.state.pso.to_string()),
        json::field("pipeline", &json::string(&capture.pipeline(d.state.pso).map_or(String::new(), |p| p.name.clone()))),
        json::field("shaders", &format!("[{shaders}]")),
        json::field("counts", &json::string(&d.counts())),
        json::field("layout", &format!("[{elements}]")),
        json::field("index_buffer", &g.index_buffer.map_or("null".into(), |(res, offset, size, format)| {
            format!("{{{},{},{},{}}}", json::field("res", &res.to_string()), json::field("offset", &offset.to_string()), json::field("size", &size.to_string()), json::field("format", &json::string(&mesh::format_name(format))))
        })),
        json::field("vertices", &g.positions.len().to_string()),
        json::field("indices", &g.indices.len().to_string()),
        json::field("triangles", &(if g.mode == 4 { g.indices.len() / 3 } else { 0 }).to_string()),
        json::field("mode", &g.mode.to_string()),
        json::field("min", &numbers(&min)),
        json::field("max", &numbers(&max)),
        json::field("notes", &format!("[{}]", g.notes.iter().map(|n| json::string(n)).collect::<Vec<_>>().join(","))),
    ]
    .join(",");
    format!("{{{fields}}}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use capture::tests::{buffer, write};
    use capture::{Cmd, Part, Pipeline, Submit, Va};

    /// The frames of a capture: the submissions and lists each one was made of.
    #[test]
    fn the_frames_of_a_capture_name_their_lists() {
        let dir = std::env::temp_dir().join(format!("victory-assets-frames-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let resources = [buffer(1, 64, "vertex")];
        let draw = Cmd::Draw { vertices: 3, instances: 1, first: 0, first_instance: 0 };
        let lists = [vec![draw.clone()], vec![draw]];
        let submits = [
            Submit { frame: 0, lists: vec![0], deltas: Vec::new(), views: Vec::new() },
            Submit { frame: 0, lists: vec![1, capture::MISSING], deltas: Vec::new(), views: Vec::new() },
            Submit { frame: 2, lists: vec![capture::MISSING], deltas: Vec::new(), views: Vec::new() },
        ];
        let path = write(&dir, &resources, &lists, &submits, &[], &[], &[]);
        let frames = frame_ranges(&Capture::open(&path).unwrap());
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[&0], (2, 2, 0, 1));
        assert_eq!(frames[&2], (1, 0, 0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A capture of one triangle, the commands run on it as the tool is run.
    #[test]
    fn a_capture_draw_is_listed_probed_and_written_as_gltf() {
        let dir = std::env::temp_dir().join(format!("victory-assets-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let capture_dir = dir.join("capture-1");
        let mut vb = Vec::new();
        for p in [[0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for x in p {
                vb.extend_from_slice(&x.to_le_bytes());
            }
        }
        let pipeline = Pipeline {
            id: 7,
            parts: vec![Part::Layout { elements: vec![("POSITION".into(), [0, 6, 0, 0, 0, 0])] }],
            // As the runtime names it: its shaders' `Debug`.
            name: "[vertex 0123456789abcdef]".into(),
        };
        let lists = [vec![
            Cmd::Pipeline { pso: 7 },
            Cmd::VertexBuffers { start: 0, count: 1, views: Some(vec![(Va::At { res: 1, offset: 0 }, 36, 12)]) },
            Cmd::Topology { kind: 3 },
            Cmd::Draw { vertices: 3, instances: 1, first: 0, first_instance: 0 },
        ]];
        let submits = [Submit { frame: 0, lists: vec![0], deltas: Vec::new(), views: Vec::new() }];
        write(&capture_dir, &[buffer(1, 36, "vb")], &lists, &submits, &[(1, 0, vb)], &[], &[pipeline]);
        let index = dir.join("shaders.tsv");
        std::fs::write(
            &index,
            format!("{}\n0123456789abcdef\tVs\tVS_Thing\tVS_Thing_80bda104_Wrapped\tshaders.rpf\t0\t0\t-\traw\n", shaders::HEADER),
        )
        .unwrap();
        let naming = Naming { index: Some(index), game: None, carriers: Vec::new() };
        let out = dir.join("out");

        run(Cli {
            command: Command::Capture {
                command: CaptureCmd::Mesh { folder: capture_dir.clone(), draw: "0:3".into(), out: out.clone(), call: 0, naming: naming.clone() },
            },
        })
        .unwrap();
        // The file is named after the shader's family and the buffer it is read from.
        let glb = out.join("VS_Thing__b1__l0c3.glb");
        let sidecar = out.join("VS_Thing__b1__l0c3.json");
        assert!(glb.is_file() && sidecar.is_file());
        assert_eq!(&std::fs::read(&glb).unwrap()[..4], b"glTF");
        let text = std::fs::read_to_string(&sidecar).unwrap();
        assert!(text.contains("\"name\": \"VS_Thing_80bda104_Wrapped\""), "{text}");
        assert!(text.contains("\"vertices\": 3"), "{text}");
        assert!(text.contains("\"triangles\": 1"), "{text}");

        for command in [
            CaptureCmd::Probe { folder: capture_dir.clone(), draw: "0:3".into(), naming: naming.clone() },
            CaptureCmd::Draws {
                folder: capture_dir.clone(),
                naming: naming.clone(),
                shader: Some("Thing".into()),
                kind: None,
                list: None,
                all: false,
                json: true,
                limit: None,
            },
            CaptureCmd::Info { folder: capture_dir.clone(), naming: naming.clone() },
            CaptureCmd::Frames { folder: capture_dir.clone(), json: true },
        ] {
            run(Cli { command: Command::Capture { command } }).unwrap();
        }
        // A draw that is not there is an error, not a crash.
        let missing = run(Cli {
            command: Command::Capture { command: CaptureCmd::Probe { folder: capture_dir.clone(), draw: "0:9".into(), naming: naming.clone() } },
        });
        assert!(missing.unwrap_err().to_string().contains("no draw at 0:9"));

        // Rule #1: a folder inside the source tree is refused.
        let inside = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("out");
        let refused = run(Cli {
            command: Command::Capture {
                command: CaptureCmd::Mesh {
                    folder: capture_dir,
                    draw: "0:3".into(),
                    out: inside.clone(),
                    call: 0,
                    naming: Naming { index: None, game: None, carriers: Vec::new() },
                },
            },
        });
        assert!(refused.is_err());
        assert!(!inside.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
