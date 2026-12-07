use super::*;

#[cfg(windows)]
pub fn controls() -> Controls {
    static MODE: LazyLock<Controls> = LazyLock::new(|| match std::env::var("VICTORY_CONTROLS").as_deref() {
        Ok("keyboard") => Controls::Keyboard,
        Ok("gamepad") => Controls::Gamepad,
        Ok("dualsense") => Controls::DualSense,
        _ => Controls::Auto,
    });
    *MODE
}

/// Whether the title sees pads only, with no keyboard nor mouse device, so it shows its
/// controller prompts from the start. True unless MOUSE AND KEYBOARD is on in F1
/// (`VICTORY_MNK=1`) or CONTROLS is KEYBOARD; GAMEPAD and DUALSENSE are pads only always.
#[cfg(windows)]
pub(crate) fn pads_only() -> bool {
    // The device tests feed keys and a mouse whatever the switches say.
    !cfg!(test) && pads_only_for(controls(), mnk_on())
}

/// [`pads_only`] for a CONTROLS mode and MOUSE AND KEYBOARD.
#[cfg(windows)]
pub(crate) fn pads_only_for(controls: Controls, mnk: bool) -> bool {
    match controls {
        Controls::Gamepad | Controls::DualSense => true,
        Controls::Keyboard => false,
        Controls::Auto => !mnk,
    }
}

/// Whether the active input path uses the keys pictured by the stock prompt renderer.
#[cfg(windows)]
pub fn uses_stock_key_prompts() -> bool {
    stock_key_prompts_for(
        controls(), mnk_on(), native_mouse_enabled(),
        std::env::var_os("VICTORY_MNK_BINDINGS").is_some(),
    )
}

#[cfg(windows)]
pub(crate) fn stock_key_prompts_for(mode: Controls, mnk: bool, native_mouse: bool, bindings_set: bool) -> bool {
    // The launcher also supplies bindings.ini in native mouse mode. Only the legacy
    // sampler consumes that profile in fallback_for_seat; the native path uses fallback_key.
    !pads_only_for(mode, mnk) && (native_mouse || !bindings_set)
}

/// MOUSE AND KEYBOARD in F1 (`VICTORY_MNK=1`).
#[cfg(windows)]
pub(crate) fn mnk_on() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MNK").is_some_and(|v| v == "1"));
    *ON
}

#[cfg(not(windows))]
pub(crate) fn pads_only() -> bool {
    false
}

/// Whether the title's prompts are to show keys: MOUSE AND KEYBOARD on in F1 or CONTROLS
/// KEYBOARD, the opposite of [`pads_only`]. GAMEPAD and DUALSENSE never.
#[cfg(windows)]
pub fn key_prompts() -> bool {
    !pads_only_for(controls(), mnk_on())
}

/// Pick PlayStation artwork from the physical pad at startup. A remapper's
/// virtual Xbox pad can still own gameplay without choosing the artwork.
#[cfg(windows)]
pub fn prefers_playstation_prompts() -> bool {
    match controls() {
        Controls::DualSense => true,
        Controls::Keyboard => false,
        Controls::Auto | Controls::Gamepad => {
            playstation::mode() != playstation::Mode::Off
                && playstation::ready_at_start()
        }
    }
}

#[cfg(not(windows))]
pub fn key_prompts() -> bool {
    false
}

/// The keys MOUSE AND KEYBOARD binds to each gamepad control (`bindings.ini`), for the
/// keyboard prompts; `None` while it is off or its file does not read.
#[cfg(windows)]
pub fn prompt_keys() -> Option<Vec<(victory_core::pad::PadControl, Vec<u8>)>> {
    mnk::prompt_keys()
}

#[cfg(not(windows))]
pub fn prompt_keys() -> Option<Vec<(victory_core::pad::PadControl, Vec<u8>)>> {
    None
}

#[cfg(windows)]
pub(crate) fn host() -> Box<dyn Source> {
    Box::new(host::Host::default())
}

#[cfg(not(windows))]
pub(crate) fn host() -> Box<dyn Source> {
    struct Nothing;
    impl Source for Nothing {
        fn pad(&mut self, _: usize) -> Option<PadState> {
            None
        }
        fn keys(&mut self) -> Vec<KeyState> {
            Vec::new()
        }
        fn rumble(&mut self, _: usize, _: [u16; 4]) {}
    }
    Box::new(Nothing)
}

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::info!("GameInputCreate");
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}
