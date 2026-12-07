//! Native mouse input shares the gameplay pad; the legacy sampler keeps
//! XInput available only for navigating F1.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum XInputRoute {
    Gameplay,
    MenuOnly,
    Off,
}

impl XInputRoute {
    pub(super) fn for_poll(dualsense_only: bool, native_mouse: bool, mnk_bindings: bool) -> Self {
        if dualsense_only {
            Self::Off
        } else if !native_mouse && mnk_bindings {
            Self::MenuOnly
        } else {
            Self::Gameplay
        }
    }
}

#[cfg(test)]
mod tests;
