use std::os::windows::ffi::OsStrExt;
use std::time::{Duration, Instant};

use super::*;
use crate::modules::xgameruntime::method;

fn call<F: Copy>(object: *mut c_void, slot: usize) -> F {
    // SAFETY: every object here starts with the runtime header.
    method(unsafe { &*object.cast::<Object>() }, slot)
}

fn factory() -> *mut c_void {
    let mut factory = std::ptr::null_mut();
    assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
    factory
}

fn open(path: &std::path::Path) -> *mut c_void {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let open: extern "system" fn(*mut c_void, *const u16, *const Guid, Out) -> HRESULT =
        call(factory(), 0x20);
    let mut file = std::ptr::null_mut();
    assert_eq!(
        open(factory(), wide.as_ptr(), std::ptr::null(), &mut file),
        S_OK
    );
    file
}

fn status_array(capacity: u32) -> *mut c_void {
    let create: extern "system" fn(
        *mut c_void,
        u32,
        *const c_char,
        *const Guid,
        Out,
    ) -> HRESULT = call(factory(), 0x28);
    let mut array = std::ptr::null_mut();
    let name = c"test".as_ptr();
    assert_eq!(
        create(factory(), capacity, name, std::ptr::null(), &mut array),
        S_OK
    );
    array
}

fn new_queue(source_type: u64) -> *mut c_void {
    let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
        call(factory(), 0x50);
    let desc = QueueDesc {
        source_type,
        capacity: 0x80,
        priority: 0,
        name: c"test".as_ptr(),
        options: 1,
    };
    let mut queue = std::ptr::null_mut();
    assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
    queue
}

fn request(
    options: u64,
    destination: *mut c_void,
    destination_size: usize,
    source: *const c_void,
    offset: u64,
    source_size: usize,
) -> Request {
    Request {
        options,
        destination,
        page_offset: 0,
        destination_size: destination_size as u32,
        source,
        offset,
        source_size: source_size as u32,
        intermediate_size: 0,
        tag: 0,
        name: std::ptr::null(),
    }
}

fn enqueue(queue: *mut c_void, request: &Request) {
    let f: extern "system" fn(*mut c_void, *const Request) = call(queue, 0x18);
    f(queue, request);
}

fn enqueue_status(queue: *mut c_void, array: *mut c_void, index: u32) {
    let f: extern "system" fn(*mut c_void, *mut c_void, u32) = call(queue, 0x20);
    f(queue, array, index);
}

fn void(object: *mut c_void, slot: usize) {
    let f: extern "system" fn(*mut c_void) = call(object, slot);
    f(object);
}

fn result(array: *mut c_void, index: u32) -> HRESULT {
    let f: extern "system" fn(*mut c_void, u32) -> HRESULT = call(array, 0x20);
    f(array, index)
}

/// Polls as the title does, then returns the entry's result.
fn wait(array: *mut c_void, index: u32) -> HRESULT {
    let done: extern "system" fn(*mut c_void, u32) -> bool = call(array, 0x18);
    let start = Instant::now();
    while !done(array, index) {
        assert!(start.elapsed() < Duration::from_secs(10), "never completed");
        std::thread::sleep(Duration::from_millis(1));
    }
    result(array, index)
}

fn file_with(bytes: &[u8]) -> (tempfile::TempDir, *mut c_void) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.bin");
    std::fs::write(&path, bytes).unwrap();
    let file = open(&path);
    (dir, file)
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
}

#[test]
fn request_layout_is_the_titles() {
    assert_eq!(size_of::<Request>(), 0x48);
    assert_eq!(std::mem::offset_of!(Request, destination_size), 0x18);
    assert_eq!(std::mem::offset_of!(Request, source), 0x20);
    assert_eq!(std::mem::offset_of!(Request, source_size), 0x30);
    assert_eq!(std::mem::offset_of!(Request, name), 0x40);
    assert_eq!(std::mem::offset_of!(QueueDesc, options), 0x18);
}

fn compress_zlib(plain: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; zlib_rs::compress_bound(plain.len())];
    let (packed, rc) =
        zlib_rs::compress_slice(&mut buf, plain, zlib_rs::DeflateConfig::new(6));
    assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    packed.to_vec()
}

#[test]
fn repeated_compressed_reads_preserve_the_short_stream_tail() {
    let packed = compress_zlib(b"abc");
    let (_dir, file) = file_with(&packed);
    for sentinel in [11, 22, 33, 44] {
        let mut out = [sentinel; 8];
        let r = request(ZLIB, out.as_mut_ptr().cast(), out.len(), file, 0, packed.len());
        execute(&r, || ()).unwrap();
        assert_eq!(&out[..3], b"abc");
        assert_eq!(&out[3..], &[sentinel; 5]);
    }
}

#[test]
fn model_replacements_only_override_the_matching_file_request() {
    use victory_mods::models::{Block, Codec};

    let packed = compress_zlib(b"stock body");
    let Some(home) = std::env::var_os("VICTORY_MODEL_TEST_HOME") else {
        // The archive map is process-wide. Set it in an isolated test
        // process, with a profile and catalogue like a normal launch.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let profile = dir.path().join("profile");
        let layout = victory_mods::Layout::at(&profile, dir.path());
        let package = layout.root.join("models/Tesla");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("vehicles.rpf"), &packed).unwrap();
        std::fs::write(package.join("body.bin"), b"Tesla body").unwrap();
        std::fs::write(package.join("model.json"), format!(r#"{{
            "version":1,"game_blake3":"test-build","archive":"vehicles.rpf","blocks":[{{
            "offset":0,"source_bytes":{},"codec":"zlib","original_blake3":"{}","file":"body.bin"}}]
        }}"#, packed.len(), blake3::hash(&packed))).unwrap();
        let replacement = layout.root.join("models/Roadster");
        std::fs::create_dir(&replacement).unwrap();
        std::fs::write(replacement.join("model.json"), r#"{
            "version":2,"game_blake3":"test-build","archive":"levels.rpf","patched_archive":"levels.rpf"
        }"#).unwrap();
        let mut rpf = [0; 74];
        rpf[..4].copy_from_slice(b"9FPR");
        rpf[64..].copy_from_slice(b"stock body");
        std::fs::write(game.join("levels.rpf"), rpf).unwrap();
        rpf[64..].copy_from_slice(b"Tesla body");
        std::fs::write(replacement.join("levels.rpf"), rpf).unwrap();

        let mut catalog = victory_mods::Catalog::discover(layout).unwrap();
        assert_eq!(catalog.packages.len(), 2);
        for model in 0..catalog.packages.len() {
            assert!(!catalog.packages[model].enabled);
            catalog.set_enabled(model, true).unwrap();
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "modules::dstorage::tests::model_replacements_only_override_the_matching_file_request", "--nocapture"])
            .env("VICTORY_MODEL_TEST_HOME", dir.path())
            .env("VICTORY_HOME", profile)
            .output().unwrap();
        assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    };

    let game = std::path::PathBuf::from(home).join("game");
    let path = game.join("vehicles.rpf");
    let mut archive = model_patches::Archive::new(&path).unwrap();
    let block = |original_blake3| Block {
        offset: 0,
        source_bytes: packed.len() as u32,
        codec: Codec::Zlib,
        original_blake3,
        replacement: b"Tesla body".to_vec(),
    };
    assert!(archive.add(vec![block(blake3::hash(b"other file").to_hex().to_string())]).is_err());
    let original = blake3::hash(&packed).to_hex().to_string();
    archive.add(vec![block(original.clone())]).unwrap();
    assert!(archive.add(vec![block(original)]).is_err());
    drop(archive);

    install_model_patches(&game, "test-build");
    let file = open(&path);
    let mut exact = [0; 10];
    let patched = request(ZLIB, exact.as_mut_ptr().cast(), exact.len(), file, 0, packed.len());
    execute(&patched, || ()).unwrap();
    assert_eq!(&exact, b"Tesla body");

    let mut wider = [0xAA; 11];
    let other_size = request(ZLIB, wider.as_mut_ptr().cast(), wider.len(), file, 0, packed.len());
    execute(&other_size, || ()).unwrap();
    assert_eq!(&wider[..10], b"stock body");
    assert_eq!(wider[10], 0xAA);

    let mut raw = vec![0; packed.len()];
    let other_codec = request(0, raw.as_mut_ptr().cast(), raw.len(), file, 0, packed.len());
    execute(&other_codec, || ()).unwrap();
    assert_eq!(raw, packed);
    assert_eq!(std::fs::read(path).unwrap(), packed);
    assert_eq!(release(file.cast::<Instance<File>>()), 0);

    let other_dir = game.join("other");
    std::fs::create_dir(&other_dir).unwrap();
    let other = other_dir.join("vehicles.rpf");
    std::fs::write(&other, &packed).unwrap();
    let file = open(&other);
    let other_file = request(ZLIB, exact.as_mut_ptr().cast(), exact.len(), file, 0, packed.len());
    execute(&other_file, || ()).unwrap();
    assert_eq!(&exact, b"stock body");
    assert_eq!(release(file.cast::<Instance<File>>()), 0);

    crate::modules::files::mount_at('G', &game);
    let file = open(std::path::Path::new(r"G:/LEVELS.RPF"));
    let patched = request(0, exact.as_mut_ptr().cast(), exact.len(), file, 64, exact.len());
    execute(&patched, || ()).unwrap();
    assert_eq!(&exact, b"Tesla body");
    assert_eq!(&std::fs::read(game.join("levels.rpf")).unwrap()[64..], b"stock body");
    assert_eq!(release(file.cast::<Instance<File>>()), 0);
}

#[test]
fn raw_and_zlib_reads_from_a_file() {
    let plain = pattern(300_000);
    let packed = compress_zlib(&plain);
    let mut contents = plain.clone();
    contents.extend_from_slice(&packed);
    let (_dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(1));

    let mut raw = vec![0u8; 1000];
    let mut inflated = vec![0u8; plain.len()];
    let at = |b: &mut Vec<u8>| b.as_mut_ptr().cast();
    enqueue(queue, &request(0, at(&mut raw), 1000, file, 5000, 1000));
    let offset = plain.len() as u64;
    let zlib = request(
        ZLIB,
        at(&mut inflated),
        plain.len(),
        file,
        offset,
        packed.len(),
    );
    enqueue(queue, &zlib);
    enqueue_status(queue, array, 0);
    assert_eq!(result(array, 0), E_PENDING, "pending until done");
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(raw, plain[5000..6000]);
    assert_eq!(inflated, plain);
    void(queue, 0x40);
}

/// A request names the file it reads, for its failure's warning; one
/// whose bytes are no zlib stream fails as bad data; a memory source
/// names no file.
#[test]
fn a_request_names_the_file_it_reads() {
    let (dir, file) = file_with(b"these bytes are no zlib stream");
    let mut out = vec![0u8; 64];
    let r = request(ZLIB, out.as_mut_ptr().cast(), out.len(), file, 0, 30);
    assert_eq!(source_path(&r), dir.path().join("data.bin").to_string_lossy());
    let mut landed = false;
    assert_eq!(execute(&r, || landed = true), Err(INVALID_DATA));
    assert!(landed, "the source was read before zlib failed");
    let source = [0u8; 4];
    let memory = request(ZLIB | MEMORY_SOURCE, out.as_mut_ptr().cast(), out.len(), source.as_ptr().cast(), 0, 4);
    assert_eq!(source_path(&memory), "");
}

#[test]
fn memory_sources_inflate_too() {
    let plain = pattern(70_000);
    let packed = compress_zlib(&plain);
    let (queue, array) = (new_queue(1), status_array(1));
    let mut out = vec![0u8; plain.len()];
    let options = ZLIB | MEMORY_SOURCE;
    let r = request(
        options,
        out.as_mut_ptr().cast(),
        out.len(),
        packed.as_ptr().cast(),
        0,
        packed.len(),
    );
    enqueue(queue, &r);
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out, plain);
}

#[test]
fn statuses_complete_in_order_with_the_first_failure() {
    let contents = pattern(4096);
    let (_dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(3));
    // Requests in flight together run in any order, so none of them
    // shares a destination (failed ones leave theirs undefined).
    let mut buffers = [[0u8; 16]; 5];
    let [failed, failed_too, out, other, bcpack] = buffers.each_mut().map(|b| b.as_mut_ptr().cast());

    // Segment 0: a read past the end, then a bad stream; the first wins.
    enqueue(queue, &request(0, failed, 16, file, 4090, 16));
    enqueue(queue, &request(ZLIB, failed_too, 16, file, 0, 16));
    enqueue_status(queue, array, 0);
    // Segment 1: two reads.
    enqueue(queue, &request(0, other, 16, file, 0, 16));
    enqueue(queue, &request(0, out, 16, file, 100, 16));
    enqueue_status(queue, array, 1);
    void(queue, 0x30);
    // Segment 2: a BCPack request (BC7) whose stream is empty fails.
    with_test_tables();
    enqueue(queue, &request(7 << 1, bcpack, 16, file, 0, 0));
    enqueue_status(queue, array, 2);
    void(queue, 0x30);

    assert_eq!(wait(array, 2), INVALID_DATA);
    assert_eq!(result(array, 0), END_OF_FILE);
    assert_eq!(result(array, 1), S_OK);
    assert_eq!(buffers[2], contents[100..116]);
    assert_eq!(buffers[3], contents[..16]);
}

fn error_event(queue: *mut c_void) -> HANDLE {
    let f: extern "system" fn(*mut c_void) -> HANDLE = call(queue, 0x48);
    let event = f(queue);
    assert!(!event.is_null());
    event
}

fn signaled(event: HANDLE) -> bool {
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    // SAFETY: the queue's event, open while the queue is.
    unsafe { WaitForSingleObject(event, 0) == 0 }
}

/// `RetrieveErrorRecord` into a record filled with garbage first.
fn retrieve(queue: *mut c_void) -> (u32, ErrorRecord) {
    let f: extern "system" fn(*mut c_void, *mut ErrorRecord) = call(queue, 0x50);
    let mut bytes = [0xa5u8; size_of::<ErrorRecord>()];
    let record = bytes.as_mut_ptr().cast::<ErrorRecord>();
    f(queue, record);
    // SAFETY: written whole above.
    let record = unsafe { record.read_unaligned() };
    (record.failure_count, record)
}

/// A failed request sets the queue's error event; the record counts
/// the failures since the last retrieval and names the first enqueued,
/// then is empty again.
#[test]
fn a_failed_request_is_in_the_error_record() {
    let contents = pattern(4096);
    let (dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(2));
    let event = error_event(queue);
    let mut buffers = [[0u8; 16]; 3];
    let [past_end, bad_stream, fine] = buffers.each_mut().map(|b| b.as_mut_ptr().cast());
    let mut past = request(0, past_end, 16, file, 4090, 16);
    past.tag = 0x1234;
    past.name = c"past the end".as_ptr();
    enqueue(queue, &request(0, fine, 16, file, 0, 16));
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert!(!signaled(event), "nothing failed yet");

    enqueue(queue, &past);
    enqueue(queue, &request(ZLIB, bad_stream, 16, file, 0, 16));
    enqueue_status(queue, array, 1);
    void(queue, 0x30);
    assert_eq!(wait(array, 1), END_OF_FILE);
    assert!(signaled(event));
    let (count, record) = retrieve(queue);
    assert_eq!(count, 2);
    let failure = (record.hresult, record.command_type);
    assert_eq!(failure, (END_OF_FILE, COMMAND_REQUEST));
    assert_eq!(record.options, 0);
    assert_eq!(record.destination, past_end);
    assert_eq!((record.destination_size, record.source_size), (16, 16));
    assert_eq!((record.file_offset, record.tag), (4090, 0x1234));
    assert!(record.source.is_null());
    let len = record.filename.iter().position(|&c| c == 0).unwrap();
    let path = String::from_utf16(&record.filename[..len]).unwrap();
    assert_eq!(std::path::Path::new(&path), dir.path().join("data.bin"));
    let name = CStr::from_bytes_until_nul(&record.name).unwrap();
    assert_eq!(name, c"past the end");

    // Retrieved: no failures, the event reset.
    assert!(!signaled(event));
    let (count, record) = retrieve(queue);
    let none = (count, record.command_type, record.hresult);
    assert_eq!(none, (0, COMMAND_NONE, 0));
    void(queue, 0x40);
}

#[test]
fn half_a_queue_waits_for_the_submit() {
    use crate::modules::xmem;
    // Two pages the title owns: the one its list still names from
    // earlier, and the one it maps for this batch when it submits.
    let mut pages = [0usize; 2];
    let mut n = 2;
    assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    let [stale, right] = pages;
    let plain = pattern(64);
    let mut list = [stale];
    let (queue, array) = (new_queue(1), status_array(1));
    // More than half of the queue's 128.
    for i in 0..100 {
        let mut r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            list.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        r.page_offset = i * 64;
        enqueue(queue, &r);
    }
    std::thread::sleep(Duration::from_millis(50));
    // SAFETY: our own list, which a worker may be reading.
    unsafe { std::ptr::write_volatile(list.as_mut_ptr(), right) };
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    let bytes = |page: usize| -> Vec<u8> {
        xmem::page_window(&[page], 0, 6400).unwrap().bytes().to_vec()
    };
    assert!(bytes(stale) == [0; 6400], "written to the page the list named before");
    assert!(bytes(right) == plain.repeat(100), "not written to the page the list names");
}

#[test]
fn a_full_queue_submits_itself() {
    let (_dir, file) = file_with(&pattern(64));
    let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
        call(factory(), 0x50);
    let desc = QueueDesc {
        source_type: 0,
        capacity: 4,
        priority: 1,
        name: c"small".as_ptr(),
        options: 1,
    };
    let mut queue = std::ptr::null_mut();
    assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
    let array = status_array(1);
    let mut outs = [[0u8; 16]; 4];
    for out in &mut outs[..2] {
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
    }
    enqueue_status(queue, array, 0);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(result(array, 0), E_PENDING, "three of four: not submitted");
    // One more than fits: would wait for good.
    for out in &mut outs[2..] {
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
    }
    assert_eq!(wait(array, 0), S_OK);
    void(queue, 0x40);
    assert!(outs[..2].iter().all(|out| out[..] == pattern(64)[8..24]));
}

/// A stand-in `ID3D12Fence`: its references and the value signalled.
#[repr(C)]
struct TestFence {
    vtable: *const Methods<11>,
    refs: AtomicU32,
    value: AtomicU64,
}

extern "system" fn fence_add_ref(this: *const TestFence) -> u32 {
    // SAFETY: the test's fence.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn fence_release(this: *const TestFence) -> u32 {
    // SAFETY: as above.
    unsafe { &*this }.refs.fetch_sub(1, Ordering::Relaxed) - 1
}
extern "system" fn fence_signal(this: *const TestFence, value: u64) -> HRESULT {
    // SAFETY: as above.
    unsafe { &*this }.value.store(value, Ordering::Release);
    S_OK
}

static TEST_FENCE_TABLE: Methods<11> = Methods({
    let mut table = [std::ptr::null::<()>(); 11];
    table[1] = fence_add_ref as *const ();
    table[2] = fence_release as *const ();
    table[10] = fence_signal as *const ();
    table
});

#[test]
fn signals_and_events_come_after_the_reads_before_them() {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    let (_dir, file) = file_with(&pattern(64));
    let queue = new_queue(0);
    let fence = TestFence {
        vtable: &TEST_FENCE_TABLE,
        refs: AtomicU32::new(1),
        value: AtomicU64::new(0),
    };
    let fence_ptr = (&raw const fence).cast_mut().cast::<c_void>();
    // SAFETY: an unnamed manual-reset event.
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let mut out = [0u8; 16];
    enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
    let signal: extern "system" fn(*mut c_void, *mut c_void, u64) = call(queue, 0x28);
    signal(queue, fence_ptr, 5);
    let set_event: extern "system" fn(*mut c_void, HANDLE) = call(queue, 0x60);
    set_event(queue, event);
    assert_eq!(fence.refs.load(Ordering::Relaxed), 2, "held while queued");
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(fence.value.load(Ordering::Acquire), 0, "signalled before the submit");
    void(queue, 0x30);
    // SAFETY: our event.
    assert_eq!(unsafe { WaitForSingleObject(event, 10_000) }, WAIT_OBJECT_0);
    // The fence is signalled on the signal thread, so it may come a little after.
    let start = std::time::Instant::now();
    while fence.refs.load(Ordering::Acquire) != 1 {
        assert!(start.elapsed() < Duration::from_secs(10), "never signalled");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(fence.value.load(Ordering::Acquire), 5);
    assert_eq!(out[..], pattern(64)[8..24], "the event came before the read finished");
    void(queue, 0x40);
    // SAFETY: our event.
    unsafe { CloseHandle(event) };
}

#[test]
fn older_factory_ids_and_file_handles() {
    for iid in [FACTORY_X, FACTORY_X1] {
        let mut f = std::ptr::null_mut();
        assert_eq!(DStorageGetFactory(&iid, &mut f), S_OK, "{iid}");
        assert_eq!(f, factory());
    }
    let (_dir, file) = file_with(&pattern(1234));
    let get: extern "system" fn(*mut c_void) -> HANDLE = call(file, 0x20);
    let handle = get(file);
    assert!(!handle.is_null());
    let mut size = 0i64;
    // SAFETY: the handle we were given, ours to close.
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Storage::FileSystem::GetFileSizeEx;
        assert_ne!(GetFileSizeEx(handle, &mut size), 0);
        assert_ne!(CloseHandle(handle), 0);
    }
    assert_eq!(size, 1234);
    // Close, then the last reference.
    void(file, 0x18);
    void(file, 0x10);
}

#[test]
fn a_queue_without_options_submits_itself_at_half() {
    /// `DSTORAGE_QUEUE_DESC`: no options.
    #[repr(C)]
    struct Desc {
        source_type: u64,
        capacity: u16,
        priority: i8,
        name: *const c_char,
    }
    assert_eq!(size_of::<Desc>(), 0x18);
    let (_dir, file) = file_with(&pattern(64));
    let create: extern "system" fn(*mut c_void, *const Desc, *const Guid, Out) -> HRESULT =
        call(factory(), 0x18);
    let desc = Desc {
        source_type: 0,
        capacity: 4,
        priority: 0,
        name: c"auto".as_ptr(),
    };
    let mut queue = std::ptr::null_mut();
    assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
    let array = status_array(1);
    let mut out = [0u8; 16];
    enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
    enqueue_status(queue, array, 0);
    // Two of four: submitted without the title's submit.
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out[..], pattern(64)[8..24]);
    void(queue, 0x40);
}

#[test]
fn query_reports_the_description_and_room() {
    let queue = new_queue(1);
    let mut info1 = [0u8; 0x28];
    let query1: extern "system" fn(*mut c_void, *mut u8) = call(queue, 0x68);
    query1(queue, info1.as_mut_ptr());
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    assert_eq!(info1[0], 1, "source type");
    assert_eq!(u16_at(&info1, 8), 0x80, "capacity");
    assert_eq!(info1[0x18], 1, "options: auto-submit disabled");
    assert_eq!(u16_at(&info1, 0x20), 0x7f, "empty slots, one kept free");
    let mut info = [0u8; 0x20];
    let query: extern "system" fn(*mut c_void, *mut u8) = call(queue, 0x58);
    query(queue, info.as_mut_ptr());
    assert_eq!(u16_at(&info, 8), 0x80);
    assert_eq!(u16_at(&info, 0x18), 0x7f);
    let (count, _) = retrieve(queue);
    assert_eq!(count, 0, "no failures");
    assert!(!signaled(error_event(queue)));
    void(queue, 0x40);
}

#[test]
fn a_list_that_changes_during_the_write_has_its_new_pages_written() {
    use crate::modules::xmem;
    let mut pages = [0usize; 4];
    let mut n = 4;
    assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
    // In place (consecutive pages) and through a buffer.
    for old in [[pages[0], pages[1]], [pages[1], pages[0]]] {
        let new = [pages[3], pages[2]];
        let mut list = old;
        let at = list.as_mut_ptr();
        let len = PAGE + 100;
        let r = request(PAGE_DESTINATION, at.cast(), len, std::ptr::null(), 0, len);
        let mut runs = 0;
        let written = into_destination(&r, len, |out| {
            runs += 1;
            out.fill(0xa5);
            // SAFETY: our own list.
            unsafe { at.cast::<[usize; 2]>().write_volatile(new) };
            Ok(out.len())
        });
        assert_eq!((written, runs), (Ok(()), 2));
        assert!(xmem::page_window(&new[..1], 0, PAGE).unwrap().bytes().iter().all(|&b| b == 0xa5));
        assert!(xmem::page_window(&new[1..], 0, 100).unwrap().bytes().iter().all(|&b| b == 0xa5));
        for page in new {
            xmem::page_window(&[page], 0, PAGE).unwrap().bytes().fill(0);
        }
    }
}

#[test]
fn a_read_into_memory_guarded_for_a_moment_is_tried_again() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, PAGE_READONLY, VirtualAlloc, VirtualProtect,
    };
    let plain = pattern(3 * 4096);
    let (_dir, file) = file_with(&plain);
    // SAFETY: a fresh allocation; its middle page is read-only until the
    // thread opens it, as a guard of the GPU side's would be.
    let at = unsafe {
        VirtualAlloc(std::ptr::null(), plain.len(), MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
    } as usize;
    assert_ne!(at, 0);
    let protect = move |to| {
        let mut old = 0;
        // SAFETY: as above.
        unsafe { VirtualProtect((at + 4096) as *const _, 4096, to, &mut old) }
    };
    assert_ne!(protect(PAGE_READONLY), 0);
    let opener = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        protect(PAGE_READWRITE)
    });
    let r = request(0, at as *mut c_void, plain.len(), file, 0, plain.len());
    assert_eq!(execute(&r, || ()), Ok(()));
    assert_ne!(opener.join().unwrap(), 0);
    // SAFETY: as above, all of it readable.
    assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, plain.len()) }, plain);
}

/// What ways of reading a file give, at `VICTORY_BENCH_FILE` (a file of
/// the title's, only read): 24 threads, requests of 48 KiB at random,
/// first from places nobody read lately, then the same once more.
/// `VICTORY_BENCH_FILE=... cargo test --release -p victory-hle --lib
/// read_bench -- --ignored --nocapture`
#[test]
#[ignore = "a benchmark"]
fn read_bench() {
    const THREADS: usize = 24;
    const SIZE: usize = 48 << 10;
    const READS: usize = 12_000;
    let path = std::env::var("VICTORY_BENCH_FILE").expect("VICTORY_BENCH_FILE");
    let len = std::fs::metadata(&path).unwrap().len();
    let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..2 {
        for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct, Io::Windows] {
            let file = Files::open_for_test(&path, mode);
            let at: Vec<u64> = (0..READS).map(|_| (random() % (len - SIZE as u64)) & !15).collect();
            for pass in ["cold", "again"] {
                let next = std::sync::atomic::AtomicUsize::new(0);
                let busy = AtomicU64::new(0);
                let start = Instant::now();
                std::thread::scope(|s| {
                    for _ in 0..THREADS {
                        s.spawn(|| {
                            let mut out = vec![0u8; SIZE];
                            while let Some(&at) = at.get(next.fetch_add(1, Ordering::Relaxed)) {
                                let began = Instant::now();
                                let mut done = 0;
                                while done < SIZE {
                                    done += file.read_at(&mut out[done..], at + done as u64).unwrap();
                                }
                                busy.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                            }
                        });
                    }
                });
                let took = start.elapsed().as_secs_f64();
                println!(
                    "{round} {mode:?} {pass}: {:.0} MB/s, {:.2} ms a read",
                    (READS * SIZE) as f64 / took / 1e6,
                    busy.load(Ordering::Relaxed) as f64 / READS as f64 / 1e3
                );
            }
        }
    }
}

/// Inflate and BCPack speed on one worker, over chunks taken from a
/// title's packs: `VICTORY_BENCH_CHUNKS` names a folder with
/// `chunks.bin` and `chunks.tsv` (kind, offset, packed size, size; kind
/// 32 zlib, else BCPack with the BC number in kind >> 2).
/// `cargo test -p victory-hle --release decode_bench -- --ignored --nocapture`
#[test]
#[ignore = "a benchmark"]
fn decode_bench() {
    let dir = std::path::PathBuf::from(std::env::var("VICTORY_BENCH_CHUNKS").expect("VICTORY_BENCH_CHUNKS"));
    let blob = std::fs::read(dir.join("chunks.bin")).unwrap();
    let index = std::fs::read_to_string(dir.join("chunks.tsv")).unwrap();
    let tables = Tables::builtin().unwrap();
    let mut kinds: BTreeMap<u32, Vec<(usize, usize, usize)>> = BTreeMap::new();
    for line in index.lines() {
        let v: Vec<usize> = line.split('\t').map(|f| f.parse().unwrap()).collect();
        kinds.entry(v[0] as u32).or_default().push((v[1], v[2], v[3]));
    }
    let mut out = Vec::new();
    for (kind, chunks) in &kinds {
        let (mut failed, mut bytes, mut packed) = (0, 0, 0);
        let start = Instant::now();
        for &(at, len, size) in chunks {
            out.resize(size, 0);
            let source = &blob[at..at + len];
            let ok = if *kind == 32 {
                inflate(source, &mut out).is_ok()
            } else {
                bcpack::decode((kind >> 2) as u8, source, &mut out, &tables).is_ok()
            };
            failed += usize::from(!ok);
            (bytes, packed) = (bytes + size, packed + len);
        }
        let took = start.elapsed().as_secs_f64();
        println!(
            "kind {kind}: {} chunks, {} failed, {:.1} MB packed, {:.1} MB out, {:.0} MB/s out, {:.1} us a chunk",
            chunks.len(),
            failed,
            packed as f64 / 1e6,
            bytes as f64 / 1e6,
            bytes as f64 / took / 1e6,
            took * 1e6 / chunks.len() as f64
        );
    }
}

/// A file another handle holds open for writing, with delete access, is
/// opened again for the workers (refused, os error 32, while the reopened
/// handle shared reading alone), and reads its bytes.
#[test]
fn a_file_another_handle_writes_and_may_delete_is_opened_again() {
    use std::os::windows::fs::{FileExt, OpenOptionsExt};
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
    let every = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.bin");
    std::fs::write(&path, pattern(8192)).unwrap();
    // A writer that may also delete, and lets every other handle in.
    let _writer = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .share_mode(every)
        .open(&path)
        .unwrap();
    let first = std::fs::OpenOptions::new().read(true).share_mode(every).open(&path).unwrap();
    let again = reopen(&first, 0).expect("opened again beside a writer");
    let mut out = [0u8; 16];
    assert_eq!(again.seek_read(&mut out, 100).unwrap(), 16);
    assert_eq!(out[..], pattern(8192)[100..116]);
}

/// Every way of reading a file gives its bytes, also past its end.
#[test]
fn every_way_of_reading_gives_the_same_bytes() {
    let plain = pattern(300_001);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.bin");
    std::fs::write(&path, &plain).unwrap();
    for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct, Io::Windows] {
        let file = Files::open_for_test(path.to_str().unwrap(), mode);
        for (at, len) in [(0, 4096), (1, 100), (4095, 2), (8192, 200_000), (12_345, 250_000), (299_990, 11), (300_000, 1)] {
            let mut out = vec![0u8; len];
            let mut done = 0;
            while done < len {
                let n = file.read_at(&mut out[done..], (at + done) as u64).unwrap();
                assert_ne!(n, 0, "{mode:?} {at} {len}");
                done += n;
            }
            assert!(out == plain[at..at + len], "{mode:?} {at} {len}");
        }
        let mut out = [0u8; 16];
        assert_eq!(file.read_at(&mut out, 299_999).unwrap(), 2, "{mode:?}");
        assert_eq!(file.read_at(&mut out, 300_001).unwrap(), 0, "{mode:?}");
        assert_eq!(file.read_at(&mut out, 400_000).unwrap(), 0, "{mode:?}");
    }
}

/// Exercises the real dispatch with the optional native runtime available.
#[test]
#[ignore = "requires experimental bridge and Microsoft runtime beside test executable"]
fn native_dispatch_reads_and_falls_back_on_end_of_file() {
    let data = pattern(300_001);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native-data.bin");
    std::fs::write(&path, &data).unwrap();
    let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
    assert!(file.native.get().is_none(), "native must open lazily");
    let mut valid = vec![0u8; 100];
    assert_eq!(file.read_owned_at(&mut valid, 0, 239).unwrap(), valid.len());
    assert!(file.native.get().is_some_and(Option::is_some), "native bridge did not load");
    assert_eq!(&valid[..], &data[239..339]);
    let mut eof = vec![0u8; 16];
    assert_eq!(file.read_owned_at(&mut eof, 0, 299_999).unwrap(), 2);
    assert_eq!(&eof[..2], &data[299_999..]);
    assert_eq!(file.read_owned_at(&mut eof, 0, 300_001).unwrap(), 0);
}

#[test]
fn oversized_native_staging_request_reads_through_win32() {
    let data = pattern(16 * 1024 * 1024 + 1);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oversized-staging.bin");
    std::fs::write(&path, &data).unwrap();
    let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
    let mut actual = vec![0; data.len()];
    assert_eq!(file.read_owned_at(&mut actual, 0, 0).unwrap(), data.len());
    assert!(actual == data, "Win32 read changed the bytes");
    assert!(file.native.get().is_none(), "oversized read must not open the native bridge");
}

#[test]
#[ignore = "requires experimental bridge and Microsoft runtime beside test executable"]
fn native_dispatch_concurrent_reads_match() {
    let data = pattern(1_000_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native-concurrent.bin");
    std::fs::write(&path, &data).unwrap();
    let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
    assert!(file.native.get().is_none(), "native must open lazily");
    std::thread::scope(|scope| {
        for worker in 0..4usize {
            let file = &file;
            let data = &data;
            scope.spawn(move || {
                for i in 0..50 {
                    let at = worker * 50_000 + i * 239;
                    let mut actual = vec![0; 8193];
                    assert_eq!(file.read_owned_at(&mut actual, 0, at as u64).unwrap(), actual.len());
                    assert_eq!(&actual[..], &data[at..at + actual.len()]);
                }
            });
        }
    });
    assert!(file.native.get().is_some_and(Option::is_some), "native bridge did not load");
}

#[test]
#[ignore = "requires test-only simulated-stall bridge, never use in production"]
fn native_dispatch_falls_back_after_simulated_stall() {
    let path = std::env::temp_dir().join(format!("victory-files-timeout-{}", std::process::id()));
    let data = pattern(300_001);
    std::fs::write(&path, &data).unwrap();
    println!("FILE={}", path.display());
    let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
    assert!(file.native.get().is_none(), "native must open lazily");
    let mut actual = vec![0u8; 100];
    let start = std::time::Instant::now();
    assert_eq!(file.read_owned_at(&mut actual, 0, 239).unwrap(), 100);
    assert!(start.elapsed().as_millis() >= 90 && start.elapsed().as_secs() < 3);
    assert!(file.native.get().is_some_and(Option::is_some), "test bridge did not load");
    assert_eq!(&actual[..], &data[239..339]);
    let start = std::time::Instant::now();
    assert_eq!(file.read_owned_at(&mut actual, 0, 239).unwrap(), 100);
    assert!(start.elapsed().as_millis() < 90, "native must disable after a timeout");
    assert_eq!(&actual[..], &data[239..339]);
    let reopened = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
    assert!(reopened.native.get().is_none(), "native must open lazily");
    assert_eq!(reopened.read_owned_at(&mut actual, 0, 239).unwrap(), 100);
    assert!(reopened.native.get().is_some_and(Option::is_none), "new native opens must stop after a timeout");
    assert_eq!(&actual[..], &data[239..339]);
    // The process invoking this test cleans up after exit; the quarantine
    // intentionally retains the file while a queued request may be live.
}

#[test]
#[ignore = "requires bridge and VICTORY_DSTORAGE_IO=windows in a fresh test process"]
fn native_only_reads_owned_compressed_source() {
    let plain = pattern(80_000);
    let packed = compress_zlib(&plain);
    let mut contents = plain.clone();
    contents.extend_from_slice(&packed);
    let (_dir, source) = file_with(&contents);
    let files = &unsafe { &*source.cast::<Instance<File>>() }.state.files;
    assert!(files.native.get().is_none(), "raw-only file must not open native bridge");
    let attempts = NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed);
    let guest_reads = GUEST_WIN32_READS.load(Ordering::Relaxed);
    let mut raw = vec![0u8; 1000];
    let r = request(0, raw.as_mut_ptr().cast(), raw.len(), source, 5000, raw.len());
    assert_eq!(execute(&r, || ()), Ok(()));
    assert_eq!(&raw[..], &plain[5000..6000]);
    assert_eq!(NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed), attempts,
        "raw guest destination must never use native memcpy");
    assert!(GUEST_WIN32_READS.load(Ordering::Relaxed) > guest_reads);
    assert!(files.native.get().is_none(), "raw guest read must not initialize native bridge");
    let mut inflated = vec![0u8; plain.len()];
    let r = request(ZLIB, inflated.as_mut_ptr().cast(), inflated.len(), source,
        plain.len() as u64, packed.len());
    let successes = NATIVE_READ_SUCCESSES.load(Ordering::Relaxed);
    assert_eq!(execute(&r, || ()), Ok(()));
    assert_eq!(inflated, plain);
    assert!(files.native.get().is_some_and(Option::is_some), "native bridge not loaded");
    assert!(NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed) > attempts);
    assert!(NATIVE_READ_SUCCESSES.load(Ordering::Relaxed) > successes,
        "compressed owned source must actually use native reads");
}

#[test]
#[ignore = "requires test-only busy-then-fail bridge, never use in production"]
fn native_busy_does_not_hide_later_failures() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let captured = Arc::new(Mutex::new(Vec::new()));
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false)
        .with_max_level(tracing::Level::INFO).with_writer(move || Sink(writer.clone())).finish();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native-errors.bin");
    let data = pattern(4096);
    std::fs::write(&path, &data).unwrap();
    let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
    let before = [NATIVE_READ_BUSY.load(Ordering::Relaxed), NATIVE_READ_ERRORS.load(Ordering::Relaxed),
        NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed), NATIVE_READ_ABORTS.load(Ordering::Relaxed),
        NATIVE_READ_FALLBACKS.load(Ordering::Relaxed)];
    tracing::subscriber::with_default(subscriber, || {
        for _ in 0..4 {
            let mut out = vec![0; 100];
            assert_eq!(file.read_owned_at(&mut out, 0, 239).unwrap(), 100);
            assert_eq!(&out[..], &data[239..339]);
        }
    });
    assert!(file.native.get().is_some_and(Option::is_some));
    let after = [NATIVE_READ_BUSY.load(Ordering::Relaxed), NATIVE_READ_ERRORS.load(Ordering::Relaxed),
        NATIVE_READ_TIMEOUTS.load(Ordering::Relaxed), NATIVE_READ_ABORTS.load(Ordering::Relaxed),
        NATIVE_READ_FALLBACKS.load(Ordering::Relaxed)];
    assert_eq!(after, [before[0]+1, before[1]+1, before[2]+1, before[3]+1, before[4]+4]);
    let log = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(log.contains("INFO") && log.contains("native staging busy"), "{log}");
    assert!(log.contains("WARN") && log.contains("native staging read failed"), "{log}");
    assert!(log.contains("WARN") && log.contains("native staging timed out"), "{log}");
    assert!(log.contains("WARN") && log.contains("native staging aborted or disabled"), "{log}");
}

#[test]
#[ignore = "synthetic cache-hot native-read benchmark; requires native bridge"]
fn native_staging_saturation_benchmark() {
    use std::sync::{Arc, Barrier, Mutex};
    let data = pattern(4 * 1024 * 1024);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native-bench.bin");
    std::fs::write(&path, &data).unwrap();
    let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
    let barrier = Arc::new(Barrier::new(13));
    let durations = Mutex::new(Vec::with_capacity(1200));
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        for worker in 0..12usize {
            let file = &file;
            let data = &data;
            let durations = &durations;
            let barrier = barrier.clone();
            scope.spawn(move || {
                let mut out = vec![0; 65_536];
                barrier.wait();
                for i in 0..100usize {
                    let at = (worker * 71_113 + i * 47_119) % (data.len() - out.len());
                    let start = std::time::Instant::now();
                    assert_eq!(file.read_owned_at(&mut out, 0, at as u64).unwrap(), out.len());
                    durations.lock().unwrap().push(start.elapsed().as_micros() as u64);
                    assert_eq!(&out[..], &data[at..at+out.len()]);
                }
            });
        }
        barrier.wait();
    });
    let elapsed_ms = started.elapsed().as_millis();
    let mut samples = durations.into_inner().unwrap();
    samples.sort_unstable();
    assert_eq!(samples.len(), 1200);
    assert!(file.native.get().is_some_and(Option::is_some), "native bridge unavailable");
    println!("BENCH elapsed_ms={elapsed_ms} p50_us={} p95_us={} attempts={} success={} busy={} other_errors={}",
        samples[600], samples[1140], NATIVE_READ_ATTEMPTS.load(Ordering::Relaxed),
        NATIVE_READ_SUCCESSES.load(Ordering::Relaxed), NATIVE_READ_BUSY.load(Ordering::Relaxed),
        NATIVE_READ_ERRORS.load(Ordering::Relaxed));
}

#[test]
#[ignore = "requires native bridge in a fresh test process"]
fn native_snapshots_and_effective_limits_are_reported() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let captured = Arc::new(Mutex::new(Vec::new()));
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false)
        .with_max_level(tracing::Level::INFO).with_writer(move || Sink(writer.clone())).finish();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native-snapshots.bin");
    let data = pattern(4096);
    std::fs::write(&path, &data).unwrap();
    let file = Files::open_for_test(path.to_str().unwrap(), Io::Windows);
    tracing::subscriber::with_default(subscriber, || {
        for _ in 0..256 {
            let mut out = vec![0; 100];
            assert_eq!(file.read_owned_at(&mut out, 0, 239).unwrap(), 100);
            assert_eq!(&out[..], &data[239..339]);
        }
    });
    assert!(file.native.get().is_some_and(Option::is_some));
    let log = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    for threshold in [1, 16, 64, 256] {
        assert!(log.contains(&format!("native_completed_total={threshold}")), "{log}");
    }
    if std::env::var("VICTORY_DS_EXPECT_LIMITS").as_deref() == Ok("1") {
        assert!(log.contains("slots=12") && log.contains("wait_ms=0") && log.contains("staging_bytes=67108864"), "{log}");
    } else {
        assert!(log.contains("effective limits unavailable"), "{log}");
    }
}

/// Lanes without workers: what `start` picks, and when statuses land.
fn lanes(staging: u64) -> Lanes {
    Lanes {
        lanes: HashMap::new(),
        next_id: 0,
        next_seq: 0,
        staged: 0,
        staging,
        starved: false,
        next: false,
        clock: [0; 3],
        now: 0,
        lane_now: [0; 3],
        done: Default::default(),
        refused: 0,
        bcpack: Default::default(),
        since: None,
        running_since: HashMap::new(),
    }
}

fn read(lanes: &mut Lanes, id: u64, options: u64, size: u32) {
    let mut r = request(options, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
    (r.destination_size, r.source_size) = (size, size);
    let lane = lanes.lanes.get_mut(&id).unwrap();
    let note = Note::default();
    lane.unsubmitted.push(Command::Read(Read::new(r, note)));
}

#[test]
fn queued_reads_keep_the_file_open_until_completion() {
    let contents = pattern(64);
    let (dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(1));
    let mut buffers = [[0u8; 16]; 2];
    for (i, out) in buffers.iter_mut().enumerate() {
        enqueue(
            queue,
            &request(
                0,
                out.as_mut_ptr().cast(),
                out.len(),
                file,
                (i * out.len()) as u64,
                out.len(),
            ),
        );
    }
    enqueue_status(queue, array, 0);
    // The queue has auto-submit disabled, so both queued reads retain the file.
    assert_eq!(release(file.cast::<Instance<File>>()), 2);

    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    std::fs::remove_file(dir.path().join("data.bin")).unwrap();
    assert_eq!(buffers[0], contents[..16]);
    assert_eq!(buffers[1], contents[16..32]);
    assert_eq!(release(queue.cast::<Instance<Queue>>()), 0);
    assert_eq!(release(array.cast::<Instance<StatusArray>>()), 0);
}

#[test]
fn closing_a_queue_releases_unsubmitted_file_reads() {
    let (dir, file) = file_with(&pattern(64));
    let queue = new_queue(0);
    let mut out = [0u8; 16];
    enqueue(
        queue,
        &request(0, out.as_mut_ptr().cast(), out.len(), file, 0, out.len()),
    );
    assert_eq!(release(file.cast::<Instance<File>>()), 1);

    void(queue, 0x40);
    std::fs::remove_file(dir.path().join("data.bin")).unwrap();
    assert_eq!(out, [0; 16]);
    assert_eq!(release(queue.cast::<Instance<Queue>>()), 0);
}

#[test]
fn read_into_rejects_a_null_source() {
    let mut out = [0u8; 1];
    for options in [0, MEMORY_SOURCE] {
        let r = request(options, out.as_mut_ptr().cast(), 1, std::ptr::null(), 0, 1);
        assert_eq!(read_into(&r, &mut out), Err(E_INVALIDARG));
    }
}

#[test]
fn a_head_too_big_for_staging_lets_the_next_lane_start() {
    for next in [false, true] {
        let mut l = lanes(100);
        l.next = next;
        l.lanes.insert(0, Lane::new(1, 64));
        l.lanes.insert(1, Lane::new(1, 64));
        read(&mut l, 0, ZLIB, 50);
        read(&mut l, 0, ZLIB, 80);
        read(&mut l, 1, ZLIB, 30);
        l.submit(0, false);
        l.submit(1, false);
        let first = l.start().unwrap();
        assert_eq!((first.lane, l.staged), (0, 50));
        // Lane 0 has started more bytes, but lane 1's clock is
        // pushed ahead so that lane 0 stays the pick by weight.
        l.lanes.get_mut(&1).unwrap().clock = 1000;
        match l.start() {
            None => assert!(!next && l.refused == 1, "50 + 80 > 100"),
            Some(job) => {
                assert!(next);
                assert_eq!((job.lane, job.staging, l.staged, l.refused), (1, 30, 80, 0));
                assert!(l.starved);
                l.finish(job, Ok(()));
            }
        }
        l.finish(first, Ok(()));
        assert_eq!(l.start().unwrap().lane, 0);
    }
}

#[test]
fn priorities_share_by_bytes_about_tenfold() {
    let mut l = lanes(STAGING);
    l.lanes.insert(0, Lane::new(0, 4096));
    l.lanes.insert(1, Lane::new(1, 4096));
    l.lanes.insert(2, Lane::new(2, 4096)); // real-time: as high
    for _ in 0..400 {
        for id in 0..3 {
            read(&mut l, id, 0, 4096);
        }
    }
    (0..3).for_each(|id| l.submit(id, false));
    let mut started = [0u32; 3];
    for _ in 0..330 {
        let job = l.start().unwrap();
        started[job.lane as usize] += 1;
        l.finish(job, Ok(()));
    }
    // Normal gets about a tenth of what high and real-time get together.
    assert_eq!(started[1] + started[2], 300, "{started:?}");
    assert_eq!(started[0], 30, "{started:?}");
    assert!(started[1].abs_diff(started[2]) <= 1, "{started:?}");
}

#[test]
fn staging_bounds_compressed_bytes_in_flight() {
    let mut l = lanes(100);
    l.lanes.insert(0, Lane::new(0, 64));
    read(&mut l, 0, ZLIB, 60);
    read(&mut l, 0, ZLIB, 60);
    read(&mut l, 0, 0, 1000); // raw: straight to its destination
    l.submit(0, false);
    let first = l.start().unwrap();
    assert!(l.start().is_none(), "60 + 60 > 100");
    l.finish(first, Ok(()));
    let second = l.start().unwrap();
    let raw = l.start().unwrap();
    assert_eq!((second.staging, raw.staging), (60, 0));
    // Alone, a request larger than the buffer still runs.
    read(&mut l, 0, ZLIB, 500);
    l.submit(0, false);
    assert!(l.start().is_none());
    l.finish(second, Ok(()));
    assert!(l.start().is_some());
}

#[test]
fn a_poll_sees_an_entry_written_while_it_waits() {
    let array = status_array(1).cast::<Instance<StatusArray>>();
    // SAFETY: an array we created.
    let entry = || &unsafe { &*array }.state.entries[0];
    entry().store(E_PENDING, Ordering::Release);
    assert!(!wait_written(array, 0, 100), "nothing writes it");
    let at = array as usize;
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(2));
        // SAFETY: as above, held until the join.
        unsafe { &*(at as Array) }.state.entries[0].store(S_OK, Ordering::Release);
        wake_pollers();
    });
    assert!(wait_written(array, 0, 5_000_000));
    writer.join().unwrap();
    void(array.cast(), 0x10);
}

#[test]
fn a_status_waits_for_every_earlier_read() {
    let mut l = lanes(STAGING);
    l.lanes.insert(0, Lane::new(0, 64));
    let array = status_array(2).cast::<Instance<StatusArray>>();
    let status = |index| {
        add_ref_instance(array);
        Command::Status(Status { array, index, enqueued: 0 })
    };
    read(&mut l, 0, 0, 16);
    read(&mut l, 0, 0, 16);
    l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
    read(&mut l, 0, 0, 16);
    l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
    // SAFETY: an array we created.
    for entry in unsafe { &(*array).state.entries }.iter() {
        entry.store(E_PENDING, Ordering::Release);
    }
    l.submit(0, false);
    let [first, second, last] = std::array::from_fn(|_| l.start().unwrap());
    // The last read and the first finish; the second then fails.
    l.finish(last, Ok(()));
    l.finish(first, Ok(()));
    let results = || (result(array.cast(), 0), result(array.cast(), 1));
    assert_eq!(results(), (E_PENDING, E_PENDING));
    l.finish(second, Err(INVALID_DATA));
    assert_eq!(results(), (INVALID_DATA, S_OK));
}

#[test]
fn zlib_then_bcpack() {
    with_test_tables();
    let packed = compress_zlib(&BC4_STREAM);
    let (_dir, file) = file_with(&packed);
    let (queue, array) = (new_queue(0), status_array(1));
    let mut out = [0u8; 16];
    let options = ZLIB | 4 << 1;
    let mut r = request(options, out.as_mut_ptr().cast(), 16, file, 0, packed.len());
    r.intermediate_size = BC4_STREAM.len() as u32;
    enqueue(queue, &r);
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out, bc4_blocks());
}

/// BCPack tables we made (uniform models; BC4 index pairs: low 3 bits,
/// next 3 bits), in a folder kept for the test process.
fn with_test_tables() {
    static DIR: OnceLock<()> = OnceLock::new();
    DIR.get_or_init(|| {
        let mut t = Vec::new();
        for m in 0..128 {
            let g = m / 16;
            for b in 0..9 {
                let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                t.extend_from_slice(&f.to_le_bytes());
            }
        }
        t.extend([0; 256 + 64 + 256]);
        t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4));
        t.resize(bcpack::TABLES_SIZE, 0);
        let dir = tempfile::tempdir().unwrap().keep();
        std::fs::write(dir.join("tables.bin"), t).unwrap();
        use_bcpack_tables(dir);
    });
}

/// Two BC4 blocks from the format's test encoder: endpoints 10, -3 with
/// indices p -> p & 7, then the same block plus 1 everywhere.
const BC4_STREAM: [u8; 88] = [
    0, 0, 0, 0, 0, 0, 0, 0, 5, 5, 5, 5, 4, 4, 4, 4, 1, 1, 1, 1, 0x10, 0x10, 0x10, 0x10, 2, 1,
    0, 0, 0, 0, 0, 0, 0, 0, 0x14, 5, 0x20, 0x68, 0xb0, 0xf8, 3, 3, 2, 2, 0x24, 0x24, 0x24,
    0x24, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 0x10, 0x10, 0x10, 0x10, 0, 0, 0, 0,
    0x20, 0x68, 0xb0, 0xf8, 0x24, 0x24, 0x24, 0x24, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// What `BC4_STREAM` unpacks to.
fn bc4_blocks() -> [u8; 16] {
    let code = [0u64, 2, 3, 4, 5, 6, 7, 1];
    let block = |e0: u64, e1: u64, add: usize| {
        let bits = (0..16).fold(0, |a, p| a | code[(p + add) & 7] << (16 + 3 * p));
        (e0 | e1 << 8 | bits).to_le_bytes()
    };
    let mut out = [0; 16];
    out[..8].copy_from_slice(&block(138, 125, 0));
    out[8..].copy_from_slice(&block(139, 126, 1));
    out
}

#[test]
fn bcpack_requests_unpack_into_the_destination() {
    with_test_tables();
    let mut contents = pattern(100);
    contents.extend_from_slice(&BC4_STREAM);
    let (_dir, file) = file_with(&contents);
    let (queue, array) = (new_queue(0), status_array(1));
    let mut out = [0u8; 16];
    enqueue(queue, &request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88));
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out, bc4_blocks());
}

#[test]
fn decoded_disk_block_returns_after_a_ram_hit_and_ttl_expiry_in_a_new_process() {
    const CHILD_ROOT: &str = "VICTORY_TEST_DECODED_CACHE_ROOT";
    const CHILD_READ: &str = "VICTORY_TEST_DECODED_CACHE_READ";
    if let Some(root) = std::env::var_os(CHILD_ROOT).map(std::path::PathBuf::from) {
        with_test_tables();
        use_decoded_cache(root.join("cache"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !disk_cache::writable() {
            assert!(std::time::Instant::now() < deadline, "disk cache not ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        let file = open(&root.join("packed.bin"));
        let decode = || {
            let mut out = [0; 16];
            let mut source_read = false;
            let request = request(4 << 1, out.as_mut_ptr().cast(), 16, file, 0, BC4_STREAM.len());
            execute(&request, || source_read = true).unwrap();
            assert_eq!(out, bc4_blocks());
            source_read
        };
        if std::env::var_os(CHILD_READ).is_some_and(|v| v == "1") {
            assert!(!decode());
            assert_eq!(disk_cache::activity(), (1, 0));
            assert!(!decode());
            assert_eq!(disk_cache::activity(), (1, 0), "the second read stayed in RAM");
            std::thread::sleep(Duration::from_millis(1100));
            assert!(!decode());
            assert_eq!(disk_cache::activity(), (2, 0), "the expired block came back from disk");
        } else {
            assert!(decode());
            while disk_cache::activity().1 == 0 {
                assert!(std::time::Instant::now() < deadline, "decoded block was not published");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("cache")).unwrap();
    std::fs::write(dir.path().join("packed.bin"), BC4_STREAM).unwrap();
    for read in ["0", "1"] {
        let name = concat!(module_path!(), "::decoded_disk_block_returns_after_a_ram_hit_and_ttl_expiry_in_a_new_process");
        let name = name.split_once("::").unwrap().1;
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD_ROOT, dir.path())
            .env(CHILD_READ, read)
            .env("VICTORY_DSTORAGE_CACHE_MB", "1")
            .env("VICTORY_DSTORAGE_CACHE_DISK_MB", "1")
            .env("VICTORY_DSTORAGE_CACHE_TTL_SECONDS", "1")
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&result.stderr));
    }
}

/// One synthetic BC2 block: zero predictor/residuals, explicit alpha 8,
/// black endpoints and rank-zero colour indices (code 2 for every pixel).
/// Encoded with uniform test models, independently of the built-in tables.
#[test]
fn bc2_requests_support_file_memory_and_zlib_sources() {
    with_test_tables();
    let packed = [
        0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 4, 4, 4, 4,
        1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0,
        2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1,
        2, 2, 2, 2, 2, 2, 2, 2, 0, 0, 0, 0, 0, 0, 0, 4,
        4, 4, 4, 4, 5, 5, 1, 1, 4, 16, 4, 1, 1, 0, 0, 1,
        8, 1, 2, 2, 2, 2, 0, 0, 0, 0, 0, 1, 1, 2, 9, 2,
        3, 3, 2, 2, 5, 17, 5, 2, 2, 0, 0,
    ];
    let expected = [0x88u8, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x88,
                    0, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa];
    for memory in [false, true] {
        for zlib in [false, true] {
            let source = if zlib { compress_zlib(&packed) } else { packed.to_vec() };
            let (_dir, file) = file_with(&source);
            let (queue, array) = (new_queue(u64::from(memory)), status_array(1));
            let mut out = [0xa5u8; 16];
            let options = (2 << 1) | if memory { MEMORY_SOURCE } else { 0 }
                | if zlib { ZLIB } else { 0 };
            let origin = if memory { source.as_ptr().cast() } else { file };
            let mut r = request(options, out.as_mut_ptr().cast(), out.len(), origin, 0, source.len());
            r.intermediate_size = packed.len() as u32;
            enqueue(queue, &r);
            enqueue_status(queue, array, 0);
            void(queue, 0x30);
            assert_eq!(wait(array, 0), S_OK, "memory={memory} zlib={zlib}");
            assert_eq!(out, expected, "memory={memory} zlib={zlib}");
        }
    }
}

#[test]
fn a_closed_queue_completes_nothing() {
    let (_dir, file) = file_with(&pattern(64));
    let (queue, array) = (new_queue(0), status_array(1));
    let mut out = [0u8; 16];
    enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
    enqueue_status(queue, array, 0);
    void(queue, 0x40);
    void(queue, 0x30);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(result(array, 0), E_PENDING);
    assert_eq!(out, [0; 16]);
}

#[test]
fn physical_page_destinations() {
    use crate::modules::xmem;
    let mut pages = [0usize; 2];
    let mut n = 2;
    assert_eq!(
        xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()),
        1
    );
    // Where the title would see them: a reservation of 64 KiB pages.
    let mapped = xmem::XMemVirtualAlloc(
        std::ptr::null_mut(),
        2 * PAGE,
        0x2000 | 0x2040_0000, // reserve, 64 KiB pages
        0,
        0x04,
    );
    assert!(!mapped.is_null());
    assert_eq!(
        xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()),
        mapped
    );

    let plain = pattern(100);
    let (queue, array) = (new_queue(1), status_array(1));
    let mut r = request(
        PAGE_DESTINATION | MEMORY_SOURCE,
        pages.as_mut_ptr().cast(),
        plain.len(),
        plain.as_ptr().cast(),
        0,
        plain.len(),
    );
    r.page_offset = (PAGE - 40) as u64; // across the page boundary
    enqueue(queue, &r);
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    // SAFETY: both pages are mapped read-write.
    let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE - 40), 100) };
    assert_eq!(seen, plain);
}
#[test]
fn zlib_into_pages_in_place_and_across_allocations() {
    use crate::modules::xmem;
    let allocate = |n: usize| {
        let (mut pages, mut given) = (vec![0usize; n], n);
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
            1
        );
        pages
    };
    let (a, b) = (allocate(3), allocate(1));
    let plain = pattern(2 * PAGE + 100);
    let packed = compress_zlib(&plain);
    // One allocation's pages in order (one window), then pages of two
    // (through a buffer), both from 50 bytes into the first.
    let mut destinations = [a.clone(), vec![a[0], a[1], b[0]]];
    let (queue, array) = (new_queue(1), status_array(1));
    for pages in &mut destinations {
        let mut r = request(
            ZLIB | PAGE_DESTINATION | MEMORY_SOURCE,
            pages.as_mut_ptr().cast(),
            plain.len(),
            packed.as_ptr().cast(),
            0,
            packed.len(),
        );
        r.page_offset = 50;
        enqueue(queue, &r);
    }
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    for pages in &destinations {
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            3 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 3, pages.as_ptr()),
            mapped
        );
        // SAFETY: all three pages are mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), 3 * PAGE) };
        assert!(seen[..50].iter().all(|&b| b == 0));
        assert_eq!(seen[50..50 + plain.len()], plain);
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 3, std::ptr::null()),
            mapped
        );
    }
    assert_eq!(xmem::XMemFreePhysicalPages(3, a.as_ptr()), 1);
    assert_eq!(xmem::XMemFreePhysicalPages(1, b.as_ptr()), 1);
}

#[test]
fn zlib_inflate_handles_short_exact_empty_and_bad_streams() {
    let plain = pattern(65_537);
    let packed = compress_zlib(&plain);

    // Exact fit.
    let mut exact = vec![0u8; plain.len()];
    assert_eq!(inflate(&packed, &mut exact), Ok(plain.len()));
    assert_eq!(exact, plain);

    // Short stream into a larger buffer passes and returns bytes written;
    // guard bytes outside the slice passed to `inflate` stay untouched.
    let mut larger = vec![0xAA; plain.len() + 64];
    assert_eq!(
        inflate(&packed, &mut larger[..plain.len() + 32]),
        Ok(plain.len())
    );
    assert_eq!(&larger[..plain.len()], &plain[..]);
    assert!(larger[plain.len() + 32..].iter().all(|&b| b == 0xAA));

    // Empty valid stream passes for empty or non-empty destinations.
    let empty = compress_zlib(&[]);
    assert_eq!(inflate(&empty, &mut []), Ok(0));
    let mut scratch = [0x55u8; 4];
    assert_eq!(inflate(&empty, &mut scratch), Ok(0));

    // Oversized stream (destination too small, including empty) fails.
    let mut small = vec![0u8; plain.len() - 1];
    assert_eq!(inflate(&packed, &mut small), Err(INVALID_DATA));
    assert_eq!(inflate(&packed, &mut []), Err(INVALID_DATA));

    // Truncated stream (missing trailer or payload bytes) fails.
    let mut out = vec![0u8; plain.len()];
    assert_eq!(
        inflate(&packed[..packed.len() - 1], &mut out),
        Err(INVALID_DATA)
    );
    assert_eq!(
        inflate(&packed[..packed.len() / 2], &mut out),
        Err(INVALID_DATA)
    );
    assert_eq!(inflate(&[], &mut out), Err(INVALID_DATA));

    // Corrupt Adler-32 trailer fails.
    let mut bad_adler = packed.clone();
    *bad_adler.last_mut().unwrap() ^= 1;
    assert_eq!(inflate(&bad_adler, &mut out), Err(INVALID_DATA));

    // Corrupt header/payload fails, and subsequent valid inflate on the
    // same thread still succeeds (verifies thread-local state reset).
    let mut bad_body = packed.clone();
    bad_body[2] ^= 0xFF;
    assert_eq!(inflate(&bad_body, &mut out), Err(INVALID_DATA));
    assert_eq!(inflate(&packed, &mut out), Ok(plain.len()));
    assert_eq!(out, plain);
}

/// The legacy CreateQueue (factory 0x18) takes the description without
/// options; QueryInterface answers for IUnknown and nulls `*out`
/// otherwise, and so does DStorageGetFactory for an unknown id.
#[test]
fn the_legacy_queue_creation_and_query_interface() {
    let data = pattern(64);
    let (_dir, file) = file_with(&data);
    let create: extern "system" fn(*mut c_void, *const u8, *const Guid, Out) -> HRESULT = call(factory(), 0x18);
    // DSTORAGE_QUEUE_DESC: source type, capacity, priority, name.
    let mut desc = [0u8; 0x18];
    desc[8..10].copy_from_slice(&64u16.to_le_bytes());
    desc[16..].copy_from_slice(&(c"old".as_ptr() as usize).to_le_bytes());
    let mut queue = std::ptr::null_mut();
    assert_eq!(create(factory(), desc.as_ptr(), std::ptr::null(), &mut queue), S_OK);
    let array = status_array(1);
    let mut out = [0u8; 16];
    enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
    enqueue_status(queue, array, 0);
    void(queue, 0x30);
    assert_eq!(wait(array, 0), S_OK);
    assert_eq!(out, data[..16]);

    type Query = extern "system" fn(*mut c_void, *const Guid, Out) -> HRESULT;
    let other = Guid::new(1, 2, 3, [4; 8]);
    for object in [factory(), queue, array] {
        let mut found = std::ptr::null_mut();
        assert_eq!(call::<Query>(object, 0)(object, &IUNKNOWN, &mut found), S_OK);
        assert_eq!(found, object);
        let mut found = object;
        assert_eq!(call::<Query>(object, 0)(object, &other, &mut found), E_NOINTERFACE);
        assert!(found.is_null());
    }
    let mut found = factory();
    assert_eq!(call::<Query>(found, 0)(found, &FACTORY, &mut found), S_OK);
    assert_eq!(found, factory());
    let mut f = factory();
    assert_eq!(DStorageGetFactory(&other, &mut f), E_NOINTERFACE);
    assert!(f.is_null());
    void(queue, 0x40);
    void(queue, 0x10); // the reference QueryInterface took
}

/// Spare buffers are kept while the bytes kept
/// stay within the budget, counted again when one leaves, and not bounded
/// at all with none.
#[test]
fn spare_buffers_are_kept_within_the_budget() {
    assert!(within(0, 100, 0), "no budget: no bound");
    assert!(within(900, 100, 1000));
    assert!(!within(901, 100, 1000));
    assert!(!within(u64::MAX, 100, 1000), "no wraparound");
    let kept = AtomicU64::new(10);
    let budget = 260;
    assert!(scratch_keep(&kept, 100, budget));
    assert!(scratch_keep(&kept, 100, budget));
    assert!(!scratch_keep(&kept, 100, budget), "a third does not fit");
    assert_eq!(kept.load(Ordering::Relaxed), 210, "and is not counted");
    scratch_left(&kept, 100);
    assert!(scratch_keep(&kept, 100, budget), "room again");
    assert!(scratch_keep(&kept, 1 << 40, 0), "no budget, no bound");
    scratch_left(&kept, 1 << 40);
    scratch_left(&kept, 200);
    assert_eq!(kept.load(Ordering::Relaxed), 10);
}

/// A buffer a request is done with is the next request's (the pages are
/// already in the working set), zeroed again as `vec![0; len]` was; one
/// larger than the spare ones is made, and one past the most a worker
/// keeps is not kept.
#[test]
fn a_spare_buffer_is_reused_zeroed_and_counted_while_kept() {
    let spare = || SPARE.with_borrow(|s| s.0.len());
    // On a thread of its own: the spare buffers are the thread's. (The
    // total kept is shared with the other tests' workers, so it is only
    // bounded from below here.)
    std::thread::spawn(move || {
        let mut first = Scratch::zeroed(100_000);
        first.fill(0xAB);
        let at = first.as_ptr();
        let capacity = first.bytes.capacity();
        drop(first);
        assert_eq!(spare(), 1, "kept");
        assert!(KEPT.load(Ordering::Relaxed) >= capacity as u64, "and counted");
        let second = Scratch::zeroed(90_000);
        assert_eq!(second.as_ptr(), at, "the same memory");
        assert_eq!(second.len(), 90_000);
        assert!(second.iter().all(|&b| b == 0), "zeroed again");
        assert_eq!(spare(), 0, "in use, not spare");
        drop(second);
        // Larger than any spare one: another buffer, and both are kept.
        let big = Scratch::zeroed(capacity + 1);
        assert!(big.iter().all(|&b| b == 0));
        drop(big);
        assert_eq!(spare(), 2);
        // Past the most a worker keeps: made and let go, never kept.
        let huge = Scratch::zeroed(SPARE_MAX + 1);
        assert!(!huge.keep);
        drop(huge);
        assert_eq!(spare(), 2);
    })
    .join()
    .expect("the worker");
}

/// A worker keeps three spare buffers at most; the rest are let go at the
/// end of their requests (the budget's own rules are tested above).
#[test]
fn a_worker_keeps_three_spare_buffers_at_most() {
    std::thread::spawn(|| {
        let held: Vec<Scratch> = (0..SPARE_COUNT + 2).map(|_| Scratch::zeroed(70_000)).collect();
        drop(held);
        assert_eq!(SPARE.with_borrow(|s| s.0.len()), SPARE_COUNT);
    })
    .join()
    .expect("the worker");
}
