use super::*;

/// `VICTORY_DUMP_PSO=<dir>`: each of the first calls of the two unknown
/// pipeline methods as a file `<slot>-<call>.bin`, for reading their formats
/// away from the game: the description's 128 bytes, then for every
/// (address, size) pair in it, the address, the size and the bytes.
#[cfg(windows)]
pub(crate) fn dump_description(slot: usize, calls: u32, desc: *const u8) {
    use std::sync::OnceLock;
    const CALLS: u32 = 600;
    static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| std::env::var_os("VICTORY_DUMP_PSO").map(Into::into)) else {
        return;
    };
    let mut head = [0u8; 128];
    if calls > CALLS || desc.is_null() || !crate::host::read_into(desc, &mut head) {
        return;
    }
    let mut file = head.to_vec();
    let words: Vec<u64> = head
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap_or_default()))
        .collect();
    for pair in words[1..].chunks_exact(2) {
        let (at, size) = (pair[0], pair[1]);
        if at == 0 || !(1..=1 << 20).contains(&size) {
            continue;
        }
        let mut bytes = vec![0u8; size as usize];
        if crate::host::read_into(at as *const u8, &mut bytes) {
            file.extend(at.to_le_bytes());
            file.extend(size.to_le_bytes());
            file.extend(bytes);
        }
    }
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join(format!("{slot:#x}-{calls:05}.bin")), file);
}

/// Device methods 0x1c8 `DeserializeGraphicsPipelineStateX` and 0x218
/// `DeserializeComputePipelineStateX` (`SLOT`; the console's device method
/// table). The title calls both (title+0x2477578 and title+0x24800d5) to
/// load pipelines it cached from `Serialize*PipelineStateX`, asks for
/// `ID3D12PipelineState`, and on success draws with what `out` names; on
/// failure it goes without that pipeline, silently.
///
/// A description (`D3D12XBOX_DESERIALIZE_*_PIPELINE_STATE`) is a root
/// signature, the console driver's pipeline packet and metadata, then per
/// stage (graphics: PS, VS, GS, ES, HS, LS, FS; compute: CS) its native code
/// and metadata, each a pointer and a size. A compute description's parts
/// are the entries of an `FSPX` blob (`victory_shader::native`), and
/// `pipeline::deserialize_compute` loads it; this answers the graphics
/// ones, and compute ones with `VICTORY_DESERIALIZE_COMPUTE=0`. A graphics
/// description has a 388-byte packet of the driver's registers (blend,
/// rasterizer, depth and target state, in a form not decoded) and stage
/// metadata of another layout than compute's, and its parts are in the
/// title's packed data, not in an image to compare with. The calls fail,
/// with `out` null, and the first ones log the description's parts.
///
/// The metadata is the FSPX resource records behind a short header
/// (`victory_shader::loose_metadata`). The first calls log every part and
/// what parsing made of it. With `VICTORY_LOOSE_PIPELINES=1`, a 0x218 call
/// whose parts make an FSPX program (`victory_shader::loose_compute`) gets
/// a compute pipeline from that container.
/// shortcut: graphics pipelines are not made (the register block and input
/// layout are not decoded), nor compute ones by default: those calls fail
/// as they always did, with `out` null. Answering `S_OK` without making
/// the pipeline would hand the title whatever its stack held as an object.
pub(crate) extern "system" fn unknown_pipeline<const SLOT: usize>(
    this: This,
    desc: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    use std::sync::atomic::{AtomicU32, Ordering};
    static CALLS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
    static MAKE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let compute = SLOT == 0x218;
    let calls = CALLS[usize::from(compute)].fetch_add(1, Ordering::Relaxed) + 1;
    #[cfg(windows)]
    dump_description(SLOT, calls, desc);
    if !out.is_null() {
        // SAFETY: the title's out pointer (a local of its own).
        unsafe { *out = std::ptr::null() };
    }
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("VICTORY_DESERIALIZE_DUMP") {
        dump_description_dir(
            std::path::Path::new(&dir),
            desc,
            if compute { 1 } else { 7 },
        );
    }
    let make = SLOT == 0x218
        && *MAKE.get_or_init(|| std::env::var("VICTORY_LOOSE_PIPELINES").as_deref() == Ok("1"));
    // The opt-in trace (`pipeline::loose_trace`) takes the place of the
    // lines below.
    #[cfg(windows)]
    let traced = pipeline::loose_trace::rejected(SLOT, desc);
    #[cfg(not(windows))]
    let traced = false;
    let log = !traced && (calls <= 4 || calls.is_power_of_two());
    if !make && !log {
        return E_NOTIMPL;
    }
    // Title memory at `at`, read through the kernel: neither the
    // description nor its parts are known to be mapped.
    #[cfg(windows)]
    let read = |at: u64, size: u64| -> Option<Vec<u8>> {
        let mut bytes = vec![0u8; usize::try_from(size).ok().filter(|&n| n <= 1 << 20)?];
        (at != 0 && crate::host::read_into(at as *const u8, &mut bytes)).then_some(bytes)
    };
    #[cfg(not(windows))]
    let read = |_: u64, _: u64| None::<Vec<u8>>;
    let words: Vec<u64> = read(desc as u64, 128)
        .map(|b| b.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect())
        .unwrap_or_default();
    let pairs = if SLOT == 0x218 { 4 } else { 6 };
    let parts: Vec<Option<Vec<u8>>> = (0..pairs)
        .map(|i| words.get(1 + 2 * i..3 + 2 * i).and_then(|w| read(w[0], w[1])))
        .collect();
    let part = |i: usize| parts.get(i).and_then(|p| p.as_deref());
    let built = (SLOT == 0x218).then(|| match (part(0), part(2), part(3)) {
        (Some(packet), Some(code), Some(meta)) => {
            victory_shader::loose_compute(packet, code, meta).map_err(|e| e.to_string())
        }
        _ => Err("a part is not readable".to_owned()),
    });
    if log {
        let hex = |p: Option<&[u8]>| {
            p.map(|b| {
                let shown: String = b.iter().take(0x400).map(|v| format!("{v:02x}")).collect();
                format!("{:#x} bytes: {shown}", b.len())
            })
        };
        let metadata: Vec<String> = (3..pairs)
            .step_by(2)
            .map(|i| {
                part(i).map_or("not readable".to_owned(), |m| {
                    match victory_shader::loose_metadata(m) {
                        Ok(m) => format!(
                            "v{} code dwords {:#x}, {} root parameters, {} resources",
                            m.version, m.code_dwords, m.layout.len(), m.used.len()
                        ),
                        Err(e) => e.to_string(),
                    }
                })
            })
            .collect();
        let stages = deserialize_parts(desc, if compute { 1 } else { 7 });
        tracing::warn!(
            method = if compute { "DeserializeComputePipelineStateX" } else { "DeserializeGraphicsPipelineStateX" },
            calls,
            description = format_args!("{words:x?}"),
            parts = format_args!("{:?}", parts.iter().map(|p| hex(p.as_deref())).collect::<Vec<_>>()),
            metadata = format_args!("{metadata:?}"),
            program = format_args!("{:?}", built.as_ref().map(|b| b.as_ref().map(Vec::len))),
            stages = format_args!("{stages}"),
            make,
            "a pipeline made from loose parts"
        );
    }
    match built {
        Some(Ok(container)) if make => {
            /// `pipeline::ComputeHead`'s layout.
            #[repr(C)]
            struct Head {
                root: This,
                code: *const u8,
                size: usize,
            }
            let head = Head {
                root: words.first().map_or(std::ptr::null(), |&w| w as This),
                code: container.as_ptr(),
                size: container.len(),
            };
            pipeline::create_compute(this, (&raw const head).cast(), iid, out)
        }
        _ => E_NOTIMPL,
    }
}

/// Saves a deserialize description's parts whole under `dir`
/// (`VICTORY_DESERIALIZE_DUMP`), so that the graphics layouts can be worked
/// out from many of them: one folder per distinct description, named by
/// the BLAKE3 of its parts, holding `packet`, `metadata` and each stage's
/// `<stage>.code` and `<stage>.meta`. Read through the kernel, as
/// [`deserialize_parts`] does; at most 4,096 descriptions.
#[cfg(windows)]
pub(crate) fn dump_description_dir(dir: &std::path::Path, desc: *const u8, stages: usize) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SAVED: AtomicU32 = AtomicU32::new(0);
    if SAVED.load(Ordering::Relaxed) >= 4096 {
        return;
    }
    let read = |at: u64, len: u64| -> Option<Vec<u8>> {
        // A part is a few KiB; refuse what cannot be one.
        if at == 0 || len == 0 || len > 1 << 24 {
            return None;
        }
        let mut bytes = vec![0u8; len as usize];
        crate::host::read_into(at as *const u8, &mut bytes).then_some(bytes)
    };
    let Some(fields) = read(desc as u64, (5 + 4 * stages as u64) * 8) else {
        return;
    };
    let field =
        |i: usize| u64::from_le_bytes(fields[8 * i..8 * i + 8].try_into().expect("8 bytes"));
    let names: &[&str] = if stages == 1 {
        &["cs"]
    } else {
        &["ps", "vs", "gs", "es", "hs", "ls", "fs"]
    };
    let mut files = vec![
        ("packet".to_owned(), read(field(1), field(2))),
        ("metadata".to_owned(), read(field(3), field(4))),
    ];
    for (i, name) in names.iter().enumerate() {
        let at = 5 + 4 * i;
        files.push((format!("{name}.code"), read(field(at), field(at + 1))));
        files.push((format!("{name}.meta"), read(field(at + 2), field(at + 3))));
    }
    let mut hasher = blake3::Hasher::new();
    for (name, bytes) in &files {
        hasher.update(name.as_bytes());
        hasher.update(bytes.as_deref().unwrap_or_default());
    }
    let folder = dir.join(&hasher.finalize().to_hex()[..16]);
    if folder.exists() || std::fs::create_dir_all(&folder).is_err() {
        return;
    }
    SAVED.fetch_add(1, Ordering::Relaxed);
    for (name, bytes) in files {
        if let Some(bytes) = bytes {
            let _ = std::fs::write(folder.join(name), bytes);
        }
    }
}

/// The parts of a deserialize description with `stages` shaders, for the
/// log: each part's size and first words (read through the kernel: no
/// pointer of it is known to be mapped).
pub(crate) fn deserialize_parts(desc: *const u8, stages: usize) -> String {
    #[cfg(windows)]
    {
        let read = |at: usize, len: usize| -> Option<Vec<u8>> {
            let mut bytes = vec![0u8; len];
            (at != 0 && crate::host::read_into(at as *const u8, &mut bytes)).then_some(bytes)
        };
        let u64s = |b: &[u8]| -> Vec<u64> { b.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect() };
        let u32s = |b: &[u8]| -> Vec<u32> { b.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect() };
        // Root signature, packet (pointer, size), metadata (pointer, size),
        // then four words a stage.
        let words = 5 + 4 * stages;
        let Some(fields) = read(desc as usize, words * 8).map(|b| u64s(&b)) else {
            return "(the description is not readable)".into();
        };
        let part = |name: &str, at: u64, size: u64| {
            let head = read(at as usize, (size as usize).min(32)).map(|b| u32s(&b));
            format!("{name} {size} B {head:x?}")
        };
        let mut out = vec![format!("root signature {:#x}", fields[0]), part("packet", fields[1], fields[2]), part("metadata", fields[3], fields[4])];
        let names: &[&str] = if stages == 1 { &["CS"] } else { &["PS", "VS", "GS", "ES", "HS", "LS", "FS"] };
        for (i, name) in names.iter().enumerate() {
            let s = &fields[5 + 4 * i..9 + 4 * i];
            if s[0] != 0 || s[1] != 0 {
                out.push(format!("{name}: {}, {}", part("code", s[0], s[1]), part("metadata", s[2], s[3])));
            }
        }
        out.join("; ")
    }
    #[cfg(not(windows))]
    {
        let _ = (desc, stages);
        String::new()
    }
}

/// The host device's state: the console's device is removed when the host's is
/// (VIctory 13185f5: the default answer, E_NOTIMPL, reads as a lost device).
pub(crate) extern "system" fn removed_reason(_: This) -> HRESULT {
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            return e.code().0;
        }
    }
    S_OK
}

/// IUnknown 3, object methods 4, device methods 76 (0x18-0x290), then the
/// methods `ID3D12Device1` to `ID3D12Device8` add, in order: 3, 1, 3, 6, 9,
/// 1, 2, 9 (0x298-0x3a0, the console's own among them), then those of
/// `ID3D12Device9` to `ID3D12Device11`: 139 slots in all, as
/// the console's `ID3D12Device11` lays them out (the
/// test `device_slots_are_where_the_console_puts_them` names each one we fill).
/// Every slot exists so that a call to one we have not written logs it.
pub(crate) static FUNCTIONS: Table<160> = {
    let mut f = object::d3d12_object(object::missing_table::<{ object::DEVICE }, 160>());
    f[0] = query_interface as *const (); // 0x00
    f[7] = node_count as *const (); // 0x38
    f[8] = queue::create as *const (); // 0x40
    f[9] = list::create_allocator as *const (); // 0x48
    f[12] = list::create_list as *const (); // 0x60
    f[10] = pipeline::create_graphics as *const (); // 0x50
    f[11] = pipeline::create_compute as *const (); // 0x58
    f[13] = check_feature_support as *const (); // 0x68
    f[14] = descriptor::create_heap as *const (); // 0x70
    f[15] = descriptor::increment_size as *const (); // 0x78
    f[16] = root::create as *const (); // 0x80
    f[17] = descriptor::create_cbv as *const (); // 0x88
    f[18] = descriptor::create_srv as *const (); // 0x90
    f[19] = descriptor::create_uav as *const (); // 0x98
    f[20] = descriptor::create_rtv as *const (); // 0xa0
    f[21] = descriptor::create_dsv as *const (); // 0xa8
    f[22] = descriptor::create_sampler as *const (); // 0xb0
    f[23] = descriptor::copy as *const (); // 0xb8
    f[24] = descriptor::copy_simple as *const (); // 0xc0
    f[25] = resource::allocation_info as *const (); // 0xc8
    f[26] = resource::custom_heap_properties as *const (); // 0xd0
    f[27] = resource::create_committed as *const (); // 0xd8
    f[28] = resource::create_heap as *const (); // 0xe0
    f[29] = resource::create_placed as *const (); // 0xe8
    f[36] = fence::create as *const (); // 0x120
    f[37] = removed_reason as *const (); // 0x128
    f[38] = resource::copyable_footprints as *const (); // 0x130
    f[39] = query::create as *const (); // 0x138
    f[41] = signature::create as *const (); // 0x148
    f[48] = queue::create_x as *const (); // 0x180
    f[57] = unknown_pipeline::<0x1c8> as *const (); // 0x1c8 DeserializeGraphicsPipelineStateX
    f[61] = descriptor::create_sampler_x as *const (); // 0x1e8
    f[62] = pipeline::create_compute_x as *const (); // 0x1f0
    f[67] = pipeline::deserialize_compute as *const (); // 0x218 DeserializeComputePipelineStateX
    f[69] = object::ignore as *const (); // 0x228 debug error filter
    f[70] = descriptor::create_placed_srv as *const (); // 0x230
    f[71] = descriptor::create_placed_uav as *const (); // 0x238
    f[73] = list::create_list_x as *const (); // 0x248
    f[74] = resource::register_page_pool as *const (); // 0x250
    f[75] = resource::unregister_page_pool as *const (); // 0x258
    // CreateCommittedResourceX: its description is PC's plus DCC options,
    // which we have no use for (the AMD upscaler's, on Series S).
    f[76] = resource::create_committed as *const (); // 0x260
    f[78] = frame::set_interval as *const (); // 0x270
    f[79] = frame::schedule as *const (); // 0x278
    f[80] = frame::wait as *const (); // 0x280
    f[81] = frame::statistics as *const (); // 0x288
    f[86] = pipeline::create_stream as *const (); // 0x2b0
    f[108] = resource::allocation_info2 as *const (); // 0x360
    f[127] = resource::create_committed3 as *const (); // 0x3f8
    f[133] = resource::create_at_address as *const (); // 0x428
    Table(f)
};
const _: () = assert!(object::slots(&FUNCTIONS) >= object::console_slots::DEVICE);
