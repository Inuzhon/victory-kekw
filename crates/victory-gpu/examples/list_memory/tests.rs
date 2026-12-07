use super::*;

#[test]
fn smoke_bounds_each_live_batch() {
    let run = workload(&["--smoke".into()]).unwrap();
    assert_eq!((run.lists, run.copies), (4, 64));
    for (count, size) in run.uploads {
        assert!(count > 0 && count as u64 * size <= 16 << 20);
    }
}

#[test]
fn full_profile_keeps_positional_controls() {
    let default = workload(&[]).unwrap();
    let run = workload(&["1".into(), "2".into()]).unwrap();
    assert_eq!((run.lists, run.copies, run.uploads), (1, 2, default.uploads));
    assert_eq!((default.lists, default.copies), (500, 20_000));
    assert!(workload(&["--smok".into()]).is_none());
    assert!(workload(&["--smoke".into(), "1".into()]).is_none());
}
