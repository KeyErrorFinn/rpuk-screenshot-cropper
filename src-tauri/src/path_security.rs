//! Every path that comes from the page is checked here against the saved settings.

use crate::error::{AppError, Result};
use crate::node_compat::{join, resolve};
use serde_json::Value;

fn comparable(value: &str) -> String {
    resolve(value).to_lowercase()
}

pub fn require_configured_root(
    requested: &str,
    configured: Option<&str>,
    label: &str,
) -> Result<String> {
    let Some(configured) = configured.filter(|value| !value.is_empty()) else {
        return Err(AppError::new(
            format!("{label} folder is not configured"),
            "FOLDER_NOT_CONFIGURED",
        ));
    };
    if requested.trim().is_empty() {
        return Err(AppError::new(
            format!("Invalid {label} folder"),
            "INVALID_PATH",
        ));
    }
    if comparable(requested) != comparable(configured) {
        return Err(AppError::new(
            format!("{label} folder does not match the configured folder"),
            "PATH_NOT_ALLOWED",
        ));
    }
    Ok(resolve(configured))
}

/// One plain file or folder name. A colon would name a drive or an alternate data stream.
pub fn require_child_name<'a>(value: &'a str, label: &str) -> Result<&'a str> {
    let invalid = value.trim().is_empty()
        || value == "."
        || value == ".."
        || value.contains(['/', '\\', ':', '\0']);
    if invalid {
        return Err(AppError::new(
            format!("Invalid {label}"),
            "INVALID_PATH_SEGMENT",
        ));
    }
    Ok(value)
}

/// Whether `candidate` is `root` or something below it.
pub fn is_inside(root: &str, candidate: &str) -> bool {
    let root = comparable(root);
    let candidate = comparable(candidate);
    candidate == root
        || candidate
            .strip_prefix(root.trim_end_matches('\\'))
            .is_some_and(|rest| rest.starts_with('\\'))
}

pub fn require_path_inside(root: &str, candidate: &str, label: &str) -> Result<String> {
    if is_inside(root, candidate) {
        return Ok(resolve(candidate));
    }
    Err(AppError::new(
        format!("{label} is outside the configured folder"),
        "PATH_NOT_ALLOWED",
    ))
}

/// The two folders may be the same, because output goes into its own `cropped` subfolder, but not nested.
pub fn require_compatible_folder_roots(
    source: &str,
    destination: &str,
) -> Result<(String, String)> {
    let source = resolve(source);
    let destination = resolve(destination);
    if comparable(&source) != comparable(&destination)
        && (is_inside(&source, &destination) || is_inside(&destination, &source))
    {
        return Err(AppError::new(
            "Screenshot and destination folders cannot contain one another",
            "INVALID_SETTINGS_PATHS",
        ));
    }
    Ok((source, destination))
}

pub fn setting<'a>(settings: &'a Value, key: &str) -> Option<&'a str> {
    settings.get(key).and_then(Value::as_str)
}

pub fn configured_source_path(settings: &Value, root: &str, filename: &str) -> Result<String> {
    let root = require_configured_root(
        root,
        setting(settings, "screenshotFolderPath"),
        "Screenshot",
    )?;
    let filename = require_child_name(filename, "filename")?;
    require_path_inside(&root, &join(&root, filename), "Source image")
}

pub fn configured_cropped_folder(settings: &Value, root: &str, folder: &str) -> Result<String> {
    let root = require_configured_root(
        root,
        setting(settings, "destinationFolderPath"),
        "Destination",
    )?;
    let cropped = join(&root, "cropped");
    let folder = require_child_name(folder, "folder name")?;
    require_path_inside(&cropped, &join(&cropped, folder), "Cropped folder")
}

pub fn configured_cropped_path(
    settings: &Value,
    root: &str,
    folder: &str,
    filename: &str,
) -> Result<String> {
    let folder = configured_cropped_folder(settings, root, folder)?;
    let filename = require_child_name(filename, "filename")?;
    require_path_inside(&folder, &join(&folder, filename), "Cropped image")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SOURCE: &str = r"C:\Screenshots";
    const DESTINATION: &str = r"C:\Cropped";

    fn settings() -> Value {
        json!({ "screenshotFolderPath": SOURCE, "destinationFolderPath": DESTINATION })
    }

    #[test]
    fn accepts_the_configured_roots_and_direct_image_children() {
        assert_eq!(
            require_configured_root("c:/screenshots/", Some(SOURCE), "Screenshot").unwrap(),
            SOURCE
        );
        assert_eq!(
            configured_source_path(&settings(), SOURCE, "shot.png").unwrap(),
            r"C:\Screenshots\shot.png"
        );
        assert_eq!(
            configured_cropped_path(&settings(), DESTINATION, "14-09-26", "cropped_shot.png")
                .unwrap(),
            r"C:\Cropped\cropped\14-09-26\cropped_shot.png"
        );
    }

    #[test]
    fn rejects_roots_that_do_not_match_saved_settings() {
        let error =
            require_configured_root(r"C:\Elsewhere", Some(DESTINATION), "Destination").unwrap_err();
        assert_eq!(error.code, "PATH_NOT_ALLOWED");
        let error = require_configured_root(SOURCE, None, "Screenshot").unwrap_err();
        assert_eq!(error.code, "FOLDER_NOT_CONFIGURED");
    }

    #[test]
    fn rejects_traversal_and_nested_path_segments() {
        for value in [
            "",
            " ",
            ".",
            "..",
            "../secret",
            r"..\secret",
            "folder/file",
            r"folder\file",
            "C:",
            r"C:\secret",
            "shot.png:stream",
            "a\0b",
        ] {
            assert!(require_child_name(value, "name").is_err(), "{value:?}");
        }
    }

    #[test]
    fn rejects_candidates_outside_an_approved_root() {
        assert!(
            require_path_inside(DESTINATION, r"C:\Cropped\..\Windows\secret.png", "x").is_err()
        );
        assert!(require_path_inside(DESTINATION, r"C:\CroppedElsewhere\a.png", "x").is_err());
        assert!(require_path_inside(r"C:\", r"C:\a.png", "x").is_ok());
    }

    #[test]
    fn allows_screenshots_and_output_to_share_the_same_root() {
        assert_eq!(
            require_compatible_folder_roots(SOURCE, SOURCE).unwrap(),
            (SOURCE.to_string(), SOURCE.to_string())
        );
    }

    #[test]
    fn allows_separate_roots_but_rejects_distinct_parent_and_child_roots() {
        assert!(require_compatible_folder_roots(SOURCE, r"D:\Cropped").is_ok());
        for (source, destination) in [
            (SOURCE, r"C:\Screenshots\Exports"),
            (r"C:\Screenshots\Incoming", SOURCE),
        ] {
            let error = require_compatible_folder_roots(source, destination).unwrap_err();
            assert_eq!(error.code, "INVALID_SETTINGS_PATHS");
        }
    }
}
