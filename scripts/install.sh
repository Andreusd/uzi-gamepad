#!/bin/bash
# One-time setup script for UziController.
set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_USER="${SUDO_USER:-$USER}"
SKIP_SUDO="${UZICONTROLLER_SKIP_SUDO:-0}"

echo "=== 1. Generating tray icons ==="
/usr/bin/python3 "${PROJECT_ROOT}/icons/generate_icons.py"

echo "=== 2. Installing CLI to ~/.local/bin/uzicontroller ==="
mkdir -p "$HOME/.local/bin"
chmod +x "${PROJECT_ROOT}/scripts/uzicontroller"
chmod +x "${PROJECT_ROOT}/scripts/uzicontroller-hid-reorder"
ln -sf "${PROJECT_ROOT}/scripts/uzicontroller" "$HOME/.local/bin/uzicontroller"

if [[ "$SKIP_SUDO" != "1" ]]; then
  echo "=== 3. Installing locked-down root HID reorder helper ==="
  sudo install -o root -g root -m 0755 \
    "${PROJECT_ROOT}/scripts/uzicontroller-hid-reorder" \
    /usr/local/sbin/uzicontroller-hid-reorder

  echo "=== 4. Installing passwordless sudoers rule for uzicontroller-hid-reorder ==="
  TMP_SUDOERS="$(mktemp)"
  trap 'rm -f "$TMP_SUDOERS"' EXIT
  cat > "$TMP_SUDOERS" <<EOF
# Allow ${TARGET_USER} to reorder PlayStation/HID controller slots without a password
${TARGET_USER} ALL=(root) NOPASSWD: /usr/local/sbin/uzicontroller-hid-reorder
EOF
  sudo visudo -cf "$TMP_SUDOERS"
  sudo install -o root -g root -m 0440 "$TMP_SUDOERS" /etc/sudoers.d/uzicontroller
else
  echo "=== 3-4. Skipping root HID reorder helper (UZICONTROLLER_SKIP_SUDO=1) ==="
fi

echo "=== 5. Installing and starting uzicontroller.service (user tray) ==="
mkdir -p "$HOME/.config/systemd/user"
cp "${PROJECT_ROOT}/uzicontroller.service" "$HOME/.config/systemd/user/uzicontroller.service"
systemctl --user daemon-reload
systemctl --user enable --now uzicontroller.service

echo ""
echo "=== UziController installation complete! ==="
echo "Check live status: uzicontroller status"
