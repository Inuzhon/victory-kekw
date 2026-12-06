#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use victory_mcp::{Bridge, GameClock, GameInfo, GameScreenshot, PlayerCommand, PlayerPose, PlayerReply, TeleportReport, TeleportState, TimeReport, ToolError};

struct Mcp {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    request_id: u64,
}

impl Mcp {
    fn new(instance: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_victory-mcp"))
            .args(["--instance", instance])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self { child, input: Some(input), output, request_id: 0 }
    }

    fn write(&mut self, message: Value) {
        writeln!(self.input.as_mut().unwrap(), "{message}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.request_id += 1;
        let id = self.request_id;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id);
        reply
    }

    fn tool(&mut self, name: &str) -> Value {
        self.tool_args(name, json!({}))
    }

    fn tool_args(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))["result"]["structuredContent"].clone()
    }

    fn finish(mut self) {
        drop(self.input.take());
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn info(build: &str) -> GameInfo {
    GameInfo { build: build.to_owned(), console: "series-s", diagnostics: true }
}

#[test]
fn legacy_client_follows_a_bridge_and_reads_on_the_game_tick() {
    let instance = format!("test-legacy-{}", std::process::id());
    let mut mcp = Mcp::new(&instance);
    let init = mcp.request("initialize", json!({"protocolVersion": "2025-11-25"}));
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    mcp.write(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let tools = mcp.request("tools/list", json!({}));
    assert_eq!(tools["result"]["tools"][0]["name"], "game_status");
    assert_eq!(tools["result"]["tools"][1]["name"], "player_pose");
    assert!(tools["result"].get("ttlMs").is_none());
    assert_eq!(mcp.tool("game_status")["error"]["code"], "game_unavailable");
    assert_eq!(mcp.tool("game_screenshot")["error"]["code"], "game_unavailable");

    let bridge = Bridge::start(&instance, info("first-build")).unwrap();
    assert!(Bridge::start(&instance, info("conflicting-build")).is_err());
    let status = mcp.tool("game_status");
    assert_eq!(status["build"], "first-build");
    assert_eq!(status["console"], "series-s");
    assert_eq!(status["diagnostics"], true);
    assert_eq!(status["pid"], std::process::id());
    assert_eq!(status["script_hook"], "unavailable");
    assert_eq!(mcp.tool("player_pose")["error"]["code"], "script_hook_unavailable");

    let tick = bridge.game_tick();
    tick.hook_installed();
    assert_eq!(mcp.tool("game_status")["script_hook"], "waiting_for_tick");
    assert_eq!(mcp.tool("player_pose")["error"]["code"], "waiting_for_tick");
    tick.poll(|_, _| panic!("there is no pending pose request"));
    assert!(mcp.tool("game_status")["script_tick_age_ms"].is_u64());
    assert_eq!(mcp.tool("player_pose")["error"]["code"], "tick_timeout");
    tick.poll(|_, _| panic!("the expired request must never read the player"));

    let scene = AtomicU8::new(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            let until = Instant::now() + Duration::from_secs(10);
            let mut last_teleport: Option<TeleportReport> = None;
            while Instant::now() < until {
                match scene.load(Ordering::Acquire) {
                    4 => break,
                    2 => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    3 if last_teleport.is_some() => {
                        let report = last_teleport.as_ref().unwrap();
                        let pose = PlayerPose {
                            position: report.target.position, heading_degrees: report.target.heading_degrees, game_time_ms: 1250,
                        };
                        if tick.publish_teleport(&TeleportReport { state: TeleportState::Arrived { pose }, ..report.clone() }) {
                            last_teleport = None;
                        }
                    }
                    _ => {}
                }
                tick.poll(|command, permit| match command {
                    PlayerCommand::Pose if scene.load(Ordering::Acquire) == 0 => {
                        Err(ToolError::new("player_unavailable", "No player in this scene."))
                    }
                    PlayerCommand::Pose => Ok(PlayerReply::Pose(PlayerPose {
                        position: [10.5, 20.25, 30.0], heading_degrees: 90.0, game_time_ms: 1234,
                    })),
                    PlayerCommand::Teleport { ticket, target } => {
                        permit.begin()?;
                        let report = TeleportReport { ticket, target, state: TeleportState::Streaming };
                        assert!(tick.publish_teleport(&report));
                        last_teleport = Some(report.clone());
                        Ok(PlayerReply::Teleport(report))
                    }
                    PlayerCommand::Clock => Ok(PlayerReply::Clock(GameClock {
                        hours: 21, minutes: 5, seconds: 30, day_of_month: 6, month: 12, year: 2026, day_of_week: 0,
                    })),
                    PlayerCommand::TimeSet { target } => {
                        permit.begin()?;
                        let before = GameClock {
                            hours: 21, minutes: 5, seconds: 30, day_of_month: 6, month: 12, year: 2026, day_of_week: 0,
                        };
                        let after = GameClock {
                            hours: i32::from(target.hours), minutes: i32::from(target.minutes), seconds: i32::from(target.seconds),
                            ..before
                        };
                        Ok(PlayerReply::TimeSet(TimeReport { requested: target, before, after }))
                    }
                });
                thread::sleep(Duration::from_millis(5));
            }
        });
        assert_eq!(mcp.tool("player_pose")["error"]["code"], "player_unavailable");
        scene.store(1, Ordering::Release);
        let pose = mcp.tool("player_pose");
        assert_eq!(pose["position"], json!([10.5, 20.25, 30.0]));
        assert_eq!(pose["heading_degrees"], 90.0);
        assert_eq!(pose["game_time_ms"], 1234);
        let clock = mcp.tool("game_clock");
        assert_eq!(clock["hours"], 21);
        assert_eq!(clock["minutes"], 5);
        assert_eq!(clock["seconds"], 30);
        assert_eq!(clock["day_of_month"], 6);
        assert_eq!(clock["month"], 12);
        assert_eq!(clock["year"], 2026);
        assert_eq!(clock["day_of_week"], 0);
        let invalid_time = mcp.tool_args("game_time_set", json!({"hours": 25, "minutes": 0}));
        assert_eq!(invalid_time["error"]["code"], "invalid_time");
        let night = mcp.tool_args("game_time_set", json!({"hours": 23, "minutes": 30, "paused": true}));
        assert_eq!(night["requested"]["hours"], 23);
        assert_eq!(night["requested"]["minutes"], 30);
        assert_eq!(night["requested"]["seconds"], 0);
        assert_eq!(night["requested"]["paused"], true);
        assert_eq!(night["before"]["hours"], 21);
        assert_eq!(night["after"]["hours"], 23);
        assert_eq!(night["after"]["minutes"], 30);
        assert_eq!(night["after"]["seconds"], 0);
        let invalid = mcp.tool_args("player_teleport", json!({"position": [1e20, 0, 0], "heading_degrees": 90}));
        assert_eq!(invalid["error"]["code"], "invalid_target");
        let started = mcp.tool_args("player_teleport", json!({"position": [7, 8, 9], "heading_degrees": 360}));
        assert_eq!(started["state"], "streaming");
        assert_eq!(started["target"]["heading_degrees"], 0.0);
        scene.store(2, Ordering::Release);
        thread::sleep(Duration::from_millis(1000));
        assert_eq!(mcp.tool("game_status")["script_hook"], "stalled");
        let ticket = json!({"ticket": started["ticket"]});
        assert_eq!(mcp.tool_args("teleport_status", ticket.clone())["state"], "streaming");
        scene.store(3, Ordering::Release);
        let mut arrived = Value::Null;
        for _ in 0..20 {
            arrived = mcp.tool_args("teleport_status", ticket.clone());
            if arrived["state"] == "arrived" {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(arrived["state"], "arrived");
        assert_eq!(arrived["pose"]["position"], json!([7.0, 8.0, 9.0]));
        scene.store(4, Ordering::Release);
    });

    drop(bridge);
    assert_eq!(mcp.tool("game_status")["error"]["code"], "game_unavailable");
    let _next_bridge = Bridge::start(&instance, info("next-build")).unwrap();
    assert_eq!(mcp.tool("game_status")["build"], "next-build");
    mcp.finish();
}

#[test]
fn modern_discovery_and_tool_calls_are_stateless() {
    let instance = format!("test-modern-{}", std::process::id());
    let mut mcp = Mcp::new(&instance);
    let params = json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}});
    let discovery = mcp.request("server/discover", params.clone());
    assert_eq!(discovery["result"]["supportedVersions"], json!(["2026-07-28"]));
    assert_eq!(discovery["result"]["resultType"], "complete");
    assert_eq!(discovery["result"]["ttlMs"], 0);
    assert_eq!(discovery["result"]["cacheScope"], "private");
    assert_eq!(discovery["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "victory-mcp");
    let mismatched = mcp.request("tools/list", json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2099-01-01"}}));
    assert_eq!(mismatched["error"]["code"], -32022);

    let list = mcp.request("tools/list", params.clone());
    assert_eq!(list["result"]["resultType"], "complete");
    assert_eq!(list["result"]["ttlMs"], 0);
    assert_eq!(list["result"]["cacheScope"], "private");
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 7);
    assert_eq!(list["result"]["tools"][2]["annotations"]["readOnlyHint"], false);
    assert_eq!(list["result"]["tools"][4]["name"], "game_screenshot");
    assert_eq!(list["result"]["tools"][5]["name"], "game_clock");
    assert_eq!(list["result"]["tools"][6]["name"], "game_time_set");
    assert_eq!(list["result"]["tools"][6]["annotations"]["readOnlyHint"], false);
    let _bridge = Bridge::start_with_screenshot(&instance, info("modern-build"), || {
        Ok(GameScreenshot { path: "frame-31.png".into(), frame: 31, width: 1280, height: 720 })
    }).unwrap();
    let mut params = params;
    params["name"] = json!("game_status");
    params["arguments"] = json!({"unknown": true});
    let invalid = mcp.request("tools/call", params.clone());
    assert_eq!(invalid["error"]["code"], -32602);
    params["arguments"] = json!({});
    let status = mcp.request("tools/call", params.clone());
    assert_eq!(status["result"]["structuredContent"]["build"], "modern-build");
    assert_eq!(status["result"]["isError"], false);
    params["name"] = json!("game_screenshot");
    let screenshot = mcp.request("tools/call", params.clone());
    assert_eq!(screenshot["result"]["structuredContent"],
        json!({"path": "frame-31.png", "frame": 31, "width": 1280, "height": 720}));
    params["arguments"] = json!({"path": "caller-selected.png"});
    assert_eq!(mcp.request("tools/call", params)["error"]["code"], -32602);
    mcp.finish();
}
