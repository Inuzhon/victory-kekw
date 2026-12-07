use super::*;
use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

struct Rig {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    event: HANDLE,
    submitted: u64,
}

impl Drop for Rig {
    fn drop(&mut self) {
        // SAFETY: our own event.
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

impl Rig {
    /// The software adapter only (never the card).
    fn new() -> Option<Rig> {
        // SAFETY: plain object creation on a device of our own.
        unsafe {
            let adapter = crate::host::warp_adapter().ok()?;
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            let device = device?;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .ok()?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).ok()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            Some(Rig { device, queue, allocator, list, fence, event, submitted: 0 })
        }
    }

    fn run(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) {
        record(&self.list);
        self.submitted += 1;
        // SAFETY: our list, queue and fence; the allocator is reset
        // only after the card finished.
        unsafe {
            self.list.Close().unwrap();
            let run: ID3D12CommandList = windows::core::Interface::cast(&self.list).unwrap();
            self.queue.ExecuteCommandLists(&[Some(run)]);
            self.queue.Signal(&self.fence, self.submitted).unwrap();
            self.fence.SetEventOnCompletion(self.submitted, self.event).unwrap();
            assert_eq!(WaitForSingleObject(self.event, 60_000), WAIT_OBJECT_0, "the software adapter did not finish");
            let removed = self.device.GetDeviceRemovedReason();
            assert!(removed.is_ok(), "device lost: {removed:?}");
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
        }
    }

    fn buffer(&self, kind: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES, bytes: u64) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: plain buffer creation.
        unsafe { self.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out).unwrap() };
        out.unwrap()
    }
}

fn map(buffer: &ID3D12Resource) -> *mut u8 {
    let mut data = std::ptr::null_mut();
    // SAFETY: a CPU-visible buffer of our own.
    unsafe { buffer.Map(0, None, Some(&mut data)).unwrap() };
    data.cast()
}

/// A texture case: console description and the host's.
struct Case {
    dimension: Dimension,
    width: u32,
    height: u32,
    depth: u32,
    mips: u32,
    format: DXGI_FORMAT,
    swizzle: Swizzle,
}

/// The bytes the CPU detile and the card detile leave in a buffer laid
/// out as the host texture's subresources, for `case`, from the same
/// pseudo-random tiled bytes; `held` as the mask of held levels (the
/// CPU's zeros for the others, as `Staging::detile` writes them).
fn both(rig: &mut Rig, d: &Detiler, case: &Case, held: u32) -> bool {
    let texture = Texture::new(&TextureDesc {
        dimension: case.dimension,
        width: case.width,
        height: case.height,
        depth_or_array: case.depth,
        mips: case.mips,
        format: case.format.0 as u32,
        samples: 1,
        swizzle: case.swizzle,
    })
    .unwrap();
    let layout = texture.planes[0].layout.clone();
    let three_d = case.dimension == Dimension::Tex3d;
    let host_desc = D3D12_RESOURCE_DESC {
        Dimension: if three_d { D3D12_RESOURCE_DIMENSION_TEXTURE3D } else { D3D12_RESOURCE_DIMENSION_TEXTURE2D },
        Width: u64::from(case.width),
        Height: case.height,
        DepthOrArraySize: case.depth as u16,
        MipLevels: case.mips as u16,
        Format: case.format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let count = if three_d { case.mips } else { case.mips * case.depth };
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut total = 0u64;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        rig.device.GetCopyableFootprints(&host_desc, 0, count, 0, Some(footprints.as_mut_ptr()), Some(rows.as_mut_ptr()), None, Some(&mut total));
    }
    // The title's bytes.
    let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ u64::from(case.width * 31 + case.height);
    let tiled: Vec<u8> = (0..layout.size)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 24) as u8
        })
        .collect();
    // The CPU's way, as `Staging::detile`.
    // (A last row's padding lies past `total`: room for the CPU's fills.)
    let mut cpu = vec![0xA5u8; total as usize + 4096];
    for (i, (footprint, &r)) in footprints.iter().zip(&rows).enumerate() {
        let (mip, slice) = (i as u32 % case.mips, i as u32 / case.mips);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * r as usize * f.Depth as usize;
        let linear = &mut cpu[footprint.Offset as usize..][..len];
        if mip < 32 && held & (1 << mip) == 0 {
            linear.fill(0);
            continue;
        }
        layout.detile(&tiled, mip, slice, linear, pitch, pitch * r as usize).unwrap();
    }
    // The card's way.
    let raw = raw_layout(&layout);
    let jobs = jobs(&layout, &footprints, &rows, case.mips, &raw).expect("detilable on the card");
    let upload = rig.buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ, raw.bytes);
    let data = map(&upload);
    // SAFETY: the mapping holds `raw.bytes`.
    unsafe {
        std::ptr::copy_nonoverlapping(tiled.as_ptr(), data, tiled.len());
        write_tables(&layout, &raw, data);
        write_mask(&raw, data, held);
    }
    let linear = rig.buffer(D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON, total);
    let back = rig.buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, total);
    rig.run(|list| {
        record(list, d, &upload, &linear, &jobs);
        // SAFETY: an open list; the buffers outlive the run. The linear
        // buffer is promoted to the copy source state by the copy.
        unsafe { list.CopyBufferRegion(&back, 0, &linear, 0, total) };
    });
    let read = map(&back);
    // SAFETY: the read-back buffer holds `total` bytes the list wrote.
    let card = unsafe { std::slice::from_raw_parts(read.cast_const(), total as usize) };
    // A row's own bytes must agree (the rest of a pitch is padding the
    // copy into the texture never reads).
    let mut same = true;
    for (i, (footprint, &r)) in footprints.iter().zip(&rows).enumerate() {
        let mip = i as u32 % case.mips;
        let m = &layout.mips[mip as usize];
        let n = layout.desc.element_bytes as usize;
        let f = footprint.Footprint;
        for z in 0..m.depth as usize {
            for y in 0..m.height as usize {
                let at = footprint.Offset as usize + z * f.RowPitch as usize * r as usize + y * f.RowPitch as usize;
                let own = m.width as usize * n;
                if cpu[at..at + own] != card[at..at + own] {
                    if same {
                        eprintln!(
                            "{:?} {}x{}x{} {:?}: subresource {i} (mip {mip}) row {y} depth {z} differs",
                            case.swizzle, case.width, case.height, case.depth, case.format
                        );
                    }
                    same = false;
                }
            }
        }
    }
    same
}

/// The card detiles every addressable mode as the CPU does, byte for
/// byte, on the software adapter: BC and plain formats of every element
/// size, mip tails, arrays, thick 3D, linear, and levels on demand that
/// are not the title's.
#[test]
fn the_card_detiles_as_the_cpu_does() {
    let Some(mut rig) = Rig::new() else {
        eprintln!("no software adapter: not run");
        return;
    };
    let d = make(&rig.device).expect("the detile shader compiles");
    let t2 = |width, height, mips, format, swizzle| Case { dimension: Dimension::Tex2d, width, height, depth: 1, mips, format, swizzle };
    let cases = [
        t2(1024, 1024, 11, DXGI_FORMAT_BC7_UNORM, Swizzle::SW_64KB_S),
        t2(516, 264, 10, DXGI_FORMAT_BC1_UNORM, Swizzle::SW_64KB_S),
        t2(256, 256, 9, DXGI_FORMAT_BC3_UNORM, Swizzle::SW_4KB_S),
        t2(100, 60, 7, DXGI_FORMAT_BC5_UNORM, Swizzle::SW_4KB_S),
        t2(300, 200, 9, DXGI_FORMAT_R8G8B8A8_UNORM, Swizzle::SW_64KB_S),
        t2(129, 65, 8, DXGI_FORMAT_R8G8B8A8_UNORM, Swizzle::SW_4KB_S),
        t2(97, 61, 7, DXGI_FORMAT_R8_UNORM, Swizzle::SW_64KB_S),
        t2(77, 33, 7, DXGI_FORMAT_R16_UNORM, Swizzle::SW_4KB_D),
        t2(64, 64, 7, DXGI_FORMAT_R16G16B16A16_FLOAT, Swizzle::SW_64KB_D),
        t2(50, 30, 6, DXGI_FORMAT_R32G32B32A32_FLOAT, Swizzle::SW_256B_S),
        t2(33, 17, 6, DXGI_FORMAT_R8_UNORM, Swizzle::SW_256B_D),
        t2(130, 70, 8, DXGI_FORMAT_R8G8B8A8_UNORM, Swizzle::LINEAR),
        t2(61, 3, 6, DXGI_FORMAT_R8_UNORM, Swizzle::LINEAR),
        Case { depth: 6, ..t2(128, 128, 8, DXGI_FORMAT_BC1_UNORM, Swizzle::SW_4KB_S) },
        Case { depth: 3, ..t2(70, 70, 4, DXGI_FORMAT_R8G8B8A8_UNORM, Swizzle::SW_64KB_S) },
        Case { dimension: Dimension::Tex3d, depth: 16, ..t2(64, 32, 7, DXGI_FORMAT_R8G8B8A8_UNORM, Swizzle::SW_4KB_S) },
        Case { dimension: Dimension::Tex3d, depth: 5, ..t2(67, 24, 6, DXGI_FORMAT_R16G16B16A16_FLOAT, Swizzle::SW_4KB_S) },
        Case { dimension: Dimension::Tex3d, depth: 40, ..t2(33, 20, 6, DXGI_FORMAT_R16_UNORM, Swizzle::SW_64KB_S) },
    ];
    let mut all = true;
    for case in &cases {
        all &= both(&mut rig, &d, case, u32::MAX);
    }
    // Levels on demand: levels 0 and 1 not the title's (zeros), the rest held.
    all &= both(&mut rig, &d, &cases[0], !0b11);
    all &= both(&mut rig, &d, &cases[1], !0b10);
    all &= both(&mut rig, &d, &cases[4], !0b1);
    assert!(all, "the card's detiling differs from the CPU's (see above)");
}

/// The costs this replaces, on this PC (run alone, in release:
/// `cargo test --release -p victory-gpu --lib gpudetile::tests::cpu_costs -- --ignored --nocapture`).
#[test]
#[ignore = "a timing, not a check"]
fn cpu_costs() {
    for (width, mips, format, swizzle) in [
        (2048u32, 12u32, DXGI_FORMAT_BC7_UNORM, Swizzle::SW_64KB_S),
        (2048, 12, DXGI_FORMAT_BC1_UNORM, Swizzle::SW_64KB_S),
        (1024, 11, DXGI_FORMAT_R8G8B8A8_UNORM, Swizzle::SW_64KB_S),
        (512, 10, DXGI_FORMAT_BC7_UNORM, Swizzle::SW_4KB_S),
        (1024, 11, DXGI_FORMAT_R8G8B8A8_UNORM, Swizzle::SW_4KB_S),
    ] {
        let texture = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width,
            height: width,
            depth_or_array: 1,
            mips,
            format: format.0 as u32,
            samples: 1,
            swizzle,
        })
        .unwrap();
        let layout = &texture.planes[0].layout;
        // Copies of the title's bytes past the CPU's caches (some 200
        // MB), read in turn: cold, as title memory is.
        let copies = ((200usize << 20) / layout.size as usize).clamp(2, 64);
        let tiled: Vec<Vec<u8>> = (0..copies).map(|c| (0..layout.size).map(|i| (i * 7 + c as u64) as u8).collect()).collect();
        // Linear rows of 256-byte aligned pitch, subresources 512 aligned.
        let mut places = vec![];
        let mut total = 0usize;
        for m in &layout.mips {
            let pitch = (m.width as usize * layout.desc.element_bytes as usize).next_multiple_of(256);
            places.push((total, pitch, m.height as usize));
            total = (total + pitch * m.height as usize).next_multiple_of(512);
        }
        // Destinations in write-combined memory, as an upload heap's
        // mapping is on a card.
        let wc = |bytes: usize| -> &'static mut [u8] {
            use windows_sys::Win32::System::Memory::*;
            // SAFETY: a fresh allocation of our own, never freed (a test).
            unsafe {
                let at = VirtualAlloc(std::ptr::null(), bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE | PAGE_WRITECOMBINE);
                assert!(!at.is_null());
                std::slice::from_raw_parts_mut(at.cast::<u8>(), bytes)
            }
        };
        let linear = wc(total + 4096);
        let raw = wc(layout.size as usize);
        let time = |f: &mut dyn FnMut(&[u8])| {
            let started = std::time::Instant::now();
            for t in &tiled {
                f(t);
            }
            started.elapsed().as_secs_f64() / copies as f64
        };
        let detile = time(&mut |t| {
            for (mip, &(at, pitch, h)) in places.iter().enumerate() {
                layout.detile(t, mip as u32, 0, &mut linear[at..], pitch, pitch * h).unwrap();
            }
        });
        let copy = time(&mut |t| {
            raw.copy_from_slice(t);
            std::hint::black_box(&raw);
        });
        let hash = time(&mut |t| {
            std::hint::black_box(blake3::hash(t));
        });
        let mb = layout.size as f64 / 1e6;
        eprintln!(
            "{swizzle:?} {width}x{width} {format:?}: {mb:.1} MB, cold, into write-combined memory; detile {:.2} ms ({:.1} GB/s), plain copy {:.2} ms ({:.1} GB/s), blake3 {:.2} ms ({:.1} GB/s)",
            detile * 1e3,
            mb / detile / 1e3,
            copy * 1e3,
            mb / copy / 1e3,
            hash * 1e3,
            mb / hash / 1e3
        );
    }
}
