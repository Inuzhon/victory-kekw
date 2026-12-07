use super::*;

fn sample(n: usize) -> Vec<u8> {
    let mut x = 0x1234_5678u32;
    (0..n)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            if i % 7 < 3 {
                (x >> 24) as u8
            } else {
                (i / 50) as u8
            }
        })
        .collect()
}

#[test]
fn our_inflater_reads_zopfli_and_stored() {
    let data = sample(40_000);
    let mut z = vec![0x78, 0xda];
    z.extend(zopfli(&data));
    z.extend(adler32(&data).to_be_bytes());
    let got = inflate(&z, usize::MAX).unwrap();
    assert_eq!((got.data == data, got.stream_len), (true, z.len()));
    assert!(inflate(&z, 39_999).is_none());
    assert_eq!(inflate_prefix(&z, 10).unwrap(), data[..10]);
}

#[test]
fn exact_streams_hit_the_length() {
    let mut data = sample(30_000);
    data.extend(std::iter::repeat_n(0, 2000));
    let base = split_stream(&data, data.len(), zopfli).unwrap().len();
    for target in [base + 1, base + 7, base + 300, base + 10_000] {
        let s = exact(&data, target, zopfli).unwrap();
        assert_eq!(s.len(), target);
        assert_eq!(inflate(&s, usize::MAX).unwrap().data, data);
    }
    assert!(exact(&data, base - 200, zopfli).is_none());
}
