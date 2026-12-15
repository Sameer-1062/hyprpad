use crate::gesture::{Direction, Edge, EdgeMode, EdgeSettings, GestureConfig, TapZone};
use evdev::Key;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ActionSpec {
    /// Coalesced PipeWire volume change in percent (e.g. +2 or -2)
    Volume { volume: i32 },
    /// Coalesced backlight brightness change in percent (e.g. +2 or -2)
    Brightness { brightness: i32 },
    /// Coalesced MPRIS media seek in seconds (e.g. +3 or -3 via playerctl)
    Seek { seek: i32 },
    /// Explicitly do nothing (useful to exempt an app from a default binding)
    Noop { noop: bool },
    /// Spawn arbitrary command
    Exec { exec: Vec<String> },
    /// Emit key combo via virtual uinput keyboard
    Keys { keys: Vec<String> },
    /// Dispatch directly via Hyprland IPC socket
    Hyprctl { hyprctl: String },
}

impl ActionSpec {
    fn validate(&self, ctx: &str) -> Result<(), String> {
        match self {
            ActionSpec::Volume { volume } => {
                if *volume == 0 || volume.unsigned_abs() > 50 {
                    return Err(format!(
                        "{ctx}: volume step must be in -50..=50 (non-zero), got {volume}"
                    ));
                }
            }
            ActionSpec::Brightness { brightness } => {
                if *brightness == 0 || brightness.unsigned_abs() > 50 {
                    return Err(format!(
                        "{ctx}: brightness step must be in -50..=50 (non-zero), got {brightness}"
                    ));
                }
            }
            ActionSpec::Seek { seek } => {
                if *seek == 0 || seek.unsigned_abs() > 600 {
                    return Err(format!(
                        "{ctx}: seek step must be in -600..=600 (non-zero), got {seek}"
                    ));
                }
            }
            ActionSpec::Noop { noop } => {
                if !*noop {
                    return Err(format!("{ctx}: noop must be true"));
                }
            }
            ActionSpec::Exec { exec } => {
                if exec.is_empty() || exec[0].trim().is_empty() {
                    return Err(format!("{ctx}: exec command cannot be empty"));
                }
            }
            ActionSpec::Keys { keys } => {
                if keys.is_empty() || keys.len() > 8 {
                    return Err(format!("{ctx}: keys must contain 1..=8 key names"));
                }
                for k in keys {
                    if parse_key(k).is_none() {
                        return Err(format!("{ctx}: unknown key name '{k}'"));
                    }
                }
            }
            ActionSpec::Hyprctl { hyprctl } => {
                if hyprctl.trim().is_empty() {
                    return Err(format!("{ctx}: hyprctl command cannot be empty"));
                }
                if hyprctl.contains('\0') || hyprctl.contains('\n') || hyprctl.contains('\r') {
                    return Err(format!("{ctx}: hyprctl command contains control characters"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Binding {
    Direct(ActionSpec),
    PerApp {
        #[serde(default)]
        default: Option<ActionSpec>,
        #[serde(default)]
        apps: BTreeMap<String, ActionSpec>,
    },
}

impl Binding {
    pub fn resolve(&self, active_class: Option<&str>) -> Option<&ActionSpec> {
        match self {
            Binding::Direct(action) => Some(action),
            Binding::PerApp { default, apps } => {
                if let Some(cls) = active_class {
                    let cls_lower = cls.to_lowercase();
                    // Deterministic longest-pattern match so specific patterns beat short substrings
                    let mut best: Option<(usize, &ActionSpec)> = None;
                    for (pattern, action) in apps {
                        let pat = pattern.to_lowercase();
                        if !pat.is_empty()
                            && cls_lower.contains(&pat)
                            && best.is_none_or(|(len, _)| pat.len() > len)
                        {
                            best = Some((pat.len(), action));
                        }
                    }
                    if let Some((_, action)) = best {
                        return Some(action);
                    }
                }
                default.as_ref()
            }
        }
    }

    fn validate(&self, ctx: &str) -> Result<(), String> {
        match self {
            Binding::Direct(a) => a.validate(ctx),
            Binding::PerApp { default, apps } => {
                if default.is_none() && apps.is_empty() {
                    return Err(format!("{ctx}: binding has neither 'default' nor 'apps'"));
                }
                if let Some(d) = default {
                    d.validate(&format!("{ctx}.default"))?;
                }
                for (app, act) in apps {
                    if app.trim().is_empty() {
                        return Err(format!("{ctx}.apps: app pattern cannot be empty"));
                    }
                    act.validate(&format!("{ctx}.apps.{app}"))?;
                }
                Ok(())
            }
        }
    }
}

/// Tap / double-tap bindings for an edge: either zoned (`left`/`center`/`right` or `top`/`center`/`bottom`)
/// or a single whole-edge binding (`Direct` / `PerApp`).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum TapConfig {
    Whole(Binding),
    Zoned {
        #[serde(default, alias = "top")]
        left: Option<Binding>,
        #[serde(default)]
        center: Option<Binding>,
        #[serde(default, alias = "bottom")]
        right: Option<Binding>,
    },
}

impl TapConfig {
    pub fn binding_for(&self, zone: TapZone) -> Option<&Binding> {
        match self {
            TapConfig::Whole(b) => Some(b),
            TapConfig::Zoned {
                left,
                center,
                right,
            } => match zone {
                TapZone::Start => left.as_ref(),
                TapZone::Center => center.as_ref(),
                TapZone::End => right.as_ref(),
            },
        }
    }

    pub fn zone_mask(&self) -> [bool; 3] {
        match self {
            TapConfig::Whole(_) => [true, true, true],
            TapConfig::Zoned {
                left,
                center,
                right,
            } => [left.is_some(), center.is_some(), right.is_some()],
        }
    }

    pub fn is_non_empty(&self) -> bool {
        self.zone_mask().iter().any(|&v| v)
    }

    fn validate(&self, ctx: &str) -> Result<(), String> {
        match self {
            TapConfig::Whole(b) => b.validate(ctx),
            TapConfig::Zoned {
                left,
                center,
                right,
            } => {
                if !self.is_non_empty() {
                    return Err(format!(
                        "{ctx}: tap config has no bindings (expected left/center/right)"
                    ));
                }
                if let Some(b) = left {
                    b.validate(&format!("{ctx}.left"))?;
                }
                if let Some(b) = center {
                    b.validate(&format!("{ctx}.center"))?;
                }
                if let Some(b) = right {
                    b.validate(&format!("{ctx}.right"))?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct EdgeSection {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub size: Option<f64>,
    #[serde(default)]
    pub deadzone_mm: Option<f64>,
    #[serde(default)]
    pub escape_mm: Option<f64>,
    #[serde(default)]
    pub step_mm: Option<f64>,
    #[serde(default)]
    pub swipe_threshold_mm: Option<f64>,
    #[serde(default)]
    pub acceleration: Option<bool>,
    #[serde(default)]
    pub on_up: Option<Binding>,
    #[serde(default)]
    pub on_down: Option<Binding>,
    #[serde(default)]
    pub on_left: Option<Binding>,
    #[serde(default)]
    pub on_right: Option<Binding>,
    #[serde(default)]
    pub on_tap: Option<TapConfig>,
    #[serde(default)]
    pub on_double_tap: Option<TapConfig>,
}

impl EdgeSection {
    fn validate(&self, name: &str) -> Result<(), String> {
        if let Some(ref m) = self.mode {
            match m.to_lowercase().as_str() {
                "slider" | "swipe" | "disabled" | "none" => {}
                other => {
                    return Err(format!(
                        "edges.{name}.mode: invalid mode '{other}' (expected slider, swipe, or disabled)"
                    ));
                }
            }
        }

        let check_range = |val: Option<f64>, field: &str, min: f64, max: f64| -> Result<(), String> {
            if let Some(v) = val {
                if !v.is_finite() || v < min || v > max {
                    return Err(format!(
                        "edges.{name}.{field}: must be finite and in {min}..={max}, got {v}"
                    ));
                }
            }
            Ok(())
        };

        check_range(self.size, "size", 0.01, 0.45)?;
        check_range(self.deadzone_mm, "deadzone_mm", 0.2, 40.0)?;
        check_range(self.escape_mm, "escape_mm", 0.5, 60.0)?;
        check_range(self.step_mm, "step_mm", 0.5, 60.0)?;
        check_range(self.swipe_threshold_mm, "swipe_threshold_mm", 2.0, 120.0)?;

        if let Some(ref b) = self.on_up {
            b.validate(&format!("edges.{name}.on_up"))?;
        }
        if let Some(ref b) = self.on_down {
            b.validate(&format!("edges.{name}.on_down"))?;
        }
        if let Some(ref b) = self.on_left {
            b.validate(&format!("edges.{name}.on_left"))?;
        }
        if let Some(ref b) = self.on_right {
            b.validate(&format!("edges.{name}.on_right"))?;
        }
        if let Some(ref t) = self.on_tap {
            t.validate(&format!("edges.{name}.on_tap"))?;
        }
        if let Some(ref t) = self.on_double_tap {
            t.validate(&format!("edges.{name}.on_double_tap"))?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct EdgesConfig {
    #[serde(default)]
    pub left: EdgeSection,
    #[serde(default)]
    pub right: EdgeSection,
    #[serde(default)]
    pub top: EdgeSection,
    #[serde(default)]
    pub bottom: EdgeSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    #[serde(default)]
    pub device: Option<String>,
    /// Disable-While-Typing hold-off window in ms (0 = disabled, default = 300ms, max = 5000ms)
    #[serde(default = "default_dwt_ms")]
    pub dwt_ms: u64,
    #[serde(default)]
    pub edges: EdgesConfig,
}

fn default_dwt_ms() -> u64 {
    300
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

impl Default for AppConfig {
    fn default() -> Self {
        let mut browser_new_tab = BTreeMap::new();
        browser_new_tab.insert(
            "firefox".to_string(),
            ActionSpec::Keys {
                keys: vec!["LEFTCTRL".to_string(), "T".to_string()],
            },
        );
        browser_new_tab.insert(
            "chromium".to_string(),
            ActionSpec::Keys {
                keys: vec!["LEFTCTRL".to_string(), "T".to_string()],
            },
        );

        let mut browser_close_tab = BTreeMap::new();
        browser_close_tab.insert(
            "firefox".to_string(),
            ActionSpec::Keys {
                keys: vec!["LEFTCTRL".to_string(), "W".to_string()],
            },
        );
        browser_close_tab.insert(
            "chromium".to_string(),
            ActionSpec::Keys {
                keys: vec!["LEFTCTRL".to_string(), "W".to_string()],
            },
        );

        let mut browser_next_tab = BTreeMap::new();
        browser_next_tab.insert(
            "firefox".to_string(),
            ActionSpec::Keys {
                keys: vec!["LEFTCTRL".to_string(), "TAB".to_string()],
            },
        );
        browser_next_tab.insert(
            "chromium".to_string(),
            ActionSpec::Keys {
                keys: vec!["LEFTCTRL".to_string(), "TAB".to_string()],
            },
        );

        let mut browser_prev_tab = BTreeMap::new();
        browser_prev_tab.insert(
            "firefox".to_string(),
            ActionSpec::Keys {
                keys: vec![
                    "LEFTCTRL".to_string(),
                    "LEFTSHIFT".to_string(),
                    "TAB".to_string(),
                ],
            },
        );
        browser_prev_tab.insert(
            "chromium".to_string(),
            ActionSpec::Keys {
                keys: vec![
                    "LEFTCTRL".to_string(),
                    "LEFTSHIFT".to_string(),
                    "TAB".to_string(),
                ],
            },
        );

        Self {
            device: None,
            dwt_ms: default_dwt_ms(),
            edges: EdgesConfig {
                left: EdgeSection {
                    mode: Some("slider".to_string()),
                    size: Some(0.08),
                    step_mm: Some(2.0),
                    acceleration: Some(true),
                    on_up: Some(Binding::Direct(ActionSpec::Volume { volume: 2 })),
                    on_down: Some(Binding::Direct(ActionSpec::Volume { volume: -2 })),
                    ..Default::default()
                },
                right: EdgeSection {
                    mode: Some("slider".to_string()),
                    size: Some(0.08),
                    step_mm: Some(2.0),
                    acceleration: Some(true),
                    on_up: Some(Binding::Direct(ActionSpec::Brightness { brightness: 2 })),
                    on_down: Some(Binding::Direct(ActionSpec::Brightness { brightness: -2 })),
                    ..Default::default()
                },
                top: EdgeSection {
                    mode: Some("slider".to_string()),
                    size: Some(0.10),
                    step_mm: Some(11.0),
                    acceleration: Some(false),
                    swipe_threshold_mm: Some(15.0),
                    on_right: Some(Binding::PerApp {
                        default: None,
                        apps: browser_next_tab,
                    }),
                    on_left: Some(Binding::PerApp {
                        default: None,
                        apps: browser_prev_tab,
                    }),
                    on_tap: Some(TapConfig::Zoned {
                        left: Some(Binding::PerApp {
                            default: None,
                            apps: browser_close_tab,
                        }),
                        center: None,
                        right: Some(Binding::PerApp {
                            default: None,
                            apps: browser_new_tab,
                        }),
                    }),
                    on_down: Some(Binding::Direct(ActionSpec::Keys {
                        keys: vec!["SUPER".to_string(), "D".to_string()],
                    })),
                    ..Default::default()
                },
                bottom: EdgeSection {
                    mode: Some("slider".to_string()),
                    size: Some(0.13),
                    step_mm: Some(3.0),
                    acceleration: Some(true),
                    on_right: Some(Binding::Direct(ActionSpec::Seek { seek: 3 })),
                    on_left: Some(Binding::Direct(ActionSpec::Seek { seek: -3 })),
                    on_tap: Some(TapConfig::Zoned {
                        left: Some(Binding::Direct(ActionSpec::Exec {
                            exec: vec!["playerctl".into(), "previous".into()],
                        })),
                        center: Some(Binding::Direct(ActionSpec::Exec {
                            exec: vec!["playerctl".into(), "play-pause".into()],
                        })),
                        right: Some(Binding::Direct(ActionSpec::Exec {
                            exec: vec!["playerctl".into(), "next".into()],
                        })),
                    }),
                    ..Default::default()
                },
            },
        }
    }
}

impl AppConfig {
    pub fn default_config_path() -> Option<PathBuf> {
        if let Some(xdg) = non_empty_env("XDG_CONFIG_HOME") {
            return Some(PathBuf::from(xdg).join("hyprpad/config.toml"));
        }
        non_empty_env("HOME").map(|h| PathBuf::from(h).join(".config/hyprpad/config.toml"))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.dwt_ms > 5000 {
            return Err(format!("dwt_ms must be <= 5000, got {}", self.dwt_ms));
        }
        if let Some(ref d) = self.device {
            if d.trim().is_empty() {
                return Err("device path cannot be empty".to_string());
            }
        }
        self.edges.left.validate("left")?;
        self.edges.right.validate("right")?;
        self.edges.top.validate("top")?;
        self.edges.bottom.validate("bottom")?;
        Ok(())
    }

    pub fn load(explicit_path: Option<&Path>) -> Result<(Self, Option<PathBuf>), String> {
        let path = match explicit_path {
            Some(p) => {
                if !p.exists() {
                    return Err(format!("Config file not found: {}", p.display()));
                }
                Some(p.to_path_buf())
            }
            None => Self::default_config_path().filter(|p| p.exists()),
        };

        let Some(p) = path else {
            return Ok((Self::default(), None));
        };

        let content = fs::read_to_string(&p)
            .map_err(|e| format!("Failed to read {}: {e}", p.display()))?;
        let cfg: AppConfig = toml::from_str(&content)
            .map_err(|e| format!("Failed to parse {}: {e}", p.display()))?;
        cfg.validate()
            .map_err(|e| format!("Invalid config in {}: {e}", p.display()))?;
        Ok((cfg, Some(p)))
    }

    pub fn to_gesture_config(&self) -> GestureConfig {
        let build =
            |edge: Edge, sec: &EdgeSection, default_mode: EdgeMode, default_size: f64| -> EdgeSettings {
                let allow_inward_swipe = match edge {
                    Edge::Top => sec.on_down.is_some(),
                    Edge::Bottom => sec.on_up.is_some(),
                    Edge::Left => sec.on_right.is_some(),
                    Edge::Right => sec.on_left.is_some(),
                };
                let mut s = EdgeSettings {
                    mode: match sec.mode.as_deref().map(|m| m.to_lowercase()).as_deref() {
                        Some("slider") => EdgeMode::Slider,
                        Some("swipe") => EdgeMode::Swipe,
                        Some("disabled") | Some("none") => EdgeMode::Disabled,
                        _ => default_mode,
                    },
                    size: default_size,
                    tap_zones: sec.on_tap.as_ref().map_or([false; 3], TapConfig::zone_mask),
                    double_tap_zones: sec
                        .on_double_tap
                        .as_ref()
                        .map_or([false; 3], TapConfig::zone_mask),
                    allow_inward_swipe,
                    ..Default::default()
                };
                if let Some(v) = sec.size {
                    s.size = v;
                }
                if let Some(v) = sec.deadzone_mm {
                    s.deadzone_mm = v;
                }
                if let Some(v) = sec.escape_mm {
                    s.escape_mm = v;
                }
                if let Some(v) = sec.step_mm {
                    s.step_mm = v;
                }
                if let Some(v) = sec.swipe_threshold_mm {
                    s.swipe_threshold_mm = v;
                }
                if let Some(v) = sec.acceleration {
                    s.acceleration = v;
                }
                s
            };

        GestureConfig {
            left: build(Edge::Left, &self.edges.left, EdgeMode::Disabled, 0.08),
            right: build(Edge::Right, &self.edges.right, EdgeMode::Disabled, 0.08),
            top: build(Edge::Top, &self.edges.top, EdgeMode::Disabled, 0.10),
            bottom: build(Edge::Bottom, &self.edges.bottom, EdgeMode::Disabled, 0.13),
        }
    }

    fn section(&self, edge: Edge) -> &EdgeSection {
        match edge {
            Edge::Left => &self.edges.left,
            Edge::Right => &self.edges.right,
            Edge::Top => &self.edges.top,
            Edge::Bottom => &self.edges.bottom,
        }
    }

    pub fn binding_for(&self, edge: Edge, direction: Direction) -> Option<&Binding> {
        let sec = self.section(edge);
        match direction {
            Direction::Up => sec.on_up.as_ref(),
            Direction::Down => sec.on_down.as_ref(),
            Direction::Left => sec.on_left.as_ref(),
            Direction::Right => sec.on_right.as_ref(),
        }
    }

    pub fn tap_binding_for(&self, edge: Edge, zone: TapZone, double: bool) -> Option<&Binding> {
        let sec = self.section(edge);
        let cfg = if double {
            sec.on_double_tap.as_ref()?
        } else {
            sec.on_tap.as_ref()?
        };
        cfg.binding_for(zone)
    }
}

pub fn parse_key(name: &str) -> Option<Key> {
    let normalized = name.trim().to_uppercase();
    let stripped = normalized.strip_prefix("KEY_").unwrap_or(&normalized);

    let key = match stripped {
        "CTRL" | "CONTROL" | "LEFTCTRL" | "LCTRL" => Key::KEY_LEFTCTRL,
        "RIGHTCTRL" | "RCTRL" => Key::KEY_RIGHTCTRL,
        "SHIFT" | "LEFTSHIFT" | "LSHIFT" => Key::KEY_LEFTSHIFT,
        "RIGHTSHIFT" | "RSHIFT" => Key::KEY_RIGHTSHIFT,
        "ALT" | "LEFTALT" | "LALT" => Key::KEY_LEFTALT,
        "RIGHTALT" | "RALT" => Key::KEY_RIGHTALT,
        "SUPER" | "META" | "LEFTMETA" | "LMETA" => Key::KEY_LEFTMETA,
        "RIGHTMETA" | "RMETA" => Key::KEY_RIGHTMETA,
        "ESC" | "ESCAPE" => Key::KEY_ESC,
        "TAB" => Key::KEY_TAB,
        "ENTER" | "RETURN" => Key::KEY_ENTER,
        "SPACE" => Key::KEY_SPACE,
        "BACKSPACE" => Key::KEY_BACKSPACE,
        "DELETE" | "DEL" => Key::KEY_DELETE,
        "UP" => Key::KEY_UP,
        "DOWN" => Key::KEY_DOWN,
        "LEFT" => Key::KEY_LEFT,
        "RIGHT" => Key::KEY_RIGHT,
        "HOME" => Key::KEY_HOME,
        "END" => Key::KEY_END,
        "PAGEUP" | "PGUP" => Key::KEY_PAGEUP,
        "PAGEDOWN" | "PGDN" => Key::KEY_PAGEDOWN,
        "A" => Key::KEY_A,
        "B" => Key::KEY_B,
        "C" => Key::KEY_C,
        "D" => Key::KEY_D,
        "E" => Key::KEY_E,
        "F" => Key::KEY_F,
        "G" => Key::KEY_G,
        "H" => Key::KEY_H,
        "I" => Key::KEY_I,
        "J" => Key::KEY_J,
        "K" => Key::KEY_K,
        "L" => Key::KEY_L,
        "M" => Key::KEY_M,
        "N" => Key::KEY_N,
        "O" => Key::KEY_O,
        "P" => Key::KEY_P,
        "Q" => Key::KEY_Q,
        "R" => Key::KEY_R,
        "S" => Key::KEY_S,
        "T" => Key::KEY_T,
        "U" => Key::KEY_U,
        "V" => Key::KEY_V,
        "W" => Key::KEY_W,
        "X" => Key::KEY_X,
        "Y" => Key::KEY_Y,
        "Z" => Key::KEY_Z,
        "0" => Key::KEY_0,
        "1" => Key::KEY_1,
        "2" => Key::KEY_2,
        "3" => Key::KEY_3,
        "4" => Key::KEY_4,
        "5" => Key::KEY_5,
        "6" => Key::KEY_6,
        "7" => Key::KEY_7,
        "8" => Key::KEY_8,
        "9" => Key::KEY_9,
        "F1" => Key::KEY_F1,
        "F2" => Key::KEY_F2,
        "F3" => Key::KEY_F3,
        "F4" => Key::KEY_F4,
        "F5" => Key::KEY_F5,
        "F6" => Key::KEY_F6,
        "F7" => Key::KEY_F7,
        "F8" => Key::KEY_F8,
        "F9" => Key::KEY_F9,
        "F10" => Key::KEY_F10,
        "F11" => Key::KEY_F11,
        "F12" => Key::KEY_F12,
        "VOLUMEUP" => Key::KEY_VOLUMEUP,
        "VOLUMEDOWN" => Key::KEY_VOLUMEDOWN,
        "MUTE" => Key::KEY_MUTE,
        "PLAYPAUSE" => Key::KEY_PLAYPAUSE,
        "NEXTSONG" => Key::KEY_NEXTSONG,
        "PREVIOUSSONG" => Key::KEY_PREVIOUSSONG,
        "BRIGHTNESSUP" => Key::KEY_BRIGHTNESSUP,
        "BRIGHTNESSDOWN" => Key::KEY_BRIGHTNESSDOWN,
        _ => return None,
    };
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_zoned_taps_seek_and_top_pull_down() {
        let raw = r#"
dwt_ms = 300

[edges.top]
mode = "swipe"
size = 0.10
[edges.top.on_down]
default = { keys = ["SUPER", "D"] }
[edges.top.on_down.apps]
firefox = { noop = true }

[edges.bottom]
mode = "slider"
size = 0.13
on_right = { seek = 3 }
on_left = { seek = -3 }
[edges.bottom.on_tap]
left = { exec = ["playerctl", "previous"] }
center = { exec = ["playerctl", "play-pause"] }
right = { exec = ["playerctl", "next"] }
"#;

        let cfg: AppConfig = toml::from_str(raw).expect("valid toml");
        cfg.validate().expect("valid config");
        let gcfg = cfg.to_gesture_config();
        assert!(gcfg.top.allow_inward_swipe);
        assert_eq!(gcfg.bottom.tap_zones, [true, true, true]);
        assert_eq!(gcfg.bottom.double_tap_zones, [false, false, false]);

        let top_down = cfg.binding_for(Edge::Top, Direction::Down).unwrap();
        assert!(matches!(
            top_down.resolve(Some("firefox")),
            Some(ActionSpec::Noop { noop: true })
        ));
        assert!(matches!(
            top_down.resolve(Some("kitty")),
            Some(ActionSpec::Keys { .. })
        ));

        let b_center = cfg
            .tap_binding_for(Edge::Bottom, TapZone::Center, false)
            .unwrap()
            .resolve(None);
        assert!(matches!(b_center, Some(ActionSpec::Exec { .. })));
    }

    #[test]
    fn parses_and_validates_bundled_config_example_toml() {
        let raw = include_str!("../config.example.toml");
        let cfg: AppConfig = toml::from_str(raw).expect("config.example.toml must parse cleanly");
        cfg.validate()
            .expect("config.example.toml must pass validation");
        let gcfg = cfg.to_gesture_config();
        assert!(gcfg.top.allow_inward_swipe);
        assert_eq!(gcfg.top.tap_zones, [true, false, true]);
        assert_eq!(gcfg.bottom.tap_zones, [true, true, true]);
    }

    #[test]
    fn parses_whole_edge_tap_and_rejects_typos() {
        let whole_raw = r#"
[edges.bottom]
mode = "disabled"
on_tap = { exec = ["playerctl", "play-pause"] }
"#;
        let cfg: AppConfig = toml::from_str(whole_raw).expect("whole-edge on_tap must parse");
        cfg.validate().expect("whole-edge on_tap must validate");
        assert_eq!(cfg.to_gesture_config().bottom.tap_zones, [true, true, true]);
        assert!(cfg
            .tap_binding_for(Edge::Bottom, TapZone::Center, false)
            .is_some());

        // Typos must be rejected loudly instead of silently ignored
        let typo_raw = "dwt = 300\n";
        assert!(toml::from_str::<AppConfig>(typo_raw).is_err());

        let edge_typo = "[edges.left]\nstep = 2.0\n";
        assert!(toml::from_str::<AppConfig>(edge_typo).is_err());
    }

    #[test]
    fn rejects_invalid_nan_inf_and_bad_mode_configs() {
        let bad_nan = "[edges.left]\nmode = \"slider\"\nsize = nan\n";
        let cfg: AppConfig = toml::from_str(bad_nan).unwrap();
        assert!(cfg.validate().is_err());

        let bad_mode = "[edges.left]\nmode = \"slidr\"\n";
        let cfg2: AppConfig = toml::from_str(bad_mode).unwrap();
        assert!(cfg2.validate().is_err());

        let bad_key = "[edges.top]\nmode = \"swipe\"\non_down = { keys = [\"NOT_A_KEY\"] }\n";
        let cfg3: AppConfig = toml::from_str(bad_key).unwrap();
        assert!(cfg3.validate().is_err());
    }

    #[test]
    fn parses_key_aliases() {
        assert_eq!(parse_key("ctrl"), Some(Key::KEY_LEFTCTRL));
        assert_eq!(parse_key("KEY_T"), Some(Key::KEY_T));
        assert_eq!(parse_key("super"), Some(Key::KEY_LEFTMETA));
        assert_eq!(parse_key("unknown_key_xyz"), None);
    }
}
