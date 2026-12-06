//! Screenshots the title asks for (`XAppCaptureTakeScreenshot`, in
//! `victory_hle`): the next frame the host presents is copied into a
//! read-back buffer on its present list, which then runs at once, and its
//! rows are saved as a PNG at the path asked for, on a thread of their own.
//! The tools bridge uses the same read-back and waits for a completed PNG.
//!
//! Also what the diagnostics captures (`capture`) read frames back and
//! write PNG files with.
//!
//! shortcut: the frame after the call, not the one on screen at the call
//! (a flip-model back buffer holds nothing once presented); the title's
//! next frame is what it drew for the photo, give or take its interface.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

struct Pending {
    title: Vec<PathBuf>,
    capture: Option<Capture>,
}

static PENDING: Mutex<Pending> = Mutex::new(Pending { title: Vec::new(), capture: None });

#[derive(Debug)]
pub struct SavedScreenshot {
    pub path: PathBuf,
    pub frame: u64,
    pub width: u32,
    pub height: u32,
}

struct Capture {
    directory: PathBuf,
    deadline: Instant,
    reply: mpsc::Sender<io::Result<SavedScreenshot>>,
}

impl Capture {
    fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    fn write(self, png: &[u8], frame: u64, width: u32, height: u32) {
        let result = (|| {
            if self.expired() {
                return Err(capture_timeout());
            }
            let mut file = tempfile::Builder::new().prefix(&format!("frame-{frame}-"))
                .suffix(".tmp").tempfile_in(&self.directory)?;
            file.write_all(png)?;
            if self.expired() {
                return Err(capture_timeout());
            }
            let path = file.path().with_extension("png");
            file.persist_noclobber(&path).map_err(|error| error.error)?;
            Ok(SavedScreenshot { path, frame, width, height })
        })();
        if let Err(mpsc::SendError(Ok(saved))) = self.reply.send(result) {
            let _ = std::fs::remove_file(saved.path);
        }
    }
}

enum Destination {
    Title(PathBuf),
    Capture(Capture),
}

pub(crate) struct Request(Destination);

impl Request {
    pub(crate) fn fail(self, reason: &str) {
        tracing::warn!(reason, "screenshot not saved");
        if let Destination::Capture(capture) = self.0 {
            let _ = capture.reply.send(Err(io::Error::other(reason.to_owned())));
        }
    }
}

/// Asks for the next presented frame to be saved as a PNG at `path`.
pub fn request(path: PathBuf) {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).title.push(path);
}

/// Waits outside the rendering thread for one frame and its finished PNG.
/// Once the deadline passes, a queued request cannot capture a later frame.
pub fn capture_next(directory: PathBuf, timeout: Duration) -> io::Result<SavedScreenshot> {
    let deadline = Instant::now() + timeout;
    let (reply, result) = mpsc::channel();
    {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if pending.capture.as_ref().is_some_and(|capture| !capture.expired()) {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "A frame capture is already waiting."));
        }
        pending.capture = Some(Capture { directory, deadline, reply });
    }
    result.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => capture_timeout(),
        mpsc::RecvTimeoutError::Disconnected if Instant::now() >= deadline => capture_timeout(),
        mpsc::RecvTimeoutError::Disconnected => io::Error::other("The renderer did not complete the screenshot."),
    })?
}

fn capture_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "No screenshot was ready before the capture deadline.")
}

/// Takes at most one screenshot for this frame, in title-request order.
pub(crate) fn take() -> Option<Request> {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if !pending.title.is_empty() {
        return Some(Request(Destination::Title(pending.title.remove(0))));
    }
    pending.capture.take().filter(|capture| !capture.expired())
        .map(|capture| Request(Destination::Capture(capture)))
}

/// Records a copy of subresource `sub` of `texture` (in the copy-source
/// state) into a new read-back buffer on `list`: the buffer and the rows'
/// footprint.
pub(crate) fn read_back(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    sub: u32,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = 0;
    // SAFETY: a live texture; outputs for one subresource.
    unsafe {
        let desc = texture.GetDesc();
        device.GetCopyableFootprints(
            &desc,
            sub,
            1,
            0,
            Some(&mut footprint),
            None,
            None,
            Some(&mut total),
        );
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; an open list; locations naming live resources.
    unsafe {
        device
            .CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
            .ok()?;
        let buffer = buffer?;
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: sub,
            },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        Some((buffer, footprint))
    }
}

/// Saves the frame read back into `buffer` (its copy has run) as an RGB PNG:
/// the rows are copied out here, encoded and written on a thread
/// of their own. 8-bit RGBA and BGRA, and 10-bit RGB, frames; others are
/// logged and not saved.
pub(crate) fn save(
    request: Request,
    buffer: &ID3D12Resource,
    footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    frame: u64,
) {
    let f = footprint.Footprint;
    let (width, height, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
    let Some(kind) = Kind::of(f.Format) else {
        request.fail(&format!("Unsupported screenshot colour format {}.", f.Format.0));
        return;
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy has run (the present list was waited for); the
    // mapping spans the footprint's rows.
    let rows = unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() || data.is_null() {
            request.fail("The screenshot read-back buffer could not be mapped.");
            return;
        }
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * height).to_vec();
        buffer.Unmap(0, None);
        rows
    };
    std::thread::spawn(move || {
        if matches!(&request.0, Destination::Capture(capture) if capture.expired()) {
            return;
        }
        let png = encode_png(
            width as u32,
            height as u32,
            &filtered_rgb(kind, width, height, pitch, &rows),
        );
        match request.0 {
            Destination::Title(path) => {
                let written = path.parent().map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::write(&path, png));
                match written {
                    Ok(()) => tracing::info!(path = %path.display(), width, height, "screenshot saved"),
                    Err(e) => tracing::warn!(error = %e, path = %path.display(), "screenshot not saved"),
                }
            }
            Destination::Capture(capture) => capture.write(&png, frame, width as u32, height as u32),
        }
    });
}

/// The pixel layouts [`save`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Rgba8,
    Bgra8,
    Rgb10A2,
}

impl Kind {
    fn of(format: DXGI_FORMAT) -> Option<Kind> {
        Some(match format {
            DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => Kind::Rgba8,
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Kind::Bgra8,
            DXGI_FORMAT_R10G10B10A2_UNORM => Kind::Rgb10A2,
            _ => return None,
        })
    }
}

/// PNG scanlines of 8-bit RGB (filter byte 0, then the pixels) from rows of
/// four-byte pixels `pitch` bytes apart.
fn filtered_rgb(kind: Kind, width: usize, height: usize, pitch: usize, rows: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width * 3 + 1) * height);
    for y in 0..height {
        raw.push(0);
        for p in rows[y * pitch..][..width * 4].chunks_exact(4) {
            match kind {
                Kind::Rgba8 => raw.extend_from_slice(&p[..3]),
                Kind::Bgra8 => raw.extend([p[2], p[1], p[0]]),
                Kind::Rgb10A2 => {
                    let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                    raw.extend([0, 10, 20].map(|shift| ((v >> shift & 0x3ff) >> 2) as u8));
                }
            }
        }
    }
    raw
}

/// A PNG of `w * h` pixels of 8-bit RGB from its scanlines `raw` (each row
/// behind its filter byte).
pub(crate) fn encode_png(w: u32, h: u32, raw: &[u8]) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(w.to_be_bytes());
    header.extend(h.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]); // 8-bit RGB
    chunk(&mut png, b"IHDR", &header);
    let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
    let (idat, rc) = zlib_rs::compress_slice(&mut compressed, raw, zlib_rs::DeflateConfig::new(3));
    debug_assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    chunk(&mut png, b"IDAT", idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(data);
    let crc = crc32(&png[start..]);
    png.extend(crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Requests are served one per frame, in order.
    #[test]
    fn requests_are_taken_in_order_one_at_a_time() {
        assert!(take().is_none());
        let timeout = capture_next(PathBuf::from("unused"), Duration::ZERO).unwrap_err();
        assert_eq!(timeout.kind(), io::ErrorKind::TimedOut);
        assert!(take().is_none());
        request(PathBuf::from("a.png"));
        request(PathBuf::from("b.png"));
        assert!(matches!(take(), Some(Request(Destination::Title(path))) if path.as_path() == std::path::Path::new("a.png")));
        assert!(matches!(take(), Some(Request(Destination::Title(path))) if path.as_path() == std::path::Path::new("b.png")));
        assert!(take().is_none());
    }

    /// Each layout comes out as RGB, rows past the width and pitch padding
    /// left out.
    #[test]
    fn pixels_become_rgb_scanlines() {
        let pitch = 12;
        let mut rows = vec![0xee; pitch * 2];
        rows[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        rows[pitch..pitch + 8].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        assert_eq!(
            filtered_rgb(Kind::Rgba8, 2, 2, pitch, &rows),
            [0, 1, 2, 3, 5, 6, 7, 0, 9, 10, 11, 13, 14, 15]
        );
        assert_eq!(
            filtered_rgb(Kind::Bgra8, 2, 1, pitch, &rows),
            [0, 3, 2, 1, 7, 6, 5]
        );
        // 10-bit: red 0x3ff, green 0x200, blue 0.
        let v: u32 = 0x3ff | 0x200 << 10;
        assert_eq!(
            filtered_rgb(Kind::Rgb10A2, 1, 1, 4, &v.to_le_bytes()),
            [0, 255, 128, 0]
        );
        assert_eq!(Kind::of(DXGI_FORMAT_R16G16B16A16_FLOAT), None);
    }

    /// A PNG's structure: signature, IHDR of the size, a CRC that a
    /// standard CRC-32 check value confirms, and the trailer.
    #[test]
    fn png_files_have_their_structure() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b"IEND"), 0xae42_6082, "the PNG check value");
        let png = encode_png(2, 1, &[0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 1]);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }
}
