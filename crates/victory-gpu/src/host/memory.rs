use super::*;

impl Host {
/// Whether this device is a discrete NVIDIA adapter (`0x10DE`, non-UMA).
pub(super) fn discrete_nvidia(&self) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let Some(adapter) = self.adapter.as_ref() else {
            return false;
        };
        // SAFETY: plain DXGI adapter query.
        let nvidia = unsafe { adapter.GetDesc1() }.is_ok_and(|d| d.VendorId == 0x10DE);
        if !nvidia {
            return false;
        }
        let mut arch = D3D12_FEATURE_DATA_ARCHITECTURE::default();
        // SAFETY: writes `arch` of the given size.
        let ok = unsafe {
            self.device
                .CheckFeatureSupport(
                    D3D12_FEATURE_ARCHITECTURE,
                    (&raw mut arch).cast(),
                    size_of_val(&arch) as u32,
                )
                .is_ok()
        };
        let discrete = ok && !arch.UMA.as_bool();
        tracing::info!(discrete, "write-back scratch default");
        discrete
    })
}

/// The card's memory as the system accounts it to this process, in
/// bytes: the budget and the use of the card's own memory, then of the
/// PC's memory shared with the card (where the system moves what does
/// not fit on the card).
/// How long between sweeps made behind flights ([`late_free_present`]).
/// Each settles everything in the air first, and that frame took 36 to
/// 82 ms instead of ~31 on an RTX 5070 Ti: at every 1.5 s, the 0.7
/// frames a second over 50 ms that made the prison stutter; without
/// sweeps, none. So while memory is not pressed they come every
/// `VICTORY_SWEEP_EVERY_MS` (15,000 by default; 1,500 as before), and
/// every 1.5 s while it is: the PC's memory under the residency
/// thresholds ([`crate::residency::pressured`]) or the card's use (less
/// the texture pool's free part) at the line textures are made up to
/// ([`crate::resource::room_line`]): textures are held back for room
/// then, and the sweep is what lets idle ones go (at 97% of the budget
/// instead, ~150,000 slots were held back a 5 s line for a minute of the
/// cutscene). Looked at twice a second.
pub(super) fn sweep_every_ms(&self) -> u64 {
    const PRESSED_MS: u64 = 1500;
    static EVERY: OnceLock<u64> = OnceLock::new();
    let every = *EVERY.get_or_init(|| {
        std::env::var("VICTORY_SWEEP_EVERY_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(15_000)
    });
    if every <= PRESSED_MS {
        return every;
    }
    static LOOKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static PRESSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    let now = now_ms();
    if now >= LOOKED.load(Ordering::Relaxed) + 500 {
        LOOKED.store(now, Ordering::Relaxed);
        crate::residency::refresh();
        // The card past the line textures are made up to: textures are
        // held back for room, and it is the sweep that lets idle ones go.
        // Asked as the texture pass asks it (`crate::resource::room`,
        // with what is kept for render targets and buffer copies): by
        // the card's use alone it said "not pressed" for seconds at a
        // time while every pass held new textures back (a cutscene:
        // thousands of slots a second held, served up to 32 s after
        // their write, sweeps every 15 s meanwhile).
        // `VICTORY_SWEEP_PRESS_BY_ROOM=0`: by the use alone, as before.
        static BY_ROOM: OnceLock<bool> = OnceLock::new();
        let by_room = *BY_ROOM.get_or_init(|| std::env::var_os("VICTORY_SWEEP_PRESS_BY_ROOM").is_none_or(|v| v != "0"));
        let memory = self.video_memory();
        let card = if by_room {
            !crate::resource::room(memory)
        } else {
            memory.is_none_or(|[budget, used, ..]| {
                used.saturating_sub(crate::pool::texture_room()) >= crate::resource::room_line(budget)
            })
        };
        let pressed = crate::residency::pressured() || card;
        if PRESSED.swap(pressed, Ordering::Relaxed) != pressed {
            tracing::info!(pressed, every_ms = if pressed { PRESSED_MS } else { every }, "sweeps behind flights");
        }
    }
    if PRESSED.load(Ordering::Relaxed) { PRESSED_MS } else { every }
}

pub(crate) fn video_memory(&self) -> Option<[u64; 4]> {
    let adapter = self.adapter.as_ref()?;
    let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: plain queries that fill our structures.
    unsafe {
        adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
            .ok()?;
        adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
            .ok()?;
    }
    // The card's budget moved by 256 MB or more since the last look:
    // said at once, with what was in use at the last look, so the log
    // has the moment. (It fell from 11,242 MB to some 10,300 MB with
    // the first world frame in runs 179 to 185, and the memory line,
    // seconds later, was the first to show it. We reserve nothing
    // and make the swap chain once, at the start.)
    static LAST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
    let now = [own.Budget, own.CurrentUsage, shared.CurrentUsage];
    let last = [0, 1, 2].map(|i| LAST[i].swap(now[i], Ordering::Relaxed));
    if last[0] != 0 && last[0].abs_diff(own.Budget) >= (256u64 << 20) {
        tracing::info!(
            "the system changed the budget of the card's memory from {} MB to {} MB (frame {}); at the last look {} MB of the card's and {} MB of the PC's shared memory were in use",
            last[0] >> 20,
            own.Budget >> 20,
            crate::frame::current(),
            last[1] >> 20,
            last[2] >> 20
        );
        self.log_video_memory("right after that change");
    }
    // (`VICTORY_VRAM_BUDGET_MB`: no more than that is taken as the budget)
    let budget = vram_budget_cap().map_or(own.Budget, |cap| own.Budget.min(cap));
    Some([budget, own.CurrentUsage, shared.Budget, shared.CurrentUsage])
}

/// Both of the system's memory groups for this process, in bytes: for
/// the card's own memory and then for the PC's memory shared with the
/// card, the budget, the use, what could still be reserved and what
/// is reserved (the layer reserves none).
pub(crate) fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
    let adapter = self.adapter.as_ref()?;
    let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: plain queries that fill our structures.
    unsafe {
        adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
            .ok()?;
        adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
            .ok()?;
    }
    let all = |m: &DXGI_QUERY_VIDEO_MEMORY_INFO| {
        [m.Budget, m.CurrentUsage, m.AvailableForReservation, m.CurrentReservation]
    };
    Some([all(&own), all(&shared)])
}

/// Logs [`Self::video_memory_groups`], with `when` it is said.
pub(crate) fn log_video_memory(&self, when: &str) {
    let Some([own, shared]) = self.video_memory_groups() else {
        return;
    };
    tracing::info!(
        "video memory as the system counts it, {}: the card's own: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved; the PC's shared with the card: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved (the layer reserves none)",
        when,
        own[0] >> 20,
        own[1] >> 20,
        own[2] >> 20,
        own[3] >> 20,
        shared[0] >> 20,
        shared[1] >> 20,
        shared[2] >> 20,
        shared[3] >> 20
    );
}

/// A buffer to fetch `total` bytes into: the usual size (16 MiB steps)
/// while the PC has room, smaller ones when host memory pressure
/// is on or the system turns it down, and one more try of the
/// least after a moment (the card retires what it holds meanwhile).
/// `None` only when not even the least fits: the caller skips the fetch
/// (`crate::fetchmem::skipped`). The buffer, its mapping and its size.
#[allow(dead_code)]
pub(super) fn fetch_buffer(&self, total: u64) -> Option<(ID3D12Resource, usize, u64)> {
    crate::fetchmem::buffer(
        total,
        crate::residency::pressured(),
        |size| self.shared_buffer(size),
        || std::thread::sleep(std::time::Duration::from_millis(5)),
    )
    .map(|((buffer, data), size)| (buffer, data as usize, size))
}

/// A buffer in system memory that the CPU maps (write-back, so reading
/// it is fast too) and shaders read and write: for host copies of title
/// memory that shaders write, which upload memory cannot be. Starts in
/// the common state (buffers move out of it implicitly).
pub(crate) fn shared_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    // (one made ahead, if it is of that size and one is in store: `crate::ahead`)
    if size == crate::ahead::SIZE
        && let Some(made) = crate::ahead::shared()
    {
        return Some(made);
    }
    self.shared_buffer_now(size)
}

/// [`Host::shared_buffer`], made now.
pub(crate) fn shared_buffer_now(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    // (cut from a block, if it is small enough: `crate::pool::cpu_buffer`)
    if let Some(cut) = crate::pool::cpu_buffer(&self.device, crate::pool::CpuBuffer::Shared, size) {
        return Some(cut);
    }
    self.shared_buffer_own(size)
}

/// [`Host::shared_buffer_now`] as an allocation of its own.
pub(crate) fn shared_buffer_own(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    MADE[2].fetch_add(1, Ordering::Relaxed);
    MADE[3].fetch_add(size, Ordering::Relaxed);
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: plain creation and mapping of a CPU-visible buffer.
    let made = unsafe {
        self.device
            .CreateCommittedResource(
                &heap,
                buffer_not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
            .and_then(|()| {
                let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                buffer_resident(&self.device, b)?;
                buffer_mapped(&self.device)?;
                b.Map(0, None, Some(&mut data))
            })
    };
    #[cfg(feature = "diagnostics")]
    if made.is_ok()
        && let Some(b) = &buffer
    {
        crate::book::made(b, || "a shared buffer".into());
    }
    match made {
        Ok(()) => {
            let buffer = buffer?;
            crate::residency::placed(&buffer, size);
            Some((buffer, data.cast()))
        }
        Err(e) => {
            tracing::warn!(error = %e, size, "no shared buffer");
            None
        }
    }
}

/// Whether buffers can lie in the card's memory and be mapped by the CPU
/// (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR, and a system and driver
/// that offer it); logged once.
pub(crate) fn mapped_card_memory(&self) -> bool {
    static THERE: OnceLock<bool> = OnceLock::new();
    *THERE.get_or_init(|| {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        // SAFETY: writes `options` of the given size.
        let ok = unsafe {
            self.device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS16,
                    (&raw mut options).cast(),
                    size_of_val(&options) as u32,
                )
                .is_ok()
        };
        let supported = ok && options.GPUUploadHeapSupported.as_bool();
        tracing::info!(supported, "card memory the CPU maps");
        supported
    })
}

/// A buffer in the card's own memory that the CPU maps, shaders read and
/// (with `written`) may write. The CPU should only write it: a read of the
/// mapping crosses the bus a few bytes at a time.
pub(crate) fn mapped_card_buffer(&self, size: u64, written: bool) -> Option<(ID3D12Resource, *mut u8)> {
    if !self.mapped_card_memory() {
        return None;
    }
    MADE[4].fetch_add(1, Ordering::Relaxed);
    MADE[5].fetch_add(size, Ordering::Relaxed);
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: if written {
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
        } else {
            D3D12_RESOURCE_FLAG_NONE
        },
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: plain creation and mapping of a CPU-visible buffer.
    let made = unsafe {
        self.device
            .CreateCommittedResource(
                &heap,
                buffer_not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
            .and_then(|()| {
                let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                buffer_resident(&self.device, b)?;
                hot(&self.device, b);
                buffer_mapped(&self.device)?;
                b.Map(0, None, Some(&mut data))
            })
    };
    match made {
        Ok(()) => {
            let buffer = buffer?;
            crate::residency::placed(&buffer, size);
            Some((buffer, data.cast()))
        }
        Err(e) => {
            tracing::warn!(error = %e, size, "no buffer in card memory the CPU maps");
            None
        }
    }
}

/// Non-blocking check whether the main direct-queue fence has reached `value`.
pub(crate) fn fence_reached(&self, value: u64) -> bool {
    if value == 0 {
        return true;
    }
    // SAFETY: `self.fence` lives as long as `Host`.
    let completed = unsafe { self.fence.GetCompletedValue() };
    completed != u64::MAX && completed >= value
}

/// A device-local buffer shaders may write (unordered access) and indirect
/// execution may read, starting in the common state.
pub(crate) fn uav_buffer(&self, size: u64) -> Option<ID3D12Resource> {
    // (one made ahead, if title buffers already want card copies and one is in store)
    if size == crate::ahead::SIZE
        && let Some(made) = crate::ahead::card_if_ready()
    {
        return Some(made);
    }
    self.uav_buffer_now(size)
}

/// [`Host::uav_buffer`], made now.
pub(crate) fn uav_buffer_now(&self, size: u64) -> Option<ID3D12Resource> {
    MADE[4].fetch_add(1, Ordering::Relaxed);
    MADE[5].fetch_add(size, Ordering::Relaxed);
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a device-local buffer.
    let made = unsafe {
        self.device.CreateCommittedResource(
            &heap,
            buffer_not_resident(),
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut buffer,
        )
    };
    #[cfg(feature = "diagnostics")]
    if let Some(b) = &buffer {
        crate::book::made(b, || "an unordered access buffer".into());
    }
    let made = made.and_then(|()| match &buffer {
        Some(b) if wait_resident_buffers() => resident_soon(&self.device, b, true),
        _ => buffer_mapped(&self.device),
    });
    if made.is_ok()
        && let Some(b) = &buffer
    {
        hot(&self.device, b);
    }
    match made {
        Ok(()) => {
            if let Some(buffer) = &buffer {
                crate::residency::placed(buffer, size);
            }
            buffer
        }
        Err(e) => {
            tracing::warn!(error = %e, size, "no unordered-access buffer");
            None
        }
    }
}

pub(super) fn read_defrag_counters(&self) -> Option<(u64, u64, u64)> {
    let slot = DEFRAG_COUNTER.lock().unwrap_or_else(|e| e.into_inner());
    let counter = slot.as_ref()?;
    if !counter.armed {
        return Some((0, 0, 0));
    }
    // SAFETY: objects this process owns. The fence waits for the copy.
    unsafe {
        let allocator: ID3D12CommandAllocator = self
            .device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .ok()?;
        let list: ID3D12GraphicsCommandList = self
            .device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
            .ok()?;
        crate::barstat::rb(&list, &[transition(
            &counter.gpu,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        list.CopyBufferRegion(&counter.readback, 0, &counter.gpu, 0, 16);
        list.Close().ok()?;
        self.queue.ExecuteCommandLists(&[Some(list.cast().ok()?)]);
        let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        self.queue.Signal(&fence, 1).ok()?;
        if fence.GetCompletedValue() < 1 {
            let event = CreateEventW(None, false, false, None).ok()?;
            fence.SetEventOnCompletion(1, event).ok()?;
            WaitForSingleObject(event, INFINITE);
        }
        let mut data = std::ptr::null_mut();
        counter.readback.Map(0, None, Some(&mut data)).ok()?;
        let words = std::slice::from_raw_parts(data as *const u32, 4);
        let out = (u64::from(words[0]), u64::from(words[1]), u64::from(words[2]));
        counter.readback.Unmap(0, None);
        Some(out)
    }
}
}
