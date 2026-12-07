use super::*;

fn tag(code: u16, body: &[u8]) -> Vec<u8> {
    let mut t = (code << 6 | 63).to_le_bytes().to_vec();
    t.extend_from_slice(&(body.len() as u32).to_le_bytes());
    t.extend_from_slice(body);
    t
}

fn edges(points: &[Point], curved: bool) -> Vec<Edge> {
    (0..points.len())
        .map(|i| {
            let (a, b) = (points[i], points[(i + 1) % points.len()]);
            let ctrl =
                (curved && i % 2 == 0).then_some(((a.0 + b.0) / 2 + 40, (a.1 + b.1) / 2 - 40));
            Edge {
                from: a,
                ctrl,
                to: b,
                fill0: 1,
                fill1: 0,
                line: 0,
                moved: i == 0,
            }
        })
        .collect()
}

/// A small movie of our own: two shapes, a sprite placing them, names.
pub(crate) fn movie() -> Vec<u8> {
    let mut m = b"GFX\x08\0\0\0\0".to_vec();
    let mut w = BitWriter::default();
    w.ub(16, 5);
    for v in [0, 12800, 0, 9600] {
        w.sb(v, 16);
    }
    w.align();
    m.extend_from_slice(&w.out);
    m.extend_from_slice(&[0, 30, 1, 0]);
    m.extend(define_shape3(
        1,
        [255, 255, 255, 255],
        &edges(&[(0, 0), (1280, 0), (1280, 1280), (0, 1280)], true),
    ));
    m.extend(define_shape3(
        2,
        [0, 0, 0, 255],
        &edges(&[(300, 300), (900, 310), (600, 1000)], false),
    ));
    let mut sprite = vec![3, 0, 1, 0];
    for (depth, ch) in [(1u16, 1u16), (2, 2)] {
        let mut p = vec![2];
        p.extend_from_slice(&depth.to_le_bytes());
        p.extend_from_slice(&ch.to_le_bytes());
        sprite.extend(tag(PLACE_OBJECT2, &p));
    }
    sprite.extend(tag(SHOW_FRAME, &[]));
    sprite.extend(tag(END, &[]));
    m.extend(tag(DEFINE_SPRITE, &sprite));
    m.extend(tag(SYMBOL_CLASS, b"\x01\x00\x03\x00pkg.thing_7\0"));
    m.extend(tag(SHOW_FRAME, &[]));
    m.extend(tag(END, &[]));
    let len = m.len() as u32;
    m[4..8].copy_from_slice(&len.to_le_bytes());
    m
}

#[test]
fn shapes_written_read_back() {
    let e = edges(&[(-500, 20), (700, -40), (1900, 2000), (3, 77)], true);
    let t = define_shape3(9, [1, 2, 3, 4], &e);
    let tags = tags(&t, 0, t.len()).unwrap();
    let s = parse_shape(tags[0].code, &t[tags[0].body.clone()]).unwrap();
    assert_eq!(s.id, 9);
    assert_eq!(s.fills, vec![Fill::Solid([1, 2, 3, 4])]);
    assert_eq!(s.edges, e);
}

#[test]
fn movie_parts_found_and_shapes_replaced() {
    let m = movie();
    assert!(is_movie(&m));
    let tags = movie_tags(&m).unwrap();
    let sprite = tags.iter().find(|t| t.code == DEFINE_SPRITE).unwrap();
    let (id, places) = sprite_places(&m, sprite.body.clone()).unwrap();
    assert_eq!((id, places.len(), places[1].character), (3, 2, Some(2)));
    let names = tags.iter().find(|t| t.code == SYMBOL_CLASS).unwrap();
    assert_eq!(
        symbol_names(&m[names.body.clone()]).unwrap(),
        vec![(3, "pkg.thing_7".to_string())]
    );
    let new = define_shape3(
        2,
        [0, 0, 0, 255],
        &edges(&[(400, 400), (800, 400), (800, 800)], false),
    );
    let out = replace_shapes(&m, &HashMap::from([(2, new.clone())])).unwrap();
    let out = with_length(out, m.len() + 64).unwrap();
    assert_eq!(declared_len(&out), Some(m.len() + 64));
    let after = movie_tags(&out).unwrap();
    assert_eq!(after.len(), tags.len());
    for (a, b) in tags.iter().zip(&after) {
        let same = m[a.start..a.body.end] == out[b.start..b.body.end];
        let replaced = out[b.start..b.body.end] == new[..];
        assert!(same || replaced);
    }
}
