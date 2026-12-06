//! MCP lives in a separate process so a client can survive title relaunches.
//! The game exposes a typed, local-only bridge and reads game state on its tick.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(windows)]
mod bridge;
#[cfg(windows)]
mod pipe;

#[cfg(windows)]
pub use bridge::{
    Bridge, GameClock, GameInfo, GameTick, PlayerCommand, PlayerPose, PlayerReply, StartPermit,
    TeleportReport, TeleportState, TimeReport,
};

pub const DEFAULT_INSTANCE: &str = "play";
pub const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Tool {
    GameStatus,
    PlayerPose,
    PlayerTeleport(TeleportTarget),
    TeleportStatus { ticket: u64 },
    GameScreenshot,
    GameClock,
    GameTimeSet(TimeTarget),
}

#[derive(Debug, Serialize)]
pub struct GameScreenshot {
    pub path: String,
    pub frame: u64,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TeleportTarget {
    pub position: [f32; 3],
    pub heading_degrees: f32,
}

impl TeleportTarget {
    /// Wide input limit to reject numerical garbage before the title sees it.
    pub const COORDINATE_LIMIT: f32 = 100_000.0;

    pub fn validate(self) -> ToolResult<Self> {
        if self.position.iter().any(|v| !v.is_finite() || v.abs() > Self::COORDINATE_LIMIT)
            || !(0.0..=360.0).contains(&self.heading_degrees)
        {
            return Err(ToolError::new("invalid_target", "Supply three finite world coordinates and a heading from 0 to 360 degrees."));
        }
        Ok(Self { heading_degrees: self.heading_degrees.rem_euclid(360.0), ..self })
    }
}

/// What `game_time_set` asks for: the time of day, and whether the clock runs.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimeTarget {
    pub hours: u8,
    pub minutes: u8,
    #[serde(default)]
    pub seconds: u8,
    /// `Some(true)` stops the clock, `Some(false)` starts it again; `None` leaves it as it is.
    #[serde(default)]
    pub paused: Option<bool>,
}

impl TimeTarget {
    pub fn validate(self) -> ToolResult<Self> {
        if self.hours > 23 || self.minutes > 59 || self.seconds > 59 {
            return Err(ToolError::new("invalid_time", "Supply hours 0-23 and minutes and seconds 0-59."));
        }
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<u64>,
}

impl ToolError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.to_owned(), message: message.into(), ticket: None }
    }
}

pub type ToolResult<T> = Result<T, ToolError>;

pub fn valid_instance(name: &str) -> bool {
    !name.is_empty() && name.len() <= 48 && name.bytes().all(|b| {
        b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
    })
}

/// Each tool request connects afresh, so an MCP client follows a restarted title.
pub fn call(instance: &str, tool: Tool) -> ToolResult<Value> {
    #[cfg(windows)]
    {
        pipe::call(instance, tool)
    }
    #[cfg(not(windows))]
    {
        let _ = (instance, tool);
        Err(ToolError::new("unsupported_platform", "The VIctory game bridge requires Windows."))
    }
}
