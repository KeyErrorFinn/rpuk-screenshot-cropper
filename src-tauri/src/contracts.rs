//! Checks on arguments from the page: the limits the zod schemas set in the Electron version.

use crate::error::{AppError, Result};
use serde::Deserialize;
use serde_json::{Map, Value};

const PREFERENCES: [&str; 4] = [
    "walkthroughComplete",
    "cropRecoveryNotice",
    "workspacePreferences",
    "activityHistory",
];

#[derive(Clone, Debug, Deserialize)]
pub struct ImageReference {
    pub folder: String,
    pub name: String,
}

fn length(value: &str) -> usize {
    value.encode_utf16().count()
}

fn text(value: &str, maximum: usize, label: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || length(value) > maximum {
        return Err(AppError::invalid_arguments(format!("Invalid {label}")));
    }
    Ok(value.to_string())
}

pub fn path(value: &str) -> Result<String> {
    text(value, 32767, "path")
}

pub fn child(value: &str) -> Result<String> {
    let value = text(value, 255, "path segment")?;
    if value.contains(['/', '\\']) || value == "." || value == ".." {
        return Err(AppError::invalid_arguments("Invalid path segment"));
    }
    Ok(value)
}

pub fn list<T, U>(
    values: Vec<T>,
    maximum: usize,
    check: impl Fn(T) -> Result<U>,
) -> Result<Vec<U>> {
    if values.len() > maximum {
        return Err(AppError::invalid_arguments("Too many items in one request"));
    }
    values.into_iter().map(check).collect()
}

pub fn images(values: Vec<ImageReference>) -> Result<Vec<ImageReference>> {
    list(values, 1000, |image| {
        Ok(ImageReference {
            folder: child(&image.folder)?,
            name: child(&image.name)?,
        })
    })
}

pub fn filenames(values: Vec<String>) -> Result<Vec<String>> {
    if values.is_empty() {
        return Err(AppError::invalid_arguments("Invalid crop request"));
    }
    list(values, 1000, |value| child(&value))
}

pub fn tags(values: Vec<String>) -> Result<Vec<String>> {
    let values = list(values, 50, |value| text(&value, 40, "tag"))?;
    if values.len() > 20 {
        return Err(AppError::invalid_arguments("Invalid tags"));
    }
    let mut unique: Vec<String> = Vec::new();
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    Ok(unique)
}

pub fn preference(key: &str) -> Result<&str> {
    if PREFERENCES.contains(&key) {
        return Ok(key);
    }
    Err(AppError::invalid_arguments("Unknown preference"))
}

pub fn batch(value: &str) -> Result<String> {
    text(value, 128, "batch")
}

pub fn token(value: &str) -> Result<&str> {
    if length(value) > 4096 {
        return Err(AppError::invalid_arguments("Invalid access token"));
    }
    Ok(value)
}

pub fn clipboard_text(value: &str) -> Result<&str> {
    if value.is_empty() || length(value) > 1_000_000 {
        return Err(AppError::invalid_arguments("Invalid text"));
    }
    Ok(value)
}

fn object<'a>(value: &'a Value, label: &str) -> Result<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| AppError::invalid_arguments(format!("Invalid {label}")))
}

fn crop_insets(value: &Value) -> Result<Value> {
    let value = object(value, "crop area")?;
    let mut result = Map::new();
    let invalid = || AppError::invalid_arguments("Invalid crop area");
    for edge in ["top", "right", "bottom", "left"] {
        let number = value
            .get(edge)
            .filter(|item| item.as_f64().is_some_and(|n| n >= 0.0));
        result.insert(edge.to_string(), number.ok_or_else(invalid)?.clone());
    }
    for reference in ["referenceWidth", "referenceHeight"] {
        if let Some(item) = value.get(reference) {
            if !item.as_f64().is_some_and(|number| number > 0.0) {
                return Err(invalid());
            }
            result.insert(reference.to_string(), item.clone());
        }
    }
    Ok(Value::Object(result))
}

fn crop_presets(value: &Value) -> Result<Value> {
    object(value, "crop presets")?
        .iter()
        .map(|(key, preset)| Ok((key.clone(), crop_insets(preset)?)))
        .collect::<Result<Map<_, _>>>()
        .map(Value::Object)
}

pub fn crop_configuration(value: Option<Value>) -> Result<Value> {
    let mut result = Map::new();
    let Some(value) = value else {
        return Ok(Value::Object(result));
    };
    let value = object(&value, "crop configuration")?;
    if let Some(insets) = value.get("cropInsets") {
        result.insert("cropInsets".into(), crop_insets(insets)?);
    }
    if let Some(presets) = value.get("cropPresets") {
        result.insert("cropPresets".into(), crop_presets(presets)?);
    }
    Ok(Value::Object(result))
}

/// Checked settings with only the known keys.
pub fn settings(value: &Value) -> Result<Map<String, Value>> {
    let value = object(value, "settings")?;
    let mut result = Map::new();
    for key in ["screenshotFolderPath", "destinationFolderPath"] {
        let folder = value.get(key).and_then(Value::as_str).unwrap_or("");
        result.insert(key.to_string(), path(folder)?.into());
    }
    let keep = value.get("keepOriginalImage").and_then(Value::as_bool);
    let keep = keep.ok_or_else(|| AppError::invalid_arguments("Invalid settings"))?;
    result.insert("keepOriginalImage".into(), keep.into());
    if let Some(item) = value.get("gyazoAccessToken") {
        let item = item
            .as_str()
            .ok_or_else(|| AppError::invalid_arguments("Invalid access token"))?;
        result.insert("gyazoAccessToken".into(), token(item)?.into());
    }
    let insets = value.get("cropInsets").unwrap_or(&Value::Null);
    result.insert("cropInsets".into(), crop_insets(insets)?);
    if let Some(presets) = value.get("cropPresets") {
        result.insert("cropPresets".into(), crop_presets(presets)?);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reference(folder: &str, name: &str) -> ImageReference {
        ImageReference {
            folder: folder.into(),
            name: name.into(),
        }
    }

    #[test]
    fn rejects_traversal_oversized_batches_and_malformed_settings() {
        assert_eq!(
            child("../escape").unwrap_err().code,
            "INVALID_IPC_ARGUMENTS"
        );
        assert!(child(&"x".repeat(256)).is_err());
        assert!(images(vec![reference("date", "shot.png"); 1001]).is_err());
        assert!(images(vec![reference("..", "shot.png")]).is_err());
        let insets = json!({ "top": 0, "right": 0, "bottom": 0, "left": 0 });
        let settings_with = |keep: Value, insets: Value| json!({ "screenshotFolderPath": "C:/source", "destinationFolderPath": "C:/output", "keepOriginalImage": keep, "cropInsets": insets });
        assert!(settings(&settings_with(json!("yes"), insets.clone())).is_err());
        assert!(settings(&settings_with(json!(true), json!({ "top": -1 }))).is_err());
        assert!(settings(&settings_with(json!(true), insets)).is_ok());
    }

    #[test]
    fn settings_keep_known_keys_only() {
        let value = settings(&json!({ "screenshotFolderPath": " C:/source ", "destinationFolderPath": "C:/output", "keepOriginalImage": false, "gyazoAccessToken": "", "other": 1, "cropInsets": { "top": 1, "right": 0, "bottom": 0, "left": 0, "more": 2 }, "cropPresets": {} })).unwrap();
        assert_eq!(value["screenshotFolderPath"], "C:/source");
        assert!(!value.contains_key("other"));
        assert!(value["cropInsets"].get("more").is_none());
    }

    #[test]
    fn accepts_a_complete_resolution_aware_configuration() {
        let value = json!({ "cropInsets": { "top": 36, "right": 0, "bottom": 53, "left": 0, "referenceWidth": 1920, "referenceHeight": 1080 }, "cropPresets": {} });
        assert_eq!(crop_configuration(Some(value.clone())).unwrap(), value);
        assert_eq!(crop_configuration(None).unwrap(), json!({}));
    }

    #[test]
    fn limits_preferences_filenames_and_tags() {
        assert!(preference("settings").is_err());
        assert!(preference("activityHistory").is_ok());
        assert!(filenames(vec![]).is_err());
        assert_eq!(
            tags(vec![" raid ".into(), "raid".into(), "night".into()]).unwrap(),
            ["raid", "night"]
        );
        assert!(tags((0..21).map(|index| index.to_string()).collect()).is_err());
    }
}
