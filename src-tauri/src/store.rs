//! Settings and history in one JSON file, with the same keys electron-store used.

use crate::error::{AppError, Result};
use serde_json::{Map, Value};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

type Stamp = Option<(SystemTime, u64)>;

struct Cached {
    stamp: Stamp,
    values: Map<String, Value>,
}

pub struct Store {
    path: PathBuf,
    cached: Mutex<Cached>,
}

/// Writes to a temporary file in the same folder and renames it, so a crash never leaves half a file.
pub fn write_atomically(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!(
        "{}-{:08x}.tmp",
        std::process::id(),
        fastrand::u32(..)
    ));
    let written = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()
    })();
    let result = written.and_then(|()| {
        // Antivirus and indexing tools can hold the old file for a moment.
        let mut attempt = 0;
        loop {
            match fs::rename(&temporary, path) {
                Err(error) if error.kind() == ErrorKind::PermissionDenied && attempt < 20 => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(25));
                }
                other => return other,
            }
        }
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn stamp(path: &Path) -> Stamp {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

fn read_values(path: &Path) -> Result<Map<String, Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(error.into()),
    };
    match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
        Ok(Value::Object(values)) => Ok(values),
        _ => Err(AppError::new(
            format!("{} is damaged and could not be read", path.display()),
            "INVALID_STORE",
        )),
    }
}

impl Store {
    /// Opens the file, or starts empty when there is none. A damaged file is kept under another name.
    pub fn open(path: PathBuf) -> Result<Self> {
        let values = match read_values(&path) {
            Err(error) if error.code == "INVALID_STORE" => {
                let kept =
                    path.with_extension(format!("damaged-{}.json", crate::node_compat::now_ms()));
                fs::rename(&path, kept)?;
                Map::new()
            }
            other => other?,
        };
        let cached = Mutex::new(Cached {
            stamp: stamp(&path),
            values,
        });
        Ok(Self { path, cached })
    }

    /// Runs `action` on the current values. The file is read again if another copy of the app has changed it.
    fn with<T>(&self, action: impl FnOnce(&mut Map<String, Value>) -> (T, bool)) -> Result<T> {
        let mut cached = self
            .cached
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let current = stamp(&self.path);
        if current != cached.stamp {
            if let Ok(values) = read_values(&self.path) {
                cached.values = values;
                cached.stamp = current;
            }
        }
        let (result, changed) = action(&mut cached.values);
        if changed {
            let text = serde_json::to_vec_pretty(&cached.values)?;
            write_atomically(&self.path, &text)?;
            cached.stamp = stamp(&self.path);
        }
        Ok(result)
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.with(|values| (values.get(key).cloned(), false))
            .ok()
            .flatten()
    }

    pub fn set(&self, key: &str, value: Value) -> Result<()> {
        self.with(|values| (values.insert(key.to_string(), value), true))
            .map(|_| ())
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        self.with(|values| {
            let removed = values.shift_remove(key).is_some();
            ((), removed)
        })
    }

    pub fn object(&self, key: &str) -> Map<String, Value> {
        match self.get(key) {
            Some(Value::Object(value)) => value,
            _ => Map::new(),
        }
    }

    pub fn array(&self, key: &str) -> Vec<Value> {
        match self.get(key) {
            Some(Value::Array(value)) => value,
            _ => Vec::new(),
        }
    }

    /// Changes one object without losing changes made to it at the same time elsewhere.
    pub fn update_object<T>(
        &self,
        key: &str,
        change: impl FnOnce(&mut Map<String, Value>) -> T,
    ) -> Result<T> {
        self.with(|values| {
            let entry = values
                .entry(key.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            (change(entry.as_object_mut().expect("object")), true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_survive_reopening_and_no_temporary_file_is_left() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        let store = Store::open(path.clone()).unwrap();
        store.set("settings", json!({ "b": 1, "a": 1.5 })).unwrap();
        store.set("gone", json!(true)).unwrap();
        store.delete("gone").unwrap();
        let reopened = Store::open(path).unwrap();
        assert_eq!(reopened.get("settings"), Some(json!({ "b": 1, "a": 1.5 })));
        assert_eq!(reopened.get("gone"), None);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_second_copy_of_the_app_does_not_overwrite_other_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        let first = Store::open(path.clone()).unwrap();
        let second = Store::open(path).unwrap();
        first.set("one", json!(1)).unwrap();
        second.set("two", json!("second")).unwrap();
        assert_eq!(first.get("two"), Some(json!("second")));
        assert_eq!(second.get("one"), Some(json!(1)));
    }

    #[test]
    fn a_damaged_file_is_kept_instead_of_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        fs::write(&path, "{ not json").unwrap();
        let store = Store::open(path).unwrap();
        store.set("one", json!(1)).unwrap();
        let kept = fs::read_dir(directory.path())
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().contains("damaged"))
            .unwrap();
        assert_eq!(fs::read_to_string(kept.path()).unwrap(), "{ not json");
    }
}
