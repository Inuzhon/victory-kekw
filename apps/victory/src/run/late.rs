use super::*;

/// Title DLLs the title loads itself (`LoadLibrary`) that nothing imports,
/// e.g. The title's upscaler behind its FidelityFX loader.
#[cfg(windows)]
pub(crate) struct LateDlls {
    pub(crate) host: victory_hle::HostPolicy,
    pub(crate) title_dir: std::path::PathBuf,
    pub(crate) cache_dir: std::path::PathBuf,
    pub(crate) policy: victory_loader::UnimplementedPolicy,
    /// Every title DLL mapped so far, to bind new ones against.
    pub(crate) mapped: std::sync::Mutex<Vec<(String, victory_loader::LoadedImage)>>,
    pub(crate) lock: LoaderLock,
}

#[cfg(windows)]
impl LateDlls {
    /// Every `LoadLibrary` of the title comes here first. Returns a title
    /// image called `file`, mapping it and the title DLLs it needs first,
    /// binding them and running their `DllMain` on the calling thread, as
    /// the Windows loader would; `None` if `file` is no title image.
    pub(crate) fn load(
        &self,
        file: &str,
        show: impl Fn(&str, victory_loader::BindReport),
    ) -> Result<Option<usize>> {
        self.load_with(
            file,
            |wanted| victory_loader::load_title_dll(file, &self.title_dir, &self.cache_dir, wanted),
            |name, dll, resolver| {
                println!(
                    "title dll      {name} at {:#x} (loaded by the title)",
                    dll.base()
                );
                show(name, dll.bind_imports(resolver, self.policy)?);
                Ok(())
            },
            |_, dll| {
                // SAFETY: bound above, dependencies attached first.
                unsafe { dll.attach() }
            },
        )
    }

    pub(crate) fn load_with(
        &self,
        file: &str,
        map: impl FnOnce(&dyn Fn(&str) -> bool) -> Result<Vec<(String, victory_loader::LoadedImage)>>,
        mut bind: impl FnMut(
            &str,
            &victory_loader::LoadedImage,
            &dyn victory_loader::ImportResolver,
        ) -> Result<()>,
        mut attach: impl FnMut(&str, &victory_loader::LoadedImage) -> Result<()>,
    ) -> Result<Option<usize>> {
        use victory_hle::runtime::{forget_image, image_named, publish_images, stage_image_path};
        // Waits while another thread initialises a DLL; a `DllMain` that
        // loads another DLL re-enters.
        self.lock.hold(|| {
            if let Some(base) = image_named(file) {
                return Ok(Some(base));
            }
            let new = {
                let mut mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
                let wanted = |dll: &str| title_dll(&self.host, dll) && image_named(dll).is_none();
                let new = map(&wanted)?;
                let hle = victory_hle::HleResolver::new(self.host.clone());
                let old = victory_loader::WithTitleDlls {
                    inner: &hle,
                    dlls: &mapped,
                };
                let resolver = victory_loader::WithTitleDlls {
                    inner: &old,
                    dlls: &new,
                };
                // As at startup: Bink imports of DLLs loaded later too
                // (VICTORY_SKIP_BINK; bound as before otherwise).
                let resolver = victory_hle::modules::bink::SkipMovies { inner: &resolver };
                let bound = (|| -> Result<()> {
                    for (name, dll) in &new {
                        bind(name, dll, &resolver)?;
                    }
                    Ok(())
                })();
                if let Err(error) = bound {
                    for (_, dll) in new.into_iter().rev() {
                        // SAFETY: never attached or published, so no title code holds it.
                        unsafe { dll.unload() };
                    }
                    return Err(error);
                }
                for (name, dll) in &new {
                    stage_image_path(dll.base(), &self.title_dir.join(name));
                }
                // Visible to this thread before their `DllMain`s run (which
                // may load more), and hidden from other threads until every
                // `DllMain` in this batch succeeds.
                mapped.extend(new.iter().cloned());
                new
            };
            if new.is_empty() {
                return Ok(None);
            }
            let failed = new.iter().enumerate().find_map(|(i, (name, dll))| {
                attach(name, dll)
                    .err()
                    .map(|e| (i, e.context(format!("attaching {name}"))))
            });
            let bases: Vec<_> = new.iter().map(|(_, d)| d.base()).collect();
            let Some((i, error)) = failed else {
                publish_images(&bases);
                return Ok(new.last().map(|(_, dll)| dll.base()));
            };
            // As `LoadLibrary` does when a `DllMain` fails: detach what this
            // load attached (the failed one too) and unmap all of it.
            self.mapped
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, d)| !bases.contains(&d.base()));
            for (_, done) in new[..=i].iter().rev() {
                // SAFETY: attached (or failing to) on this thread just now.
                unsafe { done.detach() };
            }
            for (_, dll) in new.into_iter().rev() {
                forget_image(dll.base());
                // SAFETY: detached, and never published to any other thread.
                unsafe { dll.unload() };
            }
            Err(error)
        })
    }
}
