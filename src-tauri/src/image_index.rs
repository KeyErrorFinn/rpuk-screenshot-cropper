//! Gives each image a lasting ID that survives renames. Favourites, tags and upload history are saved under it.

use crate::error::Result;
use crate::node_compat::{js_file_number, js_number, json_number, now_ms, stat, Stats};
use crate::pipeline::sha256_hex;
use crate::store::Store;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;

#[derive(Clone, Debug, PartialEq)]
pub struct ImageRecord {
    pub id: String,
    pub size: u64,
    pub mtime_ms: f64,
    pub width: u32,
    pub height: u32,
}

#[derive(Default)]
struct Index {
    records: Map<String, Value>,
    paths: Map<String, Value>,
    file_keys: Map<String, Value>,
    verified: HashSet<String>,
    dirty: bool,
    scheduled: bool,
}

pub struct ImageIndex {
    store: Arc<Store>,
    index: Mutex<Index>,
    persist_delay: Duration,
}

fn file_identity(path: &str, stats: &Stats) -> String {
    let created = js_number(stats.birthtime_ms);
    if stats.ino != 0 {
        return format!(
            "{}:{}:{created}",
            js_file_number(stats.dev),
            js_file_number(stats.ino)
        );
    }
    format!("{path}:{created}:{}", js_number(stats.size as f64))
}

fn record_of(value: &Value) -> Option<ImageRecord> {
    Some(ImageRecord {
        id: value.get("id")?.as_str()?.to_string(),
        size: value.get("size")?.as_f64()? as u64,
        mtime_ms: value.get("mtimeMs")?.as_f64()?,
        width: value.get("width")?.as_u64()? as u32,
        height: value.get("height")?.as_u64()? as u32,
    })
}

fn last_seen(value: &Value) -> i64 {
    value
        .get("lastSeenAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0) as i64
}

impl ImageIndex {
    pub fn new(store: Arc<Store>, persist_delay: Duration) -> Self {
        let mut saved = store.object("imageIndex");
        let mut take = |key: &str| match saved.remove(key) {
            Some(Value::Object(value)) => value,
            _ => Map::new(),
        };
        let index = Mutex::new(Index {
            records: take("records"),
            paths: take("paths"),
            file_keys: take("fileKeys"),
            ..Index::default()
        });
        Self {
            store,
            index,
            persist_delay,
        }
    }

    pub fn metadata(
        self: &Arc<Self>,
        path: &str,
        load: impl FnOnce() -> Result<(u32, u32)>,
    ) -> Result<ImageRecord> {
        {
            let index = self.index.lock().unwrap();
            if index.verified.contains(path) {
                if let Some(record) = index.known(path) {
                    return Ok(record);
                }
            }
        }
        let stats = stat(Path::new(path))?;
        let key = file_identity(path, &stats);
        let mut index = self.index.lock().unwrap();
        let known = index.known(path);
        if let Some(record) = known
            .as_ref()
            .filter(|record| record.size == stats.size && record.mtime_ms == stats.mtime_ms)
        {
            let changed = index.confirm(path, &record.id, &key);
            self.schedule(index, changed);
            return Ok(record.clone());
        }

        let id = index
            .file_keys
            .get(&key)
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| known.map(|record| record.id))
            .unwrap_or_else(|| sha256_hex(&format!("file:{key}")));
        let saved_size = index
            .records
            .get(&id)
            .and_then(record_of)
            .filter(|record| record.width > 0 && record.height > 0);
        let (width, height) = match saved_size {
            Some(record) => (record.width, record.height),
            None => {
                // Reading the image takes a while, so other images must not wait for it.
                drop(index);
                let size = load()?;
                index = self.index.lock().unwrap();
                size
            }
        };
        let previous = index
            .records
            .get(&id)
            .and_then(|record| record.get("path"))
            .and_then(Value::as_str)
            .map(String::from);
        if let Some(previous) = previous.filter(|previous| previous != path) {
            if index.paths.get(&previous).and_then(Value::as_str) == Some(&id) {
                index.paths.shift_remove(&previous);
            }
        }
        index.records.insert(
            id.clone(),
            json!({
                "id": id, "fileKey": key, "path": path, "size": stats.size, "mtimeMs": json_number(stats.mtime_ms),
                "width": width, "height": height, "lastSeenAt": now_ms(),
            }),
        );
        index.paths.insert(path.to_string(), id.clone().into());
        index.file_keys.insert(key, id.clone().into());
        index.verified.insert(path.to_string());
        self.schedule(index, true);
        Ok(ImageRecord {
            id,
            size: stats.size,
            mtime_ms: stats.mtime_ms,
            width,
            height,
        })
    }

    /// What is already known about a file, without touching the disk.
    pub fn peek(self: &Arc<Self>, path: &str) -> Option<ImageRecord> {
        let mut index = self.index.lock().unwrap();
        let record = index.known(path)?;
        let saved = index.records.get_mut(&record.id)?;
        let old = now_ms() - last_seen(saved) > DAY;
        if old {
            saved["lastSeenAt"] = now_ms().into();
        }
        self.schedule(index, old);
        Some(record)
    }

    /// Checks files again on their next use: one file, everything in one folder, or all of them.
    pub fn invalidate(&self, changed: Option<&str>) {
        let mut index = self.index.lock().unwrap();
        match changed {
            None => index.verified.clear(),
            Some(changed) => index.verified.retain(|path| {
                !path
                    .strip_prefix(changed)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(['\\', '/']))
            }),
        }
    }

    /// Forgets images that have not been seen for 45 days.
    pub fn cleanup(self: &Arc<Self>) {
        let cutoff = now_ms() - 45 * DAY;
        let mut index = self.index.lock().unwrap();
        let expired: HashSet<String> = index
            .records
            .iter()
            .filter(|(_, record)| last_seen(record) < cutoff)
            .map(|(id, _)| id.clone())
            .collect();
        if expired.is_empty() {
            return;
        }
        let kept = |id: &Value| !id.as_str().is_some_and(|id| expired.contains(id));
        index.records.retain(|id, _| !expired.contains(id));
        index.paths.retain(|_, id| kept(id));
        index.file_keys.retain(|_, id| kept(id));
        self.schedule(index, true);
    }

    /// Saves soon, so that a scan of many images causes one write.
    fn schedule(self: &Arc<Self>, mut index: std::sync::MutexGuard<'_, Index>, changed: bool) {
        if !changed {
            return;
        }
        index.dirty = true;
        if std::mem::replace(&mut index.scheduled, true) {
            return;
        }
        drop(index);
        let this = Arc::downgrade(self);
        let delay = self.persist_delay;
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            if let Some(this) = this.upgrade() {
                this.flush();
            }
        });
    }

    pub fn flush(&self) {
        let value = {
            let mut index = self.index.lock().unwrap();
            index.scheduled = false;
            if !std::mem::take(&mut index.dirty) {
                return;
            }
            json!({ "records": index.records, "paths": index.paths, "fileKeys": index.file_keys })
        };
        if self.store.set("imageIndex", value).is_err() {
            self.index.lock().unwrap().dirty = true;
        }
    }
}

impl Index {
    fn known(&self, path: &str) -> Option<ImageRecord> {
        let id = self.paths.get(path)?.as_str()?;
        self.records.get(id).and_then(record_of)
    }

    fn confirm(&mut self, path: &str, id: &str, key: &str) -> bool {
        self.verified.insert(path.to_string());
        let mut changed = false;
        if let Some(record) = self.records.get_mut(id) {
            if record.get("fileKey").and_then(Value::as_str) != Some(key) {
                record["fileKey"] = key.into();
                changed = true;
            }
            if now_ms() - last_seen(record) > HOUR {
                record["lastSeenAt"] = now_ms().into();
                changed = true;
            }
        }
        if self.file_keys.get(key).and_then(Value::as_str) != Some(id) {
            self.file_keys.insert(key.to_string(), id.into());
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Setup {
        directory: tempfile::TempDir,
        store: Arc<Store>,
        index: Arc<ImageIndex>,
    }

    fn setup(delay_ms: u64) -> Setup {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(directory.path().join("config.json")).unwrap());
        let index = Arc::new(ImageIndex::new(
            store.clone(),
            Duration::from_millis(delay_ms),
        ));
        Setup {
            directory,
            store,
            index,
        }
    }

    impl Setup {
        fn file(&self, name: &str) -> String {
            let path = self.directory.path().join(name);
            if !path.exists() {
                fs::write(&path, name).unwrap();
            }
            path.to_string_lossy().into_owned()
        }
    }

    #[test]
    fn identity_survives_a_rename_and_cached_dimensions_avoid_reading_again() {
        let setup = setup(60_000);
        let first_path = setup.file("first.png");
        let first = setup
            .index
            .metadata(&first_path, || Ok((1920, 1080)))
            .unwrap();
        setup
            .index
            .metadata(&first_path, || panic!("cached"))
            .unwrap();
        let second_path = setup.directory.path().join("renamed.png");
        fs::rename(&first_path, &second_path).unwrap();
        let moved = setup
            .index
            .metadata(&second_path.to_string_lossy(), || panic!("cached"))
            .unwrap();
        assert_eq!(first.id, moved.id);
        assert_eq!(moved.width, 1920);
        assert!(setup.index.peek(&first_path).is_none());
    }

    #[test]
    fn files_are_checked_again_only_after_a_change_is_reported() {
        let setup = setup(60_000);
        let path = setup.file("shot.png");
        let before = setup.index.metadata(&path, || Ok((100, 50))).unwrap();
        fs::write(&path, "longer contents").unwrap();
        assert_eq!(setup.index.metadata(&path, || panic!()).unwrap(), before);
        setup
            .index
            .invalidate(Some(&setup.directory.path().to_string_lossy()));
        let after = setup.index.metadata(&path, || panic!()).unwrap();
        assert_eq!(after.size, 15);
        assert_eq!(after.id, before.id);
    }

    #[test]
    fn a_scan_causes_one_write_and_is_read_back() {
        let setup = setup(60_000);
        let paths: Vec<_> = (0..20)
            .map(|index| setup.file(&format!("{index}.png")))
            .collect();
        for path in &paths {
            setup.index.metadata(path, || Ok((100, 50))).unwrap();
        }
        assert!(setup.store.get("imageIndex").is_none());
        setup.index.flush();
        assert_eq!(
            setup.store.object("imageIndex")["records"]
                .as_object()
                .unwrap()
                .len(),
            20
        );
        let reopened = Arc::new(ImageIndex::new(setup.store.clone(), Duration::ZERO));
        assert_eq!(reopened.peek(&paths[3]), setup.index.peek(&paths[3]));
        reopened
            .metadata(&paths[3], || panic!("dimensions are saved"))
            .unwrap();
    }

    #[test]
    fn images_unseen_for_45_days_are_forgotten() {
        let setup = setup(60_000);
        let (old, recent) = (setup.file("old.png"), setup.file("recent.png"));
        let id = setup.index.metadata(&old, || Ok((1, 1))).unwrap().id;
        setup.index.metadata(&recent, || Ok((1, 1))).unwrap();
        setup.index.index.lock().unwrap().records[&id]["lastSeenAt"] = (now_ms() - 46 * DAY).into();
        setup.index.cleanup();
        let index = setup.index.index.lock().unwrap();
        assert_eq!(
            (
                index.records.len(),
                index.paths.len(),
                index.file_keys.len()
            ),
            (1, 1, 1)
        );
    }

    /// The ID is computed by the code of the Electron version, run by Node on the same file.
    #[test]
    fn ids_match_the_electron_version() {
        let setup = setup(60_000);
        let path = setup.file("shot.png");
        let script = "const s=require('fs').statSync(process.argv[1]);const v=x=>String(x??0);const k=v(s.ino)!=='0'?`${v(s.dev)}:${v(s.ino)}:${v(s.birthtimeMs)}`:`${process.argv[1]}:${v(s.birthtimeMs)}:${v(s.size)}`;const h=t=>require('crypto').createHash('sha256').update(t).digest('hex');console.log(h(`file:${k}`));console.log(h(`${process.argv[1]}\\0${s.size}\\0${s.mtimeMs}`))";
        let output = std::process::Command::new("node")
            .args(["-e", script, &path])
            .output()
            .unwrap();
        let output = String::from_utf8(output.stdout).unwrap();
        let mut lines = output.lines();
        let record = setup.index.metadata(&path, || Ok((1, 1))).unwrap();
        assert_eq!(lines.next(), Some(record.id.as_str()));
        let legacy = crate::pipeline::cache_key(&path, record.size, record.mtime_ms);
        assert_eq!(lines.next(), Some(legacy.as_str()));
    }

    #[test]
    fn a_file_without_an_index_number_uses_its_path() {
        let stats = Stats {
            dev: 1,
            ino: 0,
            size: 5,
            mtime_ms: 2.0,
            birthtime_ms: 3.5,
            is_directory: false,
        };
        assert_eq!(file_identity(r"C:\a.png", &stats), r"C:\a.png:3.5:5");
    }
}
