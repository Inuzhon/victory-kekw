//! Decoded BCPack blocks are immutable as long as their source file and codec are.
//! An atomic rename publishes a complete block. A second game process can read
//! the store while the first holds its writer lock. The storage worker can always
//! fall back to the original file, including while the index is being built.
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, OnceLock, RwLock};
use victory_trace::tracy::streaming::{self, Count, Peak, Resident};

use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetDiskFreeSpaceExW,
    GetFileInformationByHandle, GetFileInformationByHandleEx,
};

pub(super) type Key = blake3::Hash;
const MAX_FILES: usize = 32_768;
const WRITE_QUEUE_BYTES: usize = 32 << 20;
const FREE_RESERVE: u64 = 2 << 30;
const CHECKSUM_BYTES: usize = 32;

struct WriteBlock {
    key: Key,
    bytes: Arc<Vec<u8>>,
}

struct DiskCache {
    dir: PathBuf,
    known: RwLock<HashSet<Key>>,
    writer: SyncSender<WriteBlock>,
    can_write: AtomicBool,
    queued: AtomicUsize,
    hits: AtomicUsize,
    writes: AtomicUsize,
    bad: AtomicUsize,
}

static CACHE: OnceLock<Arc<DiskCache>> = OnceLock::new();

fn limit() -> u64 {
    std::env::var("VICTORY_DSTORAGE_CACHE_DISK_MB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(2048)
        .min(262_144) << 20
}

pub(super) fn open(dir: PathBuf) {
    let limit = limit();
    if limit == 0 {
        return;
    }
    let (writer, pending) = mpsc::sync_channel(128);
    let store = Arc::new(DiskCache {
        dir,
        known: RwLock::default(),
        writer,
        can_write: AtomicBool::new(false),
        queued: AtomicUsize::new(0),
        hits: AtomicUsize::new(0),
        writes: AtomicUsize::new(0),
        bad: AtomicUsize::new(0),
    });
    if CACHE.set(Arc::clone(&store)).is_err() {
        return;
    }
    if let Err(error) = std::thread::Builder::new().name("dstorage disk cache".into()).spawn(move || {
        if let Err(error) = store.run(pending, limit) {
            store.can_write.store(false, Relaxed);
            tracing::warn!(%error, "dstorage: disk cache unavailable for writes");
        }
    }) {
        tracing::warn!(%error, "dstorage: could not start disk cache worker");
    }
}

/// File IDs survive reopening the same file. The volume and timestamps keep a
/// replaced package or a different installed copy from inheriting its blocks.
pub(super) fn file_id(file: &File, name: &str) -> Option<Key> {
    CACHE.get()?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: the File owns the live handle and information is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return None;
    }
    // A mod installer can preserve the original last-write time. The
    // filesystem's change time identifies the edit in that case as well.
    // SAFETY: the File is live and the buffer has the size of FILE_BASIC_INFO.
    if unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), FileBasicInfo,
        std::ptr::from_mut(&mut basic).cast(), size_of::<FILE_BASIC_INFO>() as u32) } == 0
    {
        return None;
    }
    let mut hash = blake3::Hasher::new();
    // Bump this identity when the decoder or built-in tables change the result.
    hash.update(b"victory-dstorage-bcpack-v1\0");
    for word in [
        information.dwVolumeSerialNumber,
        information.nFileIndexHigh,
        information.nFileIndexLow,
        information.nFileSizeHigh,
        information.nFileSizeLow,
        information.ftCreationTime.dwHighDateTime,
        information.ftCreationTime.dwLowDateTime,
        information.ftLastWriteTime.dwHighDateTime,
        information.ftLastWriteTime.dwLowDateTime,
    ] {
        hash.update(&word.to_le_bytes());
    }
    hash.update(&basic.ChangeTime.to_le_bytes());
    hash.update(name.as_bytes());
    Some(hash.finalize())
}

pub(super) fn read(key: Key, size: usize) -> Option<Arc<Vec<u8>>> {
    let store = CACHE.get()?;
    if !store.known.read().unwrap_or_else(|e| e.into_inner()).contains(&key) {
        return None;
    }
    let _zone = victory_trace::tracy_zone!("DirectStorage disk cache read");
    match read_block(&store.path(key), key, size) {
        Ok(bytes) => {
            store.hits.fetch_add(1, Relaxed);
            Some(Arc::new(bytes))
        }
        Err(error) => {
            if matches!(error.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof | io::ErrorKind::NotFound) {
                store.known.write().unwrap_or_else(|e| e.into_inner()).remove(&key);
                store.bad.fetch_add(1, Relaxed);
                streaming::add(Count::DiskBadRecords, 1);
            }
            None
        }
    }
}

pub(super) fn writable() -> bool {
    CACHE.get().is_some_and(|store| store.can_write.load(Relaxed))
}

#[cfg(test)]
pub(super) fn activity() -> (usize, usize) {
    let store = CACHE.get().expect("test store opened");
    (store.hits.load(Relaxed), store.writes.load(Relaxed))
}

pub(super) fn enqueue(key: Key, bytes: Arc<Vec<u8>>) {
    let Some(store) = CACHE.get().filter(|store| store.can_write.load(Relaxed)) else { return };
    let size = bytes.capacity();
    let Ok(before) = store.queued.fetch_update(Relaxed, Relaxed, |n| {
        n.checked_add(size).filter(|&after| after <= WRITE_QUEUE_BYTES)
    }) else {
        streaming::add(Count::DiskWriteDropped, 1);
        return;
    };
    if store.writer.try_send(WriteBlock { key, bytes }).is_err() {
        store.queued.fetch_sub(size, Relaxed);
        streaming::add(Count::DiskWriteDropped, 1);
    } else {
        streaming::peak(Peak::DiskWriterBytes, (before + size) as u64);
    }
}

pub(super) fn log_activity() {
    let Some(store) = CACHE.get() else { return };
    let hits = store.hits.swap(0, Relaxed);
    let writes = store.writes.swap(0, Relaxed);
    let bad = store.bad.swap(0, Relaxed);
    if hits != 0 || writes != 0 || bad != 0 {
        tracing::info!(hits, writes, bad, "dstorage: decoded disk cache activity");
    }
}

impl DiskCache {
    fn path(&self, key: Key) -> PathBuf {
        self.dir.join(format!("{}.blk", key.to_hex()))
    }

    fn run(&self, pending: Receiver<WriteBlock>, limit: u64) -> io::Result<()> {
        let lock = OpenOptions::new().write(true).create(true).truncate(false).share_mode(0)
            .open(self.dir.join("writer.lock"));
        let (keys, mut used) = scan(&self.dir)?;
        let mut files = keys.len();
        *self.known.write().unwrap_or_else(|e| e.into_inner()) = keys;
        streaming::resident(Resident::DiskBytes, used);
        tracing::info!(files, used, limit, writer = lock.is_ok(), "dstorage: opened decoded disk cache");
        // Keep this handle alive until the last write. Another process can still
        // serve existing blocks if it cannot acquire the lock.
        let _lock = lock?;
        let temp = self.dir.join("block.pending");
        let _ = fs::remove_file(&temp);
        self.can_write.store(used < limit && files < MAX_FILES && free_space(&self.dir)? > FREE_RESERVE, Relaxed);
        for WriteBlock { key, bytes } in pending {
            let size = bytes.capacity();
            let known = self.known.read().unwrap_or_else(|e| e.into_inner()).contains(&key);
            let result = if known { Ok(()) } else {
                self.write(&temp, key, &bytes, limit, &mut used, &mut files)
            };
            drop(bytes);
            self.queued.fetch_sub(size, Relaxed);
            if let Err(error) = result {
                streaming::add(Count::DiskWriteDropped, 1);
                let _ = fs::remove_file(&temp);
                return Err(error);
            }
            self.can_write.fetch_and(used < limit && files < MAX_FILES, Relaxed);
        }
        Ok(())
    }

    fn write(&self, temp: &Path, key: Key, bytes: &[u8], limit: u64, used: &mut u64, files: &mut usize) -> io::Result<()> {
        let _zone = victory_trace::tracy_zone!("DirectStorage disk cache write");
        let path = self.path(key);
        let previous = fs::metadata(&path).ok().map(|m| charge(m.len()));
        let len = (CHECKSUM_BYTES + bytes.len()) as u64;
        let after = used.saturating_sub(previous.unwrap_or(0)).saturating_add(charge(len));
        if after > limit || (previous.is_none() && *files >= MAX_FILES) {
            streaming::add(Count::DiskWriteDropped, 1);
            return Ok(());
        }
        let free = free_space(&self.dir)?;
        if free < FREE_RESERVE + charge(len) {
            streaming::add(Count::DiskWriteDropped, 1);
            if free <= FREE_RESERVE + charge(CHECKSUM_BYTES as u64) {
                self.can_write.store(false, Relaxed);
            }
            return Ok(());
        }
        publish_block(temp, &path, key, bytes)?;
        *used = after;
        *files += usize::from(previous.is_none());
        self.known.write().unwrap_or_else(|e| e.into_inner()).insert(key);
        self.writes.fetch_add(1, Relaxed);
        streaming::add(Count::DiskWrittenBytes, bytes.len() as u64);
        streaming::resident(Resident::DiskBytes, *used);
        Ok(())
    }
}

fn scan(dir: &Path) -> io::Result<(HashSet<Key>, u64)> {
    let mut keys = HashSet::new();
    let mut used = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(key) = name.to_str().and_then(|n| n.strip_suffix(".blk"))
            .and_then(|hex| Key::from_hex(hex).ok()) else { continue };
        if entry.file_type()?.is_file() {
            used = used.saturating_add(charge(entry.metadata()?.len()));
            keys.insert(key);
        }
    }
    Ok((keys, used))
}

fn publish_block(temp: &Path, path: &Path, key: Key, bytes: &[u8]) -> io::Result<()> {
    {
        let mut file = OpenOptions::new().write(true).create_new(true).open(temp)?;
        file.write_all(checksum(key, bytes).as_bytes())?;
        file.write_all(bytes)?;
    }
    fs::rename(temp, path)
}

fn charge(len: u64) -> u64 {
    len.saturating_add(4095) & !4095
}

fn free_space(dir: &Path) -> io::Result<u64> {
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    // SAFETY: path is a NUL-terminated string and free points to writable u64.
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}

fn checksum(key: Key, bytes: &[u8]) -> Key {
    let mut hash = blake3::Hasher::new();
    hash.update(key.as_bytes());
    hash.update(bytes);
    hash.finalize()
}

fn read_block(path: &Path, key: Key, size: usize) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() != (CHECKSUM_BYTES + size) as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "wrong decoded block length"));
    }
    let mut digest = [0; CHECKSUM_BYTES];
    file.read_exact(&mut digest)?;
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes)?;
    if checksum(key, &bytes).as_bytes() != &digest {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "wrong decoded block checksum"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reopened_block_is_validated_against_its_key_and_length() {
        let dir = tempfile::tempdir().unwrap();
        let key = blake3::hash(b"one range");
        let file = dir.path().join(format!("{}.blk", key.to_hex()));
        let staged = dir.path().join("block.pending");
        let different = blake3::hash(b"another range");
        let payload = b"decoded";
        publish_block(&staged, &file, key, payload).unwrap();
        fs::write(&staged, "interrupted write").unwrap();
        assert_eq!(scan(dir.path()).unwrap(), (HashSet::from([key]), charge((CHECKSUM_BYTES + payload.len()) as u64)));
        assert_eq!(read_block(&file, key, payload.len()).unwrap(), payload);
        assert!(read_block(&file, different, payload.len()).is_err());
        assert!(read_block(&file, key, payload.len() + 1).is_err());
        let mut record = fs::read(&file).unwrap();
        record[CHECKSUM_BYTES] ^= 1;
        fs::write(&file, record).unwrap();
        assert!(read_block(&file, key, payload.len()).is_err());
    }
}
