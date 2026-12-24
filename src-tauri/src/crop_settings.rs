//! Which part of a screenshot to keep. The page has the same calculations in src/shared/cropSettings.js.

use crate::error::{AppError, Result};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct Region {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Insets {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

pub fn default_insets() -> Value {
    json!({ "top": 36, "right": 0, "bottom": 53, "left": 0 })
}

/// `Math.max(0, Math.round(value))`: halves round up.
fn pixels(value: f64) -> f64 {
    if value.is_finite() {
        (value + 0.5).floor().max(0.0)
    } else {
        0.0
    }
}

fn number(value: &Value, key: &str) -> f64 {
    value.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn scale(insets: &Value, width: u32, height: u32) -> Insets {
    let (width, height) = (f64::from(width), f64::from(height));
    let reference = |key: &str, fallback: f64| match number(insets, key) {
        value if value > 0.0 => value,
        _ => fallback,
    };
    let reference_width = reference("referenceWidth", width);
    let reference_height = reference("referenceHeight", height);
    let edge = |key: &str| pixels(number(insets, key));
    Insets {
        top: pixels(edge("top") * height / reference_height),
        right: pixels(edge("right") * width / reference_width),
        bottom: pixels(edge("bottom") * height / reference_height),
        left: pixels(edge("left") * width / reference_width),
    }
}

/// The saved preset for this exact resolution, or else the last crop area scaled to it.
pub fn insets_for_resolution(configuration: &Value, width: u32, height: u32) -> Insets {
    let preset = configuration
        .get("cropPresets")
        .and_then(|presets| presets.get(format!("{width}x{height}")));
    let fallback = default_insets();
    let insets = preset
        .or_else(|| configuration.get("cropInsets"))
        .unwrap_or(&fallback);
    scale(insets, width, height)
}

pub fn crop_region(width: u32, height: u32, insets: Insets) -> Result<Region> {
    let (full_width, full_height) = (f64::from(width), f64::from(height));
    if width == 0
        || height == 0
        || insets.left + insets.right >= full_width
        || insets.top + insets.bottom >= full_height
    {
        return Err(AppError::from(
            "Crop margins must leave part of the image visible",
        ));
    }
    Ok(Region {
        left: insets.left as u32,
        top: insets.top as u32,
        width: (full_width - insets.left - insets.right) as u32,
        height: (full_height - insets.top - insets.bottom) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insets(top: f64, right: f64, bottom: f64, left: f64) -> Insets {
        Insets {
            top,
            right,
            bottom,
            left,
        }
    }

    #[test]
    fn keeps_the_existing_1080p_crop_as_the_default() {
        let area = insets_for_resolution(&json!({}), 1920, 1080);
        assert_eq!(
            crop_region(1920, 1080, area).unwrap(),
            Region {
                left: 0,
                top: 36,
                width: 1920,
                height: 991
            }
        );
    }

    #[test]
    fn supports_cropping_all_four_edges() {
        assert_eq!(
            crop_region(1920, 1080, insets(10.0, 20.0, 30.0, 40.0)).unwrap(),
            Region {
                left: 40,
                top: 10,
                width: 1860,
                height: 1040
            }
        );
    }

    #[test]
    fn rejects_margins_that_remove_the_whole_image() {
        let error = crop_region(100, 100, insets(50.0, 0.0, 50.0, 0.0)).unwrap_err();
        assert!(error.message.contains("leave part of the image visible"));
    }

    #[test]
    fn uses_an_exact_saved_preset_for_a_matching_resolution() {
        let configuration = json!({
            "cropInsets": { "top": 36, "right": 0, "bottom": 53, "left": 0, "referenceWidth": 1920, "referenceHeight": 1080 },
            "cropPresets": { "2560x1440": { "top": 100, "right": 20, "bottom": 120, "left": 30, "referenceWidth": 2560, "referenceHeight": 1440 } },
        });
        assert_eq!(
            insets_for_resolution(&configuration, 2560, 1440),
            insets(100.0, 20.0, 120.0, 30.0)
        );
    }

    #[test]
    fn scales_the_most_recent_crop_for_an_unsaved_resolution() {
        let configuration = json!({ "cropInsets": { "top": 36, "right": 10, "bottom": 53, "left": 20, "referenceWidth": 1920, "referenceHeight": 1080 }, "cropPresets": {} });
        assert_eq!(
            insets_for_resolution(&configuration, 3840, 2160),
            insets(72.0, 20.0, 106.0, 40.0)
        );
        assert_eq!(
            insets_for_resolution(&configuration, 1280, 720),
            insets(24.0, 7.0, 35.0, 13.0)
        );
    }
}
