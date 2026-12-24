//! Crops a batch without ever putting the originals at risk. Each step is saved before the next one starts, so a batch
//! that was interrupted can be finished off or taken back the next time the app opens.
//!
//! planned -> backed-up -> staged -> committing -> complete

use crate::crop_settings::{crop_region, insets_for_resolution, Region};
use crate::error::{AppError, Result};
use crate::node_compat::{basename, dirname, extname, join, local_date, now_iso, now_ms, stat};
use crate::pipeline::try_map_concurrent;
use crate::store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::CopyFileW;

const HISTORY_LIMIT: usize = 10;
const ACTIVE_STATES: [&str; 4] = ["planned", "backed-up", "staged", "committing"];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Batch {
    id: String,
    #[serde(default)]
    created_at: Value,
    status: String,
    #[serde(default)]
    items: Vec<Item>,
    #[serde(default)]
    errors: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completed_at: Option<String>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    filename: String,
    source_path: String,
    backup_path: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    metadata: Value,
    /// Objects with `kind`, `stagedPath` and `outputPath`. Very old batches have plain paths.
    #[serde(default)]
    outputs: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    committed_outputs: Option<Vec<String>>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Item {
    fn committed(&self) -> Vec<String> {
        self.committed_outputs.clone().unwrap_or_else(|| {
            let plain = self.outputs.iter().filter_map(Value::as_str);
            plain.map(String::from).collect()
        })
    }
}

type Dimensions = Box<dyn Fn(&Path) -> Result<(u32, u32)> + Send + Sync>;
type Crop = Box<dyn Fn(&Path, Region, &Path) -> Result<()> + Send + Sync>;
type Trash = Box<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// The outside work, replaceable in tests.
pub struct Tools {
    pub dimensions: Dimensions,
    pub crop: Crop,
    pub trash: Trash,
}

pub struct CropRequest {
    pub input_path: String,
    pub output_path: String,
    pub keep_original_image: bool,
    pub filenames: Vec<String>,
    pub configuration: Value,
}

pub struct CropTransactions {
    store: Arc<Store>,
    transaction_root: String,
    undo_root: String,
    tools: Tools,
    /// One crop, undo or recovery at a time, because each rewrites the history.
    running: Mutex<()>,
}

fn wide(path: &str) -> Vec<u16> {
    // Long paths need the \\?\ form, which std adds by itself but the plain Windows call does not.
    let path = if path.len() < 240 || path.starts_with(r"\\?\") {
        path.to_string()
    } else if let Some(share) = path.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{share}")
    } else {
        format!(r"\\?\{path}")
    };
    Path::new(&path)
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect()
}

/// Copies a file with its dates, and fails if the target exists.
pub fn copy_new(source: &str, target: &str) -> Result<()> {
    let (from, to) = (wide(source), wide(target));
    // SAFETY: both strings end in a null and outlive the call.
    unsafe { CopyFileW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), true) }
        .map_err(|error| AppError::from(format!("{}: {source} -> {target}", error.message())))
}

fn exists(path: &str) -> Result<bool> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The wanted path, or `name (2).ext`, `name (3).ext` and so on when it is taken.
pub fn choose_available_path(desired: &str, reserved: &mut HashSet<String>) -> Result<String> {
    let extension = extname(desired);
    let stem = &desired[..desired.len() - extension.len()];
    for sequence in 1..10000 {
        let candidate = if sequence == 1 {
            desired.to_string()
        } else {
            format!("{stem} ({sequence}){extension}")
        };
        if !reserved.contains(&candidate.to_lowercase()) && !exists(&candidate)? {
            reserved.insert(candidate.to_lowercase());
            return Ok(candidate);
        }
    }
    Err(format!("Could not reserve an output name for {}", basename(desired)).into())
}

fn failure(filename: &str, operation: &str, error: &AppError) -> Value {
    json!({ "filename": filename, "operation": operation, "error": error.message })
}

fn remove_directory(path: &str) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn status_of(batch: &Value) -> &str {
    batch.get("status").and_then(Value::as_str).unwrap_or("")
}

/// Which file a step failed on.
struct Failed {
    filename: String,
    error: AppError,
}

fn on(filename: &str) -> impl Fn(AppError) -> Failed + '_ {
    move |error| Failed {
        filename: filename.to_string(),
        error,
    }
}

impl CropTransactions {
    pub fn new(store: Arc<Store>, data_directory: &str, tools: Tools) -> Self {
        Self {
            store,
            transaction_root: join(data_directory, "crop-transactions"),
            undo_root: join(data_directory, "crop-undo"),
            tools,
            running: Mutex::new(()),
        }
    }

    fn batches(&self) -> Vec<Value> {
        self.store.array("cropBatches")
    }

    fn save(&self, batches: &[Value]) -> Result<()> {
        self.store
            .set("cropBatches", Value::Array(batches.to_vec()))
    }

    fn save_batch(&self, batches: &mut [Value], position: usize, batch: &Batch) -> Result<()> {
        batches[position] = serde_json::to_value(batch)?;
        self.save(batches)
    }

    /// Puts missing originals back and moves the files this batch had already written to the Recycle Bin.
    fn rollback(&self, batch: &mut Batch) -> Vec<Value> {
        let mut errors = Vec::new();
        for item in &batch.items {
            let restored = exists(&item.source_path).and_then(|present| {
                if present {
                    return Ok(());
                }
                fs::create_dir_all(dirname(&item.source_path))?;
                copy_new(&item.backup_path, &item.source_path)
            });
            if let Err(error) = restored {
                errors.push(failure(
                    basename(&item.source_path),
                    "restore-source",
                    &error,
                ));
            }
            errors.extend(self.trash_outputs(item));
        }
        batch.status = if errors.is_empty() {
            "recovered"
        } else {
            "recovery-failed"
        }
        .into();
        batch.errors.clone_from(&errors);
        if errors.is_empty() {
            let _ = remove_directory(&join(&self.undo_root, &batch.id));
        }
        errors
    }

    fn trash_outputs(&self, item: &Item) -> Vec<Value> {
        let mut errors = Vec::new();
        for output in item.committed() {
            let removed = exists(&output).and_then(|present| {
                if present {
                    (self.tools.trash)(&output)
                } else {
                    Ok(())
                }
            });
            if let Err(error) = removed {
                errors.push(failure(basename(&output), "remove-output", &error));
            }
        }
        errors
    }

    pub fn crop(&self, request: &CropRequest, progress: &(dyn Fn(f64) + Sync)) -> Result<Value> {
        let _running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let suffix: String =
            std::iter::repeat_with(|| fastrand::alphanumeric().to_ascii_lowercase())
                .take(6)
                .collect();
        let id = format!("{}-{suffix}", now_ms());
        let mut batch = Batch {
            id: id.clone(),
            created_at: now_iso().into(),
            status: "planned".into(),
            items: Vec::new(),
            errors: Vec::new(),
            completed_at: None,
            other: Map::new(),
        };
        let previous = self.batches();
        let mut batches = vec![serde_json::to_value(&batch)?];
        batches.extend(previous.iter().take(HISTORY_LIMIT - 1).cloned());
        self.save(&batches)?;

        let staging = join(&self.transaction_root, &id);
        let result = self.run(request, &mut batch, &mut batches, &staging, progress);
        let Err(Failed { filename, error }) = result else {
            let _ = remove_directory(&staging);
            for expired in previous.iter().skip(HISTORY_LIMIT - 1) {
                if let Some(expired) = expired.get("id").and_then(Value::as_str) {
                    let _ = remove_directory(&join(&self.undo_root, expired));
                }
            }
            let images: Vec<Value> = batch
                .items
                .iter()
                .map(|item| json!({ "folder": item.folder, "name": basename(output_path(&item.outputs[0])) }))
                .collect();
            return Ok(json!({ "success": true, "batchId": id, "croppedImages": images }));
        };

        let mut errors = vec![failure(&filename, &batch.status, &error)];
        if batch.status == "committing" {
            errors.extend(self.rollback(&mut batch));
        } else {
            batch.status = "failed".into();
            if let Err(error) = remove_directory(&join(&self.undo_root, &id)) {
                errors.push(failure(&filename, "cleanup-backup", &error));
            }
        }
        batch.errors.clone_from(&errors);
        self.save_batch(&mut batches, 0, &batch)?;
        let _ = remove_directory(&staging);
        Ok(json!({ "success": false, "batchId": id, "errors": errors }))
    }

    fn run(
        &self,
        request: &CropRequest,
        batch: &mut Batch,
        batches: &mut [Value],
        staging: &str,
        progress: &(dyn Fn(f64) + Sync),
    ) -> std::result::Result<(), Failed> {
        let mut reserved = HashSet::new();
        for filename in &request.filenames {
            let item = self.plan(request, filename, &batch.id, staging, &mut reserved);
            batch.items.push(item.map_err(on(filename))?);
        }
        let first = request.filenames.first().map_or("", String::as_str);
        self.save_batch(batches, 0, batch).map_err(on(first))?;

        for item in &batch.items {
            fs::create_dir_all(dirname(&item.backup_path))
                .map_err(AppError::from)
                .and_then(|()| copy_new(&item.source_path, &item.backup_path))
                .map_err(on(&item.filename))?;
        }
        batch.status = "backed-up".into();
        self.save_batch(batches, 0, batch).map_err(on(first))?;

        let completed = AtomicUsize::new(0);
        try_map_concurrent(&batch.items, 2, |item| {
            self.stage(item, &request.configuration)
                .map_err(on(&item.filename))?;
            let completed = completed.fetch_add(1, Ordering::SeqCst) + 1;
            progress(completed as f64 / batch.items.len() as f64);
            Ok(())
        })?;
        batch.status = "staged".into();
        self.save_batch(batches, 0, batch).map_err(on(first))?;

        batch.status = "committing".into();
        self.save_batch(batches, 0, batch).map_err(on(first))?;
        for position in 0..batch.items.len() {
            let filename = batch.items[position].filename.clone();
            for output in batch.items[position].outputs.clone() {
                let target = output_path(&output).to_string();
                let staged = output["stagedPath"].as_str().unwrap_or_default();
                fs::create_dir_all(dirname(&target))
                    .map_err(AppError::from)
                    .and_then(|()| copy_new(staged, &target))
                    .map_err(on(&filename))?;
                let committed = &mut batch.items[position].committed_outputs;
                committed.get_or_insert_default().push(target);
                self.save_batch(batches, 0, batch).map_err(on(&filename))?;
            }
        }
        try_map_concurrent(&batch.items, 2, |item| {
            fs::remove_file(&item.source_path)
                .map_err(AppError::from)
                .map_err(on(&item.filename))
        })?;
        batch.completed_at = Some(now_iso());
        let committing = std::mem::replace(&mut batch.status, "complete".into());
        self.save_batch(batches, 0, batch).map_err(|error| {
            batch.status = committing;
            batch.completed_at = None;
            on(first)(error)
        })
    }

    fn plan(
        &self,
        request: &CropRequest,
        filename: &str,
        id: &str,
        staging: &str,
        reserved: &mut HashSet<String>,
    ) -> Result<Item> {
        let source_path = join(&request.input_path, filename);
        let (width, height) = (self.tools.dimensions)(Path::new(&source_path))?;
        let modified = stat(Path::new(&source_path))?.mtime_ms;
        let folder = local_date(modified).format("%d-%m-%y").to_string();
        let mut output = |kind: &str, name: &str| -> Result<Value> {
            let directory = join(&join(&request.output_path, kind), &folder);
            let target = choose_available_path(&join(&directory, name), reserved)?;
            let staged = join(&join(&join(staging, kind), &folder), basename(&target));
            Ok(json!({ "kind": kind, "stagedPath": staged, "outputPath": target }))
        };
        let mut outputs = vec![output("cropped", &format!("cropped_{filename}"))?];
        if request.keep_original_image {
            outputs.push(output("original", filename)?);
        }
        Ok(Item {
            filename: filename.to_string(),
            backup_path: join(&join(&self.undo_root, id), filename),
            source_path,
            folder,
            metadata: json!({ "width": width, "height": height }),
            outputs,
            committed_outputs: Some(Vec::new()),
            other: Map::new(),
        })
    }

    fn stage(&self, item: &Item, configuration: &Value) -> Result<()> {
        let size = |key: &str| item.metadata[key].as_u64().unwrap_or(0) as u32;
        let (width, height) = (size("width"), size("height"));
        for output in &item.outputs {
            let staged = output["stagedPath"].as_str().unwrap_or_default();
            fs::create_dir_all(dirname(staged))?;
            if output["kind"] == "cropped" {
                let insets = insets_for_resolution(configuration, width, height);
                let region = crop_region(width, height, insets)?;
                (self.tools.crop)(Path::new(&item.source_path), region, Path::new(staged))?;
            } else {
                copy_new(&item.source_path, staged)?;
            }
        }
        Ok(())
    }

    /// Takes back one batch, or the newest complete one. Refuses if a file is already at an original place.
    pub fn undo(&self, id: Option<&str>) -> Result<Value> {
        let _running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut batches = self.batches();
        let position = batches.iter().position(|batch| match id {
            Some(id) => batch["id"] == id,
            None => status_of(batch) == "complete",
        });
        let Some(position) = position.filter(|index| status_of(&batches[*index]) == "complete")
        else {
            return Ok(
                json!({ "success": false, "reason": "Crop batch is not available to undo" }),
            );
        };
        let mut batch: Batch = serde_json::from_value(batches[position].clone())?;

        let mut conflicts = Vec::new();
        for item in &batch.items {
            if exists(&item.source_path)? {
                conflicts.push(json!({ "filename": item.filename, "error": "A file already exists at the original location" }));
            }
        }
        if !conflicts.is_empty() {
            return Ok(json!({ "success": false, "conflicts": conflicts }));
        }

        let mut errors = Vec::new();
        let mut restored = Vec::new();
        for item in &batch.items {
            let copied = fs::create_dir_all(dirname(&item.source_path))
                .map_err(AppError::from)
                .and_then(|()| copy_new(&item.backup_path, &item.source_path));
            if let Err(error) = copied {
                errors.push(failure(&item.filename, "restore-source", &error));
                continue;
            }
            restored.push(json!({ "name": item.filename }));
            errors.extend(self.trash_outputs(item));
        }
        batch.status = if errors.is_empty() {
            "undone"
        } else {
            "undo-failed"
        }
        .into();
        batch.errors.clone_from(&errors);
        self.save_batch(&mut batches, position, &batch)?;
        Ok(json!({ "success": errors.is_empty(), "errors": errors, "restoredImages": restored }))
    }

    /// Deals with batches that were interrupted. Returns their IDs and anything that could not be put right.
    pub fn recover(&self) -> Result<(Vec<String>, Vec<Value>)> {
        let _running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut batches = self.batches();
        let mut recovered = Vec::new();
        let mut errors = Vec::new();
        for value in &mut batches {
            if !ACTIVE_STATES.contains(&status_of(value)) {
                continue;
            }
            let Ok(mut batch) = serde_json::from_value::<Batch>(value.clone()) else {
                continue;
            };
            if batch.status == "committing" {
                errors.extend(self.rollback(&mut batch));
            } else {
                batch.status = "aborted".into();
                let _ = remove_directory(&join(&self.undo_root, &batch.id));
            }
            *value = serde_json::to_value(&batch)?;
            recovered.push(batch.id);
        }
        if !recovered.is_empty() {
            self.save(&batches)?;
        }
        let _ = remove_directory(&self.transaction_root);
        Ok((recovered, errors))
    }

    pub fn history(&self) -> Vec<Value> {
        let summary = |batch: &Value| {
            let items = batch["items"].as_array().cloned().unwrap_or_default();
            let files: Vec<&Value> = items.iter().map(|item| &item["filename"]).collect();
            let mut summary = json!({
                "id": batch["id"], "createdAt": batch["createdAt"], "status": batch["status"], "itemCount": items.len(),
                "files": files, "errors": batch.get("errors").cloned().unwrap_or(json!([])),
            });
            if let Some(completed) = batch.get("completedAt") {
                summary["completedAt"] = completed.clone();
            }
            summary
        };
        self.batches().iter().map(summary).collect()
    }
}

fn output_path(output: &Value) -> &str {
    output["outputPath"].as_str().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    struct Setup {
        _directory: tempfile::TempDir,
        root: String,
        store: Arc<Store>,
        service: CropTransactions,
    }

    /// Copies the file instead of cropping it, and deletes instead of recycling.
    fn tools() -> Tools {
        Tools {
            dimensions: Box::new(|path| {
                fs::metadata(path)?;
                Ok((1920, 1080))
            }),
            crop: Box::new(|source, _, target| {
                fs::copy(source, target)?;
                Ok(())
            }),
            trash: Box::new(|path| Ok(fs::remove_file(path)?)),
        }
    }

    fn setup(tools: Tools) -> Setup {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        fs::create_dir_all(join(&root, "input")).unwrap();
        let store =
            Arc::new(Store::open(directory.path().join("data").join("config.json")).unwrap());
        let service = CropTransactions::new(store.clone(), &join(&root, "data"), tools);
        Setup {
            _directory: directory,
            root,
            store,
            service,
        }
    }

    impl Setup {
        fn path(&self, relative: &str) -> String {
            join(&self.root, relative)
        }

        fn write(&self, relative: &str, contents: &str) -> String {
            let path = self.path(relative);
            fs::create_dir_all(dirname(&path)).unwrap();
            fs::write(&path, contents).unwrap();
            path
        }

        fn read(&self, relative: &str) -> Option<String> {
            fs::read_to_string(self.path(relative)).ok()
        }

        fn crop(&self, filenames: &[&str], keep: bool) -> Value {
            let request = CropRequest {
                input_path: self.path("input"),
                output_path: self.path("output"),
                keep_original_image: keep,
                filenames: filenames.iter().map(ToString::to_string).collect(),
                configuration: json!({}),
            };
            self.service.crop(&request, &|_| {}).unwrap()
        }

        fn folder(&self, relative: &str) -> String {
            let modified = stat(Path::new(&self.path(relative))).unwrap().mtime_ms;
            local_date(modified).format("%d-%m-%y").to_string()
        }

        fn status(&self) -> Value {
            self.store.array("cropBatches")[0]["status"].clone()
        }
    }

    #[test]
    fn chooses_a_non_destructive_name_when_the_wanted_file_exists() {
        let setup = setup(tools());
        let desired = setup.write("cropped_shot.png", "old");
        let mut reserved = HashSet::new();
        let second = choose_available_path(&desired, &mut reserved).unwrap();
        assert_eq!(second, setup.path("cropped_shot (2).png"));
        let third = choose_available_path(&desired, &mut reserved).unwrap();
        assert_eq!(third, setup.path("cropped_shot (3).png"));
        assert!(copy_new(&desired, &desired.replace("cropped_", "other_")).is_ok());
        assert!(copy_new(&desired, &desired.replace("cropped_", "other_")).is_err());
    }

    #[test]
    fn reports_the_failing_image_and_removes_backups_when_staging_fails() {
        let mut tools = tools();
        tools.crop =
            Box::new(|source, _, _| Err(format!("Could not encode {}", source.display()).into()));
        let setup = setup(tools);
        setup.write("input/shot.png", "image");
        let result = setup.crop(&["shot.png"], false);
        assert_eq!(result["success"], false);
        assert_eq!(result["errors"][0]["filename"], "shot.png");
        assert_eq!(result["errors"][0]["operation"], "backed-up");
        assert!(result["errors"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Could not encode"));
        assert!(!exists(&setup.path(&format!(
            "data/crop-undo/{}",
            result["batchId"].as_str().unwrap()
        )))
        .unwrap());
        assert_eq!(setup.read("input/shot.png").unwrap(), "image");
        assert_eq!(setup.status(), "failed");
    }

    #[test]
    fn recovers_an_interrupted_commit() {
        let setup = setup(tools());
        let backup = setup.write("data/crop-undo/batch-1/shot.png", "original");
        let output = setup.write("output/cropped/14-09-26/cropped_shot.png", "partial output");
        setup.write("data/crop-transactions/batch-1/left.png", "staged");
        let source = setup.path("input/shot.png");
        setup.store.set("cropBatches", json!([{ "id": "batch-1", "createdAt": "x", "status": "committing", "errors": [], "items": [{ "filename": "shot.png", "sourcePath": source, "backupPath": backup, "committedOutputs": [output], "outputs": [] }] }])).unwrap();
        let (recovered, errors) = setup.service.recover().unwrap();
        assert_eq!(
            (recovered.as_slice(), errors.len()),
            (["batch-1".to_string()].as_slice(), 0)
        );
        assert_eq!(setup.read("input/shot.png").unwrap(), "original");
        assert!(setup
            .read("output/cropped/14-09-26/cropped_shot.png")
            .is_none());
        assert_eq!(setup.status(), "recovered");
        assert!(!exists(&setup.path("data/crop-transactions")).unwrap());
    }

    #[test]
    fn recovery_only_aborts_a_batch_that_had_written_nothing() {
        for status in ["planned", "backed-up", "staged"] {
            let setup = setup(tools());
            setup.write("input/shot.png", "original");
            let backup = setup.write("data/crop-undo/batch-1/shot.png", "original");
            setup.store.set("cropBatches", json!([{ "id": "batch-1", "status": status, "items": [{ "filename": "shot.png", "sourcePath": setup.path("input/shot.png"), "backupPath": backup }] }])).unwrap();
            setup.service.recover().unwrap();
            assert_eq!(setup.status(), "aborted");
            assert_eq!(setup.read("input/shot.png").unwrap(), "original");
            assert!(!exists(&setup.path("data/crop-undo/batch-1")).unwrap());
        }
    }

    #[test]
    fn a_failed_recovery_keeps_the_backups() {
        let mut tools = tools();
        tools.trash = Box::new(|_| Err("locked".into()));
        let setup = setup(tools);
        let backup = setup.write("data/crop-undo/batch-1/shot.png", "original");
        let output = setup.write("output/a.png", "x");
        setup.store.set("cropBatches", json!([{ "id": "batch-1", "status": "committing", "items": [{ "filename": "shot.png", "sourcePath": setup.path("input/shot.png"), "backupPath": backup, "outputs": [output] }] }])).unwrap();
        let (_, errors) = setup.service.recover().unwrap();
        assert_eq!(errors[0]["operation"], "remove-output");
        assert_eq!(setup.status(), "recovery-failed");
        assert_eq!(
            setup.read("data/crop-undo/batch-1/shot.png").unwrap(),
            "original"
        );
        assert_eq!(setup.read("input/shot.png").unwrap(), "original");
    }

    #[test]
    fn commits_and_undoes_a_batch_without_overwriting_existing_output() {
        let setup = setup(tools());
        let source = setup.write("input/shot.png", "new-image");
        let old = SystemTime::now() - Duration::from_secs(40 * 86400);
        fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let folder = setup.folder("input/shot.png");
        setup.write(
            &format!("output/cropped/{folder}/cropped_shot.png"),
            "old-image",
        );
        let result = setup.crop(&["shot.png"], true);
        assert_eq!(result["success"], true);
        assert_eq!(
            result["croppedImages"][0],
            json!({ "folder": folder, "name": "cropped_shot (2).png" })
        );
        assert_eq!(
            setup
                .read(&format!("output/cropped/{folder}/cropped_shot.png"))
                .unwrap(),
            "old-image"
        );
        assert_eq!(
            setup
                .read(&format!("output/original/{folder}/shot.png"))
                .unwrap(),
            "new-image"
        );
        assert!(setup.read("input/shot.png").is_none());
        assert_eq!(setup.status(), "complete");

        let undone = setup.service.undo(None).unwrap();
        assert_eq!(undone["success"], true);
        assert_eq!(undone["restoredImages"], json!([{ "name": "shot.png" }]));
        assert_eq!(setup.read("input/shot.png").unwrap(), "new-image");
        // The date decides the folder of the next crop, so it has to survive.
        assert_eq!(setup.folder("input/shot.png"), folder);
        assert!(setup
            .read(&format!("output/cropped/{folder}/cropped_shot (2).png"))
            .is_none());
        assert_eq!(setup.service.undo(None).unwrap()["success"], false);
    }

    #[test]
    fn undo_refuses_to_overwrite_a_new_file_at_the_original_place() {
        let setup = setup(tools());
        setup.write("input/shot.png", "original");
        let result = setup.crop(&["shot.png"], false);
        setup.write("input/shot.png", "replacement");
        let undone = setup.service.undo(result["batchId"].as_str()).unwrap();
        assert_eq!(undone["success"], false);
        assert_eq!(undone["conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(setup.read("input/shot.png").unwrap(), "replacement");
        assert_eq!(setup.status(), "complete");
    }

    #[test]
    fn a_failure_while_committing_puts_everything_back() {
        let setup = setup(tools());
        setup.write("input/one.png", "one");
        setup.write("input/two.png", "two");
        // An open file without delete sharing cannot be removed, so the last step fails.
        use std::os::windows::fs::OpenOptionsExt;
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(setup.path("input/two.png"))
            .unwrap();
        let result = setup.crop(&["one.png", "two.png"], false);
        drop(locked);
        assert_eq!(result["success"], false);
        assert_eq!(result["errors"][0]["filename"], "two.png");
        assert_eq!(result["errors"][0]["operation"], "committing");
        assert_eq!(setup.read("input/one.png").unwrap(), "one");
        assert_eq!(setup.read("input/two.png").unwrap(), "two");
        assert_eq!(setup.status(), "recovered");
        let folder = setup.folder("input/two.png");
        assert_eq!(
            fs::read_dir(setup.path(&format!("output/cropped/{folder}")))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn keeps_ten_batches_and_removes_the_backups_of_older_ones() {
        let setup = setup(tools());
        let mut ids = Vec::new();
        for index in 0..12 {
            let name = format!("shot{index}.png");
            setup.write(&format!("input/{name}"), "x");
            ids.push(
                setup.crop(&[&name], false)["batchId"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let history = setup.service.history();
        assert_eq!(history.len(), 10);
        assert_eq!(history[0]["id"], ids[11]);
        assert_eq!(history[0]["files"], json!(["shot11.png"]));
        assert_eq!(history[0]["itemCount"], 1);
        assert!(!exists(&setup.path(&format!("data/crop-undo/{}", ids[1]))).unwrap());
        assert!(exists(&setup.path(&format!("data/crop-undo/{}", ids[2]))).unwrap());
    }

    #[test]
    fn each_state_is_saved_before_the_next_step() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut tools = tools();
        let log = seen.clone();
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_string_lossy().into_owned();
        let store = Arc::new(Store::open(directory.path().join("config.json")).unwrap());
        let reader = store.clone();
        tools.crop = Box::new(move |source, _, target| {
            log.lock()
                .unwrap()
                .push(reader.array("cropBatches")[0]["status"].clone());
            fs::copy(source, target)?;
            Ok(())
        });
        fs::create_dir_all(join(&root, "input")).unwrap();
        fs::write(join(&root, "input/shot.png"), "x").unwrap();
        let service = CropTransactions::new(store.clone(), &root, tools);
        let request = CropRequest {
            input_path: join(&root, "input"),
            output_path: join(&root, "output"),
            keep_original_image: false,
            filenames: vec!["shot.png".into()],
            configuration: json!({}),
        };
        assert_eq!(service.crop(&request, &|_| {}).unwrap()["success"], true);
        assert_eq!(*seen.lock().unwrap(), ["backed-up"]);
        let saved = &store.array("cropBatches")[0];
        assert_eq!(
            saved["items"][0]["committedOutputs"][0],
            saved["items"][0]["outputs"][0]["outputPath"]
        );
    }
}
