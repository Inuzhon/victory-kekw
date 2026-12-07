use super::*;

pub(crate) fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
pub(crate) fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
pub(crate) fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

pub(crate) extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}

/// The input object and devices live as long as the process.
pub(crate) extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

pub(crate) extern "system" fn timestamp(_: This) -> u64 {
    now()
}

pub(crate) extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "current reading"
    );
    hand(out, found)
}

/// The reading after (`forward`) or before `reference` on its device.
pub(crate) fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    hand(out, found)
}

pub(crate) extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}

pub(crate) extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}

/// The device's reading at `time`, among those still kept.
pub(crate) extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    hand(out, history.iter().rev().find(|r| r.timestamp <= time))
}

pub(crate) fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

/// Reading callbacks are not implemented here, and the title polls instead of
/// registering one. The platform refuses the registration too (measured on
/// the host's GameInput.dll: E_NOTIMPL with the token cleared), so a title
/// that checks the HRESULT falls back to polling instead of waiting for
/// callbacks this runtime would never call.
pub(crate) extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(0) };
    }
    E_NOTIMPL
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
pub(crate) extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::info!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input device callback"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}

/// The system button callback (guide, share and the like): a registration and
/// its token; no callback ever runs. Its button filter comes between the
/// device and the context (six arguments), so it cannot share the
/// keyboard-layout handler below.
pub(crate) extern "system" fn register_button(
    _: This,
    _device: *const c_void,
    _button: u32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

/// Keyboard layout callbacks: a registration and its token; the layout never
/// changes here.
pub(crate) extern "system" fn register_layout(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

pub(crate) fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}

pub(crate) extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}

/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
pub(crate) extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
pub(crate) extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input dispatcher not implemented");
    fail(out, E_NOTIMPL)
}

pub(crate) extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("aggregate input device not implemented");
    fail(out, E_NOTIMPL)
}

pub(crate) extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id
        && (d.index != MOUSE || hub(this).state().slots[MOUSE].connected)) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}

/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
pub(crate) extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}

pub(crate) extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}

pub(crate) extern "system" fn set_focus_policy(_: This, _policy: u32) {}


impl Hub {
pub(super) fn new(source: Box<dyn Source>, one_pad: bool) -> &'static Hub {
    let hub = Box::into_raw(Box::new(Hub {
        object: Object {
            vtable: &INPUT,
            hub: std::ptr::null(),
        },
        devices: std::array::from_fn(Device::new),
        source: Mutex::new(source),
        one_pad,
        state: Mutex::new(State {
            slots: Default::default(),
            callbacks: Vec::new(),
            pending: Vec::new(),
            running: Vec::new(),
            look: MouseLook::default(),
            shown_input: [false; PADS],
        }),
        returned: Condvar::new(),
    }));
    // SAFETY: just allocated and never freed; nothing else sees it yet.
    unsafe {
        (*hub).object.hub = hub;
        for device in &mut (*hub).devices {
            device.hub = hub;
        }
        &*hub
    }
}

/// A hub over the host's input, polled from now on.
pub(super) fn start(source: Box<dyn Source>) -> &'static Hub {
    let hub = Hub::new(source, one_pad());
    hub.poll();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(POLL);
            hub.poll();
        }
    });
    hub
}

pub(super) fn state(&self) -> MutexGuard<'_, State> {
    lock(&self.state)
}

/// Reads the host once; device callbacks run on the calling thread.
pub(super) fn poll(&self) {
    let (pads, keys, mouse, overlay) = {
        let mut source = lock(&self.source);
        let mut pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
        padtape::apply(&mut pads);
        let keys = source.keys();
        let mouse = source.mouse();
        let overlay = source.overlay(&pads, &keys);
        (pads, keys, mouse, overlay)
    };
    let routing = InputRouting {
        one_pad: self.one_pad,
        pads_only: pads_only(),
        menu_open: victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed),
        #[cfg(windows)]
        captured_buttons: host::captured_game_buttons(),
        #[cfg(not(windows))]
        captured_buttons: 0,
    };
    let events = self
        .state()
        .poll(&self.devices, routing, pads, keys, mouse, overlay);
    self.deliver(events);
}

/// Runs callbacks, never under our lock: they call back into us. One
/// unregistered since the event was taken does not run, and
/// `UnregisterCallback` waits for one that runs.
pub(super) fn deliver(&self, events: Vec<Event>) {
    let me = std::thread::current().id();
    for e in events {
        let r = e.registration;
        {
            let mut state = self.state();
            if !state.callbacks.iter().any(|c| c.token == r.token) {
                continue;
            }
            state.running.push((r.token, me));
        }
        (r.callback)(
            r.token,
            r.context as *mut c_void,
            &self.devices[e.device],
            e.timestamp,
            e.current,
            e.previous,
        );
        let mut state = self.state();
        if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
            state.running.swap_remove(i);
        }
        self.returned.notify_all();
    }
}

pub(super) fn index(&self, device: *const Device) -> Option<usize> {
    self.devices.iter().position(|d| std::ptr::eq(d, device))
}
}


impl State {
pub(super) fn poll(
    &mut self,
    devices: &[Device; DEVICES],
    routing: InputRouting,
    pads: [Option<PadState>; PADS],
    keys: Vec<KeyState>,
    mouse: Option<MouseState>,
    overlay: PadOverlay,
) -> Vec<Event> {
    let now = now();
    let mut events = std::mem::take(&mut self.pending);
    // Captured mouse motion can drive the stand-in gamepad while GameInput exposes only
    // controller devices. A missing capture or an open menu resets the look.
    let look = self.look.pad(mouse.filter(|_| !routing.menu_open), &LOOK);
    let visible_mouse = mouse.filter(|_| !routing.pads_only);
    self.update(devices, MOUSE, visible_mouse.map(Value::Mouse), now, &mut events);
    // One source only: the keys' stand-in pad and that source merged.
    let base_fallback = fallback_for_seat(&keys, overlay.seat, overlay.vehicle_wheel);
    if routing.one_pad {
        let pad = pads
            .into_iter()
            .flatten()
            .fold(merged(merged(base_fallback, look), overlay.pad), merged);
        let pad = apply_trigger_overrides(pad, overlay.lt_override, overlay.rt_override);
        self.update(devices, FALLBACK, Some(routing.gamepad(pad)), now, &mut events);
        self.update(devices, KEYBOARD, (!routing.pads_only).then_some(Value::Keys(keys)), now, &mut events);
        return events;
    }
    // Counted over the pads actually shown below: an all-zero pad is no
    // device, and must not keep the keyboard's stand-in pad away.
    let mut any_pad = false;
    let mut first_merged = false;
    for (slot, pad) in pads.into_iter().enumerate() {
        // A pad that has never shown input is not a device: it neither
        // takes the keyboard's stand-in pad away nor shows up as a
        // connected device the title could wait on.
        let pad = match pad {
            Some(pad) => {
                if pad != PadState::default() {
                    self.shown_input[slot] = true;
                }
                self.shown_input[slot].then_some(pad)
            }
            None => {
                self.shown_input[slot] = false;
                None
            }
        };
        any_pad |= pad.is_some();
        let pad = pad.map(|p| {
            if !first_merged {
                first_merged = true;
                apply_trigger_overrides(
                    merged(p, overlay.pad),
                    overlay.lt_override,
                    overlay.rt_override,
                )
            } else {
                p
            }
        });
        self.update(devices, slot, pad.map(|pad| routing.gamepad(pad)), now, &mut events);
    }
    let fallback = (!any_pad).then(|| {
        routing.gamepad(apply_trigger_overrides(
            merged(merged(base_fallback, look), overlay.pad),
            overlay.lt_override,
            overlay.rt_override,
        ))
    });
    self.update(devices, FALLBACK, fallback, now, &mut events);
    self.update(devices, KEYBOARD, (!routing.pads_only).then_some(Value::Keys(keys)), now, &mut events);
    events
}

/// Records a device's state: a reading when it changed, callbacks when
/// the device came or went.
pub(super) fn update(
    &mut self,
    devices: &[Device; DEVICES],
    index: usize,
    value: Option<Value>,
    now: u64,
    events: &mut Vec<Event>,
) {
    let slot = &mut self.slots[index];
    let was = slot.connected;
    slot.connected = value.is_some();
    if let Some(value) = value
        && (!was || slot.history.back().is_none_or(|r| r.value != value))
    {
        slot.sequence += 1;
        if slot.history.len() == HISTORY {
            slot.history.pop_front();
        }
        slot.history.push_back(Ref::new(Reading {
            vtable: &READING,
            refs: AtomicU32::new(1),
            device: &devices[index],
            sequence: slot.sequence,
            timestamp: now,
            value,
        }));
    }
    if was != slot.connected {
        tracing::info!(device = index, connected = !was, "input device");
        let (current, previous) = if was {
            (0, STATUS_CONNECTED)
        } else {
            (STATUS_CONNECTED, 0)
        };
        events.extend(
            self.callbacks
                .iter()
                .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                .map(|r| r.event(index, now, current, previous)),
        );
    }
}
}
