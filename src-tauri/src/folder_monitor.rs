//! Watches the two configured folders and tells the page what changed.

use crate::logger::Logger;
use notify::event::{EventKind, RemoveKind};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

pub const SOURCE_CHANGED: &str = "images:source-changed";
pub const CROPPED_CHANGED: &str = "images:cropped-changed";
pub const IMAGE_WARNING: &str = "images:warning";

/// What the monitor needs from the rest of the app.
pub trait MonitorHost: Send + Sync + 'static {
    /// The screenshot folder and the destination folder.
    fn folders(&self) -> [Option<String>; 2];
    fn send(&self, event: &str, payload: Value);
    /// Forgets cached details of one path, or of everything.
    fn invalidate(&self, changed: Option<&str>);
    /// Looks for folders that were moved. True if one was found again.
    fn recover(&self) -> bool;
    fn logger(&self) -> &Logger;
}

pub struct Timing {
    pub recheck: Duration,
    pub restart: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            recheck: Duration::from_secs(30),
            restart: Duration::from_secs(2),
        }
    }
}

struct State {
    watchers: Vec<RecommendedWatcher>,
    paused: bool,
    /// Increases with every start and stop, so that older watchers and timers know they are finished.
    generation: u64,
}

pub struct FolderMonitor {
    host: Arc<dyn MonitorHost>,
    timing: Timing,
    state: Mutex<State>,
    this: Weak<FolderMonitor>,
}

impl FolderMonitor {
    pub fn new(host: Arc<dyn MonitorHost>, paused: bool, timing: Timing) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            host,
            timing,
            state: Mutex::new(State {
                watchers: Vec::new(),
                paused,
                generation: 0,
            }),
            this: this.clone(),
        })
    }

    pub fn paused(&self) -> bool {
        self.state.lock().unwrap().paused
    }

    pub fn set_paused(&self, paused: bool) {
        self.state.lock().unwrap().paused = paused;
        self.start();
    }

    pub fn stop(&self) {
        let watchers = {
            let mut state = self.state.lock().unwrap();
            state.generation += 1;
            std::mem::take(&mut state.watchers)
        };
        // Closed outside the lock, because closing waits for a callback that may be running.
        drop(watchers);
    }

    /// (Re)starts watching the folders in the current settings.
    pub fn start(&self) {
        self.stop();
        let generation = {
            let state = self.state.lock().unwrap();
            if state.paused {
                return;
            }
            state.generation
        };
        let events = [SOURCE_CHANGED, CROPPED_CHANGED];
        for (folder, event) in self.host.folders().into_iter().zip(events) {
            let Some(folder) = folder.filter(|folder| !folder.is_empty()) else {
                continue;
            };
            match self.watch(&folder, event, generation) {
                Ok(watcher) => {
                    let mut state = self.state.lock().unwrap();
                    if state.generation == generation {
                        state.watchers.push(watcher);
                    }
                }
                Err(error) => self.host.send(
                    IMAGE_WARNING,
                    json!({ "message": format!("Folder is unavailable: {folder}"), "detail": error.to_string() }),
                ),
            }
        }
        self.recheck_regularly(generation);
    }

    fn is_current(&self, generation: u64) -> bool {
        self.state.lock().unwrap().generation == generation
    }

    fn watch(
        &self,
        folder: &str,
        event: &'static str,
        generation: u64,
    ) -> notify::Result<RecommendedWatcher> {
        let this = self.this.clone();
        let root = folder.to_string();
        let mut watcher =
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                let Some(this) = this.upgrade() else { return };
                let failure = match &result {
                    Err(error) => Some(error.to_string()),
                    Ok(change)
                        if change.kind == EventKind::Remove(RemoveKind::Folder)
                            && change.paths.iter().any(|path| path == Path::new(&root)) =>
                    {
                        Some("The folder was removed".to_string())
                    }
                    Ok(_) => None,
                };
                if let Some(failure) = failure {
                    this.failed(&root, &failure, generation);
                } else if let Ok(change) = result {
                    this.changed(&root, event, &change);
                }
            })?;
        watcher.watch(Path::new(folder), RecursiveMode::Recursive)?;
        Ok(watcher)
    }

    fn changed(&self, root: &str, event: &str, change: &notify::Event) {
        if change.paths.is_empty() {
            // Windows lost track of the details: anything may have changed.
            self.host.invalidate(None);
            self.host.send(event, json!({ "path": null }));
        }
        for path in &change.paths {
            self.host.invalidate(Some(&path.to_string_lossy()));
            let relative = path.strip_prefix(root).unwrap_or(path);
            self.host
                .send(event, json!({ "path": relative.to_string_lossy() }));
        }
    }

    fn failed(&self, folder: &str, error: &str, generation: u64) {
        self.host
            .logger()
            .error("watcher.failed", json!({ "path": folder, "error": error }));
        self.host.send(
            IMAGE_WARNING,
            json!({ "message": format!("Folder monitoring stopped for {folder}: {error}") }),
        );
        let this = self.this.clone();
        let delay = self.timing.restart;
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            if let Some(this) = this.upgrade().filter(|this| this.is_current(generation)) {
                this.host.recover();
                this.start();
            }
        });
    }

    /// Some changes are never reported, for example on network drives, so everything is checked again regularly.
    fn recheck_regularly(&self, generation: u64) {
        let this = self.this.clone();
        let delay = self.timing.recheck;
        std::thread::spawn(move || loop {
            std::thread::sleep(delay);
            let Some(this) = this.upgrade().filter(|this| this.is_current(generation)) else {
                return;
            };
            if this.host.recover() {
                this.start();
                return;
            }
            this.host.invalidate(None);
            for event in [SOURCE_CHANGED, CROPPED_CHANGED] {
                this.host.send(event, json!({ "reconcile": true }));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    struct Host {
        folders: [Option<String>; 2],
        sent: Mutex<Vec<(String, Value)>>,
        invalidated: Mutex<Vec<Option<String>>>,
        recovers: AtomicBool,
        logger: Logger,
    }

    impl MonitorHost for Host {
        fn folders(&self) -> [Option<String>; 2] {
            self.folders.clone()
        }
        fn send(&self, event: &str, payload: Value) {
            self.sent.lock().unwrap().push((event.to_string(), payload));
        }
        fn invalidate(&self, changed: Option<&str>) {
            self.invalidated
                .lock()
                .unwrap()
                .push(changed.map(String::from));
        }
        fn recover(&self) -> bool {
            self.recovers.swap(false, Ordering::SeqCst)
        }
        fn logger(&self) -> &Logger {
            &self.logger
        }
    }

    fn setup(recheck: u64) -> (tempfile::TempDir, Arc<Host>, Arc<FolderMonitor>) {
        let directory = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let path = directory.path().join(name);
            fs::create_dir(&path).unwrap();
            Some(path.to_string_lossy().into_owned())
        };
        let host = Arc::new(Host {
            folders: [folder("source"), folder("output")],
            sent: Mutex::default(),
            invalidated: Mutex::default(),
            recovers: AtomicBool::new(false),
            logger: Logger::new(directory.path().join("logs")),
        });
        let timing = Timing {
            recheck: Duration::from_millis(recheck),
            restart: Duration::from_millis(50),
        };
        let monitor = FolderMonitor::new(host.clone(), false, timing);
        (directory, host, monitor)
    }

    fn eventually(check: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if check() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn sent(host: &Host, event: &str, payload: &Value) -> bool {
        host.sent
            .lock()
            .unwrap()
            .iter()
            .any(|(name, value)| name == event && value == payload)
    }

    #[test]
    fn reports_the_exact_changed_path_and_can_pause() {
        let (directory, host, monitor) = setup(60_000);
        monitor.start();
        fs::write(directory.path().join("source/shot.png"), "x").unwrap();
        fs::create_dir(directory.path().join("output/cropped")).unwrap();
        fs::write(directory.path().join("output/cropped/a.png"), "x").unwrap();
        assert!(eventually(|| sent(
            &host,
            SOURCE_CHANGED,
            &json!({ "path": "shot.png" })
        )));
        assert!(eventually(|| sent(
            &host,
            CROPPED_CHANGED,
            &json!({ "path": r"cropped\a.png" })
        )));
        let expected = directory
            .path()
            .join("source")
            .join("shot.png")
            .to_string_lossy()
            .into_owned();
        assert!(host.invalidated.lock().unwrap().contains(&Some(expected)));

        monitor.set_paused(true);
        assert!(monitor.paused());
        std::thread::sleep(Duration::from_millis(200));
        host.sent.lock().unwrap().clear();
        fs::write(directory.path().join("source/second.png"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(host.sent.lock().unwrap().is_empty());

        monitor.set_paused(false);
        fs::write(directory.path().join("source/third.png"), "x").unwrap();
        assert!(eventually(|| sent(
            &host,
            SOURCE_CHANGED,
            &json!({ "path": "third.png" })
        )));
        monitor.stop();
    }

    #[test]
    fn rechecks_everything_regularly() {
        let (_directory, host, monitor) = setup(60);
        monitor.start();
        assert!(eventually(|| sent(
            &host,
            SOURCE_CHANGED,
            &json!({ "reconcile": true })
        )));
        assert!(eventually(|| sent(
            &host,
            CROPPED_CHANGED,
            &json!({ "reconcile": true })
        )));
        assert!(host.invalidated.lock().unwrap().contains(&None));
        monitor.stop();
        std::thread::sleep(Duration::from_millis(100));
        host.sent.lock().unwrap().clear();
        std::thread::sleep(Duration::from_millis(200));
        assert!(host.sent.lock().unwrap().is_empty());
    }

    #[test]
    fn a_removed_folder_is_reported_and_watched_again_once_it_is_back() {
        let (directory, host, monitor) = setup(60_000);
        monitor.start();
        let source = directory.path().join("source");
        fs::remove_dir(&source).unwrap();
        fs::create_dir(&source).ok();
        let warned = || {
            host.sent.lock().unwrap().iter().any(|(event, value)| {
                event == IMAGE_WARNING
                    && value["message"]
                        .as_str()
                        .unwrap()
                        .starts_with("Folder monitoring stopped")
            })
        };
        assert!(eventually(warned));
        fs::create_dir_all(&source).unwrap();
        assert!(eventually(|| {
            let _ = fs::write(source.join("back.png"), format!("{:?}", Instant::now()));
            sent(&host, SOURCE_CHANGED, &json!({ "path": "back.png" }))
        }));
        monitor.stop();
    }

    #[test]
    fn an_unavailable_folder_gives_a_warning() {
        let (directory, host, monitor) = setup(60_000);
        fs::remove_dir(directory.path().join("source")).unwrap();
        monitor.start();
        let sent = host.sent.lock().unwrap();
        assert_eq!(sent[0].0, IMAGE_WARNING);
        assert!(sent[0].1["message"]
            .as_str()
            .unwrap()
            .starts_with("Folder is unavailable"));
    }
}
