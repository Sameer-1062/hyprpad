#!/usr/bin/env bash
set -euo pipefail

# hyprpad installer for Arch Linux + Hyprland + systemd --user
# Usage: ./install.sh [--no-udev] [--force-config]

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${HOME}/.local/bin"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/hyprpad"
SYSTEMD_USER_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user"

SKIP_UDEV=0
FORCE_CONFIG=0

for arg in "$@"; do
    case "$arg" in
        --no-udev) SKIP_UDEV=1 ;;
        --force-config) FORCE_CONFIG=1 ;;
        -h|--help)
            echo "Usage: $0 [--no-udev] [--force-config]"
            echo "  --no-udev       Skip installing /etc/udev/rules.d/99-hyprpad.rules"
            echo "  --force-config  Overwrite existing ~/.config/hyprpad/config.toml"
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

info()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn()  { printf '\033[1;33m[warn]\033[0m %s\n' "$*"; }
error() { printf '\033[1;31m[err]\033[0m %s\n' "$*" >&2; }

if [[ "${EUID}" -eq 0 ]]; then
    error "Run this script as your normal user (not root). It will prompt for sudo only if udev rules are needed."
    exit 1
fi

# 1. Check required build tools
for cmd in cargo rustc systemctl; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        error "Missing required command: $cmd"
        if [[ "$cmd" == "cargo" || "$cmd" == "rustc" ]]; then
            echo "    Install Rust on Arch: sudo pacman -S rust" >&2
        fi
        exit 1
    fi
done

# 2. Check optional runtime tools used by default config
missing_opt=()
command -v wpctl         >/dev/null 2>&1 || missing_opt+=("wireplumber")
command -v brightnessctl >/dev/null 2>&1 || missing_opt+=("brightnessctl")
command -v playerctl     >/dev/null 2>&1 || missing_opt+=("playerctl")
command -v notify-send   >/dev/null 2>&1 || missing_opt+=("libnotify")

if (( ${#missing_opt[@]} > 0 )); then
    warn "Optional packages for default bindings not found: ${missing_opt[*]}"
    echo "    Install on Arch: sudo pacman -S ${missing_opt[*]}"
fi

# 3. Build release binary
info "Building hyprpad (release)..."
(cd "$SCRIPT_DIR" && cargo build --release)

# 4. Install binary & systemd user service
info "Installing binary to ${BIN_DIR}/hyprpad..."
install -Dm755 "${SCRIPT_DIR}/target/release/hyprpad" "${BIN_DIR}/hyprpad"

info "Installing systemd user service to ${SYSTEMD_USER_DIR}/hyprpad.service..."
install -Dm644 "${SCRIPT_DIR}/contrib/hyprpad.service" "${SYSTEMD_USER_DIR}/hyprpad.service"

# 5. Install default config if absent (or --force-config)
if [[ ! -f "${CONFIG_DIR}/config.toml" || "$FORCE_CONFIG" -eq 1 ]]; then
    info "Installing config to ${CONFIG_DIR}/config.toml..."
    install -Dm644 "${SCRIPT_DIR}/config.example.toml" "${CONFIG_DIR}/config.toml"
else
    info "Keeping existing ${CONFIG_DIR}/config.toml (pass --force-config to overwrite)."
fi

# 6. Check /dev/uinput and touchpad read permissions
need_udev=0
if [[ ! -r /dev/uinput || ! -w /dev/uinput ]]; then
    need_udev=1
fi

if [[ "$SKIP_UDEV" -eq 0 && "$need_udev" -eq 1 ]]; then
    warn "/dev/uinput is not currently accessible to your user."
    if [[ ! -f /etc/udev/rules.d/99-hyprpad.rules ]]; then
        read -r -p "Install /etc/udev/rules.d/99-hyprpad.rules via sudo? [Y/n] " reply
        reply="${reply:-Y}"
        if [[ "$reply" =~ ^[Yy]$ ]]; then
            sudo install -Dm644 "${SCRIPT_DIR}/contrib/99-hyprpad.rules" /etc/udev/rules.d/99-hyprpad.rules
            sudo udevadm control --reload-rules
            sudo udevadm trigger --subsystem-match=misc --attr-match=dev=10:223 || sudo udevadm trigger
        fi
    fi
fi

# Verify touchpad visibility
if ! "${BIN_DIR}/hyprpad" --list | grep -q '/dev/input/event'; then
    warn "No touchpad readable yet. You may need to add yourself to the 'input' group and re-login:"
    echo "    sudo usermod -aG input \"\$USER\""
fi

# 7. Enable and start systemd user service
info "Enabling and starting hyprpad.service..."
systemctl --user daemon-reload
if systemctl --user is-active --quiet hyprpad.service; then
    systemctl --user restart hyprpad.service
else
    systemctl --user enable --now hyprpad.service
fi

info "Done! Service status:"
systemctl --user status hyprpad.service --no-pager -n 6 || true

cat <<'EOF'

Optional Hyprland keybinds:
  Hyprland 0.55+ (Lua, e.g. ~/.config/hypr/config/binds.lua):
    hl.bind("SUPER + G", hl.dsp.exec_cmd("sh -c 'systemctl --user restart hyprpad.service && notify-send -a hyprpad -t 1500 -h string:x-canonical-private-synchronous:hyprpad-status \"hyprpad\" \"Reloaded\"'"))
    hl.bind("SUPER + SHIFT + G", hl.dsp.exec_cmd("sh -c 'if systemctl --user is-active --quiet hyprpad.service; then systemctl --user stop hyprpad.service && notify-send -a hyprpad -t 1500 -h string:x-canonical-private-synchronous:hyprpad-status \"hyprpad\" \"Disabled\"; else systemctl --user start hyprpad.service && notify-send -a hyprpad -t 1500 -h string:x-canonical-private-synchronous:hyprpad-status \"hyprpad\" \"Enabled\"; fi'"))

  Legacy hyprland.conf:
    bind = SUPER, G, exec, systemctl --user restart hyprpad.service
    bind = SUPER SHIFT, G, exec, sh -c 'systemctl --user is-active --quiet hyprpad.service && systemctl --user stop hyprpad.service || systemctl --user start hyprpad.service'

Optional Quickshell Seek OSD:
  Copy contrib/quickshell/SeekOsd.qml into your Quickshell directory and add `SeekOsd {}` to your shell.qml.
EOF
