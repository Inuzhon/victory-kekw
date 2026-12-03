//! Switches of the rewrites that make translated shaders cheaper on any
//! host (the `VICTORY_RDNA_FLOAT` rewrites of [`super::rdna`] are the ones
//! that apply only on the console's own kind of hardware). The maximum/minimum
//! and median rewrites default to on. The multiply experiment requires
//! `VICTORY_MUL_SELF=1`. Each switch is part of [`super::translation_fingerprint`]
//! (`build.rs` lists the `VICTORY_*` names in this crate's source).
//!
//! | Switch | Rewrite |
//! |--------|---------|
//! | `VICTORY_MINMAX_NONZERO` | the test for two zeros in a maximum or minimum is left out where one operand is a constant that is not zero |
//! | `VICTORY_MED3_CLAMP` | the median of a value and two constants is a clamp |
//! | `VICTORY_MUL_SELF` | the two tests for a zero factor of a legacy product are left out where both factors are the same value |
//!
//! Rewrites that would leave out denormal flushes of values that cannot be
//! denormals are not here: the float lowering does not flush denormals
//! (`lower/minmax.rs`), so there is nothing for them to leave out.

use std::{ffi::OsString, sync::OnceLock};

/// One rewrite of this module's table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rewrite {
    MinMaxNonzero = 1,
    Med3Clamp = 2,
    LegacyMulSelf = 4,
}

/// Every rewrite.
#[cfg(test)]
pub(crate) const ALL: u32 = 7;

/// The switches, by rewrite.
const SWITCHES: [(Rewrite, &str); 3] = [
    (Rewrite::MinMaxNonzero, "VICTORY_MINMAX_NONZERO"),
    (Rewrite::Med3Clamp, "VICTORY_MED3_CLAMP"),
    (Rewrite::LegacyMulSelf, "VICTORY_MUL_SELF"),
];

/// The rewrites on, as a set of [`Rewrite`] bits, by the environment.
fn configured(mut get: impl FnMut(&str) -> Option<OsString>) -> u32 {
    SWITCHES
        .iter()
        .filter(|(rewrite, name)| {
            let value = get(name);
            match rewrite {
                Rewrite::LegacyMulSelf => value.is_some_and(|v| v == "1"),
                _ => value.is_none_or(|v| v != "0"),
            }
        })
        .fold(0, |set, (r, _)| set | *r as u32)
}

/// Whether `r` is on.
pub(crate) fn on(r: Rewrite) -> bool {
    #[cfg(test)]
    if let Some(set) = FOR_TEST.get() {
        return set & r as u32 != 0;
    }
    static SET: OnceLock<u32> = OnceLock::new();
    *SET.get_or_init(|| configured(|name| std::env::var_os(name))) & r as u32 != 0
}

#[cfg(test)]
thread_local! {
    /// Tests only: the rewrites on for this thread.
    static FOR_TEST: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Tests only: runs `f` with exactly the rewrites in `set` on, on this
/// thread (a translation runs on the thread that asks for it).
#[cfg(test)]
pub(crate) fn with<R>(set: u32, f: impl FnOnce() -> R) -> R {
    let old = FOR_TEST.replace(Some(set));
    let r = f();
    FOR_TEST.set(old);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each switch is among the `VICTORY_*` names `build.rs` finds, so its
    /// value joins the translation fingerprint and the shader cache's key.
    #[test]
    fn every_rewrite_has_a_switch_in_the_fingerprint() {
        for (r, name) in SWITCHES {
            assert!(
                env!("VICTORY_SHADER_SWITCHES").split(',').any(|n| n == name),
                "{r:?}: {name}"
            );
        }
        let all = SWITCHES.iter().fold(0, |s, (r, _)| s | *r as u32);
        assert_eq!(all, ALL);
    }

    #[test]
    fn the_multiply_rewrite_requires_explicit_opt_in() {
        assert_eq!(configured(|_| None), ALL & !(Rewrite::LegacyMulSelf as u32));
        assert_eq!(configured(|name| (name == "VICTORY_MUL_SELF").then(|| "1".into())), ALL);
        assert_eq!(configured(|_| Some("0".into())), 0);
        with(Rewrite::Med3Clamp as u32, || {
            assert!(on(Rewrite::Med3Clamp));
            assert!(!on(Rewrite::MinMaxNonzero));
        });
        with(0, || assert!(!on(Rewrite::Med3Clamp)));
        with(ALL, || assert!(on(Rewrite::MinMaxNonzero)));
    }
}
