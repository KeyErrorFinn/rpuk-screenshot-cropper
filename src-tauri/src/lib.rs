pub mod app;
mod commands;
pub mod contracts;
pub mod crop_settings;
pub mod crop_transaction;
pub mod error;
pub mod folder_monitor;
pub mod folders;
pub mod gyazo;
pub mod image_index;
pub mod imaging;
pub mod legacy_import;
pub mod logger;
pub mod node_compat;
pub mod path_security;
pub mod pipeline;
pub mod secrets;
pub mod store;
mod window;
pub mod window_bounds;

use app::Core;
use logger::Logger;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::{AppHandle, Manager, RunEvent};

const APP_ID: &str = "com.rpuk.screenshotcropper";
const TITLE: &str = "RPUK Screenshot Cropper";

/// Where this copy of the app keeps its data. The options are only for tests.
struct Locations {
    data: PathBuf,
    /// The data of version 2.x and older.
    legacy: Option<PathBuf>,
    webview: Option<PathBuf>,
    gyazo: String,
}

impl Locations {
    fn new(app_data: &Path, arguments: &[String]) -> Self {
        let option = |name: &str| {
            let found = arguments
                .iter()
                .find_map(|argument| argument.strip_prefix(name)?.strip_prefix('='));
            found.filter(|value| !value.is_empty())
        };
        let Some(data) = option("--user-data-dir").map(PathBuf::from) else {
            return Self {
                data: app_data.join(APP_ID),
                legacy: Some(app_data.join("rpuk-screenshot-cropper")),
                webview: None,
                gyazo: gyazo::ENDPOINT.into(),
            };
        };
        // Uploads can only be sent to this computer instead, and only with separate data.
        let gyazo =
            option("--gyazo-endpoint").filter(|address| address.starts_with("http://127.0.0.1:"));
        Self {
            webview: Some(data.join("webview")),
            legacy: option("--legacy-data-dir").map(PathBuf::from),
            gyazo: gyazo.unwrap_or(gyazo::ENDPOINT).into(),
            data,
        }
    }
}

fn fail(message: &str) -> ! {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(TITLE)
        .set_description(message)
        .show();
    std::process::exit(1)
}

/// Copies the data of the Electron version. If that fails the user decides, because crop history is involved.
fn import_old_data(locations: &Locations) {
    let Some(old) = &locations.legacy else { return };
    let logger = Logger::new(locations.data.join("logs"));
    loop {
        let error = match legacy_import::import(old, &locations.data) {
            Ok(legacy_import::Outcome::NotNeeded) => return,
            Ok(legacy_import::Outcome::Imported) => {
                return logger.info("import.finished", json!({}))
            }
            Err(error) => error,
        };
        logger.error("import.failed", json!({ "error": error.message }));
        let answer = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title(TITLE)
            .set_description(format!(
                "Your settings and crop history from the previous version could not be copied. Nothing has been changed or deleted.\n\n{error}\n\nYes: try again\nNo: start without them\nCancel: quit"
            ))
            .set_buttons(rfd::MessageButtons::YesNoCancel)
            .show();
        match answer {
            rfd::MessageDialogResult::Yes => {}
            rfd::MessageDialogResult::No => return,
            _ => std::process::exit(0),
        }
    }
}

fn start(app: &AppHandle, locations: Locations) -> error::Result<()> {
    import_old_data(&locations);
    let surface = Box::new(window::AppSurface(app.clone()));
    let core = Core::new(&locations.data, surface, locations.gyazo)?;
    core.prepare();
    app.manage(core.clone());
    let shown = |error: tauri::Error| error::AppError::from(error.to_string());
    window::open(app, &core, locations.webview).map_err(shown)?;
    window::add_tray(app, &core).map_err(shown)?;
    core.clean_up_later();
    Ok(())
}

pub fn run() {
    let id: Vec<u16> = APP_ID.encode_utf16().chain([0]).collect();
    // SAFETY: the string ends in a null and outlives the call.
    let _ = unsafe {
        windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(windows::core::PCWSTR(
            id.as_ptr(),
        ))
    };
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            commands::window_minimize,
            commands::window_maximize,
            commands::window_close,
            commands::window_fullscreen,
            commands::window_toggle_fullscreen,
            commands::window_minimize_to_taskbar,
            commands::page_ready,
            commands::set_unsaved_crop_area,
            commands::select_folder,
            commands::get_folder_health,
            commands::export_diagnostics,
            commands::get_app_version,
            commands::get_settings,
            commands::set_settings,
            commands::get_preference,
            commands::set_preference,
            commands::get_screenshots,
            commands::get_source_thumbnail,
            commands::get_source_image,
            commands::get_cropped_folders,
            commands::get_folder_images,
            commands::get_cropped_thumbnail,
            commands::get_cropped_image,
            commands::import_files,
            commands::import_clipboard,
            commands::toggle_favourite,
            commands::set_image_tags,
            commands::delete_cropped_images,
            commands::copy_text,
            commands::copy_source_image,
            commands::copy_cropped_image,
            commands::open_cropped_folder,
            commands::crop_screenshots,
            commands::undo_last_crop,
            commands::undo_crop_batch,
            commands::get_crop_batches,
            commands::upload_to_gyazo,
            commands::get_pending_upload,
            commands::cancel_upload,
        ])
        .setup(|app| {
            let arguments: Vec<String> = std::env::args().skip(1).collect();
            let locations = Locations::new(&app.path().data_dir()?, &arguments);
            let app = app.handle().clone();
            // Not on the main thread: importing can take a while, and the window needs a running event loop.
            std::thread::spawn(move || {
                if let Err(error) = start(&app, locations) {
                    fail(&format!("The app could not start.\n\n{error}"));
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .unwrap_or_else(|error| fail(&format!("The app could not start.\n\n{error}")))
        .run(|app, event| {
            if let RunEvent::Exit = event {
                if let Some(core) = app.try_state::<Arc<Core>>() {
                    core.shut_down();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locations(arguments: &[&str]) -> Locations {
        let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
        Locations::new(Path::new(r"C:\Roaming"), &arguments)
    }

    #[test]
    fn normal_starts_use_the_app_folder_and_the_real_service() {
        let locations = locations(&[
            "--gyazo-endpoint=http://127.0.0.1:1/",
            r"--legacy-data-dir=C:\other",
        ]);
        assert_eq!(
            locations.data,
            Path::new(r"C:\Roaming\com.rpuk.screenshotcropper")
        );
        assert_eq!(
            locations.legacy.unwrap(),
            Path::new(r"C:\Roaming\rpuk-screenshot-cropper")
        );
        assert_eq!(locations.gyazo, gyazo::ENDPOINT);
    }

    #[test]
    fn tests_never_touch_real_data_or_other_servers() {
        let own = locations(&[
            r"--user-data-dir=C:\test",
            "--gyazo-endpoint=http://127.0.0.1:81/up",
        ]);
        assert_eq!(own.data, Path::new(r"C:\test"));
        assert!(own.legacy.is_none());
        assert_eq!(own.gyazo, "http://127.0.0.1:81/up");
        let other = locations(&[
            r"--user-data-dir=C:\test",
            "--gyazo-endpoint=https://example.com",
        ]);
        assert_eq!(other.gyazo, gyazo::ENDPOINT);
    }
}
