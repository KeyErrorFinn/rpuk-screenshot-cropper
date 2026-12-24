//! What the page may ask for. `src/renderer/src/bridge.js` calls these. Every argument is checked in `Core`.

use crate::app::Core;
use crate::contracts::ImageReference;
use crate::error::{AppError, Result};
use crate::node_compat::now_iso;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::async_runtime::spawn_blocking;
use tauri::ipc::Response;
use tauri::{AppHandle, State, WebviewWindow};

type AppCore<'a> = State<'a, Arc<Core>>;

/// Runs slow work on another thread, so that the window never freezes.
async fn run<T: Send + 'static>(
    core: AppCore<'_>,
    work: impl FnOnce(&Core) -> Result<T> + Send + 'static,
) -> Result<T> {
    let core = core.inner().clone();
    spawn_blocking(move || work(&core))
        .await
        .map_err(|error| AppError::from(error.to_string()))?
}

fn window_error(error: tauri::Error) -> AppError {
    error.to_string().into()
}

// Window

/// Hides the window. It stays available from the tray.
#[tauri::command]
pub fn window_minimize(window: WebviewWindow) -> Result<()> {
    window.hide().map_err(window_error)
}

#[tauri::command]
pub fn window_maximize(window: WebviewWindow) -> Result<()> {
    if window.is_maximized().map_err(window_error)? {
        window.unmaximize().map_err(window_error)
    } else {
        window.maximize().map_err(window_error)
    }
}

#[tauri::command]
pub fn window_close(window: WebviewWindow) -> Result<()> {
    window.close().map_err(window_error)
}

#[tauri::command]
pub fn window_fullscreen(window: WebviewWindow, enabled: bool) -> Result<()> {
    window.set_fullscreen(enabled).map_err(window_error)
}

#[tauri::command]
pub fn window_toggle_fullscreen(window: WebviewWindow) -> Result<()> {
    let enabled = window.is_fullscreen().map_err(window_error)?;
    window.set_fullscreen(!enabled).map_err(window_error)
}

/// Unlike the minimise button, which hides the window, this leaves it in the taskbar.
#[tauri::command]
pub fn window_minimize_to_taskbar(window: WebviewWindow) -> Result<()> {
    window.minimize().map_err(window_error)
}

#[tauri::command]
pub async fn page_ready(core: AppCore<'_>) -> Result<()> {
    run(core, |core| {
        core.page_ready();
        Ok(())
    })
    .await
}

#[tauri::command]
pub fn set_unsaved_crop_area(core: AppCore<'_>, unsaved: bool) {
    core.unsaved_crop_area.store(unsaved, Ordering::SeqCst);
}

// Settings. A missing value is an empty list, because JSON has no `undefined`.

#[tauri::command]
pub async fn select_folder(window: WebviewWindow) -> Result<Vec<String>> {
    let chosen = spawn_blocking(move || rfd::FileDialog::new().set_parent(&window).pick_folder());
    let chosen = chosen
        .await
        .map_err(|error| AppError::from(error.to_string()))?;
    Ok(chosen
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect())
}

#[tauri::command]
pub async fn get_folder_health(core: AppCore<'_>) -> Result<Value> {
    run(core, Core::folder_health).await
}

#[tauri::command]
pub async fn export_diagnostics(
    app: AppHandle,
    window: WebviewWindow,
    core: AppCore<'_>,
) -> Result<bool> {
    let versions = json!({
        "version": app.package_info().version.to_string(),
        "tauri": tauri::VERSION,
        "webview2": tauri::webview_version().ok(),
        "platform": "win32",
    });
    run(core, move |core| {
        let name = format!("rpuk-cropper-diagnostics-{}.json", &now_iso()[..10]);
        let target = rfd::FileDialog::new()
            .set_parent(&window)
            .set_title("Export diagnostic report")
            .set_file_name(name)
            .add_filter("JSON report", &["json"])
            .save_file();
        let Some(target) = target else {
            return Ok(false);
        };
        core.export_diagnostics(&target, versions)?;
        Ok(true)
    })
    .await
}

#[tauri::command]
pub fn get_app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
pub async fn get_settings(core: AppCore<'_>) -> Result<Vec<Value>> {
    run(core, |core| {
        Ok(core.public_settings().into_iter().collect())
    })
    .await
}

#[tauri::command]
pub async fn set_settings(core: AppCore<'_>, value: Value) -> Result<bool> {
    run(core, move |core| core.set_settings(&value)).await
}

#[tauri::command]
pub async fn get_preference(core: AppCore<'_>, key: String) -> Result<Vec<Value>> {
    run(core, move |core| {
        Ok(core.preference(&key)?.into_iter().collect())
    })
    .await
}

#[tauri::command]
pub async fn set_preference(core: AppCore<'_>, key: String, value: Value) -> Result<bool> {
    run(core, move |core| core.set_preference(&key, value)).await
}

// Images. Files are sent as plain bytes.

#[tauri::command]
pub async fn get_screenshots(core: AppCore<'_>, input_path: String) -> Result<Vec<Value>> {
    run(core, move |core| core.screenshots(&input_path)).await
}

#[tauri::command]
pub async fn get_source_thumbnail(
    core: AppCore<'_>,
    input_path: String,
    filename: String,
) -> Result<Response> {
    run(core, move |core| {
        core.source_thumbnail(&input_path, &filename)
            .map(Response::new)
    })
    .await
}

#[tauri::command]
pub async fn get_source_image(
    core: AppCore<'_>,
    input_path: String,
    filename: String,
) -> Result<Response> {
    run(core, move |core| {
        core.source_image(&input_path, &filename).map(Response::new)
    })
    .await
}

#[tauri::command]
pub async fn get_cropped_folders(core: AppCore<'_>, output_path: String) -> Result<Vec<Value>> {
    run(core, move |core| core.cropped_folders(&output_path)).await
}

#[tauri::command]
pub async fn get_folder_images(
    core: AppCore<'_>,
    output_path: String,
    folder_name: String,
) -> Result<Vec<Value>> {
    run(core, move |core| {
        core.folder_images(&output_path, &folder_name)
    })
    .await
}

#[tauri::command]
pub async fn get_cropped_thumbnail(
    core: AppCore<'_>,
    output_path: String,
    folder_name: String,
    filename: String,
) -> Result<Response> {
    run(core, move |core| {
        core.cropped_thumbnail(&output_path, &folder_name, &filename)
            .map(Response::new)
    })
    .await
}

#[tauri::command]
pub async fn get_cropped_image(
    core: AppCore<'_>,
    output_path: String,
    folder_name: String,
    filename: String,
) -> Result<Response> {
    run(core, move |core| {
        core.cropped_image(&output_path, &folder_name, &filename)
            .map(Response::new)
    })
    .await
}

#[tauri::command]
pub async fn import_files(
    core: AppCore<'_>,
    paths: Vec<String>,
    clipboard_names: Vec<String>,
) -> Result<Value> {
    run(core, move |core| core.import_files(paths, &clipboard_names)).await
}

#[tauri::command]
pub async fn import_clipboard(core: AppCore<'_>) -> Result<Value> {
    run(core, Core::import_clipboard).await
}

#[tauri::command]
pub async fn toggle_favourite(
    core: AppCore<'_>,
    output_path: String,
    folder_name: String,
    filename: String,
) -> Result<bool> {
    run(core, move |core| {
        core.toggle_favourite(&output_path, &folder_name, &filename)
    })
    .await
}

#[tauri::command]
pub async fn set_image_tags(
    core: AppCore<'_>,
    output_path: String,
    folder_name: String,
    filename: String,
    tags: Vec<String>,
) -> Result<Vec<String>> {
    run(core, move |core| {
        core.set_tags(&output_path, &folder_name, &filename, tags)
    })
    .await
}

#[tauri::command]
pub async fn delete_cropped_images(
    core: AppCore<'_>,
    output_path: String,
    images: Vec<ImageReference>,
) -> Result<Value> {
    run(core, move |core| core.delete_cropped(&output_path, images)).await
}

#[tauri::command]
pub async fn copy_text(core: AppCore<'_>, text: String) -> Result<()> {
    run(core, move |_| Core::copy_text(&text)).await
}

#[tauri::command]
pub async fn copy_source_image(
    core: AppCore<'_>,
    input_path: String,
    filename: String,
) -> Result<()> {
    run(core, move |core| {
        core.copy_source_image(&input_path, &filename)
    })
    .await
}

#[tauri::command]
pub async fn copy_cropped_image(
    core: AppCore<'_>,
    output_path: String,
    folder_name: String,
    filename: String,
) -> Result<()> {
    run(core, move |core| {
        core.copy_cropped_image(&output_path, &folder_name, &filename)
    })
    .await
}

#[tauri::command]
pub async fn open_cropped_folder(
    core: AppCore<'_>,
    output_path: String,
    folder_name: String,
) -> Result<()> {
    run(core, move |core| {
        let folder = core.cropped_folder(&output_path, &folder_name)?;
        tauri_plugin_opener::open_path(folder, None::<&str>)
            .map_err(|error| error.to_string().into())
    })
    .await
}

// Cropping

#[tauri::command]
pub async fn crop_screenshots(
    core: AppCore<'_>,
    input_path: String,
    output_path: String,
    keep_original_image: bool,
    screenshot_filenames: Vec<String>,
    crop_configuration: Option<Value>,
) -> Result<Value> {
    run(core, move |core| {
        core.crop(
            &input_path,
            &output_path,
            keep_original_image,
            screenshot_filenames,
            crop_configuration,
        )
    })
    .await
}

#[tauri::command]
pub async fn undo_last_crop(core: AppCore<'_>) -> Result<Value> {
    run(core, |core| core.undo_crop(None)).await
}

#[tauri::command]
pub async fn undo_crop_batch(core: AppCore<'_>, id: String) -> Result<Value> {
    run(core, move |core| core.undo_crop(Some(&id))).await
}

#[tauri::command]
pub async fn get_crop_batches(core: AppCore<'_>) -> Result<Vec<Value>> {
    run(core, |core| Ok(core.crop_batches())).await
}

// Gyazo

#[tauri::command]
pub async fn upload_to_gyazo(
    core: AppCore<'_>,
    output_path: String,
    access_token: String,
    selected_images: Vec<ImageReference>,
) -> Result<Value> {
    let core = core.inner().clone();
    core.upload(&output_path, &access_token, selected_images)
        .await
}

#[tauri::command]
pub async fn get_pending_upload(core: AppCore<'_>) -> Result<Value> {
    run(core, Core::pending_upload).await
}

#[tauri::command]
pub fn cancel_upload(core: AppCore<'_>) -> bool {
    core.cancel_upload()
}
