#!/usr/bin/env bash
set -euo pipefail

# hyprpad uninstaller

BIN_PATH="${HOME}/.local/bin/hyprpad"
SERVICE_PATH="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user/hyprpad.service"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/hyprpad"

info() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

info "Stopping and disabling hyprpad.service..."
systemctl --user disable --now hyprpad.service 2>/dev/null || true

if [[ -f "$SERVICE_PATH" ]]; then
    info "Removing ${SERVICE_PATH}..."
    rm -f "$SERVICE_PATH"
    systemctl --user daemon-reload
fi

if [[ -f "$BIN_PATH" ]]; then
    info "Removing ${BIN_PATH}..."
    rm -f "$BIN_PATH"
fi

echo
info "hyprpad uninstalled."
if [[ -d "$CONFIG_DIR" ]]; then
    echo "Your config was preserved at ${CONFIG_DIR} (remove manually if desired)."
fi
if [[ -f /etc/udev/rules.d/99-hyprpad.rules ]]; then
    echo "If you installed udev rules, remove them with:"
    echo "  sudo rm -f /etc/udev/rules.d/99-hyprpad.rules && sudo udevadm control --reload-rules"
fi
