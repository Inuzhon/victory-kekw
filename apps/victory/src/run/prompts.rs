use super::*;

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptStyle {
    PlayStation,
    Keyboard,
    Xbox,
}

#[cfg(windows)]
pub(crate) fn prompt_style(asked: &str, keys: bool, playstation_present: impl FnOnce() -> bool) -> PromptStyle {
    match asked.trim().to_ascii_lowercase().as_str() {
        "playstation" => PromptStyle::PlayStation,
        "gamepad" | "xbox" => PromptStyle::Xbox,
        _ if playstation_present() => PromptStyle::PlayStation,
        _ if keys => PromptStyle::Keyboard,
        _ => PromptStyle::Xbox,
    }
}

#[cfg(windows)]
pub(crate) fn show_playstation_prompts(exe: &Path, build: Option<&victory_game::KnownBuild>) {
    use victory_hle::modules::dstorage;

    if build.is_none() {
        println!("prompts        Xbox buttons: PlayStation symbols require a known build");
        return;
    }
    let archive = exe.with_file_name("data.rpf");
    let start = std::time::Instant::now();
    match victory_game::prompt_glyphs::archive_patch(&archive) {
        Ok(Some(patch)) => {
            if dstorage::install_playstation_prompts(patch.offset, &patch.original, patch.replacement) {
                println!("prompts        PlayStation buttons prepared in {:.2}s", start.elapsed().as_secs_f64());
            } else {
                println!("prompts        Xbox buttons: invalid PlayStation replacement range");
            }
        }
        Ok(None) => println!("prompts        Xbox buttons: PlayStation prompt movie not found"),
        Err(error) => println!("prompts        Xbox buttons: could not prepare PlayStation prompts ({error})"),
    }
}

#[cfg(windows)]
pub(crate) fn show_keys_in_prompts(
    image: &victory_loader::LoadedImage,
    build: Option<&victory_game::KnownBuild>,
) {
    let Some(build) = build else {
        println!("prompts        gamepad pictures: keyboard prompts require a known build");
        return;
    };
    if !victory_hle::modules::gameinput::uses_stock_key_prompts() {
        println!("prompts        gamepad pictures: controller mode or legacy keyboard profile");
        return;
    }
    // SAFETY: the original executable's hash matched this build. The mapped
    // image is bound and no title thread is running yet.
    match unsafe { victory_game::prompts::hook::install(image, build.key_prompts) } {
        Ok(()) => println!("prompts        keyboard keys: hook placed"),
        Err(refused) => println!("prompts        gamepad pictures: {refused}"),
    }
}

/// The debugging aids (README): scheduled stack dumps, watched values and
/// memory saved on a crash.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn diagnostics(image: &victory_loader::LoadedImage, cfg: &victory_core::Config) {
    victory_loader::dump_stacks_on_schedule();
    victory_loader::profile_on_schedule(victory_hle::frame_phase);
    victory_hle::modules::audio::capture::start();
    watch(image.base(), image.info().size_of_image as usize);
    poke(image.base(), image.info().size_of_image as usize);
    // Debugging aid: `VICTORY_CRASH_SAVE=<rva>:<len>,...` (hex) writes those
    // title ranges to `crash-<rva>.bin` in the cache dir on a crash.
    let size = image.info().size_of_image as usize;
    let ranges = std::env::var("VICTORY_CRASH_SAVE").unwrap_or_default();
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    victory_loader::save_on_crash(
        ranges
            .split(',')
            .filter_map(|r| r.split_once(':'))
            .filter_map(|(rva, len)| Some((hex(rva)?, hex(len)?)))
            .filter(|&(rva, len)| rva.checked_add(len).is_some_and(|end| end <= size))
            .map(|(rva, len)| {
                let file = cfg.cache_dir.join(format!("crash-{rva:x}.bin"));
                (image.base() + rva, len, file)
            })
            .collect(),
    );
}
