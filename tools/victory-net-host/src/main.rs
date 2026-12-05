//! Headless victory-net host with a synthetic partner.
//!
//! One PC cannot run two game copies at a useful frame rate. This host gives
//! the game client a real loopback session and a partner that walks a small
//! circle, so the native mod can be checked for avatar creation, motion,
//! marker state and cleanup without a second player.
//!
//! Usage: `victory-net-host [seconds] [x y z]`
//! Defaults: 120 seconds around the house save position.

use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};
use victory_net::{
    BuildId, HostConfig, MovementSnapshot, PlayerId, VehiclePose, start_host,
};

const DEFAULT_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const DEFAULT_CENTRE: [f32; 3] = [-2801.158, -6284.792, 4.290];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let seconds = args
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(120);
    let centre = if let (Some(x), Some(y), Some(z)) = (args.next(), args.next(), args.next()) {
        [
            x.parse::<f32>().unwrap_or(DEFAULT_CENTRE[0]),
            y.parse::<f32>().unwrap_or(DEFAULT_CENTRE[1]),
            z.parse::<f32>().unwrap_or(DEFAULT_CENTRE[2]),
        ]
    } else {
        DEFAULT_CENTRE
    };
    let build = BuildId::from_hex(DEFAULT_BUILD)?;
    let host = start_host(
        HostConfig::new(build)
            .local_player("host")
            .with_bind(SocketAddr::from(([0, 0, 0, 0], 47820))),
    )?;
    println!(
        "victory-net host on {:?} for {seconds} s, centre {centre:?}",
        host.local_addr()
    );
    let vehicle_origin = [-2800.096, -6285.766, 3.656];
    let vehicle_heading = 2.317;
    let vehicle = host.bind_vehicle(3098136493, vehicle_origin, vehicle_heading);
    println!("vehicle bind: {vehicle:?}");
    let start = Instant::now();
    let mut last_event = Instant::now();
    while start.elapsed() < Duration::from_secs(seconds) {
        let time = start.elapsed().as_secs_f32();
        let angle = time * 0.5;
        let position = [
            centre[0] + 2.5 * angle.cos(),
            centre[1] + 2.5 * angle.sin(),
            centre[2],
        ];
        let velocity = [-1.25 * angle.sin(), 1.25 * angle.cos(), 0.0];
        let heading = (-velocity[0]).atan2(velocity[1]).to_degrees().rem_euclid(360.0);
        host.publish(MovementSnapshot {
            player: PlayerId::NONE,
            seq: 0,
            time_ms: start.elapsed().as_millis() as u32,
            received_ms: 0,
            flags: 0,
            position,
            velocity,
            heading,
        })?;
        if vehicle.is_some() {
            host.publish_vehicle(VehiclePose {
                position: vehicle_origin,
                velocity: [0.0; 3],
                heading: vehicle_heading,
                time_ms: start.elapsed().as_millis() as u32,
            });
        }
        let mut events = Vec::new();
        host.drain_events(&mut events);
        for event in events {
            println!("{event:?}");
        }
        let stats = host.stats();
        if last_event.elapsed() > Duration::from_secs(5) {
            last_event = Instant::now();
            println!(
                "player={} connected={} rx={} tx={} snapshots={}",
                stats.player.get(),
                stats.connected,
                stats.packets_received,
                stats.packets_sent,
                stats.snapshots_sent
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    host.shutdown();
    println!("stopped");
    Ok(())
}
