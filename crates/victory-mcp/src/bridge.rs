//! The I/O thread hands a bounded request to the script tick. A mutation claims
//! its permit immediately before entering the game so a timed-out request
//! cannot start on a later tick.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::{GameScreenshot, TeleportTarget, TimeTarget, Tool, ToolError, ToolResult, pipe};

const TICK_TIMEOUT: Duration = Duration::from_millis(900);

pub struct GameInfo {
    pub build: String,
    pub console: &'static str,
    pub diagnostics: bool,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct PlayerPose {
    pub position: [f32; 3],
    pub heading_degrees: f32,
    pub game_time_ms: u32,
}

/// The in-game clock, as the title reports it on a script tick.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct GameClock {
    pub hours: i32,
    pub minutes: i32,
    pub seconds: i32,
    pub day_of_month: i32,
    pub month: i32,
    pub year: i32,
    pub day_of_week: i32,
}

/// What a time change asked for, and the clock before and after it.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct TimeReport {
    pub requested: TimeTarget,
    pub before: GameClock,
    pub after: GameClock,
}

pub enum PlayerCommand {
    Pose,
    Teleport { ticket: u64, target: TeleportTarget },
    Clock,
    TimeSet { target: TimeTarget },
}

#[derive(Clone, Debug, Serialize)]
pub struct TeleportReport {
    pub ticket: u64,
    pub target: TeleportTarget,
    #[serde(flatten)]
    pub state: TeleportState,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TeleportState {
    Moving,
    Streaming,
    Arrived { pose: PlayerPose },
    Failed {
        error: ToolError,
        #[serde(skip_serializing_if = "Option::is_none")]
        pose: Option<PlayerPose>,
    },
}

impl TeleportState {
    pub fn pending(&self) -> bool {
        matches!(self, Self::Moving | Self::Streaming)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum PlayerReply {
    Pose(PlayerPose),
    Teleport(TeleportReport),
    Clock(GameClock),
    TimeSet(TimeReport),
}

const QUEUED: u8 = 0;
const STARTED: u8 = 1;
const CANCELLED: u8 = 2;

pub struct StartPermit {
    deadline: Instant,
    state: AtomicU8,
}

impl StartPermit {
    pub fn begin(&self) -> ToolResult<()> {
        if Instant::now() >= self.deadline
            || self.state.compare_exchange(QUEUED, STARTED, Ordering::AcqRel, Ordering::Acquire).is_err()
            || Instant::now() >= self.deadline
        {
            return Err(tick_timeout());
        }
        Ok(())
    }

    fn cancel(&self) -> bool {
        self.state.compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire) == Err(STARTED)
    }
}

struct Request {
    command: PlayerCommand,
    permit: Arc<StartPermit>,
    reply: mpsc::SyncSender<ToolResult<PlayerReply>>,
}

pub struct GameTick {
    start: Instant,
    hook_installed: AtomicBool,
    last_tick: AtomicU64,
    requests: Mutex<mpsc::Receiver<Request>>,
    last_teleport: Mutex<Option<TeleportReport>>,
}

impl GameTick {
    pub fn hook_installed(&self) {
        self.hook_installed.store(true, Ordering::Release);
    }

    /// Publish outside the pipe's request queue. The client can read a
    /// streaming receipt even when the game stops calling its script tick.
    pub fn publish_teleport(&self, report: &TeleportReport) -> bool {
        if let Ok(mut snapshot) = self.last_teleport.try_lock() {
            *snapshot = Some(report.clone());
            true
        } else {
            false
        }
    }

    pub fn poll(&self, run: impl FnOnce(PlayerCommand, &StartPermit) -> ToolResult<PlayerReply>) {
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        self.last_tick.store(elapsed_ms + 1, Ordering::Release);
        let request = self.requests.try_lock().ok().and_then(|queue| queue.try_recv().ok());
        if let Some(request) = request.filter(|request| Instant::now() < request.permit.deadline) {
            let result = run(request.command, &request.permit);
            let _ = request.reply.try_send(result);
        }
    }

    fn tick_age_ms(&self) -> Option<u64> {
        let stamp = self.last_tick.load(Ordering::Acquire).checked_sub(1)?;
        Some((self.start.elapsed().as_millis() as u64).saturating_sub(stamp))
    }
}

pub struct Bridge {
    tick: Arc<GameTick>,
    stop: Arc<pipe::Stop>,
    worker: Option<JoinHandle<()>>,
}

impl Bridge {
    pub fn start(instance: &str, info: GameInfo) -> io::Result<Self> {
        Self::start_with_screenshot(instance, info, || {
            Err(ToolError::new("screenshot_unavailable", "This session cannot capture a game frame."))
        })
    }

    pub fn start_with_screenshot(
        instance: &str, info: GameInfo, mut screenshot: impl FnMut() -> ToolResult<GameScreenshot> + Send + 'static,
    ) -> io::Result<Self> {
        let listener = pipe::Listener::bind(instance)?;
        let stop = Arc::new(pipe::Stop::new()?);
        let (send, receive) = mpsc::sync_channel(1);
        let tick = Arc::new(GameTick {
            start: Instant::now(),
            hook_installed: AtomicBool::new(false),
            last_tick: AtomicU64::new(0),
            requests: Mutex::new(receive),
            last_teleport: Mutex::new(None),
        });
        let worker_tick = Arc::clone(&tick);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new().name("victory-mcp-bridge".into()).spawn(move || {
            let mut next_ticket = 1;
            let result = listener.serve(&worker_stop, |tool| {
                dispatch(tool, &info, &worker_tick, &send, &mut next_ticket, &mut screenshot)
            });
            if let Err(error) = result {
                eprintln!("VIctory MCP bridge: {error}");
            }
        })?;
        Ok(Self { tick, stop, worker: Some(worker) })
    }

    pub fn game_tick(&self) -> Arc<GameTick> {
        Arc::clone(&self.tick)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn dispatch(
    tool: Tool, info: &GameInfo, tick: &GameTick, send: &mpsc::SyncSender<Request>,
    next_ticket: &mut u64, screenshot: &mut impl FnMut() -> ToolResult<GameScreenshot>,
) -> ToolResult<Value> {
    let installed = tick.hook_installed.load(Ordering::Acquire);
    let age = tick.tick_age_ms();
    let (command, ticket) = match tool {
        Tool::GameScreenshot => return screenshot().map(|captured| json!(captured)),
        Tool::GameStatus => return Ok(json!({
            "pid": std::process::id(), "build": info.build, "console": info.console,
            "diagnostics": info.diagnostics, "script_tick_age_ms": age,
            "script_hook": match (installed, age) {
                (false, _) => "unavailable",
                (true, None) => "waiting_for_tick",
                (true, Some(age)) if age >= TICK_TIMEOUT.as_millis() as u64 => "stalled",
                (true, Some(_)) => "ticking",
            }
        })),
        Tool::PlayerPose => (PlayerCommand::Pose, None),
        Tool::GameClock => (PlayerCommand::Clock, None),
        Tool::GameTimeSet(target) => (PlayerCommand::TimeSet { target: target.validate()? }, None),
        Tool::TeleportStatus { ticket } => {
            let report = tick.last_teleport.lock().unwrap_or_else(|error| error.into_inner())
                .as_ref().filter(|report| report.ticket == ticket).cloned();
            return report.map(|report| json!(report))
                .ok_or_else(|| ToolError::new("unknown_teleport", "This ticket does not match the latest teleport in this game session."));
        }
        Tool::PlayerTeleport(target) => {
            let target = target.validate()?;
            let ticket = *next_ticket;
            *next_ticket += 1;
            (PlayerCommand::Teleport { ticket, target }, Some(ticket))
        }
    };
    if !installed {
        return Err(ToolError::new("script_hook_unavailable", "Palmhook is unavailable in this session."));
    }
    let Some(age) = age else {
        return Err(ToolError::new("waiting_for_tick", "The game has not reached its first script tick."));
    };
    if age >= TICK_TIMEOUT.as_millis() as u64 {
        return Err(tick_timeout());
    }

    let permit = Arc::new(StartPermit { deadline: Instant::now() + TICK_TIMEOUT, state: AtomicU8::new(QUEUED) });
    let (reply, result) = mpsc::sync_channel(1);
    send.try_send(Request { command, permit: Arc::clone(&permit), reply })
        .map_err(|_| ToolError::new("tick_busy", "The script tick has an unanswered request."))?;
    let result = result.recv_timeout(permit.deadline.saturating_duration_since(Instant::now()));
    let reply = result.map_err(|_| {
        if permit.cancel() && let Some(ticket) = ticket {
            let mut error = ToolError::new("teleport_started", "The tick began applying the request. Poll teleport_status with this ticket.");
            error.ticket = Some(ticket);
            return error;
        }
        tick_timeout()
    })??;
    Ok(json!(reply))
}

fn tick_timeout() -> ToolError {
    ToolError::new("tick_timeout", "No script tick answered within the waiting period.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_or_expired_permit_cannot_start_a_mutation() {
        let cancelled = StartPermit { deadline: Instant::now() + TICK_TIMEOUT, state: AtomicU8::new(QUEUED) };
        assert!(!cancelled.cancel());
        assert!(cancelled.begin().is_err());

        let expired = StartPermit { deadline: Instant::now(), state: AtomicU8::new(QUEUED) };
        assert!(expired.begin().is_err());

        let started = StartPermit { deadline: Instant::now() + TICK_TIMEOUT, state: AtomicU8::new(QUEUED) };
        started.begin().unwrap();
        assert!(started.cancel());
        assert!(started.begin().is_err());
    }
}
