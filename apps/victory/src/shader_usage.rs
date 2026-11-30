use std::collections::HashMap;
use std::fs;

use anyhow::{Context, Result};

pub(crate) fn show(top: usize) -> Result<()> {
    let dir = victory_core::Config::load()?
        .cache_subdir("pipelines")?
        .join("shader-usage");
    let mut totals = HashMap::<(String, String), (u64, u64, usize)>::new();
    let mut sessions = 0;
    if dir.is_dir() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "tsv") {
                continue;
            }
            let contents = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
            for line in contents.lines().skip(1) {
                let mut fields = line.split('\t');
                let (Some(stage), Some(hash), Some(count), Some(skipped)) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                else {
                    anyhow::bail!("invalid shader usage row in {}", path.display());
                };
                let row = totals
                    .entry((stage.to_owned(), hash.to_owned()))
                    .or_default();
                row.0 += count.parse::<u64>()?;
                row.1 += skipped.parse::<u64>()?;
                row.2 += 1;
            }
            sessions += 1;
        }
    }
    println!(
        "{} shaders requested across {sessions} sessions ({})",
        totals.len(),
        dir.display()
    );
    let mut rows: Vec<_> = totals.into_iter().collect();
    rows.sort_unstable_by(|(a, x), (b, y)| y.0.cmp(&x.0).then_with(|| a.cmp(b)));
    println!("stage\thash\tpipeline_requests\tpolicy_skipped\tsessions");
    for ((stage, hash), (requests, skipped, sessions)) in rows.into_iter().take(top) {
        println!("{stage}\t{hash}\t{requests}\t{skipped}\t{sessions}");
    }
    Ok(())
}
