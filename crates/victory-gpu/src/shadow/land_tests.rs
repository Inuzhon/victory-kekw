use super::{Card, PIECE, Shadow};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

#[test]
fn physical_alias_landings_keep_gpu_words_and_later_cpu_bytes() {
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
    assert!(crate::safecopy::on());
    let title = memory(PIECE, true);
    let crate::inplace::Cover::Run(section, offset) = crate::inplace::cover(title, PIECE) else { panic!("a section view") };
    // SAFETY: another view of the same committed section, kept as the
    // other tests' views are so its address is never reused by a test.
    let alias = unsafe { MapViewOfFile(section as _, FILE_MAP_WRITE, (offset >> 32) as u32, offset as u32, PIECE).Value as usize };
    assert_ne!(alias, 0);
    crate::title_memory_remapped(alias, PIECE);
    crate::inplace::title_memory_view(alias, PIECE, section, offset);
    let mut own = vec![0u8; PIECE];
    own[..4].copy_from_slice(&0x1122aa44u32.to_ne_bytes());
    let mut other = own.clone();
    // SAFETY: the live title view; the guard is not armed yet.
    unsafe { std::ptr::copy_nonoverlapping(own.as_ptr(), title as *mut u8, PIECE) };
    let owner = Shadow::unbacked(title as u64, own.as_mut_ptr(), PIECE as u64, true);
    let foreign = Shadow::unbacked(alias as u64, other.as_mut_ptr(), PIECE as u64, true);
    let asked = crate::watch::writes(title, title + PIECE, true).expect("guarded title view").0;
    crate::watch::writes(alias, alias + PIECE, true).expect("guarded alias view");
    owner.copied[0].store(asked, Ordering::Release);
    foreign.copied[0].store(asked, Ordering::Release);
    let mut indices = other.clone();
    indices[..4].copy_from_slice(&0x17u32.to_ne_bytes());
    let mut notes = crate::land::Notes::default();
    // SAFETY: complete, stable fetched bytes; the CPU reference is owned.
    unsafe { foreign.land_card(&[(0, PIECE, indices.as_ptr() as usize)], 0, &mut notes) };
    notes.flush();
    let mut positions = own.clone();
    positions[..4].copy_from_slice(&0x11223344u32.to_ne_bytes());
    // SAFETY: the same piece of the other host GPU copy.
    unsafe { owner.land_card(&[(0, PIECE, positions.as_ptr() as usize)], 0, &mut notes) };
    notes.flush();
    // SAFETY: both title addresses are live views of this dword.
    unsafe {
        assert_eq!((title as *const u32).read(), 0x11223344);
        assert_eq!((alias as *const u32).read(), 0x11223344);
    }
    // A later CPU byte store must still coexist with another GPU byte.
    crate::watch::writing(alias, 1);
    // SAFETY: the guard was opened for this CPU store.
    unsafe { (alias as *mut u8).write(0x88) };
    crate::watch::writes(title, title + PIECE, true).expect("CPU store noted");
    positions[..4].copy_from_slice(&0x11225544u32.to_ne_bytes());
    // SAFETY: the same stable fetched bytes, with a new GPU value.
    unsafe { owner.land_card(&[(0, PIECE, positions.as_ptr() as usize)], 0, &mut notes) };
    notes.flush();
    // SAFETY: the live title view.
    assert_eq!(unsafe { (title as *const u32).read() }, 0x11225588);
}

/// Run alone in fresh processes: shared, private, then file-backed.
/// Each process retains and touches exactly the same eight CPU mirrors.
#[test]
#[ignore = "DXGI nonlocal memory measurement on a discrete adapter"]
fn measure_cpu_mirror_nonlocal_usage() {
    use super::{CardCpu, FILE_CPU_BYTES, PRIVATE_CPU_BYTES};
    const MIB: usize = 1 << 20;
    const SIZE: usize = 32 * MIB;
    let expected_file = std::env::var("VICTORY_CARD_CPU_FILE").as_deref() == Ok("1");
    if expected_file {
        let folder = std::path::PathBuf::from(std::env::var_os("VICTORY_TEST_PAGE_DIR").expect("external test folder"));
        super::cpu_mirror_files(folder.join("mirrors")).unwrap();
    }
    let host = crate::host::host().expect("D3D12 device for this measurement");
    let expected_private = std::env::var("VICTORY_CARD_CPU_HEAP").as_deref() == Ok("1");
    let nonlocal = || host.video_memory_groups().expect("DXGI memory groups")[1][1];
    let before = nonlocal();
    let commit_free = || crate::residency::memory_status().expect("system commit counters").ullAvailPageFile;
    let free_before = commit_free();
    let mut mirrors = Vec::new();
    for tag in 1u8..=8 {
        let (mirror, data) = CardCpu::allocate(SIZE as u64).expect("allocate CPU mirror");
        assert_eq!(mirror.shared().is_none(), expected_private || expected_file);
        // SAFETY: the live mirror owns SIZE writable bytes and is exclusive to this test.
        unsafe { std::ptr::write_bytes(data, tag, SIZE) };
        mirrors.push((mirror, data, tag));
    }
    let live = nonlocal();
    let free_live = commit_free();
    for (_, data, tag) in &mirrors {
        // SAFETY: all eight allocations remain alive, initialized and unmodified.
        assert_eq!(unsafe { data.add(SIZE - 1).read_volatile() }, *tag);
    }
    let private = PRIVATE_CPU_BYTES.load(Ordering::Relaxed);
    let file = FILE_CPU_BYTES.load(Ordering::Relaxed);
    assert_eq!(private, if expected_private && !expected_file { 8 * SIZE as u64 } else { 0 });
    assert_eq!(file, if expected_file { 8 * SIZE as u64 } else { 0 });
    eprintln!("mirror bytes {}: nonlocal before {before}, live {live}, private {private}, file {file}; global free commit before {free_before}, live {free_live}", 8 * SIZE);
    drop(mirrors);
    assert_eq!(PRIVATE_CPU_BYTES.load(Ordering::Relaxed), 0);
    assert_eq!(FILE_CPU_BYTES.load(Ordering::Relaxed), 0);
}

/// A copy in the card's memory of title memory at `title` (its card side
/// is never looked at here), all bytes 0 on the CPU's side.
fn copy_of(title: usize, len: usize) -> Option<Shadow> {
    let (buffer, data) = crate::host::host()?.shared_buffer(len as u64)?;
    // SAFETY: the mapping, `len` bytes.
    unsafe { std::ptr::write_bytes(data, 0, len) };
    let mut shadow = Shadow::new(buffer.clone(), data, 0, title as u64, len as u64);
    shadow.card = Some(Card {
        staging: super::CardCpu::Shared(buffer),
        before: std::sync::OnceLock::new(),
        before_lock: Mutex::new(()),
        dirty: Mutex::default(),
        sent: Mutex::default(),
            touched: Default::default(),
            me: std::sync::OnceLock::new(),
        size: len as u64,
        counted: None,
    });
    Some(shadow)
}

/// Memory that stays (`crate::watch` knows its addresses): private, or a
/// view noted as the runtime notes the title's.
fn memory(len: usize, view: bool) -> usize {
    use windows_sys::Win32::System::Memory as mem;
    // SAFETY: plain allocations of our own.
    unsafe {
        if !view {
            return mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as usize;
        }
        let section = mem::CreateFileMappingW(-1isize as _, std::ptr::null(), mem::PAGE_READWRITE, 0, len as u32, std::ptr::null());
        let at = mem::MapViewOfFile(section, mem::FILE_MAP_WRITE, 0, 0, len).Value as usize;
        crate::inplace::title_memory_section(section as usize, len as u64, true);
        crate::title_memory_remapped(at, len);
        crate::inplace::title_memory_view(at, len, section as usize, 0);
        at
    }
}

fn random(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 8) as usize
}

/// [`Shadow::land_card`] leaves title memory and the CPU's side as
/// [`Shadow::card_merge_relay`] does, with title bytes that went up
/// behind the fetch, or have not gone up, left out.
#[test]
fn pieces_land_as_the_merge_one_by_one_lands_them() {
    assert!(crate::safecopy::on());
    const LEN: usize = 3 * PIECE;
    let mut seed = 0x1234_5678_9abcu64;
    for view in [false, true] {
        let (a, b) = (memory(LEN, view), memory(LEN, view));
        let (Some(one), Some(many)) = (copy_of(a, LEN), copy_of(b, LEN)) else {
            return; // no host GPU
        };
        // SAFETY: the two memories and the two mappings.
        let bytes = |at: usize| unsafe { std::slice::from_raw_parts_mut(at as *mut u8, LEN) };
        for round in 0..40u32 {
            let base: Vec<u8> = (0..LEN).map(|_| random(&mut seed) as u8).collect();
            let (mut held, mut title, mut now) = (base.clone(), base.clone(), base);
            let (mut dirty, mut sent) = (Vec::new(), Vec::new());
            for k in 0..120 {
                let at = random(&mut seed) % LEN / 4 * 4;
                let n = (random(&mut seed) % 900 / 4 * 4).min(LEN - at);
                match k % 4 {
                    0 | 1 => now[at..at + n].fill(random(&mut seed) as u8),
                    2 => title[at..at + n].fill(random(&mut seed) as u8),
                    // Title bytes put into the CPU's side meanwhile.
                    _ => {
                        let byte = random(&mut seed) as u8;
                        held[at..at + n].fill(byte);
                        title[at..at + n].fill(byte);
                        if k % 8 == 3 {
                            dirty.push((at, at + n));
                        } else {
                            sent.push((at, at + n, u64::from(round % 3) + (k as u64 / 16)));
                        }
                    }
                }
            }
            let after = 4u64;
            for (shadow, at) in [(&one, a), (&many, b)] {
                crate::watch::writing(at, LEN);
                bytes(at).copy_from_slice(&title);
                bytes(shadow.data as usize).copy_from_slice(&held);
                let card = shadow.card.as_ref().expect("made with one");
                *card.dirty.lock().unwrap() = dirty.clone();
                *card.sent.lock().unwrap() = super::SentRuns::of(&sent);
            }
            let pieces: Vec<(usize, usize)> = (0..3).map(|p| (p * PIECE + 16, (p + 1) * PIECE - 4)).collect();
            let mut scratch = Vec::new();
            for &(lo, hi) in &pieces {
                one.card_merge_relay(lo, &now[lo..hi], after, &mut scratch);
            }
            let addressed: Vec<(usize, usize, usize)> =
                pieces.iter().map(|&(lo, hi)| (lo, hi, now.as_ptr() as usize + lo)).collect();
            let mut notes = crate::land::Notes::default();
            // SAFETY: the fetched bytes are `now`'s.
            unsafe { many.land_card(&addressed, after, &mut notes) };
            notes.flush();
            assert!(bytes(a) == bytes(b), "title memory, round {round}");
            assert!(bytes(one.data as usize) == bytes(many.data as usize), "the CPU's side, round {round}");
        }
    }
}

/// Landings of one copy on several threads, the title writing dwords of
/// the same blocks, and the title's bytes put into the CPU's side under
/// the shaders' writes ([`Shadow::merge_under_writes`]), all at once. The
/// card has never received the title's bytes: what is fetched holds older
/// ones there, which must not be taken for shaders' writes.
#[test]
fn landings_and_title_bytes_going_in_keep_each_others_bytes() {
    assert!(crate::safecopy::on());
    const BLOCKS: usize = 16;
    const LEN: usize = BLOCKS * PIECE;
    let title = memory(LEN, true);
    let Some(shadow) = copy_of(title, LEN) else {
        return; // no host GPU
    };
    shadow.pending.lock().unwrap().push((title, title + LEN));
    shadow.has_pending.store(true, Ordering::Release);
    // SAFETY: committed, aligned; touched as atomics or by the landing's
    // stores of whole dwords.
    let dword = |i: usize| unsafe { &*((title + i * 4) as *const AtomicU32) };
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let writer = s.spawn(|| {
            let mut value = 1u32;
            while !stop.load(Ordering::Relaxed) {
                for i in (1..LEN / 4).step_by(4 * 331) {
                    assert_eq!(dword(i).swap(value, Ordering::Relaxed), value - 1, "dword {i}: undone");
                }
                value += 1;
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            value - 1
        });
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                let mut runs = i64::MAX as usize;
                assert!(!shadow.merge_under_writes(title, LEN, &mut runs));
                // Sent up, as the preparing of a submission would: noted
                // with a number behind the fetches'.
                let card = shadow.card.as_ref().expect("made with one");
                let mut dirty = card.dirty.lock().unwrap();
                let mut sent = card.sent.lock().unwrap();
                sent.note(9, std::mem::take(&mut *dirty));
            }
        });
        let mut now = vec![0u8; LEN];
        for round in 1..200u32 {
            for block in (0..BLOCKS).filter(|b| !(*b as u32 * 5 + round).is_multiple_of(3)) {
                for i in (block * PIECE / 4 + 3..(block + 1) * PIECE / 4).step_by(4) {
                    now[i * 4..i * 4 + 4].copy_from_slice(&(round << 20 | i as u32).to_le_bytes());
                }
            }
            let at = now.as_ptr() as usize;
            crate::land::each(BLOCKS, &|b| {
                let mut notes = crate::land::Notes::default();
                let (lo, hi) = (b * PIECE, (b + 1) * PIECE);
                // SAFETY: the fetched bytes are `now`'s; each block once.
                unsafe { shadow.land_card(&[(lo, hi, at + lo)], 8, &mut notes) };
                notes.flush();
            });
            for i in (3..LEN / 4).step_by(4 * 53) {
                let expect = u32::from_le_bytes(now[i * 4..i * 4 + 4].try_into().expect("four"));
                assert_eq!(dword(i).load(Ordering::Relaxed), expect, "round {round} dword {i}");
            }
        }
        stop.store(true, Ordering::Relaxed);
        let last = writer.join().expect("nothing undone");
        assert!((1..LEN / 4).step_by(4 * 331).all(|i| dword(i).load(Ordering::Relaxed) == last));
    });
}
