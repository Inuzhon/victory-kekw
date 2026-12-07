use super::*;

#[test]
#[ignore = "requires a local installation pointed to by VICTORY_GAME_DIR"]
fn rebuilds_the_installed_prompt_movie() {
    let game = std::env::var_os("VICTORY_GAME_DIR").expect("set VICTORY_GAME_DIR");
    let started = std::time::Instant::now();
    let patch = archive_patch(&Path::new(&game).join("data.rpf")).unwrap().unwrap();
    assert_eq!(patch.original.len(), patch.replacement.len());
    let limit = 4 << 20;
    let before = zlib_exact::inflate(&patch.original, limit).unwrap();
    let after = zlib_exact::inflate(&patch.replacement, limit).unwrap();
    assert_ne!(before.data, after.data);
    assert_eq!(before.data.len(), after.data.len());
    assert_eq!(symbols(&before.data), symbols(&after.data));
    let names = symbols(&after.data).unwrap();
    let shapes: HashMap<_, _> = swf::movie_tags(&after.data).unwrap().into_iter()
        .filter(|tag| swf::is_shape(tag.code))
        .map(|tag| {
            let shape = swf::parse_shape(tag.code, &after.data[tag.body]).unwrap();
            (shape.id, shape)
        }).collect();
    for tag in swf::movie_tags(&after.data).unwrap() {
        if tag.code == swf::DEFINE_SPRITE
            && let Some((id, places)) = swf::sprite_places(&after.data, tag.body)
            && let Some(n @ (16 | 25 | 38)) = names.get(&id)
        {
            let visible = places.iter().filter(|place| {
                !shapes[&place.character.unwrap()].edges.is_empty()
            }).count();
            assert_eq!(visible, if *n == 38 { 1 } else { 2 }, "icon {n}");
        }
    }
    println!("prompt stream at {:#x}, {} bytes, rebuilt in {:.2}s",
        patch.offset, patch.original.len(), started.elapsed().as_secs_f64());
}

fn tag(code: u16, body: &[u8]) -> Vec<u8> {
    let mut t = (code << 6 | 63).to_le_bytes().to_vec();
    t.extend_from_slice(&(body.len() as u32).to_le_bytes());
    t.extend_from_slice(body);
    t
}

fn square(x0: f64, y0: f64, x1: f64, y1: f64, notches: usize) -> Vec<Contour> {
    // A rectangle with many small steps on top, so that labels cost bytes like lettering does.
    let mut pts = vec![(x0, y0)];
    for i in 1..=notches {
        let x = x0 + (x1 - x0) * i as f64 / (notches + 1) as f64;
        pts.extend([(x, y0), (x, y0 + 0.3), (x + 0.2, y0 + 0.3), (x + 0.2, y0)]);
    }
    pts.extend([(x1, y0), (x1, y1), (x0, y1)]);
    vec![
        (0..pts.len())
            .map(|i| (pts[i], None, pts[(i + 1) % pts.len()]))
            .collect(),
    ]
}

/// A movie of our own shaped like the title's: per button a sprite with a disc and one or two labels.
fn movie() -> Vec<u8> {
    // Header: signature, version, length (set below), an empty frame rectangle, frame rate, frame count.
    let mut m = vec![b'G', b'F', b'X', 8, 0, 0, 0, 0, 0, 0, 30, 1, 0];
    let (mut next, mut names) = (1u16, Vec::new());
    for n in [4u32, 16, 25, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39] {
        let mut parts = vec![square(1.5, 1.5, 62.5, 62.5, 4)];
        parts.push(square(16.0, 19.0, 33.0, 45.0, 30));
        if matches!(n, 16 | 25 | 35 | 37 | 38) {
            parts.push(square(32.0, 17.0, 53.0, 45.0, 30));
        }
        let mut sprite = Vec::new();
        for (depth, cs) in parts.iter().enumerate() {
            m.extend(swf::define_shape3(next, [0, 0, 0, 255], &edges(cs)));
            let mut p = vec![2];
            p.extend_from_slice(&(depth as u16 + 1).to_le_bytes());
            p.extend_from_slice(&next.to_le_bytes());
            sprite.extend(tag(swf::PLACE_OBJECT2, &p));
            next += 1;
        }
        sprite.extend(tag(swf::SHOW_FRAME, &[]));
        sprite.extend(tag(swf::END, &[]));
        let mut body = next.to_le_bytes().to_vec();
        body.extend_from_slice(&[1, 0]);
        body.extend(sprite);
        m.extend(tag(swf::DEFINE_SPRITE, &body));
        names.push((next, format!("our_pkg{SYMBOL_SUFFIX}{n}")));
        next += 1;
    }
    let mut sc = (names.len() as u16).to_le_bytes().to_vec();
    for (id, name) in &names {
        sc.extend_from_slice(&id.to_le_bytes());
        sc.extend_from_slice(name.as_bytes());
        sc.push(0);
    }
    m.extend(tag(swf::SYMBOL_CLASS, &sc));
    m.extend(tag(swf::SHOW_FRAME, &[]));
    m.extend(tag(swf::END, &[]));
    let len = m.len() as u32;
    m[4..8].copy_from_slice(&len.to_le_bytes());
    m
}

#[test]
fn kenney_paths_read() {
    for d in [
        kenney::CROSS,
        kenney::CIRCLE,
        kenney::SQUARE,
        kenney::TRIANGLE,
        kenney::L1,
        kenney::L2,
        kenney::R1,
        kenney::R2,
        kenney::TOUCHPAD,
    ] {
        let cs = contours(d);
        assert!(!cs.is_empty());
        assert!(
            cs.iter()
                .all(|c| c.first().unwrap().0 == c.last().unwrap().2),
            "closed"
        );
        let b = bbox(&cs);
        assert!(b[0] >= 0.0 && b[1] <= 64.0 && b[2] >= 0.0 && b[3] <= 64.0);
    }
    assert_eq!(columns(symbol(contours(kenney::L2))).len(), 2);
    assert_eq!(columns(symbol(contours(kenney::R2))).len(), 2);
}

#[test]
fn labels_change_and_the_rest_stays() {
    let m = movie();
    assert!(is_prompt_movie(&m));
    let out = rebuild(&m).unwrap();
    assert_eq!(out.len(), m.len());
    let (a, b) = (swf::movie_tags(&m).unwrap(), swf::movie_tags(&out).unwrap());
    assert_eq!(a.len(), b.len());
    let changed = a
        .iter()
        .zip(&b)
        .filter(|(x, y)| m[x.start..x.body.end] != out[y.start..y.body.end])
        .count();
    // Seven one-label buttons, two two-label triggers, and all three
    // layers of the stick clicks and Options.
    assert_eq!(changed, 20);
    assert_eq!(symbols(&out), symbols(&m));
    let target = zlib_exact::exact(&m, usize::MAX, zlib_exact::zopfli)
        .map_or(0, |s| s.len())
        .max(
            (1..)
                .map(|extra| m.len() / 2 + extra * 100)
                .find(|&t| zlib_exact::exact(&m, t, zlib_exact::zopfli).is_some())
                .unwrap(),
        );
    let stream = pack(&out, target).unwrap();
    assert_eq!(stream.len(), target);
    assert_eq!(zlib_exact::inflate(&stream, out.len()).unwrap().data, out);
}
