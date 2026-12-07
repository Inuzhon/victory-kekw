use super::*;

impl Engine {
pub(crate) fn flush_logs(&mut self, loaded: &mut LoadedMod, host: &dyn HostPort) {
    for line in loaded.shared.logs.borrow_mut().drain(..) {
        loaded.logs += 1;
        host.log(LogLevel::Info, &format!("{}: {line}", loaded.shared.id));
        self.receipt.event(
            "log",
            json!({ "mod": loaded.shared.id, "tick": self.sequence, "text": line }),
        );
    }
}

/// At most one menu event per tick, from key or pad presses. The
/// toggle comes first, so a button that completes the pad combination
/// is not also navigation; an input already held when a menu opens is
/// not a press.
pub(crate) fn menu_input(&mut self, menu_open: bool, pad: pad::Frame) -> Option<MenuInput> {
    let inputs = [
        (
            self.config.menu_key,
            self.config.menu_pad,
            MenuInput::Toggle,
            true,
        ),
        (VK_BACK, pad::B, MenuInput::Back, menu_open),
        (VK_RETURN, pad::A, MenuInput::Select, menu_open),
        (VK_UP, pad::UP, MenuInput::Up, menu_open),
        (VK_DOWN, pad::DOWN, MenuInput::Down, menu_open),
    ];
    let mut input = None;
    for (slot, (key, buttons, event, read)) in inputs.into_iter().enumerate() {
        let down = (self.config.keys)(key) || pad.down(buttons);
        if read && down && !self.menu_keys[slot] && input.is_none() {
            input = Some(event);
        }
        self.menu_keys[slot] = down;
    }
    input
}

/// One game frame.
pub(crate) fn tick(&mut self, game: &mut NativeContext<'_>, host: &dyn HostPort, tick: Tick) {
    self.sequence = tick.sequence;
    if !self.started {
        self.start(game, host);
    } else if self.last_scan.elapsed() >= self.config.rescan {
        self.rescan(host);
    } else {
        self.poll_scan(host);
    }

    let reading = (self.config.pad)();
    let pad = self.pad.update(reading, &*self.config.keys);
    let menu_open = self.mods().any(|loaded| loaded.had_menu);
    let input = self.menu_input(menu_open, pad);
    let display = host.display_size();
    let mut items = Vec::new();
    let mut capture = BTreeSet::new();
    let mut capture_pad = 0_u16;
    if menu_open {
        capture.extend([VK_BACK, VK_RETURN, VK_UP, VK_DOWN]);
        capture_pad = pad::MENU as u16;
    }

    self.dispatch(game, host, tick, display, pad, input);
    // Drawing order follows the profile, independently of the scheduler's turn.
    // A deferred mod keeps its last complete drawing and input capture.
    for loaded in self.mods() {
        items.extend(loaded.output.items.iter().cloned());
        capture.extend(&loaded.output.keys);
        capture_pad |= loaded.output.pad;
    }

    self.draw(items, display.unwrap_or(DEFAULT_DISPLAY), host);
    if let Some(error) = self.fonts.borrow_mut().unreported_error() {
        host.log(
            LogLevel::Error,
            &format!("fonts not loaded ({error}); labels use the 8x8 bitmap font"),
        );
        self.receipt.event("fonts", json!({ "error": error }));
    }
    let capture = (capture, capture_pad);
    if capture != self.captured && self.host.input_capture {
        host.capture_input(&capture.0.iter().copied().collect::<Vec<_>>(), capture.1);
        self.captured = capture;
    }
    if self.last_stats.elapsed() >= self.config.stats {
        self.write_stats("stats");
    }
}

pub(crate) fn dispatch(
    &mut self,
    game: &mut NativeContext<'_>,
    host: &dyn HostPort,
    tick: Tick,
    display: Option<(u32, u32)>,
    pad: pad::Frame,
    input: Option<MenuInput>,
) {
    let mut sources = std::mem::take(&mut self.sources);
    let mut active: Vec<_> = sources
        .iter_mut()
        .flat_map(|source| &mut source.mods)
        .filter(|loaded| matches!(loaded.state, State::Running(_)))
        .collect();
    let count = active.len();
    if count != 0 {
        for loaded in &mut active {
            if let Some(event) =
                input.filter(|&event| event == MenuInput::Toggle || loaded.had_menu)
                && loaded.menu_input.len() < 8
            {
                loaded.menu_input.push_back(event);
            }
        }
        let first = self.next_mod % count;
        active.rotate_left(first);
        let total = self.config.frame_budget;
        let start = (self.config.frame_clock)();
        let mut processed = 0;
        for loaded in active {
            let remaining = if processed == 0 {
                total
            } else {
                total.saturating_sub(
                    (self.config.frame_clock)().saturating_duration_since(start),
                )
            };
            // Leave a nearly exhausted frame alone. Next tick starts with this mod.
            if remaining < (total / 8).min(Duration::from_micros(250)) || remaining.is_zero() {
                break;
            }
            let State::Running(script) = &loaded.state else {
                unreachable!()
            };
            let shared = Rc::clone(&loaded.shared);
            shared.begin_tick(tick.game_timer, display, pad);
            let mut budget = self.config.tick_budget;
            let grant = budget.time.unwrap_or(remaining).min(remaining);
            budget.time = Some(grant);
            let deadline = Instant::now() + grant;
            shared.deadline.set(Some(deadline));
            let result = run(
                script,
                &shared,
                game,
                budget,
                loaded.menu_input.front().copied(),
            );
            let short_slice = processed != 0
                && grant < self.config.tick_budget.time.unwrap_or(total).min(total);
            let out_of_frame = short_slice
                && Instant::now() >= deadline
                && (sandbox::exhausted(&script.lua) || shared.native_time_exhausted.get());
            shared.deadline.set(None);
            loaded.ticks += 1;
            self.flush_logs(loaded, host);
            match result {
                Ok(()) => {
                    loaded.menu_input.pop_front();
                    loaded.consecutive = 0;
                    std::mem::swap(&mut loaded.output.items, &mut *shared.draws.borrow_mut());
                    std::mem::swap(&mut loaded.output.keys, &mut *shared.capture.borrow_mut());
                    loaded.output.pad = shared.capture_pad.get();
                    loaded.had_menu = shared.menu.borrow_mut().take().is_some();
                }
                Err(_) if out_of_frame => {
                    // The scheduler clipped this callback; never disable a mod because a
                    // previous one spent the frame. Let it start with a full slot next time.
                    break;
                }
                Err(error) => {
                    loaded.menu_input.pop_front();
                    loaded.output = ModOutput::default();
                    loaded.had_menu = false;
                    self.failed(loaded, &describe(&error), host);
                }
            }
            processed += 1;
        }
        self.next_mod = if processed == count {
            0
        } else {
            (first + processed) % count
        };
    }
    self.sources = sources;
}

pub(crate) fn failed(&mut self, loaded: &mut LoadedMod, error: &str, host: &dyn HostPort) {
    let id = &loaded.shared.id;
    loaded.errors += 1;
    loaded.consecutive += 1;
    if loaded.errors <= MAX_LOGGED_ERRORS {
        host.log(LogLevel::Error, &format!("{id}: error: {error}"));
        if loaded.errors == MAX_LOGGED_ERRORS {
            host.log(
                LogLevel::Error,
                &format!("{id}: further errors are counted but not logged"),
            );
        }
        self.receipt.event(
            "error",
            json!({
                "mod": id,
                "tick": self.sequence,
                "error": error,
                "in_a_row": loaded.consecutive,
            }),
        );
    }
    if loaded.consecutive >= self.config.max_errors {
        host.log(
            LogLevel::Error,
            &format!(
                "{id}: disabled after {} errors in a row (last: {error}); fix the file and save it to load it again",
                loaded.consecutive
            ),
        );
        self.receipt.event(
            "disabled",
            json!({
                "mod": id,
                "tick": self.sequence,
                "errors_in_a_row": loaded.consecutive,
                "error": error,
            }),
        );
        loaded.state = State::Disabled(error.to_owned());
    }
}

/// Put this frame's drawing on the overlay, if it differs from what is up.
pub(crate) fn draw(&mut self, items: Vec<Item>, display: (u32, u32), host: &dyn HostPort) {
    if !self.host.overlay {
        return;
    }
    // A menu's place follows the display size.
    let has_menu = items.iter().any(|item| matches!(item, Item::Menu(..)));
    if items == self.overlay.shown && (!has_menu || display == self.overlay.display) {
        return;
    }
    // Each change uploads a picture; changing text waits its turn.
    if self
        .overlay
        .last
        .is_some_and(|last| last.elapsed() < self.config.overlay)
    {
        return;
    }
    let composed = overlay::compose(&items, display, &mut self.fonts.borrow_mut());
    match composed {
        Some((picture, x, y)) => {
            self.overlay.visible = host.show(LAYER, &picture, x, y);
        }
        None => {
            if self.overlay.visible {
                host.hide(LAYER);
            }
            self.overlay.visible = false;
        }
    }
    self.overlay.last = Some(Instant::now());
    self.overlay.shown = items;
    self.overlay.display = display;
}

pub(crate) fn write_stats(&mut self, event: &str) {
    self.last_stats = Instant::now();
    let mods: Vec<_> = self
        .mods()
        .map(|loaded| {
            json!({
                "mod": loaded.shared.id,
                "state": loaded.state.name(),
                "ticks": loaded.ticks,
                "native_calls": loaded.shared.native_calls.get(),
                "native_errors": loaded.shared.native_errors.get(),
                "errors": loaded.errors,
                "logs": loaded.logs,
                "reason": match &loaded.state {
                    State::Running(_) => None,
                    State::Failed(reason) | State::Disabled(reason) => Some(reason),
                },
            })
        })
        .collect();
    self.receipt
        .event(event, json!({ "tick": self.sequence, "mods": mods }));
}

/// The runtime is closing: write the last counts.
pub(crate) fn shutdown(&mut self, host: &dyn HostPort) {
    self.scanner.take();
    self.write_stats("shutdown");
    host.log(LogLevel::Info, "stopped");
}

/// (id, state, ticks, errors) per mod, for tests.
#[cfg(test)]
pub(crate) fn status(&self) -> Vec<(String, &'static str, u64, u64)> {
    self.mods()
        .map(|loaded| {
            (
                loaded.shared.id.clone(),
                loaded.state.name(),
                loaded.ticks,
                loaded.errors,
            )
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn native_calls(&self, id: &str) -> u64 {
    self.mods()
        .find(|loaded| loaded.shared.id == id)
        .map_or(0, |loaded| loaded.shared.native_calls.get())
}
}
