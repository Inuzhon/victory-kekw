//! Built-in Palmhook companion for the opted-in debugger. Both player reads
//! and the game's own asynchronous teleport run on the script tick.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use palmhook::companion::{Host, Mod, Tick};
use palmhook::{EntityRef, Native, NativeContext, NativeError, Vector3};
use palmhook_host::{CompanionSource, abi};
use crate::PoseObserver;
use victory_mcp::{
    GameClock, GameTick, PlayerCommand, PlayerPose, PlayerReply, StartPermit, TeleportReport, TeleportState,
    TeleportTarget, TimeReport, ToolError, ToolResult,
};

struct TickClients {
    mcp: Option<Arc<GameTick>>,
    observer: Option<PoseObserver>,
}

static CLIENTS: OnceLock<TickClients> = OnceLock::new();
static INITIALIZED: AtomicBool = AtomicBool::new(false);
const STREAM_TIMEOUT: Duration = Duration::from_secs(60);
const LOCAL_MOVE_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) fn source(mcp: Option<Arc<GameTick>>, observer: Option<PoseObserver>) -> Result<CompanionSource> {
    ensure!(CLIENTS.set(TickClients { mcp, observer }).is_ok(), "the built-in tick companion is already registered");
    Ok(CompanionSource::InitV2(init))
}

pub(super) fn installed() {
    if INITIALIZED.load(Ordering::Acquire) && let Some(tick) = CLIENTS.get().and_then(|clients| clients.mcp.as_ref()) {
        tick.hook_installed();
    }
}

unsafe extern "C" fn init(host: *const abi::HostV2) -> *const abi::CompanionV1 {
    // SAFETY: the SDK and host are pinned to the same Palmhook C ABI. The
    // entry point borrows the host's process-lifetime record as required.
    let companion = unsafe {
        palmhook::companion::init_v2(host.cast(), "victory-mcp", || Box::new(Mcp::default()))
    };
    INITIALIZED.store(!companion.is_null(), Ordering::Release);
    companion.cast()
}

struct Teleport {
    report: TeleportReport,
    ped: EntityRef,
    deadline: Instant,
    published: bool,
    height_corrected: bool,
}

#[derive(Default)]
struct Mcp {
    teleport: Option<Teleport>,
    next_pose_sample: Option<Instant>,
}

impl Mod for Mcp {
    fn tick(&mut self, game: &mut NativeContext<'_>, host: &Host, tick: Tick) {
        let Some(clients) = CLIENTS.get() else { return };
        if let Some(observer) = clients.observer {
            let now = Instant::now();
            if self.next_pose_sample.is_none_or(|next| now >= next) {
                self.next_pose_sample = Some(now + Duration::from_millis(100));
                if let Ok(pose) = live_pose(game, tick.game_timer) {
                    observer(pose.position, pose.heading_degrees, pose.game_time_ms);
                }
            }
        }
        if let Some(queue) = &clients.mcp {
            if let Some(teleport) = &mut self.teleport {
                if teleport.report.state.pending() {
                    let state = teleport.progress(game, tick.game_timer)
                        .unwrap_or_else(|error| TeleportState::Failed { error, pose: None });
                    if !state.pending() {
                        teleport.report.state = state;
                        teleport.published = false;
                    }
                }
                teleport.publish(queue);
            }
            queue.poll(|command, permit| match command {
                PlayerCommand::Pose => {
                    let player = local_player(game)?;
                    pose(game, player, tick.game_timer).map(PlayerReply::Pose)
                }
                PlayerCommand::Teleport { ticket, target } => {
                    if !host.mutation_allowed() {
                        return Err(ToolError::new("teleport_disabled", "Launch the game with the Palmhook mutation switch VI_COMPANION_MUTATION=1."));
                    }
                    let report = self.start_teleport(game, tick.game_timer, permit, ticket, target)?;
                    if let Some(teleport) = &mut self.teleport {
                        teleport.publish(queue);
                    }
                    Ok(PlayerReply::Teleport(report))
                }
                PlayerCommand::Clock => clock(game).map(PlayerReply::Clock),
                PlayerCommand::TimeSet { target } => {
                    if !host.mutation_allowed() {
                        return Err(ToolError::new("time_set_disabled", "Launch the game with the Palmhook mutation switch VI_COMPANION_MUTATION=1."));
                    }
                    let before = clock(game)?;
                    permit.begin()?;
                    game.set_clock_time(i32::from(target.hours), i32::from(target.minutes), i32::from(target.seconds))
                        .map_err(native_error)?;
                    if let Some(paused) = target.paused {
                        game.pause_clock(paused).map_err(native_error)?;
                    }
                    Ok(PlayerReply::TimeSet(TimeReport { requested: target, before, after: clock(game)? }))
                }
            });
        }
    }
}

impl Mcp {
    fn start_teleport(
        &mut self, game: &mut NativeContext<'_>, game_time_ms: u32, permit: &StartPermit,
        ticket: u64, target: TeleportTarget,
    ) -> ToolResult<TeleportReport> {
        if self.teleport.as_ref().is_some_and(|transfer| transfer.report.state.pending())
            || game.is_player_teleport_active().map_err(native_error)?
        {
            return Err(ToolError::new("teleport_busy", "The game already has a teleport in progress."));
        }
        let ped = local_player(game)?;
        let player = game.get_player_index().map_err(native_error)?;
        if player < 0 || !game.is_player_playing(player).map_err(native_error)?
            || game.is_player_dead(player).map_err(native_error)? || !collision_loaded(game, ped)?
            || game.predicate(Native::IsPlayerSwitchInProgress).map_err(native_error)?
            || !game.predicate(Native::IsScreenFadedIn).map_err(native_error)?
            || game.predicate(Native::IsCinematicCamRendering).map_err(native_error)?
        {
            return Err(ToolError::new("player_not_ready", "Teleport requires a live player in a loaded gameplay scene."));
        }
        if !game.get_vehicle_ped_is_using(ped).map_err(native_error)?.is_none() {
            return Err(ToolError::new("player_in_vehicle", "Leave the vehicle before teleporting the player."));
        }

        let current = pose(game, ped, game_time_ms)?;
        let [x, y, z] = target.position;
        let local = (current.position[0] - x).hypot(current.position[1] - y) <= 32.0
            && (current.position[2] - z).abs() <= 8.0
            && game.get_ground_z(Vector3::new(x, y, z + 2.0)).ok().flatten()
                .is_some_and(|ground| (ground - z).abs() <= 2.0);
        let (state, timeout) = if at_target(current, target) {
            (TeleportState::Arrived { pose: current }, LOCAL_MOVE_TIMEOUT)
        } else {
            let position = Vector3::new(x, y, z);
            permit.begin()?;
            let (result, pending, timeout) = if local {
                (game.set_entity_coords_and_heading(ped, position, target.heading_degrees),
                    TeleportState::Moving, LOCAL_MOVE_TIMEOUT)
            } else {
                (game.start_player_teleport(player, position, target.heading_degrees),
                    TeleportState::Streaming, STREAM_TIMEOUT)
            };
            (result.map_or_else(|error| TeleportState::Failed { error: native_error(error), pose: Some(current) },
                |()| pending), timeout)
        };
        let report = TeleportReport { ticket, target, state };
        self.teleport = Some(Teleport {
            report: report.clone(), ped, deadline: Instant::now() + timeout,
            published: false, height_corrected: false,
        });
        Ok(report)
    }
}

impl Teleport {
    fn publish(&mut self, queue: &GameTick) {
        if !self.published {
            self.published = queue.publish_teleport(&self.report);
        }
    }

    fn progress(&mut self, game: &mut NativeContext<'_>, game_time_ms: u32) -> ToolResult<TeleportState> {
        let local = matches!(self.report.state, TeleportState::Moving);
        let active = !local && game.is_player_teleport_active().map_err(native_error)?;
        let mut observed = None;
        if !active && game.player_ped_id().map_err(native_error)? == self.ped
            && game.does_entity_exist(self.ped).map_err(native_error)?
        {
            let current = pose(game, self.ped, game_time_ms)?;
            let target = self.report.target;
            if horizontal_error(current, target) <= 1.0 && collision_loaded(game, self.ped)? {
                if at_target(current, target) {
                    return Ok(TeleportState::Arrived { pose: current });
                }
                // This setter adds the ped's model offset. Compensate once
                // from the actual pose, on the same loaded collision.
                let raised = current.position[2] - target.position[2];
                if local && !self.height_corrected && raised > 0.75 && raised <= 2.0 {
                    self.height_corrected = true;
                    let [x, y, z] = target.position;
                    let position = Vector3::new(x, y, z - raised);
                    if let Err(error) = game.set_entity_coords_and_heading(self.ped, position, target.heading_degrees) {
                        return Ok(TeleportState::Failed { error: native_error(error), pose: Some(current) });
                    }
                }
            }
            observed = Some(current);
        }
        if Instant::now() >= self.deadline {
            if active {
                game.stop_player_teleport().map_err(native_error)?;
            }
            return Ok(TeleportState::Failed {
                error: ToolError::new("teleport_timeout", "The game did not confirm the requested pose and loaded collision before the deadline."),
                pose: observed,
            });
        }
        Ok(self.report.state.clone())
    }
}

fn native_error(error: NativeError) -> ToolError {
    ToolError::new("native_call_failed", error.to_string())
}

fn local_player(game: &mut NativeContext<'_>) -> ToolResult<EntityRef> {
    let player = game.player_ped_id().map_err(native_error)?;
    if player.is_none() || !game.does_entity_exist(player).map_err(native_error)? {
        return Err(ToolError::new("player_unavailable", "The local player does not exist on this game tick."));
    }
    Ok(player)
}

fn live_pose(game: &mut NativeContext<'_>, game_time_ms: u32) -> ToolResult<PlayerPose> {
    let player = game.get_player_index().map_err(native_error)?;
    if player < 0 || !game.is_player_playing(player).map_err(native_error)?
        || !game.predicate(Native::IsScreenFadedIn).map_err(native_error)?
        || game.predicate(Native::IsCinematicCamRendering).map_err(native_error)?
    {
        return Err(ToolError::new("player_not_ready", "The player is outside live gameplay."));
    }
    let ped = local_player(game)?;
    pose(game, ped, game_time_ms)
}

fn pose(game: &mut NativeContext<'_>, player: EntityRef, game_time_ms: u32) -> ToolResult<PlayerPose> {
    let position = game.get_entity_coords(player).map_err(native_error)?;
    let heading_degrees = game.get_entity_heading(player).map_err(native_error)?;
    let position = [position.x, position.y, position.z];
    if position.into_iter().chain([heading_degrees]).any(|v| !v.is_finite()) {
        return Err(ToolError::new("invalid_pose", "The game returned non-finite coordinates or heading."));
    }
    Ok(PlayerPose { position, heading_degrees, game_time_ms })
}

fn collision_loaded(game: &mut NativeContext<'_>, player: EntityRef) -> ToolResult<bool> {
    game.entity_predicate(Native::HasCollisionLoadedAroundEntity, player).map_err(native_error)
}

/// The in-game clock, as the title reports it on this tick.
fn clock(game: &mut NativeContext<'_>) -> ToolResult<GameClock> {
    let read = |game: &mut NativeContext<'_>| {
        Ok(GameClock {
            hours: game.get_clock_hours()?,
            minutes: game.get_clock_minutes()?,
            seconds: game.int_query(Native::GetClockSeconds)?,
            day_of_month: game.int_query(Native::GetClockDayOfMonth)?,
            month: game.int_query(Native::GetClockMonth)?,
            year: game.int_query(Native::GetClockYear)?,
            day_of_week: game.int_query(Native::GetClockDayOfWeek)?,
        })
    };
    read(game).map_err(native_error)
}

fn horizontal_error(pose: PlayerPose, target: TeleportTarget) -> f32 {
    (pose.position[0] - target.position[0]).hypot(pose.position[1] - target.position[1])
}

fn at_target(pose: PlayerPose, target: TeleportTarget) -> bool {
    let angle = (pose.heading_degrees - target.heading_degrees + 180.0).rem_euclid(360.0) - 180.0;
    horizontal_error(pose, target) <= 1.0
        && (pose.position[2] - target.position[2]).abs() <= 0.75 && angle.abs() <= 5.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrival_checks_height_and_wraps_the_heading() {
        let target = TeleportTarget { position: [10.0, 20.0, 4.0], heading_degrees: 359.0 };
        let mut pose = PlayerPose { position: [10.0, 20.0, 4.0], heading_degrees: 1.0, game_time_ms: 10 };
        assert!(at_target(pose, target));
        pose.position[2] += 1.027;
        assert!(!at_target(pose, target));
    }
}
