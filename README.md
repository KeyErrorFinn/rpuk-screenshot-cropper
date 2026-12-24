# RPUK Screenshot Cropper

<p align="center">
  <a href="https://github.com/KeyErrorFinn/rpuk-screenshot-cropper/actions/workflows/ci.yml"><img alt="Continuous integration" src="https://github.com/KeyErrorFinn/rpuk-screenshot-cropper/actions/workflows/ci.yml/badge.svg" /></a>
  <a href="https://github.com/KeyErrorFinn/rpuk-screenshot-cropper/blob/main/package.json"><img alt="Version from package.json" src="https://img.shields.io/github/package-json/v/KeyErrorFinn/rpuk-screenshot-cropper?label=version&amp;color=2563eb" /></a>
  <a href="https://github.com/KeyErrorFinn/rpuk-screenshot-cropper/commits/main"><img alt="GitHub last commit" src="https://img.shields.io/github/last-commit/KeyErrorFinn/rpuk-screenshot-cropper" /></a>
  <a href="https://github.com/KeyErrorFinn/rpuk-screenshot-cropper/issues"><img alt="GitHub issues" src="https://img.shields.io/github/issues/KeyErrorFinn/rpuk-screenshot-cropper" /></a>
</p>

<p align="center">
  <img alt="Tauri" src="https://img.shields.io/badge/Tauri-24C8D8?logo=tauri&logoColor=fff" />
  <img alt="Rust" src="https://img.shields.io/badge/Rust-000000?logo=rust&logoColor=fff" />
  <img alt="React" src="https://img.shields.io/badge/React-20232A?logo=react&logoColor=61DAFB" />
  <img alt="JavaScript" src="https://img.shields.io/badge/JavaScript-F7DF1E?logo=javascript&logoColor=000" />
  <img alt="Vite" src="https://img.shields.io/badge/Vite-646CFF?logo=vite&logoColor=fff" />
  <img alt="Vitest" src="https://img.shields.io/badge/Vitest-6E9F18?logo=vitest&logoColor=fff" />
  <img alt="Playwright" src="https://img.shields.io/badge/Playwright-2EAD33?logo=playwright&logoColor=fff" />
</p>

A local Windows desktop utility for cropping repeated interface areas from game screenshots, organising the results by date, and optionally sharing selected images through Gyazo.

## Main workflows

- Watch a configured screenshot folder and load PNG, JPEG, and WebP images.
- Select individual screenshots or crop an entire incoming batch.
- Maintain resolution-aware crop presets for all four image edges.
- Preview removed areas and use local edge suggestions as a starting point.
- Preserve originals when configured and recover interrupted crop operations.
- Review cropped images in dated folders with search, tags, filters, favourites, zoom, and fullscreen viewing.
- Copy images or Gyazo links, upload selected images with retry and resume handling, and move unwanted images to the Recycle Bin.
- Import external files by drag and drop or paste an image from the clipboard.
- Track crop and upload activity, including the files that need attention after a failure.

All image processing and crop assistance happen locally. Images leave the computer only when the user explicitly uploads them to Gyazo.

## Installing and updating

Download the `setup.exe` of the newest [release](https://github.com/KeyErrorFinn/rpuk-screenshot-cropper/releases) and run it. It installs for the current Windows user and needs no administrator rights.

- **Updating version 3.0.0 or later:** run the newer `setup.exe`. It asks one question, shows a progress bar, and opens the app again.
- **Updating version 2.x:** the setup removes the old Electron app's program files. When version 3 first starts it copies the settings, Gyazo token, favourites, tags, and crop history. The old data in `%APPDATA%\rpuk-screenshot-cropper` is never changed or deleted.

## How it works

The React interface runs in WebView2 and calls Rust through a small bridge, `window.api`. Rust owns filesystem access, image processing, crop transactions, recovery, uploads, and the clipboard, and it checks every path and argument itself. The page has no direct access to files or the network. Cached metadata and lightweight WebP thumbnails keep large folders responsive.

```mermaid
flowchart LR
    Watcher["Screenshot folder"] --> UI["React interface"]
    UI --> Bridge["window.api bridge"]
    Bridge --> Rust["Rust core (Tauri 2)"]
    Rust --> Crop["Crop pipeline"]
    Crop --> Dated["Dated cropped folders"]
    Rust --> Recovery["Transaction and undo data"]
    Rust --> Gyazo["Optional Gyazo upload"]
```

Crop batches are staged before the source files are removed. Backups and batch metadata are kept in the app's data folder so interrupted work can be recovered, and undo will not overwrite a newer file at the original source path.

## Development

Requirements: Windows 10 or 11, Node.js 22 or later, a stable [Rust](https://rustup.rs) toolchain, and the Visual Studio C++ build tools.

```powershell
npm.cmd install
npm.cmd run dev
```

Changes to the interface appear at once. Changes to the Rust code rebuild and restart the app.

To keep a development copy away from your real settings, give it its own data folder:

```powershell
npm.cmd run dev -- -- -- --user-data-dir=C:\Temp\cropper-test
```

Useful commands:

```powershell
npm.cmd test
npm.cmd run test:ui
npm.cmd run test:rust
npm.cmd run format:check
npm.cmd run lint
npm.cmd run test:e2e
```

Build the installer with `npm.cmd run build`. It is written to `src-tauri/target/release/bundle/nsis/`. The version number is in `package.json` and `src-tauri/Cargo.toml`.

## Validation

The Rust tests cover cropping, transactions, recovery, uploads, folder monitoring, path checks, and the import from version 2.x. Crops and thumbnails are compared with files made by Sharp in version 2.0.2. The Node tests cover pure interface logic, and Vitest covers the bridge, dialogs, workspace preferences, and gallery behaviour. Playwright drives the real release build with its own data folder and a local stand-in for Gyazo.

The GitHub Actions workflow checks formatting, runs everything on Windows, and builds the installer.

## Data and recovery

Settings, image identities, crop history, upload state, logs, and thumbnails are stored in `%APPDATA%\com.rpuk.screenshotcropper`. The browser engine keeps its own cache in `%LOCALAPPDATA%\com.rpuk.screenshotcropper`. The Gyazo token is encrypted for the current Windows user.

Deleting a cropped image uses the Recycle Bin. Undoing a crop restores backed-up source images only when doing so will not overwrite a newer file.

## Keyboard and viewer controls

The keyboard button at the top right of the app shows these too.

- `F11`: full screen on or off.
- `Ctrl+M`: minimize to the taskbar. The minimize button hides the window in the tray.
- `Ctrl+W`: close the app.
- `Left` / `Right`: previous or next image.
- Mouse wheel: previous or next image in the normal viewer.
- `Space`: select the displayed image.
- `Ctrl+C`: copy the displayed image.
- `Escape`: close the viewer.
- `Ctrl` + mouse wheel: zoom in the viewer and the crop editor.
- `Ctrl+0`: reset that zoom.
- `Ctrl+Z`, `Ctrl+Y`, `Ctrl+Shift+Z`: crop-editor undo and redo.

## Project structure

- `src/renderer/`, React screens, crop controls, settings, activity, and gallery viewers. `src/bridge.js` in it is `window.api`.
- `src/shared/`, crop calculations and the type definitions of `window.api`.
- `src-tauri/src/`, the Rust core: `commands.rs` is what the page can call, `app.rs` does the work, and `window.rs` has the window and tray.
- `src-tauri/tauri.conf.json`, app, security, and packaging configuration.
- `src-tauri/installer.nsh` and `installer-update.nsh`, replacing version 2.x and one-step updates.
- `src-tauri/icons/`, application icons.
- `tests/`, Node and Vitest tests.
- `tests/e2e/`, Playwright tests of the release build.

## Supported platforms

Windows 10 and 11, 64-bit. macOS and Linux are not supported.

## Contributing

Focused fixes are welcome. Before changing behaviour, open an issue describing the problem and intended result. Keep credentials, generated secrets, personal data, and machine-specific configuration out of commits. Run the validation commands above and update this README whenever commands, configuration, paths, or supported behaviour change.

## Licence

No project-level licence is currently declared in this repository. Copyright remains with the repository owner and other contributors; obtain permission before redistributing or incorporating the code elsewhere. Third-party assets and dependencies retain their own licences.
