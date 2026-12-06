//! DualSense trigger payloads and the title's apply hook, after
//! gamingwithhomie/larp b8c34eb and Darner b26777d (GPL-3.0-or-later).
//! GameInput supplies a vibration level per trigger. The known title build
//! also supplies persistent effects to its pad apply method, in the layout
//! documented by lobomfz (pad_effects.rs, project #273).

pub(super) type Effect = [u8; 11];

const UNSET: Effect = [0; 11];
const OFF: Effect = [0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Triggers {
    pub left: Effect,
    pub right: Effect,
}

impl Triggers {
    pub(super) fn rumble(left: u16, right: u16) -> Self {
        let vibration = |level| {
            if level == 0 {
                return UNSET;
            }
            let level = f32::from(level) / f32::from(u16::MAX);
            multi_zone(0x26, [strength(level); 10], (28.0 + 52.0 * level).round() as u8)
        };
        Self { left: vibration(left), right: vibration(right) }
    }

    pub(super) fn or(self, fallback: Self) -> Self {
        let choose = |effect, other| if effect == UNSET { other } else { effect };
        Self { left: choose(self.left, fallback.left), right: choose(self.right, fallback.right) }
    }

    /// The title sends changes, possibly for just one side. A release lets
    /// GameInput drive that side again.
    pub(super) fn updated(self, changes: Self) -> Self {
        let update = |previous, change| match change {
            UNSET => previous,
            OFF => UNSET,
            _ => change,
        };
        Self { left: update(self.left, changes.left), right: update(self.right, changes.right) }
    }

    /// Omitting a previously driven trigger does not release it. Send an
    /// explicit off effect when its desired state becomes empty.
    pub(super) fn transition(self, wanted: Self) -> Self {
        let update = |previous, next| {
            if next == UNSET && previous != UNSET && previous != OFF { OFF } else { next }
        };
        Self { left: update(self.left, wanted.left), right: update(self.right, wanted.right) }
    }
}

#[cfg(windows)]
pub(in super::super) fn enabled() -> bool {
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("VICTORY_DS_TRIGGERS").is_some_and(|v| v == "1"));
    *ENABLED
}

fn strength(value: f32) -> u8 {
    if value.is_finite() && value > 0.0 {
        (value.min(1.0) * 7.0).round() as u8 + 1
    } else {
        0
    }
}

/// One enable bit and three bits of force per travel zone; frequency is
/// used only by the vibration effect.
fn multi_zone(mode: u8, strengths: [u8; 10], frequency: u8) -> Effect {
    let (mut mask, mut forces) = (0u16, 0u32);
    for (zone, amount) in strengths.into_iter().enumerate() {
        if amount > 0 {
            mask |= 1 << zone;
            forces |= u32::from(amount.min(8) - 1) << (3 * zone);
        }
    }
    if mask == 0 {
        return OFF;
    }
    let mut effect = [0; 11];
    effect[0] = mode;
    effect[1..3].copy_from_slice(&mask.to_le_bytes());
    effect[3..7].copy_from_slice(&forces.to_le_bytes());
    effect[9] = frequency;
    effect
}

#[derive(Clone, Copy)]
pub(super) enum Lightbar {
    Colour([u8; 3]),
    Restore,
}

#[derive(Default)]
pub(super) struct TitleEffects {
    pub triggers: Triggers,
    pub lightbar: Option<Lightbar>,
}

fn title_effect(kind: i32, values: &[u8]) -> Option<Effect> {
    let tail = |start: u8, force: u8| {
        let mut curve = [0; 10];
        curve[usize::from(start.min(9))..].fill(force);
        curve
    };
    Some(match (kind, values) {
        (2, _) => OFF,
        (3, &[start, force]) => multi_zone(0x21, tail(start, force), 0),
        (4, &[start, end, force]) if force != 0 => {
            // The break effect takes two zone bits and a single force, unlike
            // the packed per-zone feedback and vibration modes (dualsensectl).
            let start = start.clamp(2, 7);
            let end = end.clamp(start + 1, 8);
            let zones = ((1u16 << start) | (1u16 << end)).to_le_bytes();
            [0x25, zones[0], zones[1], force.min(8) - 1, 0, 0, 0, 0, 0, 0, 0]
        }
        (4, &[_, _, 0]) => OFF,
        (5, &[start, force, frequency]) => {
            if frequency == 0 { OFF } else { multi_zone(0x26, tail(start, force), frequency) }
        }
        (7, curve) => multi_zone(0x21, curve.try_into().ok()?, 0),
        (8, &[start, end, start_force, end_force]) => {
            let first = usize::from(start.min(8));
            let last = usize::from(end).clamp(first + 1, 9);
            let span = last - first;
            let (start_force, end_force) = (usize::from(start_force.min(8)), usize::from(end_force.min(8)));
            let mut curve = [0; 10];
            for (step, value) in curve[first..=last].iter_mut().enumerate() {
                let force = start_force * (span - step) + end_force * step;
                *value = ((force + span / 2) / span) as u8;
            }
            curve[last + 1..].fill(end_force as u8);
            multi_zone(0x21, curve, 0)
        }
        (9, [frequency, curve @ ..]) => {
            if *frequency == 0 { OFF } else { multi_zone(0x26, curve.try_into().ok()?, *frequency) }
        }
        _ => return None,
    })
}

#[cfg(windows)]
pub(in super::super) use hook::install;

#[cfg(windows)]
mod hook {
    use std::ffi::c_void;
    use std::mem::MaybeUninit;
    use std::ops::Range;
    use std::sync::OnceLock;

    use victory_loader::LoadedImage;
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    use super::{Lightbar, TitleEffects, enabled, title_effect};
    use super::super::host::{set_title_effects, title_pad};

    type Apply = unsafe extern "system" fn(*mut c_void, *const EffectList) -> u8;
    type GetKind = unsafe extern "system" fn(*const c_void) -> i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct EffectList {
        entries: usize,
        count: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Header {
        vtable: usize,
        target: u32,
    }

    struct Title {
        apply: Apply,
        image: Range<usize>,
        code: Vec<Range<usize>>,
    }

    static TITLE: OnceLock<Title> = OnceLock::new();

    /// The caller matched the original executable hash; no title code runs
    /// while the vtable pointer is checked and replaced.
    pub(in super::super::super) unsafe fn install(image: &LoadedImage, slot: u32, apply: u32) {
        if !enabled() {
            return;
        }
        // SAFETY: no title thread runs yet, per the caller.
        let expected = unsafe { image.read_pointer(slot) }.ok();
        let Ok(address) = image.code_address(apply) else {
            tracing::warn!("DualSense: title trigger method is unavailable; using GameInput");
            return;
        };
        if expected != Some(address) {
            tracing::warn!("DualSense: title trigger slot did not match; using GameInput");
            return;
        }
        let title = Title {
            // SAFETY: this exact build's slot holds the checked apply method.
            apply: unsafe { std::mem::transmute::<usize, Apply>(address) },
            image: image.base()..image.base() + image.info().size_of_image as usize,
            code: image.info().sections.iter().filter_map(|section| {
                let address = image.code_address(section.rva).ok()?;
                Some(address..address + section.virtual_size as usize)
            }).collect(),
        };
        if TITLE.set(title).is_err() {
            return;
        }
        // SAFETY: the original has been saved and no title thread runs yet.
        match unsafe { image.write_pointer(slot, apply_effects as *const () as usize) } {
            Ok(()) => tracing::info!("DualSense: title trigger effects connected"),
            Err(error) => tracing::warn!(%error, "DualSense: using GameInput trigger vibration"),
        }
    }

    unsafe extern "system" fn apply_effects(pad: *mut c_void, list: *const EffectList) -> u8 {
        let Some(title) = TITLE.get() else { return 0 };
        if let Some(id) = title_pad() {
            // SAFETY: the original caller owns the list and objects for this call.
            let effects = unsafe { capture(title, list as usize) };
            set_title_effects(id, effects);
        }
        // SAFETY: forward the untouched arguments to the original method.
        unsafe { (title.apply)(pad, list) }
    }

    /// Reads only layouts made of integer or float fields, for which every
    /// bit pattern is valid. An unreadable pointer has no effect.
    unsafe fn read<T: Copy>(address: usize) -> Option<T> {
        let mut value = MaybeUninit::<T>::uninit();
        // SAFETY: destination fits T; the OS checks the address in this process.
        let read = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(), address as *const c_void, value.as_mut_ptr().cast(),
                size_of::<T>(), std::ptr::null_mut(),
            )
        };
        // SAFETY: a successful read filled T, and the caller guarantees its valid bit patterns.
        (read != 0).then(|| unsafe { value.assume_init() })
    }

    unsafe fn capture(title: &Title, address: usize) -> TitleEffects {
        let mut effects = TitleEffects::default();
        // SAFETY: EffectList contains only integer fields.
        let Some(list) = (unsafe { read::<EffectList>(address) }) else { return effects };
        if list.entries == 0 || !(1..=64).contains(&list.count) {
            return effects;
        }
        for n in 0..list.count as usize {
            let Some(entry) = list.entries.checked_add(n * size_of::<usize>()) else { break };
            // SAFETY: read checks the address; both layouts contain only integers.
            let Some(object) = (unsafe { read::<usize>(entry) }) else { continue };
            let Some(header) = (unsafe { read::<Header>(object) }) else { continue };
            let Some(method) = header.vtable.checked_add(size_of::<usize>()) else { continue };
            // 0 and 1 already reach the pad through GameInput as body rumble.
            if !(2..=4).contains(&header.target)
                || !title.image.contains(&header.vtable) || !title.image.contains(&method)
            {
                continue;
            }
            // SAFETY: the second pointer is the kind getter in this build's effect objects.
            let Some(getter) = (unsafe { read::<usize>(method) }) else { continue };
            if !title.code.iter().any(|range| range.contains(&getter)) {
                continue;
            }
            // SAFETY: the caller holds this effect object, with its getter in title code.
            let kind = unsafe { std::mem::transmute::<usize, GetKind>(getter)(object as *const c_void) };
            let Some(params) = object.checked_add(0x10) else { continue };
            if header.target == 4 {
                // SAFETY: lightbar kind 1 carries three RGB bytes.
                let lightbar = match kind {
                    1 => unsafe { read::<[u8; 3]>(params) }.map(Lightbar::Colour),
                    2 => Some(Lightbar::Restore),
                    _ => None,
                };
                effects.lightbar = lightbar.or(effects.lightbar);
                continue;
            }
            // SAFETY: known kinds have the byte layouts read by encode.
            if let Some(effect) = unsafe { encode(kind, params) } {
                *if header.target == 2 { &mut effects.triggers.left } else { &mut effects.triggers.right } = effect;
            }
        }
        effects
    }

    unsafe fn encode(kind: i32, params: usize) -> Option<super::Effect> {
        // SAFETY: the kind determines the number of byte parameters.
        unsafe {
            match kind {
                2 => title_effect(kind, &[]),
                3 => title_effect(kind, &read::<[u8; 2]>(params)?),
                4 | 5 => title_effect(kind, &read::<[u8; 3]>(params)?),
                7 => title_effect(kind, &read::<[u8; 10]>(params)?),
                8 => title_effect(kind, &read::<[u8; 4]>(params)?),
                9 => title_effect(kind, &read::<[u8; 11]>(params)?),
                _ => None,
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn the_title_routes_triggers_separately_from_motors_and_lightbar() {
        #[repr(C)]
        struct Object {
            header: Header,
            values: [u8; 3],
        }
        unsafe extern "system" fn kind(_: *const c_void) -> i32 { 3 }
        unsafe extern "system" fn colour(_: *const c_void) -> i32 { 1 }
        unsafe extern "system" fn apply(_: *mut c_void, _: *const EffectList) -> u8 { 0 }

        let vtables = [[0, kind as *const () as usize], [0, colour as *const () as usize]];
        let effect = |target, table: usize, values| Object {
            header: Header { vtable: vtables[table].as_ptr() as usize, target },
            values,
        };
        let objects = [effect(0, 0, [0, 8, 0]), effect(1, 0, [0, 8, 0]),
            effect(2, 0, [4, 8, 0]), effect(3, 0, [8, 3, 0]), effect(4, 1, [1, 2, 3])];
        let entries = objects.each_ref().map(|object| object as *const Object as usize);
        let list = EffectList { entries: entries.as_ptr() as usize, count: entries.len() as u32 };
        let title = Title {
            apply,
            image: vtables.as_ptr() as usize..vtables.as_ptr() as usize + size_of_val(&vtables),
            code: vtables.iter().map(|vtable| vtable[1]..vtable[1] + 1).collect(),
        };
        // SAFETY: the mock list and objects stay in scope and all their pointers are valid.
        let captured = unsafe { capture(&title, &list as *const EffectList as usize) };
        assert_eq!(&captured.triggers.left[..3], &[0x21, 0xf0, 0x03]);
        assert_eq!(&captured.triggers.right[..3], &[0x21, 0x00, 0x03]);
        assert!(matches!(captured.lightbar, Some(Lightbar::Colour([1, 2, 3]))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_resistance_and_gameinput_vibration_can_drive_separate_sides() {
        let rumble = Triggers::rumble(0, u16::MAX);
        assert_eq!(rumble.right, [0x26, 0xff, 3, 0xff, 0xff, 0xff, 0x3f, 0, 0, 80, 0]);
        let resistance = title_effect(8, &[0, 8, 1, 8]).unwrap();
        assert_eq!(&resistance[..3], &[0x21, 0xff, 3]);
        assert_eq!(resistance[3] & 7, 0);
        assert_eq!(resistance[6] >> 3, 7);
        let mixed = Triggers { left: resistance, right: UNSET }.or(rumble);
        assert_eq!(mixed, Triggers { left: resistance, right: rumble.right });
        assert_eq!(mixed.transition(rumble), Triggers { left: OFF, right: rumble.right });
        assert_eq!(mixed.transition(Triggers::default()), Triggers { left: OFF, right: OFF });
        let released = mixed.updated(Triggers { left: OFF, right: UNSET });
        assert_eq!(released, rumble);
        assert_eq!(mixed.updated(Triggers::default()), mixed);
    }

    #[test]
    fn a_break_uses_two_zones_and_one_strength() {
        assert_eq!(
            title_effect(4, &[4, 7, 8]),
            Some([0x25, 0x90, 0, 7, 0, 0, 0, 0, 0, 0, 0]),
        );
        assert_eq!(title_effect(4, &[9, 0, 8]).unwrap()[1..4], [0x80, 1, 7]);
        assert_eq!(title_effect(4, &[0, 1, 0]), Some(OFF));
    }
}
