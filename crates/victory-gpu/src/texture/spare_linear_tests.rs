use super::*;

/// The spare detile pool empties when the pressure sweep trims it:
/// a pooled buffer of its own making goes in, and nothing stays.
#[test]
fn the_spare_detile_pool_trims_whole() {
    let Some(host) = crate::host::host() else {
        return; // no host GPU
    };
    let Some((buffer, pooled)) = linear_buffer(host, 1 << 20) else {
        return;
    };
    assert!(pooled != 0, "a 1 MiB detile target is pooled");
    {
        let mut all = SPARE_LINEAR.lock().unwrap_or_else(|e| e.into_inner());
        all.1 += pooled;
        all.0.entry(pooled).or_default().push(SpareLinear(buffer));
    }
    trim_spare_linear();
    let all = SPARE_LINEAR.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(all.1, 0, "bytes stayed after the trim");
    assert!(all.0.values().all(Vec::is_empty), "buffers stayed after the trim");
}
