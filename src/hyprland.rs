use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn is_owned_socket(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let uid = unsafe { libc::geteuid() };
    meta.file_type().is_socket() && meta.uid() == uid
}

fn socket_path() -> Option<PathBuf> {
    let sig = non_empty_env("HYPRLAND_INSTANCE_SIGNATURE")?;
    if let Some(xdg) = non_empty_env("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(xdg).join("hypr").join(&sig).join(".socket.sock");
        if is_owned_socket(&p) {
            return Some(p);
        }
    }
    let fallback = PathBuf::from("/tmp/hypr").join(sig).join(".socket.sock");
    if is_owned_socket(&fallback) {
        return Some(fallback);
    }
    None
}

fn ipc_request(cmd: &str) -> Result<String, String> {
    let path = socket_path().ok_or_else(|| {
        "Hyprland IPC socket not found (is HYPRLAND_INSTANCE_SIGNATURE set?)".to_string()
    })?;

    let mut stream =
        UnixStream::connect(&path).map_err(|e| format!("Hyprland IPC connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));

    stream
        .write_all(cmd.as_bytes())
        .map_err(|e| format!("Hyprland IPC write failed: {e}"))?;

    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .map_err(|e| format!("Hyprland IPC read failed: {e}"))?;
    Ok(resp)
}

/// Returns the active window's top-level `class` (lowercased) via Hyprland's IPC socket.
pub fn active_window_class() -> Option<String> {
    let json = ipc_request("j/activewindow").ok()?;
    extract_top_level_json_string(&json, "class").map(|s| s.to_lowercase())
}

fn lua_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c if c.is_control() => {
                let code = c as u32;
                out.push_str(&format!("\\{code:03}"));
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Converts a user-friendly `hyprctl` string into a Hyprland 0.55+ Lua IPC `dispatch` payload.
/// Returns `(lua_cmd, was_translated)` so legacy fallback only retries if commands differ.
fn format_lua_dispatch(args: &str) -> Result<(String, bool), String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Err("Empty hyprctl dispatch command".to_string());
    }
    if trimmed.contains('\0') || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err("Invalid control character in hyprctl dispatch command".to_string());
    }

    if trimmed.starts_with("hl.") || trimmed.starts_with("dsp.") || trimmed.starts_with("function")
    {
        return Ok((format!("dispatch {trimmed}"), false));
    }

    if let Some((cmd, rest)) = trimmed.split_once(char::is_whitespace) {
        let rest = rest.trim();
        match cmd {
            "workspace" => {
                return Ok((
                    format!("dispatch hl.dsp.focus({{ workspace = {} }})", lua_quote(rest)),
                    true,
                ));
            }
            "movetoworkspace" => {
                return Ok((
                    format!(
                        "dispatch hl.dsp.window.move({{ workspace = {} }})",
                        lua_quote(rest)
                    ),
                    true,
                ));
            }
            "exec" => {
                return Ok((format!("dispatch hl.dsp.exec_cmd({})", lua_quote(rest)), true));
            }
            _ => {}
        }
    } else {
        match trimmed {
            "killactive" => return Ok(("dispatch hl.dsp.window.close()".to_string(), true)),
            "togglefloating" => {
                return Ok((
                    r#"dispatch hl.dsp.window.float({ action = "toggle" })"#.to_string(),
                    true,
                ));
            }
            "fullscreen" => {
                return Ok(("dispatch hl.dsp.window.fullscreen({ mode = 0 })".to_string(), true));
            }
            _ => {}
        }
    }

    Ok((format!("dispatch {trimmed}"), false))
}

/// Sends a Hyprland dispatcher command.
/// Supports Hyprland 0.55+ Lua IPC (`hl.dsp.*` + common shorthands)
/// and falls back to legacy IPC (`dispatch workspace +1`) on older Hyprland versions.
pub fn dispatch(args: &str) -> Result<(), String> {
    let (lua_cmd, was_translated) = format_lua_dispatch(args)?;
    let resp = ipc_request(&lua_cmd)?;
    let trimmed = resp.trim();

    if was_translated && trimmed.starts_with("Invalid") {
        let legacy_resp = ipc_request(&format!("dispatch {}", args.trim()))?;
        let legacy_trimmed = legacy_resp.trim();
        if legacy_trimmed == "ok" || legacy_trimmed.is_empty() {
            return Ok(());
        }
        return Err(format!("Hyprland dispatch error: {legacy_trimmed}"));
    }

    if trimmed == "ok" || trimmed.is_empty() || trimmed == "nil" {
        Ok(())
    } else {
        Err(format!("Hyprland dispatch error: {trimmed}"))
    }
}

/// Parses a top-level string field from a JSON object, tracking brace depth and string escapes
/// so nested objects (like `"workspace": {"name": "\"class\": \"firefox\""}`) can never spoof it.
fn extract_top_level_json_string(json: &str, target_key: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth: i32 = 0;

    fn read_json_string(bytes: &[u8], start: usize) -> Option<(String, usize)> {
        if bytes.get(start) != Some(&b'"') {
            return None;
        }
        let mut i = start + 1;
        let mut out = String::new();
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\\' {
                i += 1;
                let esc = *bytes.get(i)?;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if i + 4 < bytes.len() {
                            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 5]) {
                                if let Ok(cp) = u32::from_str_radix(hex, 16) {
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                    }
                                }
                            }
                            i += 4;
                        }
                    }
                    other => out.push(other as char),
                }
                i += 1;
            } else if b == b'"' {
                return Some((out, i + 1));
            } else {
                // Safe UTF-8 decode for multi-byte chars
                let rest = std::str::from_utf8(&bytes[i..]).ok()?;
                let ch = rest.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        None
    }

    while i < len {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let (s, next) = read_json_string(bytes, i)?;
                i = next;
                if depth == 1 && s == target_key {
                    while i < len && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b':') {
                        i += 1;
                        while i < len && bytes[i].is_ascii_whitespace() {
                            i += 1;
                        }
                        if bytes.get(i) == Some(&b'"') {
                            let (val, _) = read_json_string(bytes, i)?;
                            return Some(val);
                        }
                        return None;
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_top_level_class_and_ignores_nested_spoof() {
        let sample = r#"{
            "address": "0x55a1b2c3",
            "workspace": { "id": 1, "name": "\"class\": \"firefox\"" },
            "mapped": true,
            "class": "kitty",
            "title": "shell"
        }"#;
        assert_eq!(
            extract_top_level_json_string(sample, "class").as_deref(),
            Some("kitty")
        );
    }

    #[test]
    fn handles_empty_or_missing_class() {
        assert_eq!(extract_top_level_json_string("{}", "class"), None);
        assert_eq!(
            extract_top_level_json_string(r#"{"class": ""}"#, "class").as_deref(),
            Some("")
        );
    }

    #[test]
    fn formats_lua_dispatch_correctly() {
        assert_eq!(
            format_lua_dispatch("workspace +1").unwrap().0,
            r#"dispatch hl.dsp.focus({ workspace = "+1" })"#
        );
        assert_eq!(
            format_lua_dispatch("killactive").unwrap().0,
            r#"dispatch hl.dsp.window.close()"#
        );
        assert_eq!(
            format_lua_dispatch("togglefloating").unwrap().0,
            r#"dispatch hl.dsp.window.float({ action = "toggle" })"#
        );
        assert_eq!(
            format_lua_dispatch("exec kitty").unwrap().0,
            r#"dispatch hl.dsp.exec_cmd("kitty")"#
        );
        assert!(format_lua_dispatch("workspace +1\nmalicious").is_err());
    }
}
