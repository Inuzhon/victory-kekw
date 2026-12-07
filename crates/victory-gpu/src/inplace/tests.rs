use super::*;

/// Views as the runtime tells them: a range inside one view, or over
/// views that continue each other in one section, is one run; over
/// views from elsewhere it is scattered; over a gap it has holes.
#[test]
fn the_views_say_how_much_of_a_range_is_there() {
    const K64: usize = 64 << 10;
    // Addresses nothing has: only the record is asked.
    let at = 0x7ff1_0000_0000_usize;
    for (block, blocks) in [(0, 1), (1, 1), (4, 2)] {
        super::title_memory_view(at + block * K64, blocks * K64, 7, 0);
    }
    let shown = |from: usize, len: usize| super::shown_bytes(at + from, len);
    assert_eq!(shown(0, 8 * K64), Some(4 * K64 as u64));
    assert_eq!(shown(100, K64), Some(K64 as u64));
    assert_eq!(shown(K64 + 100, 2 * K64), Some(K64 as u64 - 100));
    assert_eq!(shown(5 * K64 + 1, 10), Some(10));
    assert_eq!(shown(2 * K64, 2 * K64), None);
    assert_eq!(shown(6 * K64, 2 * K64), None);
    // The same as runs: views that touch are one, cut to the range.
    let runs = |from: usize, len: usize| super::shown_runs(at + from, len);
    assert_eq!(runs(0, 8 * K64), vec![(at, 2 * K64), (at + 4 * K64, 2 * K64)]);
    assert_eq!(runs(100, K64), vec![(at + 100, K64)]);
    assert_eq!(runs(5 * K64 + 1, 10), vec![(at + 5 * K64 + 1, 10)]);
    assert_eq!(runs(2 * K64, 2 * K64), vec![]);
    super::views_gone(at + K64, K64);
    assert_eq!(shown(0, 2 * K64), Some(K64 as u64));
    assert_eq!(runs(0, 2 * K64), vec![(at, K64)]);
    super::views_gone(at, 8 * K64);
    assert_eq!(shown(0, 8 * K64), None);
}

#[test]
fn views_say_what_one_placed_buffer_could_show() {
    let mut views = BTreeMap::new();
    let at = 0x7_0000_0000usize;
    views.insert(at, (4 * K64, 9, 16 * K64 as u64));
    // Continues the first in the section.
    views.insert(at + 4 * K64, (2 * K64, 9, 20 * K64 as u64));
    // Follows in address, from elsewhere in the section.
    views.insert(at + 6 * K64, (K64, 9, 3 * K64 as u64));
    // After a gap of one page.
    views.insert(at + 8 * K64, (K64, 9, 4 * K64 as u64));
    assert_eq!(cover_in(&views, at + K64, 2 * K64), Cover::Run(9, 17 * K64 as u64));
    assert_eq!(cover_in(&views, at + K64, 5 * K64), Cover::Run(9, 17 * K64 as u64));
    assert_eq!(cover_in(&views, at, 7 * K64), Cover::Scattered);
    assert_eq!(cover_in(&views, at + 6 * K64, 3 * K64), Cover::Holes);
    assert_eq!(cover_in(&views, at + 7 * K64, K64), Cover::None);
    assert_eq!(cover_in(&views, at - K64, 2 * K64), Cover::None);
}

/// The stretch around a run: views on both sides that follow in memory
/// and in the section, up to a view from elsewhere or a gap.
#[test]
fn a_stretch_is_the_views_around_a_run_that_follow_in_the_section() {
    let mut views = BTreeMap::new();
    let at = 0x7_2000_0000usize;
    // From elsewhere in the section, just below.
    views.insert(at - K64, (K64, 9, 40 * K64 as u64));
    for (k, n) in [(0usize, 2usize), (2, 3), (5, 1)] {
        views.insert(at + k * K64, (n * K64, 9, ((10 + k) * K64) as u64));
    }
    // Next in memory, of another section; then a gap.
    views.insert(at + 6 * K64, (K64, 8, 16 * K64 as u64));
    views.insert(at + 8 * K64, (K64, 9, 18 * K64 as u64));
    let whole = Some((at, 6 * K64, 9, 10 * K64 as u64));
    assert_eq!(stretch_in(&views, at + 3 * K64 + 5, 10), whole);
    assert_eq!(stretch_in(&views, at, 6 * K64), whole);
    assert_eq!(stretch_in(&views, at + 5 * K64, 2 * K64), None, "into the other section");
    assert_eq!(stretch_in(&views, at + 6 * K64, K64), Some((at + 6 * K64, K64, 8, 16 * K64 as u64)));
    assert_eq!(stretch_in(&views, at + 7 * K64, K64), None, "the gap");
}

/// What the runtime forgets when memory is mapped anew.
#[test]
fn remapped_memory_forgets_its_views() {
    let at = 0x7_4000_0000usize;
    title_memory_view(at, 4 * K64, 77, 0);
    title_memory_view(at + 4 * K64, K64, 77, 4 * K64 as u64);
    assert_eq!(cover(at, 5 * K64), Cover::Run(77, 0));
    // One page inside the first view goes: the whole view is forgotten
    // (the runtime maps and tells again what stays of it).
    views_gone(at + K64, K64);
    assert_eq!(cover(at, K64), Cover::None);
    assert_eq!(cover(at + 4 * K64, K64), Cover::Run(77, 4 * K64 as u64));
    views_gone(at + 4 * K64, K64);
    assert_eq!(cover(at + 4 * K64, K64), Cover::None);
}

#[test]
fn native_import_requires_the_current_eligible_section_generation() {
    const AT: usize = 0x6d00_0000_0000;
    // SAFETY: a pagefile section owned and closed by this test.
    unsafe {
        let section = mem::CreateFileMappingW(
            windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
            std::ptr::null(),
            mem::PAGE_READWRITE | mem::SEC_COMMIT,
            0,
            (2 * K64) as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let handle = section as usize;

        title_memory_section(handle, (2 * K64) as u64, false);
        title_memory_view(AT, K64, handle, 0);
        title_memory_view(AT + K64, K64, handle, K64 as u64);
        assert!(
            native_stretch(AT, 2 * K64).is_none(),
            "an ineligible backing must not reach a native import API"
        );

        // Reusing a numeric handle with different eligibility cannot
        // bless views that still identify the previous generation.
        title_memory_section(handle, (2 * K64) as u64, true);
        assert!(native_stretch(AT, 2 * K64).is_none());
        views_gone(AT, 2 * K64);

        // Independent eligible sections retain their existing import.
        title_memory_view(AT, 2 * K64, handle, 0);
        let duplicate = native_stretch(AT, 2 * K64).expect("eligible current section");
        assert!(!duplicate.section.is_null());
        drop(duplicate);

        // Once the section owner is gone, even an address record that
        // has not yet been retired cannot make a recycled handle valid.
        title_memory_section_gone(handle);
        assert!(native_stretch(AT, 2 * K64).is_none());
        views_gone(AT, 2 * K64);
        windows_sys::Win32::Foundation::CloseHandle(section);
    }
}

/// Only private memory committed whole, read-write, is taken for a part.
#[test]
fn only_private_memory_committed_whole_is_a_part() {
    // SAFETY: an allocation of the test's own.
    unsafe {
        let base = mem::VirtualAlloc(std::ptr::null(), 8 * K64, mem::MEM_RESERVE, mem::PAGE_NOACCESS).cast::<u8>();
        assert!(!base.is_null());
        assert!(!private_whole(base as usize, K64), "reserved only");
        mem::VirtualAlloc(base.cast(), 4 * K64, mem::MEM_COMMIT, mem::PAGE_READWRITE);
        assert!(private_whole(base as usize, 4 * K64));
        assert!(private_whole(base as usize + K64, 2 * K64));
        assert!(!private_whole(base as usize, 5 * K64), "reaches into the reserved half");
        let mut old = 0;
        mem::VirtualProtect(base.cast(), K64, mem::PAGE_READONLY, &mut old);
        assert!(!private_whole(base as usize, 2 * K64), "a guarded page");
        mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE);
    }
}

pub(crate) fn warp() -> Option<ID3D12Device> {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Dxgi::*;
    // SAFETY: plain DXGI queries and device creation on the software
    // adapter; a card is never opened.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        let adapter: IDXGIAdapter = factory.EnumWarpAdapter().ok()?;
        let desc = adapter.cast::<IDXGIAdapter1>().ok()?.GetDesc1().ok()?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
            return None;
        }
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
        device
    }
}

/// The probe, whole, on the software adapter: the same calls the card
/// gets. The runtime's and the kernel's rules hold there; the card's
/// driver is what a run with `VICTORY_INPLACE_PROBE=1` adds.
#[test]
fn warp_probe_opens_title_like_memory_and_the_gpu_sees_its_bytes() {
    let _turn = crate::indirect::tests::warp_turn();
    let Some(device) = warp() else { return };
    if device.cast::<ID3D12Device13>().is_err() {
        eprintln!("no ID3D12Device13 here: parts of an allocation cannot be opened");
        return;
    }
    let probe = probe(&device, &|| None, 4);
    for line in &probe.lines {
        eprintln!("in place probe: {line}");
    }
    assert!(probe.part_reads, "the GPU reads private memory in place");
    assert!(probe.part_writes, "GPU writes land in private memory");
    assert!(probe.section_reads && probe.section_writes, "a committed section in place");
    assert!(probe.section_outlives_views, "the section's heap does not depend on views");
    assert!(probe.reserved_section_refused, "a reserved section is refused");
}

/// Stage 1's own call on the software adapter: a title buffer that
/// begins and ends off the 64 KiB lines is placed over its pages, the
/// GPU reads the buffer's bytes at the offset the views use, and its
/// write lands at the title's address. Memory that is not committed
/// whole is turned down without asking the host.
#[test]
fn warp_a_title_buffer_in_place_shows_its_bytes_at_its_offset() {
    let _turn = crate::indirect::tests::warp_turn();
    let Some(device) = warp() else { return };
    if device.cast::<ID3D12Device13>().is_err() {
        return;
    }
    // SAFETY: an allocation of the test's own.
    unsafe {
        let base = mem::VirtualAlloc(std::ptr::null(), 8 * K64, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE).cast::<u8>();
        let (start, len) = (base as u64 + K64 as u64 + 0x1230, 2 * K64 as u64 + 5);
        let placed = place_part(&device, start, len).unwrap_or_else(|e| panic!("not placed: {e:?}"));
        assert_eq!(placed.bias, 0x1230);
        assert_eq!(placed.gpu, placed.buffer.GetGPUVirtualAddress() + 0x1230);
        assert_eq!(placed.buffer.GetDesc().Width, 3 * K64 as u64, "the pages that hold the buffer");
        let mut rig = Rig::new(&device).unwrap();
        fill(start as *mut u8, len as usize, 7);
        let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
        assert!(same(start as *const u8, &got), "the GPU reads the title buffer's bytes");
        rig.store(&placed.buffer, placed.bias + 16, &[0xa5; 64]).unwrap();
        assert!(same((start + 16) as *const u8, &[0xa5; 64]), "the GPU's write is at the title's address");
        drop(placed);
        // Half of it decommitted: turned down, the host not asked.
        // The heap lets go of the pages a moment after its last
        // reference, if the adapter is busy with other tests' work.
        let gone = (0..500).any(|_| {
            let done = mem::VirtualFree(base.add(2 * K64).cast(), K64, mem::MEM_DECOMMIT) != 0;
            if !done {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            done
        });
        assert!(gone, "the heap keeps the pages");
        assert!(matches!(place_part(&device, start, len), Err(None)));
        mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE);
    }
}

/// The census names each kind of memory.
#[test]
fn census_tells_private_memory_from_views() {
    // SAFETY: an allocation of the test's own.
    unsafe {
        let base = mem::VirtualAlloc(std::ptr::null(), 8 * K64, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as u64;
        let view = 0x7_8000_0000u64;
        title_memory_view(view as usize, 2 * K64, 5, 0);
        title_memory_view(view as usize + 2 * K64, K64, 5, 9 * K64 as u64);
        let lines = census_of(&[(base, 2 * K64 as u64, false), (base + 4 * K64 as u64, K64 as u64, true), (view, K64 as u64, true), (view, 3 * K64 as u64, false)]);
        let text = lines.join("\n");
        assert!(text.contains("census, title buffers: 2 of"), "{text}");
        assert!(text.contains("census,   private, committed whole (a part can be opened): 1 of"), "{text}");
        assert!(text.contains("census,   view memory, scattered pages: 1 of"), "{text}");
        assert!(text.contains("census,   view memory, one run of a section (one placed buffer): 1 of"), "{text}");
        views_gone(view as usize, 3 * K64);
        mem::VirtualFree(base as *mut c_void, 0, mem::MEM_RELEASE);
    }
}

/// The openability predicate names the two backing kinds a placement can use and the reasons
/// the other ranges cannot be opened, without creating anything.
#[test]
fn openability_names_private_and_view_memory_and_the_refusals() {
    let _turn = crate::indirect::tests::warp_turn();
    const K: usize = 64 << 10;
    // SAFETY: allocations of the test's own.
    unsafe {
        let private = mem::VirtualAlloc(std::ptr::null(), 8 * K, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as u64;
        assert_eq!(openability(private, 4 * K as u64), Openability::Private);
        let reserved = mem::VirtualAlloc(std::ptr::null(), 8 * K, mem::MEM_RESERVE, mem::PAGE_NOACCESS) as u64;
        assert_eq!(openability(reserved, K as u64), Openability::Refused(NotOpenable::Unmapped));
        mem::VirtualFree(private as *mut c_void, 0, mem::MEM_RELEASE);
        mem::VirtualFree(reserved as *mut c_void, 0, mem::MEM_RELEASE);
    }
    // A range only the view registry knows, at one section run; then adjacent views from
    // elsewhere (scattered) and a gap (holes).
    let at = 0x7_9000_0000usize;
    title_memory_view(at, 2 * K, 77, 8 * K as u64);
    assert_eq!(openability(at as u64, 2 * K as u64), Openability::View { section: 77, offset: 8 * K as u64 });
    title_memory_view(at + 2 * K, K, 78, 0);
    assert_eq!(openability(at as u64, 3 * K as u64), Openability::Refused(NotOpenable::Scattered));
    title_memory_view(at + 4 * K, K, 77, 9 * K as u64);
    assert_eq!(openability(at as u64, 5 * K as u64), Openability::Refused(NotOpenable::Holes));
    views_gone(at, 5 * K);
    assert_eq!(openability(at as u64, K as u64), Openability::Refused(NotOpenable::Unmapped));
}

/// Our own view of a section run is unmapped when the last placed buffer that holds it goes,
/// and not before: a heap is opened on it, so it must outlive the heap.
#[test]
fn our_section_view_is_unmapped_with_its_last_holder() {
    let _turn = crate::indirect::tests::warp_turn();
    const K: usize = 64 << 10;
    // SAFETY (the whole test): the section, placeholder and views made here.
    unsafe {
        let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
        let section = mem::CreateFileMappingW(
            windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
            std::ptr::null(),
            mem::PAGE_READWRITE | mem::SEC_RESERVE,
            0,
            8 * K as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let hole = mem::VirtualAlloc2(
            process,
            std::ptr::null(),
            8 * K,
            mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER,
            mem::PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        )
        .cast::<u8>();
        assert!(!hole.is_null());
        mem::VirtualFree(hole.cast(), 4 * K, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
        // A title view of the section's first four pages, committed as `xmem` commits them.
        let view = mem::MapViewOfFile3(
            section,
            process,
            hole.cast(),
            0,
            4 * K,
            mem::MEM_REPLACE_PLACEHOLDER,
            mem::PAGE_READWRITE,
            std::ptr::null_mut(),
            0,
        );
        assert!(!view.Value.is_null());
        assert!(!mem::VirtualAlloc(view.Value, 4 * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
        let state = |at: usize| {
            let mut info: mem::MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            let n = mem::VirtualQuery(at as *const c_void, &mut info, std::mem::size_of_val(&info));
            if n == 0 { 0 } else { info.State }
        };
        let ours = super::SectionView::map(section as usize, 0, 2 * K).expect("a view of ours");
        let base = ours.base();
        assert_eq!(state(base), mem::MEM_COMMIT, "our view is a mapping");
        let second = ours.clone();
        drop(ours);
        assert_eq!(state(base), mem::MEM_COMMIT, "held by the second reference");
        drop(second);
        assert_ne!(state(base), mem::MEM_COMMIT, "unmapped with the last holder");
        assert_ne!(mem::UnmapViewOfFile2(process, view, mem::MEM_PRESERVE_PLACEHOLDER), 0);
        mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
        mem::VirtualFree(hole.add(4 * K).cast(), 0, mem::MEM_RELEASE);
        windows_sys::Win32::Foundation::CloseHandle(section);
    }
}

/// A window of the page pool over more than one title view is placed through our own view of
/// its run: the card reads and writes the title's bytes, the title's views stay free to
/// change, and our view is unmapped with the last placed buffer.
#[test]
fn warp_a_page_pool_window_is_placed_over_our_view_of_its_run() {
    const K: usize = 64 << 10;
    let _turn = crate::indirect::tests::warp_turn();
    let Some(device) = warp() else { return; };
    if windows::core::Interface::cast::<ID3D12Device13>(&device).is_err() {
        return;
    }
    // SAFETY (the whole test): the section, placeholder and views made here.
    unsafe {
        let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
        let section = mem::CreateFileMappingW(
            windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
            std::ptr::null(),
            mem::PAGE_READWRITE | mem::SEC_RESERVE,
            0,
            8 * K as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        // The runtime registers a section it makes with the in-place tables, with whether the
        // host may import this exact backing; a test makes its own and registers it so.
        title_memory_section(section as usize, 8 * K as u64, true);
        // Above 4 GiB where the host still has the address: the old port gate is not part
        // of this mechanism. Any free placeholder does if the hint is taken.
        let hint = 0x60_0000_0000usize as *const c_void;
        let mut hole = mem::VirtualAlloc2(process, hint, 8 * K, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0).cast::<u8>();
        if hole.is_null() {
            hole = mem::VirtualAlloc2(process, std::ptr::null(), 8 * K, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0).cast::<u8>();
        }
        assert!(!hole.is_null());
        let base = hole as u64;
        // Two title views that follow in memory and in the section: pages 0..3 and 3..8.
        mem::VirtualFree(hole.add(3 * K).cast(), 5 * K, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
        let mut views = Vec::new();
        for (page, n) in [(0usize, 3usize), (3, 5)] {
            let view = mem::MapViewOfFile3(
                section,
                process,
                hole.add(page * K).cast(),
                (page * K) as u64,
                n * K,
                mem::MEM_REPLACE_PLACEHOLDER,
                mem::PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            );
            assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
            assert!(!mem::VirtualAlloc(view.Value, n * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
            title_memory_view(view.Value as usize, n * K, section as usize, (page * K) as u64);
            views.push(view);
        }
        let start = base + K as u64 + 0x40;
        let len = 5 * K as u64;
        let placed = place_view_part(&device, start, len).unwrap_or_else(|e| panic!("not placed: {e:?}"));
        assert_eq!(placed.bias, 0x40);
        let keep_base = placed.keep.as_ref().map(|view| view.base()).expect("our view is kept");
        // One region (one view and one heap) for the run, shared by the placements in it.
        assert_eq!(region_count(), 1);
        let mut rig = Rig::new(&device).unwrap();
        for (i, b) in std::slice::from_raw_parts_mut(start as *mut u8, len as usize).iter_mut().enumerate() {
            *b = (i * 7 + 3) as u8;
        }
        let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
        assert!(got == std::slice::from_raw_parts(start as *const u8, len as usize), "the card reads the title's bytes, across both views");
        rig.store(&placed.buffer, placed.bias + 3 * K as u64, &[0x5a; 256]).unwrap();
        assert!(std::slice::from_raw_parts((start + 3 * K as u64) as *const u8, 256).iter().all(|&b| b == 0x5a), "the card's write shows in the title's view");
        // The title's own views may change under the heap; ours is the section's.
        let mut old = 0;
        assert_ne!(mem::VirtualProtect(views[0].Value, 256, mem::PAGE_READONLY, &mut old), 0);
        assert_ne!(mem::VirtualProtect(views[0].Value, 256, mem::PAGE_READWRITE, &mut old), 0);
        let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
        assert!(got == std::slice::from_raw_parts(start as *const u8, len as usize), "the card still reads the section's pages");
        // A second placement in the same run shares its view and heap.
        let second = place_view_part(&device, base + 6 * K as u64, 100).unwrap_or_else(|e| panic!("not placed: {e:?}"));
        assert_eq!(region_count(), 1, "the second placement shares the run's heap");
        assert_eq!(rig.fetch(&second.buffer, second.bias, 100).unwrap().len(), 100);
        // The title showing other pages there forgets the region; what was placed keeps it
        // alive until it goes.
        crate::inplace::title_memory_freeing(base as usize, 8 * K);
        assert_eq!(region_count(), 0, "the run is forgotten");
        drop((placed, second));
        // Our view went with the last holder: the address is free again.
        let mut info: mem::MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        let n = mem::VirtualQuery(keep_base as *const c_void, &mut info, std::mem::size_of_val(&info));
        assert!(n != 0 && info.State != mem::MEM_COMMIT, "our view is unmapped with the placed buffer");
        for view in views {
            assert_ne!(mem::UnmapViewOfFile2(process, view, mem::MEM_PRESERVE_PLACEHOLDER), 0);
        }
        crate::inplace::views_gone(base as usize, 8 * K);
        title_memory_section_gone(section as usize);
        mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
        mem::VirtualFree(hole.add(3 * K).cast(), 0, mem::MEM_RELEASE);
        windows_sys::Win32::Foundation::CloseHandle(section);
    }
}

/// View memory that is not one run of one section, and private memory, are refused by the
/// page-pool placement: the caller makes a copy as before.
#[test]
fn place_view_part_refuses_scattered_and_private_memory() {
    const K: usize = 64 << 10;
    let _turn = crate::indirect::tests::warp_turn();
    let Some(device) = warp() else { return; };
    if windows::core::Interface::cast::<ID3D12Device13>(&device).is_err() {
        return;
    }
    // SAFETY (the whole test): the sections, placeholder and views made here.
    unsafe {
        let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
        let mut sections = Vec::new();
        for _ in 0..2 {
            let s = mem::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE | mem::SEC_RESERVE,
                0,
                2 * K as u32,
                std::ptr::null(),
            );
            assert!(!s.is_null());
            sections.push(s);
        }
        let hole = mem::VirtualAlloc2(process, std::ptr::null(), 4 * K, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0).cast::<u8>();
        assert!(!hole.is_null());
        mem::VirtualFree(hole.cast(), 2 * K, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
        let mut views = Vec::new();
        for (i, section) in sections.iter().enumerate() {
            let view = mem::MapViewOfFile3(
                *section,
                process,
                hole.add(i * 2 * K).cast(),
                0,
                2 * K,
                mem::MEM_REPLACE_PLACEHOLDER,
                mem::PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            );
            assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
            assert!(!mem::VirtualAlloc(view.Value, 2 * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
            title_memory_view(view.Value as usize, 2 * K, *section as usize, 0);
            views.push(view);
        }
        // Adjacent in address, from two sections: scattered.
        let refused = matches!(place_view_part(&device, hole as u64, 4 * K as u64), Err((crate::residency::NoDirect::NotOpenable, _)));
        assert!(refused, "a scattered range is refused");
        // Private memory is the other mechanism's; the page-pool placement refuses it too.
        let private = mem::VirtualAlloc(std::ptr::null(), 4 * K, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE);
        assert!(!private.is_null());
        let refused = matches!(place_view_part(&device, private as u64, 2 * K as u64), Err((crate::residency::NoDirect::NotOpenable, _)));
        assert!(refused, "private memory is not page-pool memory");
        mem::VirtualFree(private, 0, mem::MEM_RELEASE);
        for view in views {
            assert_ne!(mem::UnmapViewOfFile2(process, view, mem::MEM_PRESERVE_PLACEHOLDER), 0);
        }
        crate::inplace::views_gone(hole as usize, 4 * K);
        mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
        mem::VirtualFree(hole.add(2 * K).cast(), 0, mem::MEM_RELEASE);
        for section in sections {
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }
}

/// Our view keeps a section's pages alive after the title's own view is unmapped and the
/// section handle closed: a page-free or a section close cannot recycle the bytes under a
/// placed heap.
#[test]
fn our_view_keeps_the_sections_pages_after_the_title_lets_go() {
    let _turn = crate::indirect::tests::warp_turn();
    const K: usize = 64 << 10;
    // SAFETY (the whole test): the section, placeholder and views made here.
    unsafe {
        let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
        let section = mem::CreateFileMappingW(
            windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
            std::ptr::null(),
            mem::PAGE_READWRITE | mem::SEC_RESERVE,
            0,
            4 * K as u32,
            std::ptr::null(),
        );
        assert!(!section.is_null());
        let hole = mem::VirtualAlloc2(process, std::ptr::null(), 4 * K, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0).cast::<u8>();
        assert!(!hole.is_null());
        let view = mem::MapViewOfFile3(section, process, hole.cast(), 0, 4 * K, mem::MEM_REPLACE_PLACEHOLDER, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
        assert!(!view.Value.is_null());
        assert!(!mem::VirtualAlloc(view.Value, 4 * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
        std::ptr::write_bytes(view.Value.cast::<u8>(), 0x5a, 4 * K);
        let ours = super::SectionView::map(section as usize, 0, 4 * K).expect("a view of ours");
        // The title lets go of its view, then of the section.
        assert_ne!(mem::UnmapViewOfFile2(process, view, mem::MEM_PRESERVE_PLACEHOLDER), 0);
        windows_sys::Win32::Foundation::CloseHandle(section);
        let bytes = std::slice::from_raw_parts(ours.base() as *const u8, 4 * K);
        assert!(bytes.iter().all(|&b| b == 0x5a), "the section's pages stay with our view");
        drop(ours);
        mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
    }
}

/// The fallback policy: view memory first when its switch asks, private memory when
/// `VICTORY_INPLACE=3` asks.
#[test]
fn the_fallback_paths_follow_the_switches() {
    // Nothing asked for: no path.
    assert_eq!(fallback_paths(0, 0, true), (false, false));
    assert_eq!(fallback_paths(2, 1, false), (false, false));
    // The legacy levels do not take the fallback path for a title buffer; =3 does, for both.
    assert_eq!(fallback_paths(2, 0, true), (false, false));
    assert_eq!(fallback_paths(2, 0, false), (false, false));
    assert_eq!(fallback_paths(3, 0, true), (false, true));
    assert_eq!(fallback_paths(3, 0, false), (false, true));
    // View memory: windows from level 1, title buffers from level 2.
    assert_eq!(fallback_paths(0, 1, true), (true, false));
    assert_eq!(fallback_paths(0, 1, false), (false, false));
    assert_eq!(fallback_paths(0, 2, false), (true, false));
    assert_eq!(fallback_paths(3, 2, false), (true, true));
}
