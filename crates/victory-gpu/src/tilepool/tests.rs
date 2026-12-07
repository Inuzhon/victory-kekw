use super::*;

#[test]
#[ignore = "uses the selected hardware adapter and a D3D12 queue"]
fn reserved_windows_return_mapped_bytes_and_unmapped_zeros() {
    let host = host().expect("a D3D12 hardware adapter");
    let mut tested = 0;
    for kind in Kind::ALL.into_iter().filter(|&kind| usable(kind)) {
        let (pattern, zeros, map_us) = probe_kind(host, kind).expect("run a tiled buffer and read its bytes back");
        eprintln!("{} tiles: pattern={pattern} zeros={zeros} map_us={map_us}", kind.name());
        assert!(pattern && zeros, "{} tiled buffer readback", kind.name());
        tested += 1;
    }
    assert!(tested > 0, "selected adapter has no usable tiled windows");
    // SAFETY: this is a query on the live device used by the probe.
    assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
}
