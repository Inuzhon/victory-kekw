//! The probe used while the guest geometry stage is ported: it prints what a
//! container holds for a geometry shader (`emit::diagnose_gs_container`), and
//! is run by hand against a container outside this repository:
//!
//! ```text
//! VICTORY_GS_FILE=<path to a .cdxil> cargo test -p victory-shader gs_probe -- --ignored --nocapture
//! ```
//!
//! `VICTORY_GS_DIR=<dir>` prints one line per container in a directory
//! instead: `gs_signatures` the stages and the rows of the input, output and
//! per-primitive signatures, `gs_sequences` the names of the decoded
//! instructions in order. Both are how the 195 `GS_VoxelizeGeneric`
//! containers were sorted into their groups and paired with the vertex and
//! pixel shaders of their family.
//!
//! Nothing here reads a title: the paths come from the environment, and the
//! test is ignored unless asked for.
#![cfg(test)]

use crate::emit::diagnose_gs_container;

#[test]
#[ignore = "probe"]
fn gs_probe() {
    let path = std::env::var("VICTORY_GS_FILE").unwrap();
    let bytes = std::fs::read(path).unwrap();
    diagnose_gs_container(&bytes).unwrap();
}

/// One line per container of `VICTORY_GS_DIR`: its name, the stages it holds
/// and the rows of its input, output and per-primitive signatures as
/// `(row, columns, component, kind)`.
#[test]
#[ignore = "probe"]
fn gs_signatures() {
    let dir = std::env::var("VICTORY_GS_DIR").unwrap();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "cdxil"))
        .collect();
    files.sort();
    let rows = |part: Option<&[u8]>| -> String {
        let Some(part) = part else { return "-".to_owned() };
        let elements = super::signature(part).unwrap();
        elements
            .iter()
            .map(|e| {
                format!(
                    "({},{},{},{},{})",
                    e.row.map_or(-1, |r| r as i64),
                    e.cols,
                    e.comp,
                    e.kind,
                    e.index
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    for file in files {
        let bytes = std::fs::read(&file).unwrap();
        let Ok(c) = crate::Container::parse(&bytes) else {
            println!("{}  unparsable", file.display());
            continue;
        };
        let stages = c
            .part(crate::FourCC::DXIL)
            .and_then(|p| crate::native_programs(p.data).ok())
            .map(|p| {
                p.iter()
                    .map(|n| format!("{:?}", n.stage))
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .unwrap_or_default();
        println!(
            "{}  [{}]  ISG1 {}  OSG1 {}  PSG1 {}",
            file.file_name().unwrap().to_string_lossy(),
            stages,
            rows(c.part(crate::FourCC::ISG1).map(|p| p.data)),
            rows(c.part(crate::FourCC::OSG1).map(|p| p.data)),
            rows(c.part(crate::FourCC::PSG1).map(|p| p.data)),
        );
    }
}

/// One line per container of `VICTORY_GS_DIR`: the file name, the hash of its
/// DXIL part, and the names of its geometry program's instructions in order.
#[test]
#[ignore = "probe"]
fn gs_sequences() {
    let dir = std::env::var("VICTORY_GS_DIR").unwrap();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "cdxil"))
        .collect();
    files.sort();
    for file in files {
        let bytes = std::fs::read(&file).unwrap();
        let Ok(c) = crate::Container::parse(&bytes) else {
            println!("{}  unparsable", file.display());
            continue;
        };
        let Some(dxil) = c.part(crate::FourCC::DXIL) else {
            println!("{}  no DXIL part", file.display());
            continue;
        };
        let Ok(programs) = crate::native_programs(dxil.data) else {
            println!("{}  no native programs", file.display());
            continue;
        };
        for n in programs {
            let Ok(p) = crate::spill::build(&n) else {
                println!("{}  {:?}  unbuildable", file.display(), n.stage);
                continue;
            };
            let names: Vec<&str> = p
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .map(|i| i.machine.name().unwrap_or("?"))
                .collect();
            println!(
                "{}  {:?} wave64={} vgprs={} blocks={} insts={}  {}",
                file.file_name().unwrap().to_string_lossy(),
                n.stage,
                n.wave64,
                n.vgprs,
                p.blocks.len(),
                names.len(),
                names.join(" ")
            );
        }
    }
}
