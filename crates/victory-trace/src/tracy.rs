//! On-demand Tracy instrumentation. The ordinary build compiles the hooks out.
//!
//! The local zones and delayed GPU timestamp stream follow CNF's GPLv3
//! `cnf-tracy` at <https://github.com/Oryx89/cnf/blob/116b6af38989777bdde072c37cf260c0de44cf9c/crates/cnf-tracy/src/lib.rs>.

pub mod streaming;

#[cfg(feature = "tracy")]
#[doc(hidden)]
pub use tracy_client as client_api;

/// Start the loopback client after the first successful present. Native game
/// bootstrap should finish before Tracy creates its worker threads.
#[inline]
pub fn start_after_present() {
    #[cfg(feature = "tracy")]
    {
        static START: std::sync::Once = std::sync::Once::new();
        START.call_once(|| {
            let _client = tracy_client::Client::start();
        });
    }
}

#[inline]
pub fn connected() -> bool {
    #[cfg(feature = "tracy")]
    { tracy_client::Client::is_connected() }
    #[cfg(not(feature = "tracy"))]
    { false }
}

#[cfg(feature = "tracy")]
#[doc(hidden)]
#[inline]
pub fn connected_client() -> Option<tracy_client::Client> {
    if connected() { tracy_client::Client::running() } else { None }
}

/// End a frame on Tracy's main frame timeline.
#[inline]
pub fn frame_mark() {
    #[cfg(feature = "tracy")]
    if let Some(client) = connected_client() {
        client.frame_mark();
    }
}

/// A named CPU scope. Keep its guard alive for the work being timed.
#[cfg(feature = "tracy")]
#[macro_export]
macro_rules! tracy_zone {
    ($name:literal) => {
        $crate::tracy::connected_client().map(|client| client.span($crate::tracy::client_api::span_location!($name), 0))
    };
}

#[cfg(not(feature = "tracy"))]
#[doc(hidden)]
pub struct DisabledZone;

#[cfg(not(feature = "tracy"))]
#[macro_export]
macro_rules! tracy_zone {
    ($name:literal) => { $crate::tracy::DisabledZone };
}

/// Publish a numeric sample. The expression is evaluated while connected.
#[cfg(feature = "tracy")]
#[macro_export]
macro_rules! tracy_plot {
    ($name:literal, $value:expr) => {
        if let Some(client) = $crate::tracy::connected_client() {
            client.plot($crate::tracy::client_api::plot_name!($name), ($value) as f64);
        }
    };
}

#[cfg(not(feature = "tracy"))]
#[macro_export]
macro_rules! tracy_plot {
    ($name:literal, $value:expr) => {
        if false { let _ = ($value) as f64; }
    };
}

/// Completed, ordered intervals from one D3D12 queue, timed by its own clock.
#[cfg(feature = "tracy")]
pub struct GpuTrack {
    context: tracy_client::GpuContext,
    next: u16,
    last_end: i64,
}

#[cfg(feature = "tracy")]
impl GpuTrack {
    pub fn new(name: &str, now: u64, ticks_per_second: u64) -> Option<Self> {
        let now = i64::try_from(now).ok()?;
        if ticks_per_second == 0 {
            return None;
        }
        let tick_ns = (1e9 / ticks_per_second as f64) as f32;
        let context = connected_client()?.new_gpu_context(Some(name), tracy_client::GpuContextType::Direct3D12, now, tick_ns).ok()?;
        Some(Self { context, next: 0, last_end: now })
    }

    /// Align an existing row and drop any readback from before this connection.
    pub fn synchronize(&mut self, now: u64) {
        if let Ok(now) = i64::try_from(now) {
            self.context.sync_gpu_time(now);
            self.last_end = now;
        }
    }

    pub fn record(&mut self, location: &'static tracy_client::SpanLocation, start: u64, end: u64) {
        let (Ok(start), Ok(end)) = (i64::try_from(start), i64::try_from(end)) else { return };
        if start < self.last_end || end <= start {
            return;
        }
        // All four events are enqueued by one collector. Each id's timestamp
        // follows it, so wrapping the ids never reuses an outstanding value.
        let begin = self.next;
        let finish = begin.wrapping_add(1);
        self.next = finish.wrapping_add(1);
        self.context.begin_span(location, begin);
        self.context.upload_gpu_timestamp(begin, start);
        self.context.end_span(finish);
        self.context.upload_gpu_timestamp(finish, end);
        self.last_end = end;
    }
}
