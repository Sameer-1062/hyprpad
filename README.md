# hyprpad

Lightweight, low-latency touchpad edge-gesture daemon built in Rust for **Arch Linux + Hyprland**.

- **~2–3 MB RAM, ~0% idle CPU** — stripped LTO binary (~800 KB) driven by `poll()` + `signalfd`, zero polling loops.
- **Transparent passthrough** — clones your touchpad's exact `evdev` axes, physical resolution (mm), and properties (`INPUT_PROP_POINTER`, `INPUT_PROP_BUTTONPAD`) into a `uinput` virtual touchpad with Protocol B slot resync, so normal pointer movement, tap-to-click, palm rejection, and 3/4-finger Hyprland swipes stay intact.
- **Physical millimeter ergonomics** — all edge deadzones, escape angles, slider steps, and swipe thresholds scale in real millimeters from hardware axis resolution, with trajectory-based corner disambiguation and velocity-weighted slider acceleration.
- **Disable-While-Typing (DWT)** — monitors all physical keyboards read-only via `poll()` and suppresses edge touches during typing (`dwt_ms = 300`).
- **Hyprland-native & per-app aware** — queries the focused window's top-level `class` and sends dispatchers (both Hyprland 0.55+ Lua `hl.dsp.*` and legacy syntax) directly over Hyprland's Unix IPC socket, and emits key combinations (`Ctrl+T`, `Super+D`, etc.) via a built-in `uinput` virtual keyboard (no `ydotool`/`wtype` needed).
- **Live config hot-reload & sleep resilience** — automatically reloads `~/.config/hyprpad/config.toml` when edited (or on `SIGHUP`) and reconnects cleanly if the touchpad resets after suspend/resume.
- **Optional Quickshell Seek OSD** — sends strictly ordered updates over `$XDG_RUNTIME_DIR/hyprpad-seek-osd.sock` to a minimal fluid bottom-edge seek ribbon (`~/shell/SeekOsd.qml`).

---

## Default Gesture Layout

| Edge | Gesture | Action |
|---|---|---|
| **Left** | Slide up / down | Volume up / down (`wpctl`, coalesced) |
| **Right** | Slide up / down | Brightness up / down (`brightnessctl`, coalesced) |
| **Top** | Pull down (inward) | `Super + D` (launcher, everywhere) |
| **Top** | Slide right / left | Switch tabs (Firefox, Chromium, Kitty, VS Code, Obsidian) or Forward/Back (Strata, Thunar, Dolphin, Nautilus) |
| **Top** | Tap right / left | New tab/file (`Ctrl+T` / `Ctrl+Shift+T` / `Ctrl+N`) & Close tab (`Ctrl+W` / `Ctrl+Shift+Q`) |
| **Bottom** | Slide right / left | Media seek forward / backward (`playerctl`, coalesced + Quickshell `SeekOsd`) |
| **Bottom** | Tap left / center / right | `playerctl previous` / `play-pause` / `next` |

---

## Quick Install (Arch Linux + Hyprland + systemd)

```bash
git clone https://github.com/Sameer-1062/hyprpad
cd hyprpad
./install.sh
```

`install.sh` checks prerequisites (`cargo`, `rustc`, `systemctl`, and optional `wpctl`/`brightnessctl`/`playerctl`), builds the release binary, installs `~/.local/bin/hyprpad`, copies `config.example.toml` to `~/.config/hyprpad/config.toml` (preserving any existing config), optionally installs the `/dev/uinput` udev rule if needed, and enables `hyprpad.service`.

To uninstall later:
```bash
./uninstall.sh
```

### Optional: Quickshell Fluid Seek OSD

If you use [Quickshell](https://quickshell.outfoxxed.me/), copy [contrib/quickshell/SeekOsd.qml](contrib/quickshell/SeekOsd.qml) into your Quickshell config directory and add `SeekOsd {}` inside your `ShellRoot` in `shell.qml`. `hyprpad` automatically streams live seek updates over `$XDG_RUNTIME_DIR/hyprpad-seek-osd.sock` (and stays completely silent if Quickshell isn't running).

### Manual Build & Install

```bash
cargo build --release
install -Dm755 target/release/hyprpad ~/.local/bin/hyprpad
install -Dm644 config.example.toml ~/.config/hyprpad/config.toml
install -Dm644 contrib/hyprpad.service ~/.config/systemd/user/hyprpad.service

systemctl --user daemon-reload
systemctl --user enable --now hyprpad.service
```

### Permissions (One-Time Setup on Arch)

To allow your active local desktop session to create virtual input devices via `/dev/uinput` without granting broad static `input` group privileges across inactive sessions:

```bash
sudo install -Dm644 contrib/99-hyprpad.rules /etc/udev/rules.d/99-hyprpad.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

*(Ensure your user also has read access to `/dev/input/event*` for your touchpad and keyboards—via `uaccess` or the `input` group if required by your distro.)*

---

## CLI & Debugging

```bash
hyprpad --list           # List detected touchpads and physical dimensions (mm)
hyprpad --monitor        # Read-only mode (no grab), prints detected gesture events
hyprpad --dry-run        # Grabs & passes through via uinput, prints resolved actions only
hyprpad --debug          # Prints touch-down coordinates and state transitions
hyprpad --config <PATH>  # Use a custom config.toml
hyprpad --device <PATH>  # Force a specific /dev/input/eventX device
```

### Useful Service & Reload Commands

```bash
systemctl --user status hyprpad.service     # Check status, RAM, and recent logs
systemctl --user reload hyprpad.service     # Hot-reload config.toml via SIGHUP
systemctl --user restart hyprpad.service    # Full restart
journalctl --user -u hyprpad.service -f     # Follow live logs
```

### Hyprland Keybinds (`~/.config/hypr/config/binds.lua`)

- **`Super + G`** — Refresh / restart `hyprpad.service`
- **`Super + Shift + G`** — Toggle `hyprpad.service` off / on cleanly

---

## Configuration (`~/.config/hyprpad/config.toml`)

See [config.example.toml](config.example.toml) for a complete annotated reference.

Supported action types:
- `{ volume = 2 }` / `{ volume = -2 }` — coalesced PipeWire volume step (`wpctl`)
- `{ brightness = 2 }` / `{ brightness = -2 }` — coalesced backlight step (`brightnessctl`)
- `{ seek = 3 }` / `{ seek = -3 }` — coalesced MPRIS seek step (`playerctl` + Quickshell `SeekOsd`)
- `{ keys = ["LEFTCTRL", "T"] }` — direct virtual keyboard combo
- `{ exec = ["playerctl", "play-pause"] }` — spawn external command
- `{ hyprctl = "workspace +1" }` or `{ hyprctl = "hl.dsp.window.close()" }` — direct Hyprland IPC dispatch
- `{ noop = true }` — explicitly disable a default action for specific apps

Both `on_tap` (single tap) and `on_double_tap` are supported per edge, either whole-edge or split into 3 zones (`left`/`center`/`right` for Top/Bottom, `top`/`center`/`bottom` for Left/Right).

---

## Architecture

- `src/device.rs` — Touchpad auto-discovery, physical millimeter bounds, and self-device exclusion.
- `src/gesture.rs` — Pure `SYN_REPORT`-framed state machine (`Idle`, `Pending`, `Passthrough`, `Draining`, `EdgeSliding`, `EdgeSwiping`, `EdgeInwardSwiping`) with pinned slot tracking, hard pending deadlines, and `SYN_DROPPED` recovery.
- `src/virtual_dev.rs` — Exact `uinput` touchpad cloning with Protocol B slot resync + virtual keyboard emitter.
- `src/dwt.rs` — Read-only multi-keyboard `poll()` watcher for Disable-While-Typing.
- `src/action.rs` — Non-blocking bounded `CommandWorker`, dedicated `VolBriWorker`, and asynchronous `SeekPipeline` communicating over `$XDG_RUNTIME_DIR/hyprpad-seek-osd.sock`.
- `src/hyprland.rs` — Direct Unix socket IPC client with top-level JSON string parsing and Hyprland 0.55+ Lua dispatcher translation.
- `src/config.rs` — TOML parser with strict validation (range checks, finite float enforcement, key-name validation).
- `src/main.rs` — `signalfd` + `poll()` event loop with hot-reload and suspend/resume reconnect recovery.

## Testing

```bash
cargo clippy --all-targets -- -D warnings
cargo test
```
