use super::*;

#[test]
fn a_state_comes_back_as_it_was() {
    let mut g = GraphicsState { sample_mask: 7, depth_bounds: true, ..Default::default() };
    g.rasterizer.DepthBias = -3;
    g.rasterizer.SlopeScaledDepthBias = 1.25;
    g.blend.RenderTarget[3].RenderTargetWriteMask = 5;
    g.depth.StencilReadMask = 9;
    g.targets.NumRenderTargets = 2;
    g.targets.RTFormats[1] = DXGI_FORMAT_R8_UNORM;
    g.depth_format = DXGI_FORMAT_D32_FLOAT;
    g.names = vec![CString::new("POSITION").unwrap(), CString::new("T").unwrap()];
    g.inputs = g
        .names
        .iter()
        .enumerate()
        .map(|(n, name)| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(name.as_ptr().cast()),
            SemanticIndex: n as u32,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 2,
            AlignedByteOffset: D3D12_APPEND_ALIGNED_ELEMENT,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
            InstanceDataStepRate: 4,
        })
        .collect();
    let mut bytes = Vec::new();
    g.put(&mut bytes);
    let back = GraphicsState::get(&bytes).expect("whole");
    assert_eq!(back.describe(), g.describe());
    assert!(GraphicsState::get(&bytes[..bytes.len() - 1]).is_none());
    assert!(GraphicsState::get(&bytes[..9]).is_none());
}

#[test]
fn streamed_records_match_whole_records_at_every_truncation() {
    let records: [&[u8]; 5] = [b"", b"abc", &[42; 173], b"", b"last"];
    let full: Vec<u8> = records.iter().flat_map(|r| {
        (r.len() as u32).to_le_bytes().into_iter().chain(r.iter().copied())
    }).chain(u32::MAX.to_le_bytes()).collect();
    for cap in [1, 4, 17, 256] {
        for len in 0..=full.len() {
            let mut end = 0;
            let want = records.iter().take_while(|r| {
                if end + 4 + r.len() > len { return false }
                end += 4 + r.len(); true
            }).count();
            let mut count = 0;
            let actual = scan_records(BufReader::with_capacity(cap, &full[..len]), len as u64, |i, row| {
                assert_eq!(i, count);
                assert_eq!(row, records[i]);
                count += 1;
            }).unwrap();
            assert_eq!((actual, count), (end as u64, want));
        }
    }
    // A short read of a length-validated record is an I/O error, not a
    // torn-tail offset that book() is allowed to truncate the file to.
    assert!(scan_records(BufReader::new(&full[..7]), 17, |_, _| ()).is_err());
}

#[test]
fn a_torn_end_is_not_read() {
    let dir = std::env::temp_dir().join(format!("victory-known-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut bytes = Vec::new();
    for n in 0..3u8 {
        bytes.extend(20u32.to_le_bytes());
        bytes.extend([n; 20]);
    }
    std::fs::write(dir.join(PIPELINES), &bytes[..bytes.len() - 5]).unwrap();
    assert_eq!(count(&dir), 2);
    assert_eq!(keys(&dir)[1], "01".repeat(16));
    assert_eq!(walk_pipelines(&dir, |_, _| ()).unwrap(), 48);
    let mut shader = vec![5u8];
    shader.extend([9; 32]);
    shader.extend(4u32.to_le_bytes());
    shader.extend([1, 2, 3, 4]);
    let one = shader.len() as u64;
    shader.extend_from_slice(&shader.clone()[..20]);
    std::fs::write(dir.join(SHADERS), &shader).unwrap();
    let mut seen = Vec::new();
    assert_eq!(walk_shaders(&dir, |stage, hash, at, len| seen.push((stage, hash[0], at, len))), one);
    assert_eq!(seen, [(5, 9, 37, 4)]);
    let _ = std::fs::remove_dir_all(&dir);
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("victory-known-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn what_waited_is_noted_against_the_files() {
    let dir = scratch("waited");
    let a = super::super::shader("pixel", b"known test a");
    let b = super::super::shader("pixel", b"known test b");
    let mut book = Book::new(dir.clone());
    book.note([1; 16], std::slice::from_ref(&a), None);
    book.note([2; 16], &[a.clone(), b.clone()], Some(&[7, 8]));
    book.note([2; 16], &[a.clone(), b.clone()], Some(&[7, 8]));
    book.note([3; 16], &[], None);
    assert!(book.pending.is_empty(), "nothing is loaded yet: all of this is still in `waiting`");
    let mut shader = vec![1u8];
    shader.extend(blake3::hash(&a.container).as_bytes());
    shader.extend((a.container.len() as u32).to_le_bytes());
    shader.extend(&a.container);
    std::fs::write(dir.join(SHADERS), &shader).unwrap();
    let mut entry = 17u32.to_le_bytes().to_vec();
    entry.extend([1; 16]);
    entry.push(0);
    std::fs::write(dir.join(PIPELINES), &entry).unwrap();
    let (keys, shaders) = read(&dir);
    book.read(keys, shaders);
    assert!(book.waiting.is_empty());
    assert_eq!(book.pending.len(), 1, "id 1 was already on disk, the duplicate id 2 is ignored, id 3 had no shaders");
    let pending = book.pending.front().expect("one new pipeline");
    assert_eq!(pending.shaders.len(), 37 + b.container.len());
    assert_eq!(&pending.shaders[1..33], blake3::hash(&b.container).as_bytes());
    assert_eq!(&pending.pipeline[4..20], &[2; 16]);
    assert_eq!(&pending.pipeline[pending.pipeline.len() - 3..], &[1, 7, 8]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_torn_end_is_cut_before_anything_is_added() {
    let dir = scratch("cut");
    let mut bytes = Vec::new();
    for n in 0..2u8 {
        bytes.extend(20u32.to_le_bytes());
        bytes.extend([n; 20]);
    }
    std::fs::write(dir.join(PIPELINES), &bytes[..bytes.len() - 5]).unwrap();
    let c = super::super::shader("pixel", b"known test c");
    let mut book = Book::new(dir.clone());
    book.note([9; 16], &[c], None);
    let (known, shaders) = read(&dir);
    book.read(known, shaders);
    flush(&Mutex::new(book));
    assert_eq!(count(&dir), 2);
    assert_eq!(keys(&dir)[1], "09".repeat(16));
    assert_eq!(walk_shaders(&dir, |_, _, _, _| ()), 37 + 12);
    let _ = std::fs::remove_dir_all(&dir);
}

// --- Book::flush recovery ---
//
// These construct a `Book` directly, never through the process-wide
// `book()`/`BOOK` singleton (which depends on `VICTORY_PIPELINE_BOOK`
// and a configured library folder, and can only ever be initialised
// once per process). `Pending` entries below hold synthetic byte
// patterns, not real shader containers or graphics state: the bug and
// the fix are both about *when* bytes already handed to `note` reach
// disk, never about what those bytes mean.

fn flush_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("victory-known-flush-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn pending_entry(shader_tag: u8, pipeline_tag: u8) -> Pending {
    Pending { shaders: vec![shader_tag; 20], pipeline: vec![pipeline_tag; 24] }
}

fn book_with(dir: PathBuf, entries: impl IntoIterator<Item = Pending>) -> Arc<Mutex<Book>> {
    let pending: VecDeque<Pending> = entries.into_iter().collect();
    let pending_bytes = pending.iter().map(|p| p.shaders.len() + p.pipeline.len()).sum();
    Arc::new(Mutex::new(Book {
        dir,
        loaded: true,
        waiting: Vec::new(),
        keys: HashSet::new(),
        shaders: HashSet::new(),
        pending,
        pending_bytes,
        jammed: [false; 2],
    }))
}

/// Replaces the file at `path` with a directory, so `OpenOptions::open`
/// fails for it deterministically and portably — no quota or
/// permissions juggling needed to reproduce "the file could not be
/// opened".
fn block_with_directory(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
}

#[test]
fn the_pending_budget_is_bytes_not_entries() {
    // One entry whose own two buffers already fill the budget must be
    // enough to stop `accepts_more`, regardless of how few entries that
    // is: a count cap would let this through.
    let dir = flush_test_dir("budget-bytes");
    let huge = Pending { shaders: vec![0; MAX_PENDING_BYTES], pipeline: Vec::new() };
    let book = book_with(dir.clone(), [huge]);
    {
        let locked = book.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(locked.pending.len(), 1, "a single entry");
        assert!(!accepts_more(&locked, 1), "but it already fills the whole budget");
    }
    {
        let mut locked = book.lock().unwrap_or_else(|e| e.into_inner());
        locked.pending.pop_front();
        locked.pending_bytes = 0; // removed the only entry: nothing left to account for
    }
    assert!(accepts_more(&book.lock().unwrap_or_else(|e| e.into_inner()), MAX_PENDING_BYTES), "room again once it's gone");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_record_rejected_for_being_over_the_pending_budget_is_not_marked_seen() {
    let dir = flush_test_dir("over-budget");
    let shader = super::super::shader("pixel", b"known test over budget");
    let mut book = Book::new(dir.clone());
    book.loaded = true;
    let shaders = [shader.clone(), shader.clone()];
    let pipeline_bytes = 22 + 2 * 33;
    let shader_bytes = 37 + shader.container.len();
    let record_bytes = pipeline_bytes + shader_bytes;
    book.pending_bytes = MAX_PENDING_BYTES - record_bytes + 1;
    let hash = blake3::hash(&shader.container);

    book.note([1; 16], &shaders, None);
    assert!(book.pending.is_empty(), "one byte over the budget");
    assert!(!book.keys.contains(&[1; 16]));
    assert!(!book.shaders.contains(hash.as_bytes()));

    book.pending_bytes -= 1;
    book.note([1; 16], &shaders, None);
    assert_eq!(book.pending_bytes, MAX_PENDING_BYTES);
    assert_eq!(book.pending.len(), 1);
    assert_eq!(book.pending[0].shaders.len(), shader_bytes, "a repeated container is charged once");
    assert_eq!(book.pending[0].pipeline.len(), pipeline_bytes);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn waiting_records_are_checked_before_copying_state() {
    let shader = super::super::shader("pixel", b"known startup budget");
    let mut book = Book::new(PathBuf::new());
    book.pending_bytes = MAX_PENDING_BYTES - 55;

    book.note([1; 16], std::slice::from_ref(&shader), Some(&[0]));
    assert!(book.waiting.is_empty());
    book.note([1; 16], &[shader], None);
    assert_eq!(book.waiting.len(), 1);
    assert_eq!(book.pending_bytes, MAX_PENDING_BYTES);
    assert!(book.keys.is_empty() && book.shaders.is_empty());

    book.read(HashSet::new(), HashSet::new());
    assert!(book.waiting.is_empty());
    assert_eq!(book.pending_bytes, book.pending[0].shaders.len() + book.pending[0].pipeline.len());
}

#[test]
fn a_failure_opening_the_first_file_leaves_the_entry_fully_pending() {
    let dir = flush_test_dir("open-first");
    block_with_directory(&dir.join(SHADERS));
    let book = book_with(dir.clone(), [pending_entry(1, 2)]);

    flush(&book);

    let locked = book.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(locked.pending.len(), 1, "the entry must still be queued");
    assert_eq!(locked.pending[0].shaders, vec![1; 20], "nothing was written, nothing is marked done");
    assert_eq!(locked.pending[0].pipeline, vec![2; 24]);
    assert_eq!(locked.jammed, [false, false], "an open failure is not a rollback failure");
    drop(locked);
    assert!(!dir.join(PIPELINES).exists(), "the second file must never be touched before the first succeeds");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failure_opening_the_second_file_keeps_the_first_durable_without_duplicating_it() {
    let dir = flush_test_dir("open-second");
    block_with_directory(&dir.join(PIPELINES));
    let book = book_with(dir.clone(), [pending_entry(3, 4), pending_entry(5, 6)]);
    let shaders = [vec![3; 20], vec![5; 20]].concat();

    flush(&book);
    assert_eq!(std::fs::read(dir.join(SHADERS)).unwrap(), shaders);
    {
        let locked = book.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(locked.pending.len(), 2);
        assert!(locked.pending.iter().all(|entry| entry.shaders.capacity() == 0));
        assert_eq!(locked.pending_bytes, 48);
    }

    flush(&book);
    assert_eq!(std::fs::read(dir.join(SHADERS)).unwrap(), shaders, "no duplicate on retry");

    std::fs::remove_dir(dir.join(PIPELINES)).unwrap();
    flush(&book);
    assert_eq!(std::fs::read(dir.join(PIPELINES)).unwrap(), [vec![4; 24], vec![6; 24]].concat());
    let locked = book.lock().unwrap_or_else(|e| e.into_inner());
    assert!(locked.pending.is_empty());
    assert_eq!(locked.pending_bytes, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_append_handle_can_restore_the_length_of_a_real_file() {
    let dir = flush_test_dir("real-rollback");
    let path = dir.join(PIPELINES);
    std::fs::write(&path, b"existing").unwrap();
    let (mut file, len) = open_append(&path).unwrap();
    file.write_all(b"partial").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"existingpartial");
    file.set_len(len).unwrap();
    drop(file);
    append_file(&path, &mut [b"retry".as_slice()].into_iter()).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"existingretry");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An in-memory stand-in for an append-only file, used only to drive
/// `append_durably` with a write that fails after some bytes, which a
/// real temp file cannot be made to do deterministically on demand.
struct FakeFile {
    bytes: Vec<u8>,
    fail_after: Option<usize>,
    unrollable: bool,
}

impl Write for FakeFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = match &mut self.fail_after {
            Some(0) => return Err(io::Error::other("synthetic mid-write failure")),
            Some(remaining) => {
                let count = bytes.len().min(*remaining);
                *remaining -= count;
                count
            }
            None => bytes.len(),
        };
        self.bytes.extend_from_slice(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Append for FakeFile {
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        if self.unrollable {
            return Err(io::Error::other("synthetic rollback failure"));
        }
        self.bytes.truncate(len as usize);
        Ok(())
    }
}

#[test]
fn a_partial_write_is_rolled_back_so_a_retry_does_not_duplicate_a_torn_record() {
    let mut f = FakeFile { bytes: vec![0xAA; 5], fail_after: Some(3), unrollable: false };
    let failure = append_durably(&mut f, 5, [&[1, 2][..], &[3, 4, 5, 6, 7, 8]].into_iter()).unwrap_err();
    assert!(failure.rollback_error.is_none(), "a working set_len must roll back cleanly");
    assert_eq!(f.bytes, vec![0xAA; 5], "rolled back to the length from before this call, not to zero");

    // The fault is gone; retrying with the same bytes must land exactly once.
    f.fail_after = None;
    assert!(append_durably(&mut f, 5, [&[1, 2][..], &[3, 4, 5, 6, 7, 8]].into_iter()).is_ok());
    assert_eq!(f.bytes, [vec![0xAA; 5], vec![1, 2, 3, 4, 5, 6, 7, 8]].concat(), "exactly one copy");
}

#[test]
fn a_failed_rollback_is_reported_separately_from_the_write_failure() {
    let mut f = FakeFile { bytes: Vec::new(), fail_after: Some(2), unrollable: true };
    let failure = append_durably(&mut f, 0, [&[9, 9, 9, 9][..]].into_iter()).unwrap_err();
    assert!(failure.rollback_error.is_some(), "commit() uses this to jam the file instead of risking more appends");
}

#[test]
fn a_note_during_a_pipeline_write_is_flushed_after_the_active_batch() {
    let dir = flush_test_dir("concurrent");
    // A record as large as the writer buffer goes straight to the file.
    let first = Pending { shaders: vec![1; 20], pipeline: vec![1; WRITE_BUFFER_BYTES] };
    let book = book_with(dir.clone(), [first, pending_entry(2, 2)]);
    let (writing, started) = std::sync::mpsc::channel();
    let (resume, noted) = std::sync::mpsc::channel();
    let timeout = std::time::Duration::from_secs(5);
    let writer = {
        let book = book.clone();
        std::thread::spawn(move || {
            flush_with(&book, |path, records| {
                if path.ends_with(PIPELINES) {
                    let mut records = records.enumerate().map(|(index, bytes)| {
                        if index == 1 {
                            writing.send(()).unwrap();
                            noted.recv_timeout(timeout).unwrap();
                        }
                        bytes
                    });
                    append_file(path, &mut records)
                } else {
                    append_file(path, records)
                }
            });
        })
    };

    started.recv_timeout(timeout).unwrap();
    assert_eq!(std::fs::read(dir.join(PIPELINES)).unwrap(), vec![1; WRITE_BUFFER_BYTES]);
    let shader = super::super::shader("pixel", b"known concurrent note");
    let later_pipeline = {
        let mut locked = book.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(locked.pending_bytes, WRITE_BUFFER_BYTES + 24);
        locked.note([3; 16], &[shader], None);
        locked.pending[0].pipeline.clone()
    };
    resume.send(()).unwrap();
    writer.join().unwrap();

    let first_batch = [vec![1; WRITE_BUFFER_BYTES], vec![2; 24]].concat();
    assert_eq!(std::fs::read(dir.join(PIPELINES)).unwrap(), first_batch);
    assert_eq!(book.lock().unwrap_or_else(|e| e.into_inner()).pending.len(), 1);
    flush(&book);
    assert_eq!(std::fs::read(dir.join(PIPELINES)).unwrap(), [first_batch, later_pipeline].concat());
    let locked = book.lock().unwrap_or_else(|e| e.into_inner());
    assert!(locked.pending.is_empty());
    assert_eq!(locked.pending_bytes, 0);
    let _ = std::fs::remove_dir_all(&dir);
}
