use super::*;

#[test]
fn percentile_edges_are_bounded_and_slow_frames_keep_their_ids() {
    let mut dist = Distribution::default();
    assert_eq!(dist.percentile(95), None);
    for n in 1..=100 {
        dist.add(n * 1000);
    }
    for n in [50, 95, 99] {
        let got = dist.percentile(n).unwrap();
        assert!(got >= n * 1000 && got <= n * 1000 + n * 1000 / 128);
    }
    assert_eq!(dist.over_50, 51);
    assert_eq!(dist.over_100, 1);
    let mut worst = Vec::new();
    for n in 0..90 {
        top(&mut worst, (n, n % 15), |x| x.1);
    }
    assert_eq!(worst.len(), 12);
    assert_eq!(worst[0], (14, 14));
}
