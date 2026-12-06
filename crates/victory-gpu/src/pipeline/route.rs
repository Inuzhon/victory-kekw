//! A single recorded approach for the position-driven pipeline experiment.
//! The profile's first line is x y z radius heading tolerance. Each
//! following line is one exact pipeline key from the known pipeline book.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::sync::{Once, OnceLock};
use std::thread::{self, Thread};

use anyhow::{Context, Result, ensure};

use super::{library, known, make};
use crate::host::now_ms;

const MAX_KEYS: usize = 32;
const MAX_BYTES: u64 = 4096;
const HEIGHT_TOLERANCE: f32 = 1.5;

struct Gate {
    position: [f32; 3],
    radius: f32,
    heading: f32,
    tolerance: f32,
}

impl Gate {
    fn matches(&self, [x, y, z]: [f32; 3], heading: f32) -> bool {
        let [cx, cy, cz] = self.position;
        let angle = (heading - self.heading + 180.0).rem_euclid(360.0) - 180.0;
        (x - cx).hypot(y - cy) <= self.radius
            && (z - cz).abs() <= HEIGHT_TOLERANCE
            && angle.abs() <= self.tolerance
    }
}

struct Route {
    gate: Gate,
    keys: HashSet<String>,
    enabled: bool,
    entered: OnceLock<()>,
    worker: OnceLock<Thread>,
}

impl Route {
    fn parse(text: &str, enabled: bool) -> Result<Self> {
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'));
        let gate: Vec<_> = lines.next().context("missing approach")?
            .split_whitespace().map(str::parse::<f32>).collect::<std::result::Result<_, _>>()?;
        let [x, y, z, radius, heading, tolerance] = gate[..] else {
            anyhow::bail!("expected x y z radius heading tolerance");
        };
        ensure!(gate.iter().all(|v| v.is_finite())
            && radius > 0.0 && radius <= 30.0
            && (0.0..360.0).contains(&heading)
            && tolerance > 0.0 && tolerance <= 90.0, "approach values out of range");
        let mut keys = HashSet::new();
        for key in lines {
            ensure!(key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit()), "malformed pipeline key");
            keys.insert(key.to_ascii_lowercase());
            ensure!(keys.len() <= MAX_KEYS, "at most {MAX_KEYS} pipelines per approach");
        }
        ensure!(!keys.is_empty(), "the approach has no pipeline keys");
        Ok(Self {
            gate: Gate { position: [x, y, z], radius, heading, tolerance },
            keys,
            enabled,
            entered: OnceLock::new(),
            worker: OnceLock::new(),
        })
    }
}

fn route() -> Option<&'static Route> {
    static ROUTE: OnceLock<Option<Route>> = OnceLock::new();
    ROUTE.get_or_init(|| {
        let path = std::env::var_os("VICTORY_ROUTE_PROFILE")?;
        let load = || -> Result<Route> {
            let mut text = String::new();
            File::open(&path)?.take(MAX_BYTES + 1).read_to_string(&mut text)?;
            ensure!(text.len() as u64 <= MAX_BYTES, "profile exceeds {MAX_BYTES} bytes");
            let enabled = std::env::var_os("VICTORY_ROUTE_PREFETCH").is_none_or(|v| v != "0");
            Route::parse(&text, enabled)
        };
        match load() {
            Ok(route) => Some(route),
            Err(error) => {
                tracing::warn!(?path, %error, "route profile ignored");
                None
            }
        }
    }).as_ref()
}

fn probe() -> bool {
    static PROBE: OnceLock<bool> = OnceLock::new();
    *PROBE.get_or_init(|| std::env::var_os("VICTORY_ROUTE_PROBE").is_some_and(|v| v == "1"))
}

pub fn observer() -> Option<victory_mods::PoseObserver> {
    (route().is_some() || probe()).then_some(observe)
}

fn observe(position: [f32; 3], heading: f32, game_ms: u32) {
    let ms = now_ms();
    let [x, y, z] = position;
    if probe() {
        tracing::info!(ms, game_ms, x, y, z, heading, "route_pose");
    }
    let Some(route) = route() else { return };
    if route.entered.get().is_none() && route.gate.matches(position, heading) {
        route.entered.get_or_init(|| {
            tracing::info!(ms, game_ms, x, y, z, heading, enabled = route.enabled, "route_enter");
        });
        if let Some(worker) = route.worker.get() {
            worker.unpark();
        }
    }
}

pub(super) fn wants(key: &str) -> bool {
    route().is_some_and(|route| route.keys.contains(key))
}

pub(super) fn start() {
    let Some(route) = route().filter(|route| route.enabled) else { return };
    static START: Once = Once::new();
    START.call_once(|| {
        let Some(dir) = library::folder() else { return };
        if let Err(error) = thread::Builder::new().name("victory-route-prefetch".into()).spawn(move || {
            let recipes = known::recipes(&dir, &route.keys);
            let resolved = recipes.len();
            tracing::info!(ms = now_ms(), wanted = route.keys.len(), resolved, "route_book");
            if recipes.is_empty() {
                return;
            }
            let _ = route.worker.set(thread::current());
            while route.entered.get().is_none() {
                thread::park();
            }
            let mut submitted = 0;
            for (shaders, graphics) in recipes {
                if make::prefetch_route(make::Pending::new(shaders, graphics)) {
                    submitted += 1;
                }
            }
            tracing::info!(ms = now_ms(), resolved, submitted, "route_submit");
        }) {
            tracing::warn!(%error, "route worker could not start");
        }
    });
}

pub(super) fn first_use(key: &str, ready: bool, skipped: bool) {
    if probe() || wants(key) {
        tracing::info!(ms = now_ms(), frame = crate::frame::current(), key, ready, skipped, "route_first_use");
    }
}

pub(super) fn finished(key: &str, ready: bool) {
    if probe() || wants(key) {
        tracing::info!(ms = now_ms(), key, ready, "route_pso_finished");
    }
}

pub(crate) fn frame_log_started() {
    if probe() {
        tracing::info!(ms = now_ms(), "route_frame_log_origin");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approach_checks_heading_across_north_and_rejects_another_floor() {
        let gate = Gate { position: [10.0, -6.0, 3.0], radius: 4.0, heading: 350.0, tolerance: 20.0 };
        assert!(gate.matches([11.0, -5.0, 3.3], 5.0));
        assert!(!gate.matches([11.0, -5.0, 3.3], 170.0));
        assert!(!gate.matches([11.0, -5.0, 5.0], 5.0));
        assert!(!gate.matches([13.0, -3.0, 3.3], 5.0));
    }

    #[test]
    fn profile_uses_exact_keys_and_rejects_invalid_input() {
        let key = "1234567890abcdef1234567890abcdef";
        let text = format!("# porch\n10 -6 3 4 350 20\n{key}\n{}\n", key.to_ascii_uppercase());
        let parsed = Route::parse(&text, false).unwrap();
        assert!(!parsed.enabled);
        assert_eq!(parsed.keys, HashSet::from([key.to_owned()]));
        assert!(Route::parse("10 -6 3 4 350 20\n1234", true).is_err());
        assert!(Route::parse(&format!("10 -6 NaN 4 350 20\n{key}"), true).is_err());
    }
}
