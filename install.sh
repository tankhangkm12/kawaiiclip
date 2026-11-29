#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${HOME}/.local/bin"
ICON_DIR="${HOME}/.local/share/icons/hicolor/512x512/apps"
SYSTEMD_DIR="${HOME}/.config/systemd/user"

if [ -x "${REPO_DIR}/kawaiiclip" ]; then
    echo "==> Using prebuilt KawaiiClip binary..."
    BIN_SRC="${REPO_DIR}/kawaiiclip"
else
    echo "==> Building KawaiiClip (release)..."
    cd "${REPO_DIR}"
    cargo build --release
    BIN_SRC="${REPO_DIR}/target/release/kawaiiclip"
fi

echo "==> Installing binary to ${BIN_DIR}/kawaiiclip..."
install -Dm755 "${BIN_SRC}" "${BIN_DIR}/kawaiiclip"

echo "==> Installing icon to ${ICON_DIR}/kawaiiclip.png..."
install -Dm644 "${REPO_DIR}/assets/icon.png" "${ICON_DIR}/kawaiiclip.png"
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f "${HOME}/.local/share/icons/hicolor/" >/dev/null 2>&1 || true
fi

echo "==> Installing systemd user service..."
mkdir -p "${SYSTEMD_DIR}"
cat > "${SYSTEMD_DIR}/kawaiiclip.service" <<EOF
[Unit]
Description=KawaiiClip Native COSMIC Clipboard Manager
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=simple
ExecStart=${BIN_DIR}/kawaiiclip daemon
Restart=on-failure
RestartSec=2

[Install]
WantedBy=cosmic-session.target
EOF

systemctl --user daemon-reload
systemctl --user enable kawaiiclip.service
systemctl --user restart kawaiiclip.service

echo ""
echo "==> KawaiiClip installed and started!"
echo "    Status check: ${BIN_DIR}/kawaiiclip status"
echo ""
echo "Next step — bind Super+V to toggle KawaiiClip:"
echo "  In COSMIC Settings -> Keyboard -> Custom Shortcuts:"
echo "    Name:    KawaiiClip"
echo "    Command: ${BIN_DIR}/kawaiiclip toggle"
echo "    Key:     Super + V"
