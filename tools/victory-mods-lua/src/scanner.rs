//! Discover packages, read their files and unpack ZIPs away from the game thread.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread::{self, JoinHandle},
    time::SystemTime,
};

use lua_host::{LuaSource, ModBundle, read_folder};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Folder,
    Zip,
}

pub(crate) struct Package {
    pub key: String,
    pub path: PathBuf,
    pub kind: Kind,
    /// An unchanged package keeps its existing Lua states on the game thread.
    pub change: Option<Result<Vec<LuaSource>, String>>,
}

pub(crate) type Scan = Result<Vec<Package>, String>;
type Stamp = Vec<Option<(SystemTime, u64)>>;

struct Watch {
    path: PathBuf,
    kind: Kind,
    files: Vec<PathBuf>,
    stamp: Stamp,
}

fn stamp(files: &[PathBuf]) -> Stamp {
    files
        .iter()
        .map(|file| {
            let meta = fs::metadata(file).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        })
        .collect()
}

struct Catalog {
    dirs: Vec<PathBuf>,
    disabled: BTreeSet<String>,
    known: BTreeMap<String, Watch>,
}

impl Catalog {
    fn scan(&mut self) -> Scan {
        let mut found = BTreeMap::new();
        for dir in &self.dirs {
            let entries = match fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("cannot scan {}: {error}", dir.display())),
            };
            for entry in entries {
                let entry =
                    entry.map_err(|error| format!("cannot scan {}: {error}", dir.display()))?;
                let path = entry.path();
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let key = name.to_lowercase();
                if self.disabled.contains(&key) || found.contains_key(&key) {
                    continue;
                }
                let kind = if path.is_dir() {
                    // A half-saved manifest is a failed update to an existing folder.
                    if !path.join("mod.json").is_file()
                        && !self
                            .known
                            .get(&key)
                            .is_some_and(|watch| watch.path == path && watch.kind == Kind::Folder)
                    {
                        continue;
                    }
                    Kind::Folder
                } else if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
                {
                    Kind::Zip
                } else {
                    continue;
                };
                found.insert(key, (path, kind));
            }
        }
        self.known.retain(|key, _| found.contains_key(key));
        let mut result = Vec::with_capacity(found.len());
        for (key, (path, kind)) in found {
            let previous = self
                .known
                .get(&key)
                .filter(|watch| watch.path == path && watch.kind == kind);
            let change = if previous.is_some_and(|watch| stamp(&watch.files) == watch.stamp) {
                None
            } else {
                let mut watched = match kind {
                    Kind::Folder => vec![path.clone(), path.join("mod.json")],
                    Kind::Zip => vec![path.clone()],
                };
                let read = match kind {
                    Kind::Folder => read_folder(&path)
                        .map(|found| {
                            found
                                .into_iter()
                                .map(|found| {
                                    for file in found.files {
                                        // Directory timestamps also catch new modules beside existing ones.
                                        watched.extend(
                                            file.ancestors()
                                                .take_while(|part| *part != path)
                                                .map(Path::to_owned),
                                        );
                                    }
                                    found.script
                                })
                                .collect()
                        })
                        .map_err(|error| error.to_string()),
                    Kind::Zip => fs::File::open(&path)
                        .map_err(|error| format!("Cannot read {}: {error}", path.display()))
                        .and_then(|file| {
                            ModBundle::read_any(file).map_err(|error| error.to_string())
                        })
                        .map(ModBundle::into_scripts),
                };
                if read.is_err()
                    && let Some(previous) = previous
                {
                    watched.extend(previous.files.iter().cloned());
                }
                watched.sort_unstable();
                watched.dedup();
                self.known.insert(
                    key.clone(),
                    Watch {
                        path: path.clone(),
                        kind,
                        stamp: stamp(&watched),
                        files: watched,
                    },
                );
                Some(read)
            };
            result.push(Package {
                key,
                path,
                kind,
                change,
            });
        }
        Ok(result)
    }
}

pub(crate) struct Scanner {
    pump: Pump,
    pending: bool,
}

enum Pump {
    Worker {
        requests: Sender<()>,
        results: Receiver<Scan>,
        thread: JoinHandle<()>,
    },
    #[cfg(test)]
    Inline {
        catalog: Catalog,
        result: Option<Scan>,
    },
    Stopped,
}

impl Scanner {
    pub(crate) fn new(
        dir: PathBuf,
        extra: Option<PathBuf>,
        disabled: &Result<BTreeSet<String>, String>,
        #[cfg(test)] inline: bool,
    ) -> (Self, Option<String>) {
        let stopped = Self {
            pump: Pump::Stopped,
            pending: false,
        };
        let Ok(disabled) = disabled else {
            return (stopped, None);
        };
        let mut dirs = vec![dir];
        if let Some(extra) = extra.filter(|extra| extra != &dirs[0]) {
            dirs.push(extra);
        }
        let catalog = Catalog {
            dirs,
            disabled: disabled.iter().map(|name| name.to_lowercase()).collect(),
            known: BTreeMap::new(),
        };
        #[cfg(test)]
        if inline {
            return (
                Self {
                    pump: Pump::Inline {
                        catalog,
                        result: None,
                    },
                    pending: false,
                },
                None,
            );
        }
        let (requests, jobs) = mpsc::channel();
        let (output, results) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("victory-lua-files".into())
            .spawn(move || {
                let mut catalog = catalog;
                while jobs.recv().is_ok() {
                    if output.send(catalog.scan()).is_err() {
                        break;
                    }
                }
            });
        match worker {
            Ok(thread) => (
                Self {
                    pump: Pump::Worker {
                        requests,
                        results,
                        thread,
                    },
                    pending: false,
                },
                None,
            ),
            Err(error) => (
                stopped,
                Some(format!("cannot start Lua package scanner: {error}")),
            ),
        }
    }

    pub(crate) fn request(&mut self) {
        if self.pending {
            return;
        }
        self.pending = match &mut self.pump {
            Pump::Worker { requests, .. } => requests.send(()).is_ok(),
            #[cfg(test)]
            Pump::Inline { catalog, result } => {
                *result = Some(catalog.scan());
                true
            }
            Pump::Stopped => false,
        };
    }

    pub(crate) fn poll(&mut self) -> Option<Scan> {
        if !self.pending {
            return None;
        }
        let scan = match &mut self.pump {
            Pump::Worker { results, .. } => match results.try_recv() {
                Ok(scan) => scan,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => Err("Lua package scanner stopped".into()),
            },
            #[cfg(test)]
            Pump::Inline { result, .. } => result.take()?,
            Pump::Stopped => return None,
        };
        self.pending = false;
        Some(scan)
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        // The companion DLL may unload after shutdown. All worker code must finish first.
        if let Pump::Worker {
            requests, thread, ..
        } = std::mem::replace(&mut self.pump, Pump::Stopped)
        {
            drop(requests);
            let _ = thread.join();
        }
    }
}
