//! Brings settings and history over from the Electron version (2.x) the first time this version starts.
//!
//! The old folder is only ever read. The new `config.json` is written last, after every file has been copied, so an
//! import that was interrupted simply starts again.

use crate::crop_transaction::copy_new;
use crate::error::{AppError, Result};
use crate::node_compat::now_iso;
use crate::secrets;
use crate::store::write_atomically;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const COPIED_FOLDERS: [&str; 2] = ["crop-undo", "crop-transactions"];
/// Set when the token could not be carried over, until the user has been told.
pub const TOKEN_NOTICE: &str = "gyazoTokenImportFailed";

#[derive(Debug, PartialEq)]
pub enum Outcome {
    NotNeeded,
    Imported,
}

fn read_object(path: &Path) -> Result<Option<Map<String, Value>>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
        Ok(Value::Object(value)) => Ok(Some(value)),
        _ => Err(format!("{} could not be read", path.display()).into()),
    }
}

/// Copies a folder. Files that an earlier attempt already copied completely are kept.
fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    let entries = match fs::read_dir(from) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    fs::create_dir_all(to)?;
    for entry in entries {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_folder(&entry.path(), &target)?;
        } else if kind.is_file() {
            copy_file(&entry.path(), &target)
                .map_err(|error| AppError::from(format!("{}: {error}", entry.path().display())))?;
        }
    }
    Ok(())
}

fn copy_file(from: &Path, to: &Path) -> Result<()> {
    let original = fs::metadata(from)?;
    if let Ok(copied) = fs::metadata(to) {
        if copied.len() == original.len() && copied.modified()? == original.modified()? {
            return Ok(());
        }
    }
    // Copied under another name first, so that a half-copied file never looks finished.
    let mut partial = to.as_os_str().to_owned();
    partial.push(".importing");
    let partial = Path::new(&partial);
    if partial.exists() {
        fs::remove_file(partial)?;
    }
    copy_new(&from.to_string_lossy(), &partial.to_string_lossy())?;
    fs::rename(partial, to)?;
    Ok(())
}

/// Points a path that led into one of the old folders to the same place in the new one.
fn moved_path(path: &str, batch: &str, new_directory: &str) -> Option<String> {
    let normalized = path.replace('/', r"\");
    COPIED_FOLDERS.iter().find_map(|folder| {
        let inside = format!(r"\{folder}\{batch}\");
        let position = normalized.to_lowercase().rfind(&inside.to_lowercase())?;
        Some(format!("{new_directory}{}", &normalized[position..]))
    })
}

fn move_batch(batch: &mut Value, new_directory: &str) {
    let Some(id) = batch["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(String::from)
    else {
        return;
    };
    let update = |value: Option<&mut Value>| {
        if let Some(value) = value {
            if let Some(moved) = value
                .as_str()
                .and_then(|path| moved_path(path, &id, new_directory))
            {
                *value = moved.into();
            }
        }
    };
    for item in batch
        .get_mut("items")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        update(item.get_mut("backupPath"));
        for output in item
            .get_mut("outputs")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            update(output.get_mut("stagedPath"));
        }
    }
}

/// Changes the token from Electron's encryption to this version's. The rest is kept if that is not possible.
fn convert_token(config: &mut Map<String, Value>, old: &Path) {
    let Some(settings) = config.get_mut("settings").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(saved) = settings.shift_remove("gyazoAccessTokenEncrypted") else {
        return;
    };
    let converted = fs::read_to_string(old.join("Local State"))
        .map_err(AppError::from)
        .and_then(|state| secrets::decrypt_electron(saved.as_str().unwrap_or(""), &state))
        .and_then(|token| secrets::protect(&token));
    match converted {
        Ok(token) => {
            settings.insert("gyazoAccessTokenEncrypted".into(), token.into());
        }
        Err(_) => {
            config.insert(TOKEN_NOTICE.into(), true.into());
        }
    }
}

fn already_set_up(new: &Path) -> bool {
    match read_object(&new.join("config.json")) {
        Ok(Some(config)) => config.contains_key("settings") || config.contains_key("legacyImport"),
        Ok(None) => false,
        // A damaged new file is dealt with when it is opened. It must not be replaced by older data.
        Err(_) => true,
    }
}

/// Finds where the old version really kept its data. Moving Chromium's cache also moved Electron's data folder, so
/// 2.0.2 used a folder inside the cache folder, and releases before that used the old folder itself.
fn data_folder(old: &Path) -> Result<Option<PathBuf>> {
    let mut without_settings = None;
    for folder in [
        old.join("ChromiumCache-v2").join("rpuk-screenshot-cropper"),
        old.to_path_buf(),
    ] {
        if let Some(config) = read_object(&folder.join("config.json"))? {
            if config.contains_key("settings") {
                return Ok(Some(folder));
            }
            without_settings.get_or_insert(folder);
        }
    }
    Ok(without_settings)
}

pub fn import(old: &Path, new: &Path) -> Result<Outcome> {
    if already_set_up(new) {
        return Ok(Outcome::NotNeeded);
    }
    let Some(old) = data_folder(old)? else {
        return Ok(Outcome::NotNeeded);
    };
    fs::create_dir_all(new)?;
    let _lock = wait_for_lock(&new.join("import.lock"))?;
    // Another copy of the app may have finished the import while this one waited.
    if already_set_up(new) {
        return Ok(Outcome::NotNeeded);
    }
    let Some(mut config) = read_object(&old.join("config.json"))? else {
        return Ok(Outcome::NotNeeded);
    };
    for folder in COPIED_FOLDERS {
        copy_folder(&old.join(folder), &new.join(folder))?;
    }
    let new_directory = new.to_string_lossy();
    for batch in config
        .get_mut("cropBatches")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        move_batch(batch, new_directory.trim_end_matches('\\'));
    }
    convert_token(&mut config, &old);
    config.insert(
        "legacyImport".into(),
        json!({ "completedAt": now_iso(), "from": old.to_string_lossy() }),
    );
    write_atomically(
        &new.join("config.json"),
        &serde_json::to_vec_pretty(&config)?,
    )?;
    Ok(Outcome::Imported)
}

/// Opens a file that only one copy of the app can have open. Windows removes it when it is closed.
fn wait_for_lock(path: &Path) -> Result<fs::File> {
    const DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const SHARING_VIOLATION: i32 = 32;
    loop {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(DELETE_ON_CLOSE)
            .access_mode(0x4000_0000 | 0x0001_0000)
            .open(path);
        match lock {
            Err(error)
                if error.raw_os_error() == Some(SHARING_VIOLATION)
                    || error.kind() == ErrorKind::PermissionDenied =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            other => return Ok(other?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crop_transaction::{CropTransactions, Tools};
    use crate::secrets::tests::electron_secret;
    use crate::store::Store;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const NESTED: &str = "rpuk-screenshot-cropper/ChromiumCache-v2/rpuk-screenshot-cropper";

    struct Setup {
        directory: tempfile::TempDir,
        /// The folder to import from.
        root: PathBuf,
        /// The folder inside it that holds the data.
        old: PathBuf,
        new: PathBuf,
    }

    fn setup(status: &str, token: &str) -> Setup {
        setup_in(NESTED, status, token)
    }

    fn setup_in(folder: &str, status: &str, token: &str) -> Setup {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("rpuk-screenshot-cropper");
        let old = directory.path().join(folder);
        let new = directory.path().join("com.rpuk.screenshotcropper");
        let (saved, state) = electron_secret(token);
        for (path, contents) in [
            ("crop-undo/1-abc/shot.png", "original"),
            (
                "crop-transactions/1-abc/cropped/14-09-26/cropped_shot.png",
                "staged",
            ),
            ("thumbnail-cache/a.webp", "cache"),
            ("Cache/data", "browser"),
            ("Local State", state.as_str()),
        ] {
            let path = old.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        let text = |path: PathBuf| path.to_string_lossy().replace('/', r"\");
        let output = directory
            .path()
            .join(r"output\cropped\14-09-26\cropped_shot.png");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        fs::write(&output, "cropped").unwrap();
        let config = json!({
            "settings": { "screenshotFolderPath": text(directory.path().join("input")), "destinationFolderPath": text(directory.path().join("output")), "keepOriginalImage": false, "gyazoAccessTokenEncrypted": saved, "cropInsets": { "top": 36, "right": 0, "bottom": 53, "left": 0 } },
            "favouriteImages": { "id": { "folder": "14-09-26", "filename": "cropped_shot.png" } },
            "cropBatches": [{ "id": "1-abc", "createdAt": "2026-09-14T10:00:00.000Z", "status": status, "errors": [], "items": [{
                "filename": "shot.png", "sourcePath": text(directory.path().join("input").join("shot.png")), "backupPath": text(old.join("crop-undo/1-abc/shot.png")), "folder": "14-09-26",
                "outputs": [{ "kind": "cropped", "stagedPath": text(old.join("crop-transactions/1-abc/cropped/14-09-26/cropped_shot.png")), "outputPath": text(output.clone()) }],
                "committedOutputs": [text(output)],
            }] }],
        });
        fs::write(old.join("config.json"), config.to_string()).unwrap();
        Setup {
            directory,
            root,
            old,
            new,
        }
    }

    fn contents(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(directory).unwrap().flatten() {
            if entry.path().is_dir() {
                files.extend(contents(&entry.path()));
            } else {
                files.insert(entry.path(), fs::read(entry.path()).unwrap());
            }
        }
        files
    }

    fn service(new: &Path) -> (Arc<Store>, CropTransactions) {
        let store = Arc::new(Store::open(new.join("config.json")).unwrap());
        let tools = Tools {
            dimensions: Box::new(|_| Ok((1, 1))),
            crop: Box::new(|_, _, _| Ok(())),
            trash: Box::new(|path| Ok(fs::remove_file(path)?)),
        };
        (
            store.clone(),
            CropTransactions::new(store, &new.to_string_lossy(), tools),
        )
    }

    #[test]
    fn undo_still_works_once_the_old_folder_is_gone() {
        let setup = setup("complete", "tökén");
        let before = contents(&setup.root);
        assert_eq!(import(&setup.root, &setup.new).unwrap(), Outcome::Imported);
        assert_eq!(contents(&setup.root), before);
        assert!(!setup.new.join("thumbnail-cache").exists());
        assert!(!setup.new.join("Cache").exists());
        assert!(!setup.new.join("import.lock").exists());

        fs::rename(&setup.root, setup.directory.path().join("gone")).unwrap();
        let (store, crops) = service(&setup.new);
        let token = store.object("settings")["gyazoAccessTokenEncrypted"].clone();
        assert_eq!(
            secrets::unprotect(token.as_str().unwrap()).unwrap(),
            "tökén"
        );
        assert!(store.get(TOKEN_NOTICE).is_none());
        assert_eq!(store.object("favouriteImages")["id"]["folder"], "14-09-26");
        let saved = fs::read_to_string(setup.new.join("config.json")).unwrap();
        assert_eq!(
            saved
                .lines()
                .filter(|line| line.contains("rpuk-screenshot-cropper"))
                .count(),
            1,
            "only legacyImport.from may name the old folder"
        );
        assert_eq!(crops.undo(None).unwrap()["success"], true);
        assert_eq!(
            fs::read_to_string(setup.directory.path().join("input/shot.png")).unwrap(),
            "original"
        );
    }

    #[test]
    fn data_from_before_the_folder_moved_is_found() {
        let setup = setup_in("rpuk-screenshot-cropper", "complete", "x");
        assert_eq!(import(&setup.root, &setup.new).unwrap(), Outcome::Imported);
        let (store, crops) = service(&setup.new);
        assert!(store
            .object("settings")
            .contains_key("gyazoAccessTokenEncrypted"));
        assert_eq!(crops.undo(None).unwrap()["success"], true);
    }

    #[test]
    fn the_folder_that_was_used_last_wins() {
        let setup = setup("complete", "x");
        let older = setup.root.join("config.json");
        fs::write(&older, r#"{"settings":{"keepOriginalImage":true}}"#).unwrap();
        import(&setup.root, &setup.new).unwrap();
        assert_eq!(
            service(&setup.new).0.object("settings")["keepOriginalImage"],
            false
        );

        // Unless the later one was never set up.
        fs::remove_dir_all(&setup.new).unwrap();
        fs::write(setup.old.join("config.json"), "{}").unwrap();
        import(&setup.root, &setup.new).unwrap();
        assert_eq!(
            service(&setup.new).0.object("settings")["keepOriginalImage"],
            true
        );
    }

    #[test]
    fn a_crop_interrupted_in_the_old_version_is_rescued() {
        let setup = setup("committing", "x");
        import(&setup.root, &setup.new).unwrap();
        fs::rename(&setup.root, setup.directory.path().join("gone")).unwrap();
        let (_, crops) = service(&setup.new);
        let (recovered, errors) = crops.recover().unwrap();
        assert_eq!((recovered.len(), errors.len()), (1, 0));
        assert_eq!(
            fs::read_to_string(setup.directory.path().join("input/shot.png")).unwrap(),
            "original"
        );
        assert!(!setup
            .directory
            .path()
            .join("output/cropped/14-09-26/cropped_shot.png")
            .exists());
    }

    #[test]
    fn an_interrupted_import_starts_again() {
        let setup = setup("complete", "x");
        // The backup is locked, so copying stops halfway through.
        let backup = setup.old.join("crop-undo/1-abc/shot.png");
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&backup)
            .unwrap();
        assert!(import(&setup.root, &setup.new).is_err());
        assert!(!setup.new.join("config.json").exists());
        // What a crash can leave behind: a partial copy, and a wrong file under the final name.
        fs::create_dir_all(setup.new.join("crop-undo/1-abc")).unwrap();
        fs::write(setup.new.join("crop-undo/1-abc/shot.png.importing"), "ori").unwrap();
        fs::write(setup.new.join("crop-undo/1-abc/shot.png"), "or").unwrap();
        // Preferences saved without settings do not count as set up.
        fs::write(
            setup.new.join("config.json"),
            r#"{"walkthroughComplete":true}"#,
        )
        .unwrap();
        drop(locked);
        assert_eq!(import(&setup.root, &setup.new).unwrap(), Outcome::Imported);
        assert_eq!(
            fs::read_to_string(setup.new.join("crop-undo/1-abc/shot.png")).unwrap(),
            "original"
        );
        assert!(!setup
            .new
            .join("crop-undo/1-abc/shot.png.importing")
            .exists());
    }

    #[test]
    fn existing_settings_are_never_replaced() {
        let setup = setup("complete", "x");
        fs::create_dir_all(&setup.new).unwrap();
        for existing in [r#"{"settings":{}}"#, r#"{"legacyImport":{}}"#, "{ damaged"] {
            fs::write(setup.new.join("config.json"), existing).unwrap();
            assert_eq!(import(&setup.root, &setup.new).unwrap(), Outcome::NotNeeded);
            assert_eq!(
                fs::read_to_string(setup.new.join("config.json")).unwrap(),
                existing
            );
        }
    }

    #[test]
    fn nothing_happens_without_old_settings() {
        let directory = tempfile::tempdir().unwrap();
        let new = directory.path().join("new");
        assert_eq!(
            import(&directory.path().join("old"), &new).unwrap(),
            Outcome::NotNeeded
        );
        assert!(!new.exists());
    }

    #[test]
    fn an_unreadable_token_does_not_stop_the_rest() {
        let setup = setup("complete", "x");
        fs::remove_file(setup.old.join("Local State")).unwrap();
        assert_eq!(import(&setup.root, &setup.new).unwrap(), Outcome::Imported);
        let (store, _) = service(&setup.new);
        assert!(!store
            .object("settings")
            .contains_key("gyazoAccessTokenEncrypted"));
        assert_eq!(store.object("settings")["keepOriginalImage"], false);
        assert_eq!(store.get(TOKEN_NOTICE), Some(json!(true)));
    }

    #[test]
    fn two_copies_starting_together_import_once() {
        let setup = setup("complete", "x");
        let results: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| import(&setup.root, &setup.new).unwrap()))
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        });
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == Outcome::Imported)
                .count(),
            1
        );
    }
}
