//! The starting size of the window: 900x670 on a 1080p screen, and in proportion on others.

const BASELINE_DISPLAY: (f64, f64) = (1920.0, 1080.0);
const BASELINE_WINDOW: (f64, f64) = (900.0, 670.0);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// All values are in the same units, already corrected for the display's scale.
pub fn window_bounds(display: (f64, f64), work_area: Area) -> Area {
    let scale = (display.0 / BASELINE_DISPLAY.0).min(display.1 / BASELINE_DISPLAY.1);
    let width = (BASELINE_WINDOW.0 * scale).round().min(work_area.width);
    let height = (BASELINE_WINDOW.1 * scale).round().min(work_area.height);
    Area {
        x: work_area.x + ((work_area.width - width) / 2.0).floor(),
        y: work_area.y + ((work_area.height - height) / 2.0).floor(),
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: f64, y: f64, width: f64, height: f64) -> Area {
        Area {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn scales_with_the_display_and_centres_in_the_work_area() {
        for (display, work_area, expected) in [
            (
                (1920.0, 1080.0),
                area(0.0, 0.0, 1920.0, 1040.0),
                area(510.0, 185.0, 900.0, 670.0),
            ),
            (
                (2560.0, 1440.0),
                area(0.0, 0.0, 2560.0, 1400.0),
                area(680.0, 253.0, 1200.0, 893.0),
            ),
            (
                (3840.0, 2160.0),
                area(0.0, 0.0, 3840.0, 2080.0),
                area(1020.0, 370.0, 1800.0, 1340.0),
            ),
            (
                (1280.0, 720.0),
                area(0.0, 0.0, 1280.0, 680.0),
                area(340.0, 116.0, 600.0, 447.0),
            ),
            // A monitor to the left of the main one.
            (
                (1920.0, 1080.0),
                area(-1920.0, 0.0, 1920.0, 1040.0),
                area(-1410.0, 185.0, 900.0, 670.0),
            ),
            // Never larger than the usable area.
            (
                (1920.0, 1080.0),
                area(0.0, 0.0, 800.0, 600.0),
                area(0.0, 0.0, 800.0, 600.0),
            ),
        ] {
            assert_eq!(window_bounds(display, work_area), expected);
        }
    }
}
