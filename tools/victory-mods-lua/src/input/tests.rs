use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

#[test]
fn one_host_snapshot_serves_keys_and_pad_and_failures_are_neutral() {
    let _exclusive = TEST_BINDING.lock().unwrap();
    static CALLS: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn read(out: *mut VictoryInputV1) -> i32 {
        if CALLS.fetch_add(1, Ordering::Relaxed) != 0 {
            return 0;
        }
        // SAFETY: refresh supplies a live writable output.
        unsafe {
            (*out).keys[1] = 1 << (b'W' - 64);
            (*out).pad_buttons = pad::A | pad::LT;
            (*out).pad_sticks = 1;
        }
        1
    }
    // SAFETY: read lives for the process, and refresh is synchronous.
    unsafe { victory_lua_bind_input_v1(Some(read)) };
    refresh();
    assert_eq!(key(b'W'), Some(true));
    assert_eq!(key(b'A'), Some(false));
    assert_eq!(
        pad(),
        Some(pad::Reading {
            buttons: pad::A | pad::LT,
            sticks: true
        })
    );
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    refresh();
    assert_eq!(key(b'W'), Some(false));
    assert_eq!(pad(), Some(pad::Reading::default()));
    unsafe { victory_lua_bind_input_v1(None) };
    refresh();
    assert_eq!(key(b'W'), None);
    assert_eq!(pad(), None);
}
