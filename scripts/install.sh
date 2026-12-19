#!/bin/bash
# One-time setup / upgrade script for UziGamepad (Rust).
set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_USER="${SUDO_USER:-$USER}"
SKIP_SUDO="${UZIGAMEPAD_SKIP_SUDO:-0}"

echo "=== 1. Checking tray icons ==="
if [[ ! -f "${PROJECT_ROOT}/icons/uzigamepad-ok.png" ]] && command -v python3 >/dev/null 2>&1; then
  /usr/bin/python3 "${PROJECT_ROOT}/icons/generate_icons.py"
fi

echo "=== 2. Building UziGamepad Rust release binary ==="
(cd "${PROJECT_ROOT}" && cargo build --release)

echo "=== 3. Installing CLI/tray binary to ~/.local/bin/uzigamepad ==="
mkdir -p "$HOME/.local/bin"
chmod +x "${PROJECT_ROOT}/scripts/uzigamepad-hid-reorder"
rm -f "$HOME/.local/bin/uzicontroller" "$HOME/.local/bin/uzigamepad"
install -m 0755 "${PROJECT_ROOT}/target/release/uzigamepad" "$HOME/.local/bin/uzigamepad"

if [[ "$SKIP_SUDO" != "1" ]]; then
  echo "=== 4. Installing locked-down root HID reorder helper ==="
  sudo install -o root -g root -m 0755 \
    "${PROJECT_ROOT}/scripts/uzigamepad-hid-reorder" \
    /usr/local/sbin/uzigamepad-hid-reorder

  echo "=== 5. Installing passwordless sudoers rule for uzigamepad-hid-reorder ==="
  TMP_SUDOERS="$(mktemp)"
  trap 'rm -f "$TMP_SUDOERS"' EXIT
  cat > "$TMP_SUDOERS" <<EOF
# Allow ${TARGET_USER} to reorder PlayStation/HID gamepad slots without a password
${TARGET_USER} ALL=(root) NOPASSWD: /usr/local/sbin/uzigamepad-hid-reorder
EOF
  sudo visudo -cf "$TMP_SUDOERS"
  sudo install -o root -g root -m 0440 "$TMP_SUDOERS" /etc/sudoers.d/uzigamepad

  # Clean up legacy UziController root helper & sudoers rule if present
  sudo rm -f /usr/local/sbin/uzicontroller-hid-reorder /etc/sudoers.d/uzicontroller
else
  echo "=== 4-5. Skipping root HID reorder helper (UZIGAMEPAD_SKIP_SUDO=1) ==="
fi

echo "=== 6. Installing and restarting uzigamepad.service (user tray) ==="
mkdir -p "$HOME/.config/systemd/user"
if systemctl --user is-active --quiet uzicontroller.service 2>/dev/null; then
  systemctl --user stop uzicontroller.service
fi
if systemctl --user is-enabled --quiet uzicontroller.service 2>/dev/null; then
  systemctl --user disable uzicontroller.service
fi
rm -f "$HOME/.config/systemd/user/uzicontroller.service"
cp "${PROJECT_ROOT}/uzigamepad.service" "$HOME/.config/systemd/user/uzigamepad.service"
systemctl --user daemon-reload
systemctl --user enable --now uzigamepad.service
systemctl --user restart uzigamepad.service

echo ""
echo "=== UziGamepad installation complete! ==="
echo "Check live status: uzigamepad status"
