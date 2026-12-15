use evdev::{AbsoluteAxisType, Device, Key};
use std::path::{Path, PathBuf};

pub const VIRTUAL_TOUCHPAD_NAME: &str = "hyprpad Virtual Touchpad";
pub const VIRTUAL_KEYBOARD_NAME: &str = "hyprpad Virtual Keyboard";

#[derive(Debug, Clone, Copy)]
pub struct TouchpadBounds {
    pub min_x: i32,
    pub max_x: i32,
    pub min_y: i32,
    pub max_y: i32,
    /// Units per millimeter (0 if hardware doesn't report resolution)
    pub res_x: i32,
    pub res_y: i32,
}

impl TouchpadBounds {
    pub fn normalize(self, x: i32, y: i32) -> (f64, f64) {
        let width = (i64::from(self.max_x) - i64::from(self.min_x)).max(1) as f64;
        let height = (i64::from(self.max_y) - i64::from(self.min_y)).max(1) as f64;
        let nx = ((i64::from(x) - i64::from(self.min_x)) as f64 / width).clamp(0.0, 1.0);
        let ny = ((i64::from(y) - i64::from(self.min_y)) as f64 / height).clamp(0.0, 1.0);
        (nx, ny)
    }

    /// Physical width of the touchpad in millimeters (falls back to 120mm if resolution is 0).
    pub fn width_mm(self) -> f64 {
        if self.res_x > 0 {
            let span = (i64::from(self.max_x) - i64::from(self.min_x)).max(1) as f64;
            (span / f64::from(self.res_x)).clamp(20.0, 400.0)
        } else {
            120.0
        }
    }

    /// Physical height of the touchpad in millimeters (falls back to 75mm if resolution is 0).
    pub fn height_mm(self) -> f64 {
        if self.res_y > 0 {
            let span = (i64::from(self.max_y) - i64::from(self.min_y)).max(1) as f64;
            (span / f64::from(self.res_y)).clamp(15.0, 300.0)
        } else {
            75.0
        }
    }

    /// Convert a raw coordinate to physical millimeters from top-left (0, 0).
    pub fn to_mm(self, x: i32, y: i32) -> (f64, f64) {
        let (nx, ny) = self.normalize(x, y);
        (nx * self.width_mm(), ny * self.height_mm())
    }
}

#[derive(Debug, Clone)]
pub struct DetectedTouchpad {
    pub path: PathBuf,
    pub name: String,
    pub bounds: TouchpadBounds,
}

pub fn is_virtual_self(dev: &Device) -> bool {
    let name = dev.name().unwrap_or("");
    name == VIRTUAL_TOUCHPAD_NAME || name == VIRTUAL_KEYBOARD_NAME
}

pub fn is_touchpad(dev: &Device) -> bool {
    if is_virtual_self(dev) {
        return false;
    }

    let has_mt_axes = dev.supported_absolute_axes().is_some_and(|axes| {
        axes.contains(AbsoluteAxisType::ABS_MT_POSITION_X)
            && axes.contains(AbsoluteAxisType::ABS_MT_POSITION_Y)
    });

    let has_finger = dev
        .supported_keys()
        .is_some_and(|keys| keys.contains(Key::BTN_TOOL_FINGER));

    has_mt_axes && has_finger
}

pub fn read_bounds(dev: &Device) -> Result<TouchpadBounds, String> {
    let abs_state = dev
        .get_abs_state()
        .map_err(|e| format!("Failed to read abs state: {e}"))?;

    let mt_x = abs_state[AbsoluteAxisType::ABS_MT_POSITION_X.0 as usize];
    let mt_y = abs_state[AbsoluteAxisType::ABS_MT_POSITION_Y.0 as usize];

    if mt_x.maximum > mt_x.minimum && mt_y.maximum > mt_y.minimum {
        return Ok(TouchpadBounds {
            min_x: mt_x.minimum,
            max_x: mt_x.maximum,
            min_y: mt_y.minimum,
            max_y: mt_y.maximum,
            res_x: mt_x.resolution,
            res_y: mt_y.resolution,
        });
    }

    let x = abs_state[AbsoluteAxisType::ABS_X.0 as usize];
    let y = abs_state[AbsoluteAxisType::ABS_Y.0 as usize];
    if x.maximum > x.minimum && y.maximum > y.minimum {
        return Ok(TouchpadBounds {
            min_x: x.minimum,
            max_x: x.maximum,
            min_y: y.minimum,
            max_y: y.maximum,
            res_x: x.resolution,
            res_y: y.resolution,
        });
    }

    Err("Touchpad reported invalid X/Y axis bounds".to_string())
}

pub fn list_touchpads() -> Vec<DetectedTouchpad> {
    let mut found = Vec::new();
    for (path, dev) in evdev::enumerate() {
        if is_touchpad(&dev) {
            if let Ok(bounds) = read_bounds(&dev) {
                found.push(DetectedTouchpad {
                    path,
                    name: dev.name().unwrap_or("Unknown Touchpad").to_string(),
                    bounds,
                });
            }
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

pub fn open_touchpad(explicit_path: Option<&Path>) -> Result<(Device, DetectedTouchpad), String> {
    if let Some(path) = explicit_path {
        let dev = Device::open(path)
            .map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
        if is_virtual_self(&dev) {
            return Err(format!(
                "Refusing to open hyprpad's own virtual device at {}",
                path.display()
            ));
        }
        let bounds = read_bounds(&dev)?;
        let info = DetectedTouchpad {
            path: path.to_path_buf(),
            name: dev.name().unwrap_or("Unknown Touchpad").to_string(),
            bounds,
        };
        return Ok((dev, info));
    }

    let mut touchpads = list_touchpads();
    if touchpads.is_empty() {
        return Err(
            "No touchpad found. Check permissions/uaccess or 'input' group membership."
                .to_string(),
        );
    }

    let info = touchpads.remove(0);
    let dev = Device::open(&info.path)
        .map_err(|e| format!("Failed to open {}: {e}", info.path.display()))?;
    Ok((dev, info))
}
