use super::{PADS, PadState};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

type Pads = [Option<PadState>; PADS];

struct Record {
    file: std::fs::File,
    last: Option<Pads>,
}

struct Replay {
    /// `None`: a `wait` line.
    steps: Vec<Option<(u64, usize, Option<PadState>)>>,
    at: usize,
    now: Pads,
    /// The milliseconds the times of the steps count from.
    from: u64,
    go: std::path::PathBuf,
    asked: u64,
}

fn start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

fn line(text: &str) -> Option<(u64, usize, Option<PadState>)> {
    let mut words = text.split_whitespace();
    let ms = u64::from_str_radix(words.next()?, 16).ok()?;
    let slot = usize::from_str_radix(words.next()?, 16).ok().filter(|&s| s < PADS)?;
    let rest: Vec<u32> = words.map_while(|w| u32::from_str_radix(w, 16).ok()).collect();
    let pad = (rest.len() == 7).then(|| PadState {
        buttons: rest[0],
        left_trigger: f32::from_bits(rest[1]),
        right_trigger: f32::from_bits(rest[2]),
        left_x: f32::from_bits(rest[3]),
        left_y: f32::from_bits(rest[4]),
        right_x: f32::from_bits(rest[5]),
        right_y: f32::from_bits(rest[6]),
    });
    Some((ms, slot, pad))
}

pub(super) fn apply(pads: &mut Pads) {
    static REPLAY: OnceLock<Option<Mutex<Replay>>> = OnceLock::new();
    static RECORD: OnceLock<Option<Mutex<Record>>> = OnceLock::new();
    let ms = start().elapsed().as_millis() as u64;
    let replay = REPLAY.get_or_init(|| {
        let path = std::env::var_os("VICTORY_INPUT_REPLAY").filter(|v| !v.is_empty())?;
        let text = std::fs::read_to_string(&path).ok()?;
        let steps: Vec<_> = text
            .lines()
            .filter_map(|l| if l.trim() == "wait" { Some(None) } else { line(l).map(Some) })
            .collect();
        println!("input          replayed from a file: {} steps", steps.len());
        let mut go = path.clone();
        go.push(".go");
        Some(Mutex::new(Replay { steps, at: 0, now: [None; PADS], from: 0, go: go.into(), asked: 0 }))
    });
    if let Some(replay) = replay {
        let mut r = replay.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(&step) = r.steps.get(r.at) {
            match step {
                None => {
                    // Asked four times a second at most.
                    if ms < r.asked + 250 {
                        break;
                    }
                    r.asked = ms;
                    if !r.go.exists() {
                        break;
                    }
                    r.from = ms;
                }
                Some((at, slot, pad)) => {
                    if at > ms - r.from {
                        break;
                    }
                    r.now[slot] = pad;
                }
            }
            r.at += 1;
        }
        *pads = r.now;
        return;
    }
    let record = RECORD.get_or_init(|| {
        let path = std::env::var_os("VICTORY_INPUT_RECORD").filter(|v| !v.is_empty())?;
        let file = std::fs::File::create(path).ok()?;
        println!("input          recorded to a file");
        Some(Mutex::new(Record { file, last: None }))
    });
    if let Some(record) = record {
        let mut r = record.lock().unwrap_or_else(|e| e.into_inner());
        for slot in 0..PADS {
            if r.last.is_some_and(|last| last[slot] == pads[slot]) {
                continue;
            }
            let _ = match pads[slot] {
                None => writeln!(r.file, "{ms:x} {slot:x} -"),
                Some(p) => writeln!(
                    r.file,
                    "{ms:x} {slot:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                    p.buttons,
                    p.left_trigger.to_bits(),
                    p.right_trigger.to_bits(),
                    p.left_x.to_bits(),
                    p.left_y.to_bits(),
                    p.right_x.to_bits(),
                    p.right_y.to_bits(),
                ),
            };
        }
        r.last = Some(*pads);
    }
}
