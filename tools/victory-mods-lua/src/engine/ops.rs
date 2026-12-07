use super::*;

impl Engine {
/// Ask the file worker for the next snapshot. No waiting on a game tick.
pub(crate) fn rescan(&mut self, host: &dyn HostPort) {
    self.last_scan = Instant::now();
    if let Some(scanner) = &mut self.scanner {
        scanner.request();
    }
    self.poll_scan(host);
}

pub(crate) fn poll_scan(&mut self, host: &dyn HostPort) {
    if let Some(scan) = self.scanner.as_mut().and_then(Scanner::poll) {
        self.apply_scan(scan, host);
    }
}

pub(crate) fn apply_scan(&mut self, scan: Scan, host: &dyn HostPort) {
    let found = match scan {
        Ok(found) => found,
        Err(error) => {
            host.log(LogLevel::Error, &error);
            self.receipt.event("scan_error", json!({ "error": error }));
            return;
        }
    };
    let mut old: BTreeMap<_, _> = std::mem::take(&mut self.sources)
        .into_iter()
        .map(|source| (source.key.clone(), source))
        .collect();
    let present: BTreeSet<_> = found.iter().map(|package| &package.key).collect();
    old.retain(|key, source| {
        if present.contains(key) {
            return true;
        }
        for gone in &source.mods {
            host.log(LogLevel::Info, &format!("{}: removed", gone.shared.id));
            self.receipt
                .event("removed", json!({ "mod": gone.shared.id }));
        }
        false
    });
    let mut kept = Vec::with_capacity(found.len());
    for Package {
        key,
        path,
        kind,
        change,
    } in found
    {
        let existing = old.remove(&key);
        let Some(scripts) = change else {
            kept.extend(existing);
            continue;
        };
        let taken = kept
            .iter()
            .chain(old.values())
            .flat_map(|source: &Source| &source.mods)
            .map(|m| m.shared.id.clone())
            .collect();
        let label = path.file_name().unwrap_or_default().to_string_lossy();
        let (mods, complete) = self.load_source(scripts, &label, kind, taken, host);
        if let Some(previous) = existing {
            if !complete
                && previous
                    .mods
                    .iter()
                    .any(|m| matches!(m.state, State::Running(_)))
            {
                host.log(
                    LogLevel::Warn,
                    &format!("{label}: update failed, keeping the previous version"),
                );
                self.receipt
                    .event("reload_kept", json!({ "source": label }));
                kept.push(previous);
                continue;
            }
            for gone in &previous.mods {
                host.log(
                    LogLevel::Info,
                    &format!("{}: files changed, reloading", gone.shared.id),
                );
                self.receipt
                    .event("reloaded", json!({ "mod": gone.shared.id }));
            }
        }
        kept.push(Source { key, mods });
    }
    self.sources = kept;
    if !self.reported_scan {
        self.reported_scan = true;
        self.report_initial_scan(host);
    }
}

pub(crate) fn load_source(
    &mut self,
    read: Result<Vec<LuaSource>, String>,
    label: &str,
    kind: Kind,
    mut taken: BTreeSet<String>,
    host: &dyn HostPort,
) -> (Vec<LoadedMod>, bool) {
    let source_kind = match kind {
        Kind::Folder => "folder",
        Kind::Zip => "zip",
    };
    let mut mods = Vec::new();
    let mut complete = true;
    match read {
        Err(error) => {
            complete = false;
            host.log(LogLevel::Error, &format!("{label}: not loaded: {error}"));
            self.receipt
                .event("load_error", json!({ "source": label, "error": error }));
        }
        Ok(scripts) => {
            for script in scripts {
                if !taken.insert(script.id.clone()) {
                    complete = false;
                    let error = format!(
                        "{label}: not loaded: another mod is already called {}",
                        script.id
                    );
                    host.log(LogLevel::Error, &error);
                    self.receipt.event(
                        "load_error",
                        json!({ "source": label, "mod": script.id, "error": error }),
                    );
                    continue;
                }
                let loaded = self.load_mod(script, label, source_kind, host);
                complete &= matches!(loaded.state, State::Running(_));
                mods.push(loaded);
            }
        }
    }
    (mods, complete)
}

pub(crate) fn load_mod(
    &mut self,
    script: LuaSource,
    label: &str,
    source_kind: &str,
    host: &dyn HostPort,
) -> LoadedMod {
    let shared = Rc::new(
        Shared::new(
            script.id.clone(),
            script.version.clone(),
            self.host.clone(),
            Rc::clone(&self.supported),
            Rc::clone(&self.config.keys),
            Rc::clone(&self.fonts),
        )
        .with_data(crate::storage::data_dir(&self.config.dir, &script.id)),
    );
    let loaded = (|| -> mlua::Result<Script> {
        let lua = sandbox::new_lua()?;
        sandbox::install_require(&lua, &script)?;
        let (vi, timers) = api::install(&lua, &shared)?;
        let main = sandbox::run_bounded(&lua, self.config.load_budget, || {
            lua.load(&script.source)
                .set_name(sandbox::chunk_name(&script.id, &script.entry))
                .set_mode(ChunkMode::Text)
                .eval::<Value>()
        })?;
        let main = match main {
            Value::Function(main) => Some(main),
            Value::Nil => None,
            other => {
                return Err(mlua::Error::runtime(format!(
                    "the mod file must return a function or nothing; got {}",
                    other.type_name()
                )));
            }
        };
        Ok(Script {
            vi,
            main,
            timers,
            lua,
        })
    })();
    let mut loaded_mod = LoadedMod {
        shared,
        state: State::Failed(String::new()),
        ticks: 0,
        errors: 0,
        consecutive: 0,
        logs: 0,
        had_menu: false,
        output: ModOutput::default(),
        menu_input: VecDeque::new(),
    };
    // Lines the file logged while loading.
    self.flush_logs(&mut loaded_mod, host);
    match loaded {
        Ok(script_state) => {
            loaded_mod.state = State::Running(script_state);
            host.log(
                LogLevel::Info,
                &format!("{}: loaded {} from {label}", script.id, script.version),
            );
            self.receipt.event(
                "loaded",
                json!({
                    "mod": script.id,
                    "version": script.version,
                    "source": label,
                    "kind": source_kind,
                }),
            );
        }
        Err(error) => {
            let error = describe(&error);
            host.log(
                LogLevel::Error,
                &format!("{}: not loaded: {error}", script.id),
            );
            self.receipt.event(
                "load_error",
                json!({ "source": label, "mod": script.id, "error": error }),
            );
            loaded_mod.errors = 1;
            loaded_mod.state = State::Failed(error);
        }
    }
    loaded_mod
}
}
