//! The window and the tray icon.

use crate::app::{Core, Progress, Surface};
use crate::window_bounds::{window_bounds, Area};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::{Color, NewWindowResponse, PageLoadEvent};
use tauri::window::{ProgressBarState, ProgressBarStatus};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Url, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};

pub const MAIN: &str = "main";
const TITLE: &str = "RPUK Screenshot Cropper";

pub struct AppSurface(pub AppHandle);

impl Surface for AppSurface {
    fn send(&self, event: &str, payload: Value) {
        let _ = self.0.emit(event, payload);
    }

    fn progress(&self, progress: Progress) {
        let (status, progress) = match progress {
            Progress::Done => (ProgressBarStatus::None, None),
            Progress::Unknown => (ProgressBarStatus::Indeterminate, None),
            Progress::Part(value) => {
                let percent = (value.clamp(0.0, 1.0) * 100.0).round() as u64;
                (ProgressBarStatus::Normal, Some(percent))
            }
        };
        if let Some(window) = self.0.get_webview_window(MAIN) {
            let _ = window.set_progress_bar(ProgressBarState {
                status: Some(status),
                progress,
            });
        }
    }
}

pub fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Only the app's own page may be shown.
fn is_own_page(url: &Url) -> bool {
    match url.host_str() {
        Some("tauri.localhost") => true,
        Some("localhost") => cfg!(debug_assertions),
        _ => url.scheme() == "tauri" || url.as_str() == "about:blank",
    }
}

/// Sets the size from the screen the mouse is on, and centres the window there.
fn place(window: &WebviewWindow) -> tauri::Result<()> {
    let cursor = window.cursor_position()?;
    let monitor = match window.monitor_from_point(cursor.x, cursor.y)? {
        Some(monitor) => monitor,
        None => match window.primary_monitor()? {
            Some(monitor) => monitor,
            None => return Ok(()),
        },
    };
    let scale = monitor.scale_factor();
    let logical = |value: f64| value / scale;
    let work = monitor.work_area();
    let bounds = window_bounds(
        (
            logical(monitor.size().width.into()),
            logical(monitor.size().height.into()),
        ),
        Area {
            x: logical(work.position.x.into()),
            y: logical(work.position.y.into()),
            width: logical(work.size.width.into()),
            height: logical(work.size.height.into()),
        },
    );
    let physical = |value: f64| (value * scale).round();
    // The position first, because moving to a screen with another scale changes the size.
    window.set_position(PhysicalPosition::new(
        physical(bounds.x) as i32,
        physical(bounds.y) as i32,
    ))?;
    window.set_size(PhysicalSize::new(
        physical(bounds.width) as u32,
        physical(bounds.height) as u32,
    ))
}

pub fn open(app: &AppHandle, core: &Arc<Core>, webview_data: Option<PathBuf>) -> tauri::Result<()> {
    let mut builder = WebviewWindowBuilder::new(app, MAIN, WebviewUrl::default())
        .title(TITLE)
        .decorations(false)
        .shadow(true)
        .visible(false)
        .background_color(Color(9, 10, 12, 255))
        .browser_accelerator_keys(false)
        .zoom_hotkeys_enabled(false)
        .general_autofill_enabled(false)
        .on_navigation(is_own_page)
        .on_new_window(|url, _| {
            if matches!(url.scheme(), "http" | "https") {
                let _ = tauri_plugin_opener::open_url(url.as_str(), None::<&str>);
            }
            NewWindowResponse::Deny
        })
        .on_page_load(|window, payload| {
            if payload.event() == PageLoadEvent::Finished {
                let _ = window.show();
                let _ = window.set_focus();
            }
        });
    if let Some(directory) = webview_data {
        builder = builder.data_directory(directory);
    }
    let window = builder.build()?;
    place(&window)?;

    let maximized = AtomicBool::new(false);
    let asking = Arc::new(AtomicBool::new(false));
    let (this, core) = (window.clone(), core.clone());
    window.on_window_event(move |event| match event {
        WindowEvent::Resized(_) => {
            let now = this.is_maximized().unwrap_or(false);
            if maximized.swap(now, Ordering::SeqCst) != now {
                let _ = this.emit(
                    if now {
                        "window:maximized"
                    } else {
                        "window:restored"
                    },
                    (),
                );
            }
        }
        WindowEvent::CloseRequested { api, .. }
            if core.unsaved_crop_area.load(Ordering::SeqCst) =>
        {
            api.prevent_close();
            if !asking.swap(true, Ordering::SeqCst) {
                ask_before_closing(this.clone(), asking.clone());
            }
        }
        _ => {}
    });
    Ok(())
}

fn ask_before_closing(window: WebviewWindow, asking: Arc<AtomicBool>) {
    show(window.app_handle());
    std::thread::spawn(move || {
        let answer = rfd::MessageDialog::new()
            .set_parent(&window)
            .set_level(rfd::MessageLevel::Warning)
            .set_title(TITLE)
            .set_description("Discard unsaved crop-area changes?")
            .set_buttons(rfd::MessageButtons::OkCancel)
            .show();
        asking.store(false, Ordering::SeqCst);
        if answer == rfd::MessageDialogResult::Ok {
            let _ = window.destroy();
        }
    });
}

pub fn add_tray(app: &AppHandle, core: &Arc<Core>) -> tauri::Result<()> {
    let paused = core.monitoring_paused();
    let open = MenuItem::with_id(
        app,
        "show",
        "Show RPUK Screenshot Cropper",
        true,
        None::<&str>,
    )?;
    let pause = CheckMenuItem::with_id(
        app,
        "pause",
        "Pause folder monitoring",
        true,
        paused,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &pause, &separator, &quit])?;
    let core = core.clone();
    let mut tray = TrayIconBuilder::with_id("tray")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip(format!("{TITLE} v{}", app.package_info().version))
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "show" => show(app),
            "pause" => {
                let paused = pause.is_checked().unwrap_or(false);
                let core = core.clone();
                std::thread::spawn(move || core.pause_monitoring(paused));
            }
            // The same as the close button, so that unsaved changes are asked about here too.
            "quit" => match app.get_webview_window(MAIN) {
                Some(window) => drop(window.close()),
                None => app.exit(0),
            },
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}
