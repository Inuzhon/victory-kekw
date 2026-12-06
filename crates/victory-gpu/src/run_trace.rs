//! Runtime adapter for the optional session trace. Only this bridge knows about D3D12.

use std::io;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use victory_trace::{Activity, Memory, Recorder, Session, Snapshot};

static SESSION: OnceLock<Session> = OnceLock::new();

pub fn requested() -> bool {
    crate::asked_for!("VICTORY_TRACE")
}

pub struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        finish();
    }
}

pub fn start(dir: &Path, build: &str, console: &str) -> io::Result<Guard> {
    let session = Session::start(dir, build, console, sample)?;
    tracing::info!(path = %session.directory.display(), "session trace report directory");
    SESSION
        .set(session)
        .map_err(|_| io::Error::other("a session trace is already running"))?;
    Ok(Guard)
}

#[inline]
pub(crate) fn recorder() -> Option<&'static Recorder> {
    SESSION.get()?.recorder()
}

pub fn finish() {
    if let Some(session) = SESSION.get()
        && !session.finish(Duration::from_secs(2))
    {
        tracing::warn!(path = %session.directory.display(), "session trace did not finish; use its last checkpoint");
    }
}

/// Sample the existing per-process counters at the presenter's one-second cadence.
#[inline]
pub(crate) fn tracy_memory() {
    #[cfg(feature = "tracy")]
    if victory_trace::tracy::connected() {
        const MIB: f64 = 1024.0 * 1024.0;
        if let Some([local, shared]) = crate::host::made_host().and_then(|host| host.video_memory_groups()) {
            victory_trace::tracy_plot!("VRAM used (MiB)", local[1] as f64 / MIB);
            victory_trace::tracy_plot!("VRAM budget (MiB)", local[0] as f64 / MIB);
            victory_trace::tracy_plot!("Shared GPU memory (MiB)", shared[1] as f64 / MIB);
        }
        let (working, private) = crate::procmem::process_memory();
        victory_trace::tracy_plot!("Process working set (MiB)", working as f64 / MIB);
        victory_trace::tracy_plot!("Process private commit (MiB)", private as f64 / MIB);
    }
}

fn sample() -> Snapshot {
    // The writer never creates an adapter, enumerates allocations or waits on a GPU fence.
    let groups = crate::host::made_host().and_then(|host| host.video_memory_groups());
    let (working, private) = crate::procmem::process_memory();
    let kept = crate::pipeline::kept();
    let memory = Memory {
        local_used_bytes: groups.map(|g| g[0][1]),
        local_budget_bytes: groups.map(|g| g[0][0]),
        shared_used_bytes: groups.map(|g| g[1][1]),
        shared_budget_bytes: groups.map(|g| g[1][0]),
        process_working_set_bytes: (working != 0).then_some(working),
        process_private_bytes: (private != 0).then_some(private),
        system_available_bytes: crate::residency::memory_status().map(|m| m.ullAvailPhys),
        host_texture_bytes: crate::resource::HOST_TEXTURES[1].load(Relaxed),
        aliased_target_heap_bytes: crate::alias_rt::allocated_bytes(),
        texture_staging_bytes: crate::texture::live_staging_bytes(),
        list_upload_bytes: crate::host::ALIVE[7].load(Relaxed),
        host_buffer_copies_bytes: crate::shadow::live_copies()[1],
        xmem_heap_bytes: crate::procmem::heap_block_bytes(),
        gpu_buffer_mirrors_bytes: crate::shadow::live_span_bytes(),
        system_fallback_bytes: crate::residency::fallback_live_bytes(),
        shader_container_bytes: kept[1],
        translated_dxil_bytes: kept[3],
        pipeline_library_bytes: kept[4],
    };
    Snapshot {
        memory,
        activity: activity(),
    }
}

fn activity() -> Activity {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, GetProcessIoCounters, GetProcessTimes, GetThreadTimes,
        IO_COUNTERS,
    };
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // SAFETY: pseudo handles for this process and this writer thread, and sized out parameters.
    unsafe {
        let process = GetCurrentProcess();
        let process_cpu_us =
            (GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) != 0)
                .then(|| (ticks(kernel) + ticks(user)) / 10);
        let writer_cpu_us = (GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        ) != 0)
            .then(|| (ticks(kernel) + ticks(user)) / 10);
        let mut io = IO_COUNTERS::default();
        let got_io = GetProcessIoCounters(process, &mut io) != 0;
        Activity {
            process_cpu_us,
            writer_cpu_us,
            io_read_bytes: got_io.then_some(io.ReadTransferCount),
            io_write_bytes: got_io.then_some(io.WriteTransferCount),
        }
    }
}
