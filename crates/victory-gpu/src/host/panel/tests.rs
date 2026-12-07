use super::*;

/// Every character the lines use has its own picture, and no two look
/// alike.
#[test]
fn characters_differ() {
    let used: Vec<u8> = (b'0'..=b'9').chain(b'A'..=b'Z').chain(*b"./- %:").collect();
    for (i, a) in used.iter().enumerate() {
        assert_ne!(glyph(*a), glyph(b'#'), "{} has a picture", *a as char);
        assert!(glyph(*a).iter().all(|row| row >> GLYPH.0 == 0));
        for b in &used[i + 1..] {
            assert_ne!(glyph(*a), glyph(*b), "{} {}", *a as char, *b as char);
        }
    }
}

/// The frame generation line fits the box and says what is shown.
#[test]
fn generated_frames_are_told() {
    use crate::streamline::FramegenReading::*;
    assert_eq!(generated(27.5, Off), "FRAME GEN OFF");
    assert_eq!(generated(27.5, Dlss(None)), "DLSS FG WAITING FOR PRESENT");
    assert_eq!(generated(27.5, Dlss(Some(0))), "DLSS FG 0X  EST 0.0 FPS");
    assert_eq!(generated(27.5, Dlss(Some(1))), "DLSS FG 1X  EST 27.5 FPS");
    assert_eq!(generated(27.5, Dlss(Some(2))), "DLSS FG 2X  EST 55.0 FPS");
    assert_eq!(generated(27.5, Fsr), "FSR 3 FG TARGET 2X");
    assert!(generated(999.9, Dlss(Some(6))).len() <= LEFT_COLUMN);
}

/// The upscaling line names DLSS's mode and preset, and fits the box.
#[test]
fn the_upscaler_is_told() {
    assert_eq!(upscaler(Some(("quality", Some('K')))), "DLSS QUALITY  PRESET K");
    assert_eq!(upscaler(Some(("ultra performance", None))), "DLSS ULTRA PERFORMANCE");
    assert_eq!(upscaler(None), "DLSS OFF  THE TITLE UPSCALES");
    assert!(upscaler(Some(("ultra performance", Some('M')))).len() <= LEFT_COLUMN);
}

#[test]
fn a_box_is_painted() {
    let lines = vec!["I".to_owned(), " i".to_owned()];
    for scale in [1, 2, 4] {
        let (width, height) = size(PANEL, scale);
        let pitch = (width * 4).next_multiple_of(256) as usize;
        let colours = colours(DXGI_FORMAT_R10G10B10A2_UNORM).unwrap();
        let picture = painted(&lines, PANEL, scale, colours, pitch);
        assert_eq!(picture.len(), pitch * height as usize);
        let at = |x: u32, y: u32| &picture[y as usize * pitch + x as usize * 4..][..4];
        // The rim is black, the first letter's top row lit in its middle.
        assert_eq!(at(0, 0), colours[0]);
        assert_eq!(at((RIM + 2) * scale, RIM * scale), colours[1]);
        assert_eq!(at((RIM + 2) * scale + scale - 1, RIM * scale + scale - 1), colours[1]);
        assert_eq!(at(RIM * scale, RIM * scale), colours[0]);
        // Small letters are shown as capitals, a line and a cell on.
        assert_eq!(at((RIM + CELL.0 + 2) * scale, (RIM + CELL.1) * scale), colours[1]);
        // Nothing past a line's end.
        assert_eq!(at((RIM + CELL.0 * 2 + 2) * scale, (RIM + CELL.1) * scale), colours[0]);
    }
}

#[test]
fn the_table_shows_the_meter_tail_and_both_memory_segments() {
    let frame = FrameStats {
        fps: 28.4, ms: 35.3, gpu_ms: 20.0, wait_ms: 2.0, draws: 12_361.0,
        dropped: 7_008.0, texture_ms: 0.8,
        tail_ms: super::super::frame_times_line(&mut (1..=100).rev().map(|i| i as f32).collect()),
    };
    let pc = Pc {
        cpu: Some((35.0, 100.0)),
        process: (3 << 30, 4 << 30),
        system: (40 << 30, 64 << 30, 128 << 30),
        video: Some([[12 << 30, 10 << 30], [32 << 30, 2 << 30]]),
    };
    let lines = text(frame, pc, (3840, 2160));
    for line in &lines {
        assert!(line.chars().count() <= COLUMNS, "{line}");
        assert_eq!(line.chars().skip(LEFT_COLUMN).take(2).collect::<String>(), "  ");
    }
    assert!(lines[0].starts_with("FPS 28.4  FRAME 35.3 MS"));
    assert!(lines[1].starts_with("P95 95 P99 99 MAX 100 MS"));
    assert_eq!(&lines[2][RIGHT_START..], "VRAM 10.00/12.00 GIB");
    assert_eq!(&lines[3][RIGHT_START..], "SHARED GPU 2.00/32.00 GIB");
    assert_eq!(&lines[4][RIGHT_START..], "GAME RAM 3.00 GIB");
    assert_eq!(&lines[5][RIGHT_START..], "GAME COMMIT 4.00 GIB");
    assert!(lines[8].contains("F3 HIDE"));
}

/// CPU use in percent: the game's of all processors, the PC's of its
/// busy time.
#[test]
fn cpu_use_is_told_in_percent() {
    // One second on 4 processors; the game used 2 s of CPU; the PC was
    // idle 1 s of 4.
    let (game, pc) = cpu_percent((0, 0, 0), (20_000_000, 10_000_000, 40_000_000), 1.0, 4.0);
    assert!((game - 50.0).abs() < 1e-6);
    assert!((pc - 75.0).abs() < 1e-6);
    assert_eq!(cpu_percent((5, 5, 5), (5, 5, 5), 1.0, 4.0), (0.0, 0.0));
}

#[test]
fn counters_that_went_back_to_nothing_count_from_there() {
    let (mut a, mut b) = (Counters::default(), Counters::default());
    (a.0[0], b.0[0]) = (10, 30);
    (a.0[1], b.0[1]) = (50, 20);
    let c = b.since(a, 10.0);
    assert_eq!((c[0], c[1]), (2.0, 2.0));
}

#[test]
fn the_advisor_names_what_limits_the_frame_rate() {
    let base = Sample {
        fps: 20.0,
        ms: 50.0,
        gpu_ms: 46.0,
        wait_ms: 1.0,
        budget: 10.0,
        vram: 6.0,
        rays: true,
        dlss: Some("quality"),
        ..Sample::default()
    };
    let lines = advice(&base);
    assert!(lines[1].starts_with("LIMIT: YOUR GPU"), "{lines:?}");
    assert!(lines[2].contains("TURN OFF RAY TRACING"), "{lines:?}");
    let cpu = advice(&Sample { gpu_ms: 20.0, ..base });
    assert!(cpu[1].starts_with("LIMIT: YOUR CPU") && cpu[1].contains("WAITS 30"), "{cpu:?}");
    let busy = advice(&Sample { making: 40, dropped: 12.0, vram: 10.0, ..base });
    assert!(busy[1].starts_with("LIMIT: 40 SHADERS") && busy[3].starts_with("ALSO: YOUR GPU") && busy[5].starts_with("ALSO: VIDEO MEMORY"), "{busy:?}");
    assert_eq!(busy.len(), ADVICE_LINES);
    let skipped = advice(&Sample { dropped: 47.0, ..base });
    assert!(skipped[3].starts_with("NOTE: 47 DRAWS SKIPPED"), "{skipped:?}");
    let capped = advice(&Sample { fps: 60.0, ms: 16.7, cap: 60.0, ..base });
    assert!(capped[1].contains("CAP"), "{capped:?}");
    let compiling = advice(&Sample { making: 247, gpu_ms: 39.0, ..base });
    assert!(compiling[1].starts_with("LIMIT: 247 SHADERS") && !compiling.iter().any(|l| l.contains("CPU")), "{compiling:?}");
    let first = FIRST_START.map(str::to_owned);
    for line in lines.iter().chain(&cpu).chain(&busy).chain(&skipped).chain(&capped).chain(&compiling).chain(&first) {
        assert!(line.len() <= ADVISOR.columns as usize, "{line}");
        assert!(line.bytes().all(|b| b == b' ' || glyph(b) != glyph(b'~')), "{line}");
    }
}
