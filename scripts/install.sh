#!/bin/bash
# One-time setup script for UziGamepad.
set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_USER="${SUDO_USER:-$USER}"
SKIP_SUDO="${UZIGAMEPAD_SKIP_SUDO:-0}"

echo "=== 1. Generating tray icons ==="
/usr/bin/python3 "${PROJECT_ROOT}/icons/generate_icons.py"

echo "=== 2. Installing CLI to ~/.local/bin/uzigamepad ==="
mkdir -p "$HOME/.local/bin"
chmod +x "${PROJECT_ROOT}/scripts/uzigamepad"
chmod +x "${PROJECT_ROOT}/scripts/uzigamepad-hid-reorder"
rm -f "$HOME/.local/bin/uzicontroller"
ln -sf "${PROJECT_ROOT}/scripts/uzigamepad" "$HOME/.local/bin/uzigamepad"

if [[ "$SKIP_SUDO" != "1" ]]; then
  echo "=== 3. Installing locked-down root HID reorder helper ==="
  sudo install -o root -g root -m 0755 \
    "${PROJECT_ROOT}/scripts/uzigamepad-hid-reorder" \
    /usr/local/sbin/uzigamepad-hid-reorder

  echo "=== 4. Installing passwordless sudoers rule for uzigamepad-hid-reorder ==="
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
  echo "=== 3-4. Skipping root HID reorder helper (UZIGAMEPAD_SKIP_SUDO=1) ==="
fi

echo "=== 5. Installing and starting uzigamepad.service (user tray) ==="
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

echo ""
echo "=== UziGamepad installation complete! ==="
echo "Check live status: uzigamepad status"
