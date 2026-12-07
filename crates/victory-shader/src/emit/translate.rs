use super::*;

/// A switch's set of bits; `unset` when it is unset or unreadable. Pure, for
/// testing.
pub(crate) fn parse_set(value: Option<&str>, unset: u32, all: u32) -> u32 {
    let parsed = value
        .map(str::trim)
        .and_then(|v| match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        });
    parsed.map_or(unset, |n| n & all)
}

/// Everything a translation depends on besides the container: the
/// translator's own source (hashed at build time), the value of every
/// `VICTORY_*` switch it reads, the host facts the device hands it (widest
/// wave, view heap limit) and the settings above. The shader cache keys on
/// this instead of on the whole executable, so a rebuild that leaves the
/// translator alone keeps its translations. Call it after the device is made.
pub fn translation_fingerprint() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(env!("VICTORY_SHADER_SOURCE_HASH").as_bytes());
    out.push(u8::from(cfg!(feature = "diagnostics")));
    out.push(u8::from(cfg!(debug_assertions)));
    for name in SWITCHES.split(',').filter(|n| !n.is_empty()) {
        out.extend_from_slice(name.as_bytes());
        out.push(b'=');
        if let Some(value) = std::env::var_os(name) {
            out.extend_from_slice(value.as_encoded_bytes());
        }
        out.push(0);
    }
    out.extend_from_slice(&lower::host_max_wave().to_le_bytes());
    out.extend_from_slice(&lower::host_rdna().to_le_bytes());
    out.extend_from_slice(&shader::view_heap_limit().to_le_bytes());
    out.extend_from_slice(&shader::raw_views().to_le_bytes());
    out.push(u8::from(shader::view_remap()));
    out.extend_from_slice(&loop_limit().to_le_bytes());
    out.push(group_sync());
    out.extend_from_slice(&shader_opt().to_le_bytes());
    out
}

/// `VICTORY_SHADER_OPT`'s value; every pass when it is unset or
/// unreadable. Pure, for testing.
pub(crate) fn parse_shader_opt(value: Option<&str>) -> u32 {
    let parsed = value
        .map(str::trim)
        .and_then(|v| match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        });
    parsed.map_or(bitcode::opt::DEFAULT, |n| n & bitcode::opt::ALL)
}

/// `VICTORY_SHADER_LOOP_LIMIT`'s value; the default when it is unset,
/// unreadable or 0. Pure, for testing.
pub(crate) fn parse_loop_limit(value: Option<&str>) -> u32 {
    let parsed = value
        .map(str::trim)
        .and_then(|v| match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        });
    match parsed {
        Some(n) if n > 0 => n,
        _ => lower::LOOP_LIMIT,
    }
}

/// Translates the vertex, pixel, compute or mesh program of a console
/// shader container.
///
/// A program refused because the first half of an interpolation is read as
/// data is translated once more with first halves evaluated as the pair
/// they start (`lower::with_first_half_pairs`), and only such a program:
/// with that on for every program, 8,551 pixel programs of the title that
/// already translated came out changed (an extra evaluation in each), for
/// the sake of 9 that did not translate.
pub fn translate(container: &[u8]) -> Result<HostShader, ShaderError> {
    // (the key its pair meetings note a run-out by, SLOT_PAIR_MISSES; and whether
    // VICTORY_WAVE_PAIR_NOT keeps the program out of the pair form)
    lower::pair::PROGRAM_KEY.set(program_key(container));
    lower::pair::keep_out(container);
    // (whether its rays are shadow rays: occluded while the structures are not built)
    lower::intersect::note_program(container);
    match translate_plain(container) {
        Err(ShaderError::Unsupported { what, .. }) if what == lower::FIRST_HALF => {
            lower::with_first_half_pairs(|| translate_plain(container))
        }
        other => other,
    }
}

/// Prints what a container holds for a guest geometry shader; a probe used
/// while the GS stage is ported, not part of the translator.
#[cfg(test)]
pub fn diagnose_gs_container(container: &[u8]) -> Result<(), ShaderError> {
    let c = Container::parse(container)?;
    for four in [FourCC::ISG1, FourCC::OSG1, FourCC::PSG1] {
        if let Some(part) = c.part(four) {
            println!("{four:?}: {:#?}", signature(part.data)?);
        }
    }
    let dxil = c.part(FourCC::DXIL).ok_or(ShaderError::Malformed("no DXIL"))?;
    let at = std::env::var("VICTORY_PROBE_AT")
        .ok()
        .and_then(|v| usize::from_str_radix(v.trim_start_matches("0x"), 16).ok());
    for n in crate::native_programs(dxil.data)? {
        println!(
            "program {:?} wave64 {} vgprs {} layout {} used {} io {:?}",
            n.stage,
            n.wave64,
            n.vgprs,
            n.layout.len(),
            n.used.len(),
            n.io
        );
        let p = crate::spill::build(&n)?;
        if let Some(at) = at {
            for b in &p.blocks {
                let first = b.insts.first().map(|i| i.machine.offset).unwrap_or(0);
                let last = b.insts.last().map(|i| i.machine.offset).unwrap_or(0);
                if at < first || at > last {
                    continue;
                }
                println!("block at {first:#x}..={last:#x} preds {:?} exit {:?}", b.preds, b.exit);
                for i in &b.insts {
                    let name = i.machine.name().unwrap_or("?");
                    let reads = i.reads.iter().map(|(r, v)| format!("{r:?}={}", v.0)).collect::<Vec<_>>().join(" ");
                    let writes = i.writes.iter().map(|(r, v)| format!("{r:?}={}", v.0)).collect::<Vec<_>>().join(" ");
                    println!("  {:#x} {name} {reads} -> {writes}", i.machine.offset);
                }
                println!("  phis {:?}", b.phis);
            }
        }
        if n.stage != HwStage::Gs {
            continue;
        }
        println!("inputs {:?}", p.inputs.len());
        let st = structure::structure(&p);
        println!("structure {:?}", st.is_ok());
        let res = resource::track(&p, &n.layout, n.stage, st.as_ref().ok());
        println!("resources {res:?}");
    }
    Ok(())
}

pub(crate) fn translate_plain(container: &[u8]) -> Result<HostShader, ShaderError> {
    let c = Container::parse(container)?;
    let dxil = c
        .part(FourCC::DXIL)
        .or(c.part(FourCC::ACCC))
        .ok_or(ShaderError::Malformed("no DXIL part"))?;
    let mut native = crate::native_programs(dxil.data)?
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms | HwStage::Gs
            )
        })
        .ok_or(ShaderError::Unsupported {
            offset: 0,
            what: "a container without a vertex, pixel, geometry, compute or mesh program",
        })?;
    if lower::host_max_wave() == 32 && c.digest == water_tile_append::CONTAINER_ID {
        water_tile_append::rewrite(&mut native)?;
    }
    let p = crate::spill::build(&native)?;
    // Structurisation first: tracing per-lane descriptors needs it (its
    // failure is reported after the earlier stages').
    let st = structure::structure(&p);
    let res = resource::track(&p, &native.layout, native.stage, st.as_ref().ok())?;
    let io = io::raise(&p, &native)?;
    let st = st?;
    emit(&c, &native, &p, &st, &io, &res)
}
