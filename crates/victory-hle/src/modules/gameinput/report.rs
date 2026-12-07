use super::*;

pub(crate) extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    #[cfg(windows)]
    if device.index <= FALLBACK && playstation::triggers_enabled() {
        let hub = device.hub();
        if (device.index < PADS || hub.one_pad)
            && lock(&hub.source).has_trigger_motors((!hub.one_pad).then_some(device.index))
        {
            return &device.trigger_info;
        }
    }
    &device.info
}

pub(crate) extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}

/// `GetBatteryState`: XInput does not say, so the status is
/// `GameInputBatteryUnknown` with no figures.
pub(crate) extern "system" fn battery_state(_: *const Device, out: *mut BatteryState) {
    const UNKNOWN: i32 = -1;
    if !out.is_null() {
        // SAFETY: the title passes room for the structure.
        unsafe {
            out.write(BatteryState {
                charge_rate: 0.0,
                max_charge_rate: 0.0,
                remaining_capacity: 0.0,
                full_charge_capacity: 0.0,
                status: UNKNOWN,
            });
        }
    }
}

/// `IsForceFeedbackMotorPoweredOn`: no force-feedback motors are reported.
pub(crate) extern "system" fn motor_powered_on(_: *const Device, _motor: u32) -> bool {
    false
}

/// `AcquireExclusiveRawDeviceAccess`: raw device access is not offered.
pub(crate) extern "system" fn exclusive_raw_access(_: *const Device, _timeout_us: u64) -> bool {
    false
}

pub(crate) extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    let one_pad = device.hub().one_pad;
    if device.index >= PADS && !(one_pad && device.index == FALLBACK) {
        return;
    }
    let levels = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    let speeds = levels.map(|level| (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16);
    let mut source = lock(&device.hub().source);
    if one_pad {
        // The one pad is every host pad.
        for slot in 0..PADS {
            if source.pad(slot).is_some() {
                source.rumble(slot, speeds);
            }
        }
    } else {
        source.rumble(device.index, speeds);
    }
}

pub(crate) extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

/// Past the methods we know, so that a method a newer title adds logs
/// instead of jumping into whatever follows the table. The input object's.
pub(crate) extern "system" fn beyond_input<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input object method not implemented"
    );
    E_NOTIMPL
}

/// The same for a device's.
pub(crate) extern "system" fn beyond_device<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

/// The same for a reading's. Its methods return a bool, a count, a value or
/// nothing, never a result code, so this answers 0 like the unwritten ones.
pub(crate) extern "system" fn beyond_reading<const SLOT: usize>(_: *const c_void) -> usize {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input reading method not implemented"
    );
    0
}

pub(crate) fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}

pub(crate) extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}

pub(crate) extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}

pub(crate) extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}

pub(crate) extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}

pub(crate) extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}

pub(crate) extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}

pub(crate) extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        _ => 0,
    }
}

pub(crate) extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}

pub(crate) extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    let r = reading(this);
    match &r.value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            PAD_DELIVERED_TS.fetch_max(r.timestamp, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}

pub(crate) extern "system" fn mouse_state(this: *const Reading, out: *mut MouseState) -> bool {
    if let Value::Mouse(state) = &reading(this).value && !out.is_null() {
        // SAFETY: the caller supplies room for one v0 mouse state.
        unsafe { out.write(*state) };
        return true;
    }
    false
}

/// `GetRawReport`: no raw reports; the out pointer is cleared so a title
/// never reads a stale one.
pub(crate) extern "system" fn raw_report(_: *const c_void, out: *mut *mut c_void) -> bool {
    if !out.is_null() {
        // SAFETY: the title passes room for a pointer or null.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    false
}

/// Kinds our devices do not have: no count, no state.
pub(crate) extern "system" fn nothing(_: *const c_void) -> usize {
    0
}


impl Device {
pub(super) fn new(index: usize) -> Device {
    let mut id = [0; 32];
    id[..7].copy_from_slice(b"victory");
    id[31] = index as u8 + 1;
    let info = DeviceInfo {
        size: size_of::<DeviceInfo>() as u32,
        id,
        root_id: id,
        supported_input: kind(index),
        // Low and high frequency.
        rumble_motors: if index <= FALLBACK { 0x3 } else { 0 },
        ..Default::default()
    };
    Device {
        vtable: &DEVICE,
        hub: std::ptr::null(),
        index,
        info,
        #[cfg(windows)]
        trigger_info: DeviceInfo { rumble_motors: 0xf, ..info },
    }
}

pub(super) fn hub(&self) -> &'static Hub {
    // SAFETY: set by `Hub::new`; hubs are never freed.
    unsafe { &*self.hub }
}
}


impl Reading {
pub(super) fn kind(&self) -> u32 {
    match self.value {
        Value::Mouse(_) => MOUSE_KIND,
        Value::Pad(_) => GAMEPAD_KIND,
        Value::Keys(_) => KEYBOARD_KIND,
    }
}
}


impl Ref {
pub(super) fn new(reading: Reading) -> Ref {
    Ref(NonNull::from(Box::leak(Box::new(reading))))
}

/// Another reference, for the title.
pub(super) fn share(&self) -> *const Reading {
    reading_add_ref(self.0.as_ptr());
    self.0.as_ptr()
}
}
