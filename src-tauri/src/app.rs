//! Everything the app does for the page, apart from the window itself.

use crate::contracts::{self, ImageReference};
use crate::crop_transaction::{
    choose_available_path, copy_new, CropRequest, CropTransactions, Tools,
};
use crate::error::{AppError, Result};
use crate::folder_monitor::{FolderMonitor, MonitorHost, Timing, IMAGE_WARNING};
use crate::folders::{find_moved_folder, folder_identity, DirectoryCatalog};
use crate::gyazo::{UploadObserver, Uploader};
use crate::image_index::{ImageIndex, ImageRecord};
use crate::imaging;
use crate::legacy_import::TOKEN_NOTICE;
use crate::logger::{redact, Logger};
use crate::node_compat::{basename, date_milliseconds, extname, join, now_iso, stat};
use crate::path_security::{
    configured_cropped_folder, configured_cropped_path, configured_source_path,
    require_compatible_folder_roots, require_configured_root, setting,
};
use crate::pipeline::{cache_key, map_concurrent, Limiter, ThumbnailCache, IMAGE_LOAD_CONCURRENCY};
use crate::secrets;
use crate::store::Store;
use chrono::NaiveDate;
use serde_json::{json, Map, Value};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const OPERATION_PROGRESS: &str = "operations:progress";
pub const SETTINGS_CHANGED: &str = "settings:changed";
const SOURCE: &str = "screenshotFolderPath";
const DESTINATION: &str = "destinationFolderPath";

/// How far a long task is, for the bar on the taskbar button.
pub enum Progress {
    Done,
    Unknown,
    Part(f64),
}

/// The window side of the app: events to the page and the progress bar.
pub trait Surface: Send + Sync {
    fn send(&self, event: &str, payload: Value);
    fn progress(&self, progress: Progress);
}

/// Shows the progress bar until it is dropped.
struct Shown<'a>(&'a dyn Surface);

impl Drop for Shown<'_> {
    fn drop(&mut self) {
        self.0.progress(Progress::Done);
    }
}

pub struct Core {
    surface: Box<dyn Surface>,
    store: Arc<Store>,
    logger: Logger,
    catalog: DirectoryCatalog,
    index: Arc<ImageIndex>,
    thumbnails: ThumbnailCache,
    images: Limiter,
    crops: CropTransactions,
    monitor: OnceLock<Arc<FolderMonitor>>,
    uploader: Uploader,
    upload: Mutex<Option<CancellationToken>>,
    warned: Mutex<HashSet<String>>,
    page_ready: AtomicBool,
    /// Whether the crop-area page has changes that were not saved.
    pub unsaved_crop_area: AtomicBool,
}

/// Moves a file to the Recycle Bin. A thread of its own, because the Windows shell needs a certain COM setup.
fn recycle(path: &str) -> Result<()> {
    let path = path.to_string();
    std::thread::spawn(move || {
        trash::delete(&path).map_err(|error| AppError::from(error.to_string()))
    })
    .join()
    .unwrap_or_else(|_| Err("The Recycle Bin did not respond".into()))
}

fn truthy(value: Option<&Value>) -> bool {
    !matches!(value, None | Some(Value::Null | Value::Bool(false)))
}

/// `DD-MM-YY`
fn folder_date(name: &str) -> Option<NaiveDate> {
    let mut parts = name.split('-').map(|part| part.parse::<u32>().ok());
    let (day, month, year) = (parts.next()??, parts.next()??, parts.next()??);
    NaiveDate::from_ymd_opt(2000 + i32::try_from(year).ok()?, month, day)
}

fn stored_gyazo_url(image_url: Option<&Value>, image_id: Option<&Value>, filename: &str) -> Value {
    fn text(value: Option<&Value>) -> Option<&str> {
        value?.as_str().filter(|text| !text.is_empty())
    }
    if let Some(url) = text(image_url) {
        return url.into();
    }
    let Some(id) = text(image_id) else {
        return Value::Null;
    };
    let extension = extname(filename).to_lowercase();
    let extension = if extension.is_empty() {
        ".png"
    } else {
        &extension
    };
    format!("https://i.gyazo.com/{id}{extension}").into()
}

fn place(folder: &str, filename: &str) -> String {
    format!("{folder}\0{filename}")
}

/// The places of the images in one of the saved lists.
fn places(saved: &Map<String, Value>) -> HashSet<String> {
    let text = |value: &Value, key: &str| value.get(key)?.as_str().map(String::from);
    saved
        .values()
        .filter_map(|value| Some(place(&text(value, "folder")?, &text(value, "filename")?)))
        .collect()
}

fn check_access(path: &str) -> std::io::Result<()> {
    fs::metadata(path).map(|_| ())
}

impl Core {
    pub fn new(data: &Path, surface: Box<dyn Surface>, endpoint: String) -> Result<Arc<Self>> {
        Self::with_recycler(data, surface, endpoint, recycle)
    }

    fn with_recycler(
        data: &Path,
        surface: Box<dyn Surface>,
        endpoint: String,
        recycler: fn(&str) -> Result<()>,
    ) -> Result<Arc<Self>> {
        let store = Arc::new(Store::open(PathBuf::from(data).join("config.json"))?);
        let tools = Tools {
            dimensions: Box::new(imaging::dimensions),
            crop: Box::new(imaging::crop_to_file),
            trash: Box::new(recycler),
        };
        let core = Arc::new(Self {
            surface,
            logger: Logger::new(data.join("logs")),
            catalog: DirectoryCatalog::default(),
            index: Arc::new(ImageIndex::new(store.clone(), Duration::from_millis(250))),
            thumbnails: ThumbnailCache::new(data.join("thumbnail-cache")),
            images: Limiter::new(IMAGE_LOAD_CONCURRENCY),
            crops: CropTransactions::new(store.clone(), &data.to_string_lossy(), tools),
            monitor: OnceLock::new(),
            uploader: Uploader::new(endpoint),
            upload: Mutex::default(),
            warned: Mutex::default(),
            page_ready: AtomicBool::new(false),
            unsaved_crop_area: AtomicBool::new(false),
            store,
        });
        let paused = core.store.get("monitoringPaused") == Some(json!(true));
        let _ = core
            .monitor
            .set(FolderMonitor::new(core.clone(), paused, Timing::default()));
        Ok(core)
    }

    fn monitor(&self) -> &FolderMonitor {
        self.monitor.get().expect("set when the app starts")
    }

    /// The work before the window opens: finding moved folders, and finishing off interrupted crops.
    pub fn prepare(&self) {
        self.recover_folders();
        match self.crops.recover() {
            Ok((recovered, errors)) if !recovered.is_empty() => {
                let notice = if errors.is_empty() {
                    json!({ "recovered": true })
                } else {
                    json!({ "errors": errors })
                };
                let _ = self.store.set("cropRecoveryNotice", notice);
            }
            Ok(_) => {}
            Err(error) => self
                .logger
                .error("crop.recovery-failed", json!({ "error": error.message })),
        }
    }

    pub fn clean_up_later(self: &Arc<Self>) {
        let core = self.clone();
        std::thread::spawn(move || {
            core.index.cleanup();
            std::thread::sleep(Duration::from_secs(30));
            if let Err(error) = core.thumbnails.clean() {
                core.logger.error(
                    "thumbnails.cleanup-failed",
                    json!({ "error": error.message }),
                );
            }
        });
    }

    /// Called once the page listens for events, so that none are missed.
    pub fn page_ready(&self) {
        if self.page_ready.swap(true, Ordering::SeqCst) {
            return;
        }
        self.monitor().start();
        if self.store.get(TOKEN_NOTICE).is_some() {
            let message = "Your Gyazo token could not be carried over. Add it again in Settings.";
            self.surface
                .send(IMAGE_WARNING, json!({ "message": message }));
            let _ = self.store.delete(TOKEN_NOTICE);
        }
    }

    pub fn shut_down(&self) {
        self.monitor().stop();
        self.index.flush();
    }

    // Settings

    fn settings(&self) -> Value {
        Value::Object(self.store.object("settings"))
    }

    /// The settings for the page, with a readable token. `None` before the first setup.
    pub fn public_settings(&self) -> Option<Value> {
        let mut settings = self.store.get("settings")?;
        if let Some(object) = settings.as_object_mut() {
            if let Some(saved) = object.shift_remove("gyazoAccessTokenEncrypted") {
                let token = secrets::unprotect(saved.as_str().unwrap_or("")).unwrap_or_default();
                object.insert("gyazoAccessToken".into(), token.into());
            }
        }
        Some(settings)
    }

    pub fn set_settings(&self, value: &Value) -> Result<bool> {
        let mut settings = contracts::settings(value)?;
        let text = |key: &str| {
            settings
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let token = text("gyazoAccessToken");
        let (source, destination) =
            require_compatible_folder_roots(&text(SOURCE), &text(DESTINATION))?;
        check_access(&source)?;
        check_access(&destination)?;
        if !token.is_empty() {
            let protected = secrets::protect(&token)?;
            settings.shift_remove("gyazoAccessToken");
            settings.insert("gyazoAccessTokenEncrypted".into(), protected.into());
        }
        self.store.set("settings", Value::Object(settings))?;
        self.remember_folders()?;
        self.monitor().start();
        Ok(true)
    }

    fn remember_folders(&self) -> Result<()> {
        let settings = self.settings();
        let mut identities = Map::new();
        for key in [SOURCE, DESTINATION] {
            if let Some(path) = setting(&settings, key).filter(|path| !path.is_empty()) {
                identities.insert(key.into(), folder_identity(path).ok().into());
            }
        }
        self.store
            .set("folderIdentities", Value::Object(identities))
    }

    /// Finds configured folders that were renamed or moved nearby, and updates the settings.
    fn recover_folders(&self) -> Map<String, Value> {
        let settings = self.settings();
        let identities = Value::Object(self.store.object("folderIdentities"));
        let mut recovered = Map::new();
        for key in [SOURCE, DESTINATION] {
            let (Some(path), Some(identity)) = (setting(&settings, key), setting(&identities, key))
            else {
                continue;
            };
            if path.is_empty() || check_access(path).is_ok() {
                continue;
            }
            if let Some(found) = find_moved_folder(path, identity) {
                recovered.insert(key.into(), found.into());
            }
        }
        if !recovered.is_empty() {
            let _ = self
                .store
                .update_object("settings", |settings| settings.extend(recovered.clone()));
            self.catalog.clear();
            self.index.invalidate(None);
            self.logger
                .info("folders.recovered", Value::Object(recovered.clone()));
        }
        recovered
    }

    pub fn folder_health(&self) -> Result<Value> {
        let recovered = self.recover_folders();
        if !recovered.is_empty() {
            self.remember_folders()?;
            self.monitor().start();
        }
        let settings = self.settings();
        let inspect = |key: &str| {
            let Some(path) = setting(&settings, key).filter(|path| !path.is_empty()) else {
                return json!({ "status": "not-configured" });
            };
            let Err(error) = check_access(path) else {
                return json!({ "status": "available", "path": path });
            };
            let status = match error.kind() {
                ErrorKind::NotFound => "missing",
                ErrorKind::PermissionDenied => "read-only",
                _ => "unavailable",
            };
            json!({ "status": status, "path": path, "detail": error.to_string() })
        };
        Ok(json!({
            "source": inspect(SOURCE),
            "destination": inspect(DESTINATION),
            "monitoringPaused": self.monitor().paused(),
            "recovered": recovered,
        }))
    }

    pub fn preference(&self, key: &str) -> Result<Option<Value>> {
        Ok(self.store.get(contracts::preference(key)?))
    }

    pub fn set_preference(&self, key: &str, value: Value) -> Result<bool> {
        self.store.set(contracts::preference(key)?, value)?;
        Ok(true)
    }

    pub fn monitoring_paused(&self) -> bool {
        self.monitor().paused()
    }

    pub fn pause_monitoring(&self, paused: bool) {
        if let Err(error) = self.store.set("monitoringPaused", paused.into()) {
            self.logger
                .error("settings.save-failed", json!({ "error": error.message }));
        }
        self.monitor().set_paused(paused);
    }

    /// Saves a report without secrets or folder paths from the settings.
    pub fn export_diagnostics(&self, target: &Path, app: Value) -> Result<()> {
        let settings = self.settings();
        let configured = |key: &str| setting(&settings, key).is_some_and(|path| !path.is_empty());
        let report = redact(json!({
            "generatedAt": now_iso(),
            "app": app,
            "settings": {
                "screenshotFolderConfigured": configured(SOURCE),
                "destinationFolderConfigured": configured(DESTINATION),
                "keepOriginalImage": settings.get("keepOriginalImage"),
            },
            "monitoringPaused": self.monitor().paused(),
            "cropBatches": self.crops.history(),
            "uploadQueue": self.store.array("gyazoUploadQueue"),
            "recentLogs": self.logger.recent(),
        }));
        fs::write(target, serde_json::to_vec_pretty(&report)?)?;
        self.logger.info("diagnostics.exported", json!({}));
        Ok(())
    }

    // Images

    /// Details of one image, and the ID that version 1 would have given it.
    fn metadata(&self, path: &str) -> Result<(ImageRecord, String)> {
        let load = || imaging::dimensions(Path::new(path));
        let record = self.images.run(|| self.index.metadata(path, load))?;
        let legacy = cache_key(path, record.size, record.mtime_ms);
        Ok((record, legacy))
    }

    fn warn_once(&self, folder: &str, name: &str, error: &AppError) {
        let new = self
            .warned
            .lock()
            .unwrap()
            .insert(format!("{folder}:{name}"));
        if new {
            let warning =
                json!({ "message": format!("Could not load {name}"), "detail": error.message });
            self.surface.send(IMAGE_WARNING, warning);
        }
    }

    fn image_names(&self, folder: &str) -> std::io::Result<Vec<String>> {
        let entries = self.catalog.list(folder)?;
        let images = entries
            .iter()
            .filter(|entry| entry.is_file && imaging::is_supported(&entry.name));
        Ok(images.map(|entry| entry.name.clone()).collect())
    }

    /// Reads the details of all images in a folder, newest first. Unreadable ones give a warning.
    fn load_images(
        &self,
        folder: &str,
        describe: impl Fn(&str, &ImageRecord, &str) -> Result<Value> + Sync,
    ) -> Result<Vec<Value>> {
        let names = self.image_names(folder)?;
        let images = map_concurrent(&names, IMAGE_LOAD_CONCURRENCY, |name| {
            let described = self
                .metadata(&join(folder, name))
                .and_then(|(record, legacy)| {
                    let mut image = json!({
                        "name": name,
                        "modified": date_milliseconds(record.mtime_ms),
                        "width": record.width,
                        "height": record.height,
                        "fingerprint": record.id,
                    });
                    if let (Some(image), Value::Object(more)) =
                        (image.as_object_mut(), describe(name, &record, &legacy)?)
                    {
                        image.extend(more);
                    }
                    Ok(image)
                });
            described
                .map_err(|error| self.warn_once(folder, name, &error))
                .ok()
        });
        let mut images: Vec<Value> = images.into_iter().flatten().collect();
        images.sort_by_key(|image| Reverse(image["modified"].as_i64()));
        Ok(images)
    }

    pub fn screenshots(&self, input: &str) -> Result<Vec<Value>> {
        let folder = self.configured(input, SOURCE)?;
        self.load_images(&folder, |_, _, _| Ok(json!({})))
    }

    /// The full path of one of the two folders, if `requested` is really that folder.
    fn configured(&self, requested: &str, key: &str) -> Result<String> {
        let label = if key == SOURCE {
            "Screenshot"
        } else {
            "Destination"
        };
        let settings = self.settings();
        require_configured_root(&contracts::path(requested)?, setting(&settings, key), label)
    }

    pub fn cropped_folders(&self, output: &str) -> Result<Vec<Value>> {
        let cropped = join(&self.configured(output, DESTINATION)?, "cropped");
        let entries = match self.catalog.list(&cropped) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let folders = entries.iter().filter(|entry| entry.is_directory);
        let mut folders: Vec<String> = folders.map(|entry| entry.name.clone()).collect();
        // Newest first. Folders that are not dates come last.
        folders.sort_by_key(|name| Reverse(folder_date(name)));

        let uploads = self.store.object("gyazoUploads");
        let favourites = self.store.object("favouriteImages");
        let tags = self.store.object("imageTags");
        let (upload_places, favourite_places) = (places(&uploads), places(&favourites));
        let summaries = map_concurrent(&folders, 16, |folder| -> Result<Value> {
            let path = join(&cropped, folder);
            let mut names = self.image_names(&path)?;
            let (mut uploaded, mut favourite) = (0, 0);
            let mut words: Vec<String> = Vec::new();
            for name in &names {
                let file = join(&path, name);
                let record = self.index.peek(&file);
                let ids = record.as_ref().map_or(Vec::new(), |record| {
                    vec![
                        record.id.clone(),
                        cache_key(&file, record.size, record.mtime_ms),
                    ]
                });
                let known = |saved: &Map<String, Value>| ids.iter().any(|id| truthy(saved.get(id)));
                let place = place(folder, name);
                uploaded += usize::from(upload_places.contains(&place) || known(&uploads));
                favourite += usize::from(favourite_places.contains(&place) || known(&favourites));
                words.push(name.clone());
                let tags = ids.first().and_then(|id| tags.get(id)?.as_array());
                words.extend(
                    tags.into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(String::from),
                );
            }
            names.sort();
            Ok(json!({
                "folderName": folder,
                "imageCount": names.len(),
                "uploadedCount": uploaded,
                "favouriteCount": favourite,
                "searchText": words.join("\n").to_lowercase(),
                "resolutions": [],
                "contentSignature": names.join("|"),
            }))
        });
        summaries.into_iter().collect()
    }

    pub fn folder_images(&self, output: &str, folder: &str) -> Result<Vec<Value>> {
        let path = self.cropped_folder(output, folder)?;
        let uploads = self.store.object("gyazoUploads");
        let favourites = self.store.object("favouriteImages");
        let tags = self.store.object("imageTags");
        self.load_images(&path, |name, record, legacy| {
            let id = &record.id;
            let uploaded = self.saved_entry("gyazoUploads", &uploads, id, legacy, Value::clone)?;
            let favourite =
                self.saved_entry("favouriteImages", &favourites, id, legacy, |_| json!(true))?;
            let url = uploaded.map_or(Value::Null, |record| {
                stored_gyazo_url(record.get("imageUrl"), record.get("imageId"), name)
            });
            Ok(json!({
                "id": id,
                "gyazoUrl": url,
                "favourite": favourite.is_some(),
                "tags": tags.get(id).cloned().unwrap_or(json!([])),
            }))
        })
    }

    /// Finds an image in a saved list. An entry under its version 1 ID is saved again under the current one.
    fn saved_entry(
        &self,
        list: &str,
        saved: &Map<String, Value>,
        id: &str,
        legacy: &str,
        carried: impl Fn(&Value) -> Value,
    ) -> Result<Option<Value>> {
        let find = |id: &str| saved.get(id).filter(|value| truthy(Some(value)));
        if let Some(current) = find(id) {
            return Ok(Some(current.clone()));
        }
        let Some(old) = find(legacy) else {
            return Ok(None);
        };
        self.store
            .update_object(list, |saved| saved.insert(id.to_string(), carried(old)))?;
        Ok(Some(old.clone()))
    }

    fn source_file(&self, input: &str, name: &str) -> Result<String> {
        configured_source_path(
            &self.settings(),
            &contracts::path(input)?,
            &contracts::child(name)?,
        )
    }

    pub fn cropped_folder(&self, output: &str, folder: &str) -> Result<String> {
        configured_cropped_folder(
            &self.settings(),
            &contracts::path(output)?,
            &contracts::child(folder)?,
        )
    }

    fn cropped_file(&self, output: &str, folder: &str, name: &str) -> Result<String> {
        configured_cropped_path(
            &self.settings(),
            &contracts::path(output)?,
            &contracts::child(folder)?,
            &contracts::child(name)?,
        )
    }

    fn thumbnail(&self, path: &str) -> Result<Vec<u8>> {
        self.images.run(|| {
            let stats = stat(Path::new(path))?;
            self.thumbnails
                .get(path, &stats, || imaging::thumbnail(Path::new(path)))
        })
    }

    pub fn source_thumbnail(&self, input: &str, name: &str) -> Result<Vec<u8>> {
        self.thumbnail(&self.source_file(input, name)?)
    }

    pub fn cropped_thumbnail(&self, output: &str, folder: &str, name: &str) -> Result<Vec<u8>> {
        self.thumbnail(&self.cropped_file(output, folder, name)?)
    }

    pub fn source_image(&self, input: &str, name: &str) -> Result<Vec<u8>> {
        Ok(fs::read(self.source_file(input, name)?)?)
    }

    pub fn cropped_image(&self, output: &str, folder: &str, name: &str) -> Result<Vec<u8>> {
        Ok(fs::read(self.cropped_file(output, folder, name)?)?)
    }

    // Import

    fn import_folder(&self) -> Result<String> {
        let settings = self.settings();
        let configured = setting(&settings, SOURCE);
        require_configured_root(configured.unwrap_or(""), configured, "Screenshot")
    }

    /// Copies images into the screenshot folder. Pasted files only have a name, so `names` are looked up in the
    /// clipboard's own list of files.
    pub fn import_files(&self, paths: Vec<String>, names: &[String]) -> Result<Value> {
        let mut paths = contracts::list(paths, 1000, |path| contracts::path(&path))?;
        if !names.is_empty() {
            let copied = arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.get().file_list())
                .unwrap_or_default();
            let copied = copied
                .iter()
                .map(|path| path.to_string_lossy().into_owned());
            let wanted = copied.filter(|path| names.iter().any(|name| name == basename(path)));
            paths.extend(wanted.take(1000));
        }
        let folder = self.import_folder()?;
        let (mut imported, mut failed) = (Vec::new(), Vec::new());
        let mut reserved = HashSet::new();
        for path in paths {
            let name = basename(&path);
            if !imaging::is_supported(name) {
                failed.push(json!({ "filename": name, "error": "Unsupported image format" }));
                continue;
            }
            let copied =
                choose_available_path(&join(&folder, name), &mut reserved).and_then(|target| {
                    copy_new(&path, &target)?;
                    imaging::dimensions(Path::new(&target))?;
                    Ok(target)
                });
            match copied {
                Ok(target) => imported.push(json!({ "name": basename(&target) })),
                Err(error) => failed.push(json!({ "filename": name, "error": error.message })),
            }
            self.catalog.invalidate(&folder);
        }
        Ok(json!({ "imported": imported, "failed": failed }))
    }

    pub fn import_clipboard(&self) -> Result<Value> {
        let image = arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_image());
        let Some(image) = image
            .ok()
            .filter(|image| image.width > 0 && image.height > 0)
        else {
            let error =
                json!({ "filename": "Clipboard", "error": "Clipboard does not contain an image" });
            return Ok(json!({ "imported": [], "failed": [error] }));
        };
        let folder = self.import_folder()?;
        let name = format!("clipboard-{}.png", now_iso().replace([':', '.'], "-"));
        let target = choose_available_path(&join(&folder, &name), &mut HashSet::new())?;
        let (width, height) = (image.width as u32, image.height as u32);
        let pixels = image::RgbaImage::from_raw(width, height, image.bytes.into_owned())
            .ok_or_else(|| AppError::from("The image on the clipboard could not be read"))?;
        fs::write(&target, imaging::encode_png(&pixels.into())?)?;
        self.catalog.invalidate(&folder);
        Ok(json!({ "imported": [{ "name": basename(&target) }], "failed": [] }))
    }

    // Clipboard

    fn copy_image(path: &str) -> Result<()> {
        let image = imaging::decode(Path::new(path))?.image.into_rgba8();
        let data = arboard::ImageData {
            width: image.width() as usize,
            height: image.height() as usize,
            bytes: image.into_raw().into(),
        };
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_image(data))
            .map_err(|error| error.to_string().into())
    }

    pub fn copy_source_image(&self, input: &str, name: &str) -> Result<()> {
        Self::copy_image(&self.source_file(input, name)?)
    }

    pub fn copy_cropped_image(&self, output: &str, folder: &str, name: &str) -> Result<()> {
        Self::copy_image(&self.cropped_file(output, folder, name)?)
    }

    pub fn copy_text(text: &str) -> Result<()> {
        let text = contracts::clipboard_text(text)?;
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(text))
            .map_err(|error| error.to_string().into())
    }

    // Favourites, tags and deleting

    pub fn toggle_favourite(&self, output: &str, folder: &str, name: &str) -> Result<bool> {
        let (record, _) = self.metadata(&self.cropped_file(output, folder, name)?)?;
        let (folder, name) = (contracts::child(folder)?, contracts::child(name)?);
        self.store.update_object("favouriteImages", |favourites| {
            if truthy(favourites.get(&record.id)) {
                favourites.shift_remove(&record.id);
                return false;
            }
            let entry = json!({ "folder": folder, "filename": name, "savedAt": now_iso() });
            favourites.insert(record.id, entry);
            true
        })
    }

    pub fn set_tags(
        &self,
        output: &str,
        folder: &str,
        name: &str,
        tags: Vec<String>,
    ) -> Result<Vec<String>> {
        let tags = contracts::tags(tags)?;
        let (record, _) = self.metadata(&self.cropped_file(output, folder, name)?)?;
        self.store.update_object("imageTags", |saved| {
            if tags.is_empty() {
                saved.shift_remove(&record.id);
            } else {
                saved.insert(record.id, json!(tags));
            }
        })?;
        Ok(tags)
    }

    pub fn delete_cropped(&self, output: &str, images: Vec<ImageReference>) -> Result<Value> {
        let images = contracts::images(images)?;
        let root = self.configured(output, DESTINATION)?;
        let settings = self.settings();
        let results = map_concurrent(&images, 2, |ImageReference { folder, name }| {
            let path = configured_cropped_path(&settings, &root, folder, name);
            let mut result = json!({ "ok": true, "folder": folder, "filename": name });
            match path.and_then(|path| recycle(&path)) {
                Ok(()) => self
                    .catalog
                    .invalidate(&join(&join(&root, "cropped"), folder)),
                Err(error) => {
                    result["ok"] = false.into();
                    result["error"] = error.message.into();
                }
            }
            result
        });
        let (deleted, failed): (Vec<_>, Vec<_>) =
            results.into_iter().partition(|result| result["ok"] == true);
        Ok(json!({ "deleted": deleted, "failed": failed }))
    }

    // Cropping

    fn show_progress(&self, progress: Progress) -> Shown<'_> {
        self.surface.progress(progress);
        Shown(&*self.surface)
    }

    pub fn crop(
        &self,
        input: &str,
        output: &str,
        keep_original_image: bool,
        names: Vec<String>,
        configuration: Option<Value>,
    ) -> Result<Value> {
        let request = CropRequest {
            input_path: self.configured(input, SOURCE)?,
            output_path: self.configured(output, DESTINATION)?,
            keep_original_image,
            filenames: contracts::filenames(names)?,
            configuration: contracts::crop_configuration(configuration)?,
        };
        for name in &request.filenames {
            configured_source_path(&self.settings(), &request.input_path, name)?;
        }
        self.logger
            .info("crop.started", json!({ "count": request.filenames.len() }));
        let _shown = self.show_progress(Progress::Part(0.0));
        let result = self.crops.crop(&request, &|value| {
            self.surface.progress(Progress::Part(value));
            self.surface.send(
                OPERATION_PROGRESS,
                json!({ "type": "crop", "value": value }),
            );
        })?;
        if result["success"] == true {
            self.catalog.invalidate(&request.input_path);
            self.catalog
                .invalidate(&join(&request.output_path, "cropped"));
            self.index.invalidate(Some(&request.input_path));
        }
        self.logger.info(
            "crop.finished",
            json!({ "success": result["success"], "batchId": result["batchId"], "errors": result.get("errors") }),
        );
        Ok(result)
    }

    pub fn undo_crop(&self, id: Option<&str>) -> Result<Value> {
        let id = id.map(contracts::batch).transpose()?;
        let _shown = self.show_progress(Progress::Unknown);
        let result = self.crops.undo(id.as_deref())?;
        self.catalog.clear();
        self.index.invalidate(None);
        Ok(result)
    }

    pub fn crop_batches(&self) -> Vec<Value> {
        self.crops.history()
    }

    // Uploading

    pub async fn upload(
        self: &Arc<Self>,
        output: &str,
        token: &str,
        images: Vec<ImageReference>,
    ) -> Result<Value> {
        let token = contracts::token(token)?;
        let images = contracts::images(images)?;
        let output = self.configured(output, DESTINATION)?;
        let (core, root) = (self.clone(), output.clone());
        let chosen =
            tauri::async_runtime::spawn_blocking(move || core.not_yet_uploaded(&root, images));
        let (eligible, skipped) = chosen
            .await
            .map_err(|error| AppError::from(error.to_string()))??;

        let queued = |image: &ImageReference| {
            json!({
                "id": format!("{}:{}", image.folder, image.name),
                "folder": image.folder,
                "name": image.name,
                "status": "queued",
                "createdAt": now_iso(),
                "attempts": 0,
            })
        };
        self.store
            .set("gyazoUploadQueue", eligible.iter().map(queued).collect())?;
        let _shown = self.show_progress(Progress::Part(0.0));
        let cancel = CancellationToken::new();
        let previous = self.upload.lock().unwrap().replace(cancel.clone());
        if let Some(previous) = previous {
            previous.cancel();
        }
        let observer = Observer {
            core: self,
            output: &output,
        };
        let mut result = self
            .uploader
            .upload_selected(&output, token, &eligible, &cancel, &observer)
            .await;
        // A cancelled upload has already been replaced or taken out.
        if !cancel.is_cancelled() {
            *self.upload.lock().unwrap() = None;
        }
        result["skipped"] = skipped.into();
        let uploaded = result["uploaded"].as_array().into_iter().flatten();
        let links: Vec<&str> = uploaded.filter_map(|image| image["url"].as_str()).collect();
        if !links.is_empty() {
            if let Err(error) = Self::copy_text(&links.join("\n")) {
                self.logger
                    .error("clipboard.failed", json!({ "error": error.message }));
            }
        }
        if result["failed"].as_array().is_none_or(Vec::is_empty) {
            self.store.delete("gyazoUploadQueue")?;
        }
        Ok(result)
    }

    /// Leaves out images that are already on Gyazo, and counts them.
    fn not_yet_uploaded(
        &self,
        output: &str,
        images: Vec<ImageReference>,
    ) -> Result<(Vec<ImageReference>, usize)> {
        let uploads = self.store.object("gyazoUploads");
        let settings = self.settings();
        let mut eligible = Vec::new();
        let mut skipped = 0;
        for image in images {
            let path = configured_cropped_path(&settings, output, &image.folder, &image.name)?;
            // Missing or unreadable files are reported by the upload itself.
            let known = self.metadata(&path).is_ok_and(|(record, legacy)| {
                truthy(uploads.get(&record.id)) || truthy(uploads.get(&legacy))
            });
            if known {
                skipped += 1;
            } else {
                eligible.push(image);
            }
        }
        Ok((eligible, skipped))
    }

    pub fn cancel_upload(&self) -> bool {
        let upload = self.upload.lock().unwrap().take();
        if let Some(upload) = &upload {
            upload.cancel();
        }
        upload.is_some()
    }

    pub fn pending_upload(&self) -> Result<Value> {
        let old = self.store.get("pendingGyazoUpload");
        if let Some(old) = old.filter(|value| truthy(Some(value))) {
            self.store.delete("pendingGyazoUpload")?;
            return Ok(old);
        }
        let queue = self.store.array("gyazoUploadQueue");
        let images: Vec<Value> = queue
            .iter()
            .filter(|item| item["status"] == "queued" || item["status"] == "uploading")
            .map(|item| json!({ "folder": item["folder"], "name": item["name"] }))
            .collect();
        if images.is_empty() {
            return Ok(Value::Null);
        }
        Ok(
            json!({ "outputPath": setting(&self.settings(), DESTINATION), "selectedImages": images }),
        )
    }
}

/// Saves the outcome of every upload as soon as it is known.
struct Observer<'a> {
    core: &'a Core,
    output: &'a str,
}

impl Observer<'_> {
    fn save(&self, result: &mut Map<String, Value>) -> Result<()> {
        let uploaded = result["ok"] == true;
        let not_attempted = result.contains_key("notAttempted");
        let mut queue = self.core.store.array("gyazoUploadQueue");
        for item in queue.iter_mut().filter_map(Value::as_object_mut) {
            if item.get("folder") != result.get("folder")
                || item.get("name") != result.get("filename")
            {
                continue;
            }
            let attempts = item.get("attempts").and_then(Value::as_u64).unwrap_or(0);
            item.insert(
                "attempts".into(),
                (attempts + u64::from(!not_attempted)).into(),
            );
            let status = match (uploaded, not_attempted) {
                (true, _) => "complete",
                (_, true) => "blocked",
                _ => "failed",
            };
            item.insert("status".into(), status.into());
            for (key, value) in [
                ("error", result.get("error").cloned()),
                ("errorCode", result.get("code").cloned()),
                ("completedAt", uploaded.then(|| now_iso().into())),
            ] {
                match value {
                    Some(value) => item.insert(key.into(), value),
                    None => item.shift_remove(key),
                };
            }
        }
        self.core
            .store
            .set("gyazoUploadQueue", Value::Array(queue))?;
        if !uploaded {
            return Ok(());
        }
        let text = |key: &str| {
            result
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let (folder, name) = (text("folder"), text("filename"));
        let path = configured_cropped_path(&self.core.settings(), self.output, &folder, &name)?;
        let (record, _) = self.core.metadata(&path)?;
        let url = stored_gyazo_url(result.get("url"), result.get("image_id"), &name);
        result.insert("url".into(), url.clone());
        let entry = json!({
            "imageId": result.get("image_id"),
            "permalinkUrl": result.get("permalink_url"),
            "imageUrl": url,
            "folder": folder,
            "filename": name,
            "uploadedAt": now_iso(),
        });
        self.core
            .store
            .update_object("gyazoUploads", |uploads| uploads.insert(record.id, entry))?;
        Ok(())
    }
}

impl UploadObserver for Observer<'_> {
    fn finished(&self, result: &mut Map<String, Value>) -> std::result::Result<(), String> {
        self.save(result).map_err(|error| error.message)
    }

    fn progress(&self, value: f64) {
        self.core.surface.progress(Progress::Part(value));
        self.core.surface.send(
            OPERATION_PROGRESS,
            json!({ "type": "upload", "value": value }),
        );
    }
}

impl MonitorHost for Core {
    fn folders(&self) -> [Option<String>; 2] {
        let settings = self.settings();
        [SOURCE, DESTINATION].map(|key| setting(&settings, key).map(String::from))
    }

    fn send(&self, event: &str, payload: Value) {
        self.surface.send(event, payload);
    }

    fn invalidate(&self, changed: Option<&str>) {
        match changed {
            Some(path) => self.catalog.invalidate(path),
            None => self.catalog.clear(),
        }
        self.index.invalidate(changed);
    }

    fn recover(&self) -> bool {
        if self.recover_folders().is_empty() {
            return false;
        }
        let _ = self.remember_folders();
        let settings = self.public_settings().unwrap_or(Value::Null);
        self.surface.send(SETTINGS_CHANGED, settings);
        true
    }

    fn logger(&self) -> &Logger {
        &self.logger
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Page(Arc<Mutex<Vec<(String, Value)>>>);

    impl Surface for Page {
        fn send(&self, event: &str, payload: Value) {
            self.0.lock().unwrap().push((event.into(), payload));
        }
        fn progress(&self, _: Progress) {}
    }

    struct Setup {
        directory: tempfile::TempDir,
        core: Arc<Core>,
        page: Page,
    }

    fn insets() -> Value {
        json!({ "top": 10, "right": 0, "bottom": 20, "left": 5, "referenceWidth": 192, "referenceHeight": 108 })
    }

    fn setup() -> Setup {
        let directory = tempfile::tempdir().unwrap();
        for name in ["source", "output"] {
            fs::create_dir(directory.path().join(name)).unwrap();
        }
        let page = Page::default();
        let deleted = |path: &str| Ok(fs::remove_file(path)?);
        let data = directory.path().join("data");
        let core =
            Core::with_recycler(&data, Box::new(page.clone()), String::new(), deleted).unwrap();
        Setup {
            directory,
            core,
            page,
        }
    }

    impl Setup {
        fn path(&self, relative: &str) -> String {
            join(&self.directory.path().to_string_lossy(), relative)
        }

        fn image(&self, relative: &str, shade: u8) {
            let path = self.path(relative);
            fs::create_dir_all(Path::new(&path).parent().unwrap()).unwrap();
            let image = image::RgbImage::from_pixel(192, 108, image::Rgb([shade, 0, 0]));
            fs::write(path, imaging::encode_png(&image.into()).unwrap()).unwrap();
        }

        fn configured(self) -> Self {
            let settings = json!({
                "screenshotFolderPath": self.path("source"), "destinationFolderPath": self.path("output"),
                "keepOriginalImage": false, "gyazoAccessToken": "tökén", "cropInsets": insets(),
            });
            self.core.set_settings(&settings).unwrap();
            self
        }
    }

    #[test]
    fn settings_are_missing_at_first_and_the_token_is_never_saved_as_text() {
        let setup = setup();
        assert!(setup.core.public_settings().is_none());
        assert_eq!(
            setup.core.folder_health().unwrap()["source"]["status"],
            "not-configured"
        );
        let setup = setup.configured();
        let saved = fs::read_to_string(setup.path("data/config.json")).unwrap();
        assert!(!saved.contains("tökén") && saved.contains("gyazoAccessTokenEncrypted"));
        let settings = setup.core.public_settings().unwrap();
        assert_eq!(settings["gyazoAccessToken"], "tökén");
        assert!(settings.get("gyazoAccessTokenEncrypted").is_none());
        assert_eq!(
            setup.core.folder_health().unwrap()["source"]["status"],
            "available"
        );
        let nested = json!({
            "screenshotFolderPath": setup.path("source"), "destinationFolderPath": setup.path("source/sub"),
            "keepOriginalImage": false, "cropInsets": insets(),
        });
        assert_eq!(
            setup.core.set_settings(&nested).unwrap_err().code,
            "INVALID_SETTINGS_PATHS"
        );
    }

    #[test]
    fn lists_images_and_warns_once_about_a_damaged_one() {
        let setup = setup().configured();
        setup.image("source/a.png", 1);
        fs::write(setup.path("source/broken.png"), "x").unwrap();
        fs::write(setup.path("source/notes.txt"), "x").unwrap();
        for _ in 0..2 {
            let images = setup.core.screenshots(&setup.path("source")).unwrap();
            assert_eq!(images.len(), 1);
            assert_eq!(
                (&images[0]["name"], &images[0]["width"]),
                (&json!("a.png"), &json!(192))
            );
            assert!(images[0]["modified"].as_i64().unwrap() > 1_600_000_000_000);
        }
        let sent = setup.page.0.lock().unwrap();
        assert_eq!(
            sent.iter()
                .filter(|(event, _)| event == IMAGE_WARNING)
                .count(),
            1
        );
        assert_eq!(
            sent.iter()
                .find(|(event, _)| event == IMAGE_WARNING)
                .unwrap()
                .1["message"],
            "Could not load broken.png"
        );
        assert_eq!(
            setup
                .core
                .screenshots(&setup.path("output"))
                .unwrap_err()
                .code,
            "PATH_NOT_ALLOWED"
        );
    }

    #[test]
    fn crops_and_keeps_favourites_and_tags_with_the_image() {
        let setup = setup().configured();
        setup.image("source/a.png", 1);
        let (source, output) = (setup.path("source"), setup.path("output"));
        let configuration = json!({ "cropInsets": insets() });
        let result = setup
            .core
            .crop(
                &source,
                &output,
                true,
                vec!["a.png".into()],
                Some(configuration),
            )
            .unwrap();
        let folder = result["croppedImages"][0]["folder"]
            .as_str()
            .unwrap()
            .to_string();
        let cropped = setup.path(&format!("output/cropped/{folder}/cropped_a.png"));
        assert_eq!(imaging::dimensions(Path::new(&cropped)).unwrap(), (187, 78));
        assert!(Path::new(&setup.path(&format!("output/original/{folder}/a.png"))).exists());
        assert!(!Path::new(&setup.path("source/a.png")).exists());

        assert!(setup
            .core
            .toggle_favourite(&output, &folder, "cropped_a.png")
            .unwrap());
        setup
            .core
            .set_tags(&output, &folder, "cropped_a.png", vec!["Raid".into()])
            .unwrap();
        fs::rename(
            &cropped,
            setup.path(&format!("output/cropped/{folder}/renamed.png")),
        )
        .unwrap();
        setup.core.invalidate(None);
        let images = setup.core.folder_images(&output, &folder).unwrap();
        assert_eq!(images[0]["name"], "renamed.png");
        assert_eq!(images[0]["favourite"], true);
        assert_eq!(images[0]["tags"], json!(["Raid"]));
        let folders = setup.core.cropped_folders(&output).unwrap();
        assert_eq!(folders[0]["favouriteCount"], 1);
        assert_eq!(folders[0]["searchText"], "renamed.png\nraid");
        assert!(!setup
            .core
            .toggle_favourite(&output, &folder, "renamed.png")
            .unwrap());
        assert!(setup
            .core
            .crop(&source, &output, true, vec!["..".into()], None)
            .is_err());
        assert!(setup
            .core
            .crop(&output, &output, true, vec!["a.png".into()], None)
            .is_err());
    }

    #[test]
    fn entries_with_a_version_1_id_are_carried_over() {
        let setup = setup().configured();
        setup.image("output/cropped/14-09-26/a.png", 1);
        let path = setup.path("output/cropped/14-09-26/a.png");
        let stats = stat(Path::new(&path)).unwrap();
        let legacy = cache_key(&path, stats.size, stats.mtime_ms);
        setup
            .core
            .store
            .set(
                "gyazoUploads",
                json!({ legacy.clone(): { "imageId": "abc" } }),
            )
            .unwrap();
        setup
            .core
            .store
            .set("favouriteImages", json!({ legacy: true }))
            .unwrap();
        let images = setup
            .core
            .folder_images(&setup.path("output"), "14-09-26")
            .unwrap();
        assert_eq!(images[0]["gyazoUrl"], "https://i.gyazo.com/abc.png");
        assert_eq!(images[0]["favourite"], true);
        let id = images[0]["id"].as_str().unwrap();
        assert_eq!(
            setup.core.store.object("gyazoUploads")[id]["imageId"],
            "abc"
        );
        assert_eq!(setup.core.store.object("favouriteImages")[id], true);
    }

    #[test]
    fn folders_are_newest_first_and_other_names_come_last() {
        let setup = setup().configured();
        assert!(setup
            .core
            .cropped_folders(&setup.path("output"))
            .unwrap()
            .is_empty());
        setup.core.invalidate(None);
        for name in ["01-02-25", "notes", "28-12-24", "03-01-26"] {
            fs::create_dir_all(setup.path(&format!("output/cropped/{name}"))).unwrap();
        }
        setup.core.invalidate(None);
        let folders = setup.core.cropped_folders(&setup.path("output")).unwrap();
        let names: Vec<_> = folders
            .iter()
            .map(|folder| folder["folderName"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["03-01-26", "01-02-25", "28-12-24", "notes"]);
    }

    #[test]
    fn imports_files_under_a_free_name() {
        let setup = setup().configured();
        setup.image("elsewhere/a.png", 1);
        setup.image("source/a.png", 2);
        let result = setup
            .core
            .import_files(
                vec![setup.path("elsewhere/a.png"), setup.path("elsewhere/b.gif")],
                &[],
            )
            .unwrap();
        assert_eq!(result["imported"], json!([{ "name": "a (2).png" }]));
        assert_eq!(
            result["failed"],
            json!([{ "filename": "b.gif", "error": "Unsupported image format" }])
        );
    }

    #[test]
    fn a_renamed_folder_is_found_again() {
        let setup = setup().configured();
        setup.core.monitor().stop();
        fs::rename(setup.path("source"), setup.path("moved")).unwrap();
        let health = setup.core.folder_health().unwrap();
        assert_eq!(
            health["recovered"]["screenshotFolderPath"],
            setup.path("moved")
        );
        assert_eq!(
            setup.core.public_settings().unwrap()["screenshotFolderPath"],
            setup.path("moved")
        );
        setup.core.monitor().stop();
        fs::remove_dir(setup.path("moved")).unwrap();
        assert_eq!(
            setup.core.folder_health().unwrap()["source"]["status"],
            "missing"
        );
    }

    #[test]
    fn an_unfinished_upload_is_offered_again() {
        let setup = setup().configured();
        assert_eq!(setup.core.pending_upload().unwrap(), Value::Null);
        let queue = json!([{ "folder": "14-09-26", "name": "a.png", "status": "queued" }, { "folder": "14-09-26", "name": "b.png", "status": "complete" }]);
        setup.core.store.set("gyazoUploadQueue", queue).unwrap();
        let pending = setup.core.pending_upload().unwrap();
        assert_eq!(
            pending["selectedImages"],
            json!([{ "folder": "14-09-26", "name": "a.png" }])
        );
        setup
            .core
            .store
            .set("pendingGyazoUpload", json!({ "old": 1 }))
            .unwrap();
        assert_eq!(setup.core.pending_upload().unwrap(), json!({ "old": 1 }));
        assert_eq!(
            setup.core.pending_upload().unwrap()["outputPath"],
            setup.path("output")
        );
    }

    #[test]
    fn a_failed_upload_stays_in_the_queue_and_the_token_stays_out_of_the_report() {
        let setup = setup().configured();
        setup.image("output/cropped/14-09-26/a.png", 1);
        // Nothing listens on this port, so every attempt fails at once.
        let image = || {
            vec![ImageReference {
                folder: "14-09-26".into(),
                name: "a.png".into(),
            }]
        };
        let output = setup.path("output");
        let upload = setup.core.upload(&output, "tökén-abc", image());
        let result = tauri::async_runtime::block_on(upload).unwrap();
        assert_eq!(result["failed"].as_array().unwrap().len(), 1);
        assert_eq!(result["skipped"], 0);
        assert_eq!(
            setup.core.store.array("gyazoUploadQueue")[0]["status"],
            "failed"
        );
        assert!(!setup.core.cancel_upload());
        let report = setup.path("report.json");
        setup
            .core
            .export_diagnostics(Path::new(&report), json!({}))
            .unwrap();
        let report = fs::read_to_string(report).unwrap();
        assert!(!report.contains("tökén") && !report.contains("screenshotFolderPath"));
        assert!(report.contains("uploadQueue"));
    }

    #[test]
    fn only_dated_folders_of_the_configured_destination_can_be_opened() {
        let setup = setup().configured();
        let output = setup.path("output");
        let folder = setup.core.cropped_folder(&output, "14-09-26").unwrap();
        assert_eq!(folder, setup.path("output/cropped/14-09-26"));
        for (root, name) in [
            (output.as_str(), ".."),
            (&output, "a/b"),
            (&output, ""),
            ("", "14-09-26"),
            (r"C:\Windows", "14-09-26"),
        ] {
            assert!(setup.core.cropped_folder(root, name).is_err());
        }
    }

    #[test]
    fn deletes_with_a_result_for_each_image() {
        let setup = setup().configured();
        let image = ImageReference {
            folder: "14-09-26".into(),
            name: "missing.png".into(),
        };
        let result = setup
            .core
            .delete_cropped(&setup.path("output"), vec![image])
            .unwrap();
        assert_eq!(result["deleted"], json!([]));
        assert_eq!(result["failed"][0]["filename"], "missing.png");
    }
}
