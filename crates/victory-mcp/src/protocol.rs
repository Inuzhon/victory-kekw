//! The tools-only MCP stdio surface. `initialize` supports clients using the
//! session handshake, and `server/discover` supports per-request versioning.

use std::io::{self, BufRead, Read, Write};

use serde_json::{Value, json};
use victory_mcp::{TeleportTarget, Tool, ToolResult};
const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const MAX_LINE_BYTES: usize = 64 * 1024;

fn success(id: &Value, mut result: Value, modern: bool) -> Value {
    if modern {
        result["resultType"] = json!("complete");
    }
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tools() -> Value {
    let tool = |name, description, properties, required, read_only| json!({
        "name": name, "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false},
        "annotations": {"readOnlyHint": read_only, "destructiveHint": false, "openWorldHint": false}
    });
    let limit = TeleportTarget::COORDINATE_LIMIT;
    json!({"tools": [
        tool("game_status", "Read the local VIctory process, title build, console profile and script tick status.",
            json!({}), json!([]), true),
        tool("player_pose", "Read the local player's world coordinates and heading on the game script tick.",
            json!({}), json!([]), true),
        tool("player_teleport", "Start streaming a destination and teleport the local on-foot player. Poll teleport_status with the returned ticket.",
            json!({"position": {"type": "array", "minItems": 3, "maxItems": 3,
                    "items": {"type": "number", "minimum": -limit, "maximum": limit}},
                "heading_degrees": {"type": "number", "minimum": 0, "maximum": 360}}),
            json!(["position", "heading_degrees"]), false),
        tool("teleport_status", "Read the progress or confirmed arrival pose of the latest teleport.",
            json!({"ticket": {"type": "integer", "minimum": 1}}), json!(["ticket"]), true),
        tool("game_screenshot", "Save the next rendered VIctory game frame as a local PNG. Returns the path, frame number and size in pixels.",
            json!({}), json!([]), false),
        tool("game_clock", "Read the in-game clock on the game script tick: time of day and date.",
            json!({}), json!([]), true),
        tool("game_time_set", "Set the in-game time of day and, if asked, stop or start the clock. Returns the clock before and after. Needs VI_COMPANION_MUTATION=1 in the game.",
            json!({"hours": {"type": "integer", "minimum": 0, "maximum": 23},
                "minutes": {"type": "integer", "minimum": 0, "maximum": 59},
                "seconds": {"type": "integer", "minimum": 0, "maximum": 59},
                "paused": {"type": "boolean", "description": "true stops the clock, false starts it again; leave out to keep it as it is"}}),
            json!(["hours", "minutes"]), false),
    ]})
}

fn call_tool(params: &Value, backend: &mut impl FnMut(Tool) -> ToolResult<Value>) -> Option<Value> {
    let name = params.get("name")?.as_str()?;
    let args = params.get("arguments");
    let empty = args.is_none_or(|args| args.as_object().is_some_and(|map| map.is_empty()));
    let tool = match name {
        "game_status" if empty => Tool::GameStatus,
        "player_pose" if empty => Tool::PlayerPose,
        "game_screenshot" if empty => Tool::GameScreenshot,
        "game_clock" if empty => Tool::GameClock,
        "game_time_set" => Tool::GameTimeSet(serde_json::from_value(args?.clone()).ok()?),
        "player_teleport" => Tool::PlayerTeleport(serde_json::from_value(args?.clone()).ok()?),
        "teleport_status" => {
            let args = args?.as_object()?;
            if args.len() != 1 {
                return None;
            }
            Tool::TeleportStatus { ticket: args.get("ticket")?.as_u64().filter(|ticket| *ticket > 0)? }
        }
        _ => return None,
    };
    let (data, failed) = match backend(tool) {
        Ok(data) => (data, false),
        Err(error) => (json!({"error": error}), true),
    };
    Some(json!({
        "content": [{"type": "text", "text": data.to_string()}],
        "structuredContent": data,
        "isError": failed
    }))
}

#[derive(Default, PartialEq, Eq)]
enum Lifecycle {
    #[default]
    New,
    AnsweredInitialize,
    Ready,
}

impl Lifecycle {
    fn handle(&mut self, message: &Value, backend: &mut impl FnMut(Tool) -> ToolResult<Value>) -> Option<Value> {
        let id = message.get("id");
        let method = message.get("method").and_then(Value::as_str);
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_none()
            || id.is_some_and(|id| !(id.is_string() || id.is_i64() || id.is_u64()))
        {
            return Some(error(&Value::Null, -32600, "Invalid Request"));
        }
        let method = method?;
        let Some(id) = id else {
            if method == "notifications/initialized" && *self == Self::AnsweredInitialize {
                *self = Self::Ready;
            }
            return None;
        };
        let params = &message["params"];
        let requested = params["_meta"][VERSION_KEY].as_str();
        let modern = requested == Some(MODERN);
        if let Some(requested) = requested.filter(|_| !modern) {
            return Some(json!({"jsonrpc": "2.0", "id": id, "error": {
                "code": -32022, "message": "Unsupported protocol version",
                "data": {"requested": requested, "supported": [MODERN]}
            }}));
        }
        let info = json!({"name": "victory-mcp", "version": env!("CARGO_PKG_VERSION")});
        let mut result = match method {
            "server/discover" if modern => json!({
                "supportedVersions": [MODERN],
                "capabilities": {"tools": {}},
                "_meta": {"io.modelcontextprotocol/serverInfo": info}
            }),
            "initialize" if !modern && *self == Self::New => {
                let Some(version) = params.get("protocolVersion").and_then(Value::as_str) else {
                    return Some(error(id, -32602, "Missing protocolVersion"));
                };
                *self = Self::AnsweredInitialize;
                json!({
                    "protocolVersion": LEGACY.iter().copied().find(|v| *v == version).unwrap_or(LEGACY[0]),
                    "capabilities": {"tools": {}}, "serverInfo": info
                })
            }
            "ping" => json!({}),
            "tools/list" | "tools/call" if !modern && *self != Self::Ready => {
                return Some(error(id, -32000, "MCP session has not initialized"));
            }
            "tools/list" => tools(),
            "tools/call" => match call_tool(params, backend) {
                Some(result) => result,
                None => return Some(error(id, -32602, "Unknown tool or invalid arguments")),
            },
            _ => return Some(error(id, -32601, "Method not found")),
        };
        // MCP 2026-07-28 carries cache hints on complete discovery and list results.
        if modern && matches!(method, "server/discover" | "tools/list") {
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
        Some(success(id, result, modern))
    }
}

pub fn serve(mut input: impl BufRead, mut output: impl Write, mut backend: impl FnMut(Tool) -> ToolResult<Value>) -> io::Result<()> {
    let mut lifecycle = Lifecycle::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = input.by_ref().take(MAX_LINE_BYTES as u64 + 1).read_until(b'\n', &mut line)?;
        if size == 0 {
            return Ok(());
        }
        let reply = if size > MAX_LINE_BYTES {
            if line.last() != Some(&b'\n') {
                input.skip_until(b'\n')?;
            }
            Some(error(&Value::Null, -32600, "MCP message exceeds the size limit"))
        } else {
            match serde_json::from_slice(&line) {
                Ok(message) => lifecycle.handle(&message, &mut backend),
                Err(_) => Some(error(&Value::Null, -32700, "Parse error")),
            }
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}
