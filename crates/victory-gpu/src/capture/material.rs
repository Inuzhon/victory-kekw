//! Compare the title, CPU mirror and GPU bytes read by the character material
//! draw. `VICTORY_MATERIAL_PROBE` supplies its title buffer and two row offsets
//! as hexadecimal values. The probe samples one matching draw per Present.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{D3D12_RANGE, ID3D12Resource};

use crate::host::HostList;
use crate::shadow::Shadow;

const ROW_BYTES: usize = 16;
const BYTES: usize = ROW_BYTES * 2;

pub(crate) struct Config {
    pub(crate) base: u64,
    pub(crate) rows: [u64; 2],
}

pub(crate) fn config() -> Option<&'static Config> {
    static CONFIG: OnceLock<Option<Config>> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let value = std::env::var("VICTORY_MATERIAL_PROBE").ok()?;
        let mut words = value.split(',').map(|word| u64::from_str_radix(word.trim().trim_start_matches("0x"), 16).ok());
        let result = match (words.next().flatten(), words.next().flatten(), words.next().flatten(), words.next()) {
            (Some(base), Some(first), Some(second), None) if base != 0 && first < second && first % 4 == 0 && second % 4 == 0 => {
                Some(Config { base, rows: [first, second] })
            }
            _ => None,
        };
        if result.is_none() {
            tracing::warn!("VICTORY_MATERIAL_PROBE expects a buffer and two ascending word-aligned offsets");
        }
        if let Some(config) = &result {
            tracing::info!(base = format_args!("{:#x}", config.base), rows = format_args!("{:x?}", config.rows), "character material probe armed");
        }
        result
    }).as_ref()
}

static PRESENT: AtomicU64 = AtomicU64::new(0);
static LAST: AtomicU64 = AtomicU64::new(0);

pub(crate) fn skipped(reason: &'static str) {
    static REPORTED: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    if REPORTED.lock().unwrap_or_else(|e| e.into_inner()).insert(reason) {
        tracing::info!(reason, "character material probe skipped a draw");
    }
}

pub(crate) fn present(frame: u64) {
    if config().is_some() {
        PRESENT.store(frame, Relaxed);
    }
}

type Words = [u32; ROW_BYTES / 4];

fn words(bytes: &[u8]) -> Words {
    std::array::from_fn(|i| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap_or_default()))
}

fn read_words(address: *const u8) -> Option<Words> {
    let mut bytes = [0; ROW_BYTES];
    crate::host::read_into(address, &mut bytes).then(|| words(&bytes))
}

#[derive(Default)]
struct Cpu {
    guest: [Option<Words>; 2],
    mirror: [Option<Words>; 2],
    selector: Option<u32>,
}

pub(crate) struct Probe {
    readback: ID3D12Resource,
    cpu: Arc<Mutex<Cpu>>,
    present: u64,
    shadow: u64,
    slot: u32,
    selector: u32,
    rows: [u64; 2],
    written: bool,
}

pub(crate) fn record(
    list: &HostList,
    config: &Config,
    shadow: Arc<Shadow>,
    (slot, constant): (u32, u64),
    size: u64,
) -> Result<Option<Probe>, &'static str> {
    let mut raw = [0u8; 4];
    if !crate::host::read_into(constant as *const u8, &mut raw) {
        return Err("material selector memory unreadable");
    }
    let selector = u32::from_le_bytes(raw);
    let active = u64::from(selector & !3);
    if active + ROW_BYTES as u64 > size {
        return Err("draw selects outside the material SRV");
    }
    if !shadow.carded() {
        return Err("material shadow is outside card memory");
    }
    let mut rows = if config.rows.contains(&active) { config.rows } else { [config.rows[0], active] };
    rows.sort_unstable();
    let address = |row| config.base.checked_add(row).ok_or("material address overflow");
    let addresses = [address(rows[0])?, address(rows[1])?];
    if addresses.iter().any(|&address| shadow.offset_in(address).is_none() || shadow.left(address) < ROW_BYTES as u64) {
        return Err("material rows are outside the bound shadow");
    }
    let offsets = addresses.map(|address| shadow.offset(address));
    let present = PRESENT.load(Relaxed);
    if present == 0 || LAST.fetch_max(present, Relaxed) >= present {
        return Ok(None);
    }
    let readback = crate::host::host_made().and_then(|host| host.read_back_buffer(BYTES as u64)).ok_or("no material readback buffer")?;
    list.keep(&readback);
    list.keep(&shadow.buffer);
    // SAFETY: these offsets are in the live buffer bound as a shader input
    // here. Its prelude leaves it in COMMON. Our copy and its next SRV read
    // can both use implicit read promotion. Never infer the current state
    // from a write declared in an earlier submission.
    unsafe {
        for (i, offset) in offsets.into_iter().enumerate() {
            list.list.CopyBufferRegion(&readback, (i * ROW_BYTES) as u64, &shadow.buffer, offset, ROW_BYTES as u64);
        }
    }
    let shadow_id = shadow.id();
    let written = shadow.written();
    let cpu = Arc::new(Mutex::new(Cpu::default()));
    let submitted = cpu.clone();
    list.defer_host_read(addresses[0] as usize, (addresses[1] - addresses[0]) as usize + ROW_BYTES, move || {
        let guest = addresses.map(|address| read_words(address as *const u8));
        let mirror = offsets.map(|offset| read_words(shadow.card_data().wrapping_add(offset as usize)));
        let mut raw = [0; 4];
        let selector = crate::host::read_into(constant as *const u8, &mut raw).then(|| u32::from_le_bytes(raw));
        *submitted.lock().unwrap_or_else(|e| e.into_inner()) = Cpu { guest, mirror, selector };
    });
    Ok(Some(Probe { readback, cpu, present, shadow: shadow_id, slot, selector, rows, written }))
}

impl Probe {
    pub(crate) fn finished(self) {
        let mut mapped = std::ptr::null_mut();
        let mut bytes = [0; BYTES];
        // SAFETY: called after the list fence; the buffer received this range.
        unsafe {
            if self.readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: BYTES }), Some(&mut mapped)).is_err() {
                return;
            }
            if !mapped.is_null() {
                std::ptr::copy_nonoverlapping(mapped.cast::<u8>(), bytes.as_mut_ptr(), BYTES);
            }
            self.readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        }
        if mapped.is_null() {
            return;
        }
        let gpu = [words(&bytes[..ROW_BYTES]), words(&bytes[ROW_BYTES..])];
        let cpu = self.cpu.lock().unwrap_or_else(|e| e.into_inner());
        tracing::info!(
            near_present = self.present, shadow = self.shadow, slot = self.slot,
            rows = format_args!("{:x?}", self.rows), written = self.written,
            recording_selector = self.selector, submitting_selector = ?cpu.selector,
            guest = format_args!("{:08x?}", cpu.guest), mirror = format_args!("{:08x?}", cpu.mirror),
            gpu = format_args!("{gpu:08x?}"), "character material rows"
        );
    }
}
