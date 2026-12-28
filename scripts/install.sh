#!/bin/bash
# One-time setup / upgrade script for UziGamepad (Rust).
# Supports: --fast, --skip-sudo
set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_USER="${SUDO_USER:-$USER}"
SKIP_SUDO="${UZIGAMEPAD_SKIP_SUDO:-0}"
BUILD_PROFILE="release"

for arg in "$@"; do
  case "$arg" in
    --fast)
      BUILD_PROFILE="fast"
      ;;
    --skip-sudo)
      SKIP_SUDO=1
      ;;
    *)
      echo "Unknown option: $arg (supported: --fast, --skip-sudo)" >&2
      exit 1
      ;;
  esac
done

DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/uzigamepad"
ICONS_DIR="${DATA_DIR}/icons"

echo "=== 1. Checking tray icons ==="
if [[ ! -f "${PROJECT_ROOT}/icons/uzigamepad-ok.png" ]] && command -v python3 >/dev/null 2>&1; then
  /usr/bin/python3 "${PROJECT_ROOT}/icons/generate_icons.py"
fi

echo "=== 2. Building UziGamepad Rust binary (${BUILD_PROFILE}) ==="
if [[ "$BUILD_PROFILE" == "fast" ]]; then
  (cd "${PROJECT_ROOT}" && cargo build --profile fast)
else
  (cd "${PROJECT_ROOT}" && cargo build --release)
fi

echo "=== 3. Installing CLI/tray binary to ~/.local/bin/uzigamepad ==="
mkdir -p "$HOME/.local/bin"
chmod +x "${PROJECT_ROOT}/scripts/uzigamepad-hid-reorder"
rm -f "$HOME/.local/bin/uzicontroller" "$HOME/.local/bin/uzigamepad"
install -m 0755 "${PROJECT_ROOT}/target/${BUILD_PROFILE}/uzigamepad" "$HOME/.local/bin/uzigamepad"

echo "=== 3b. Installing XDG tray icons to ${ICONS_DIR} ==="
mkdir -p "${ICONS_DIR}"
cp -f "${PROJECT_ROOT}/icons/"*.png "${ICONS_DIR}/"

if [[ "$SKIP_SUDO" != "1" ]]; then
  NEED_HELPER=0
  if [[ ! -f /usr/local/sbin/uzigamepad-hid-reorder ]] || ! cmp -s "${PROJECT_ROOT}/scripts/uzigamepad-hid-reorder" /usr/local/sbin/uzigamepad-hid-reorder; then
    NEED_HELPER=1
  fi
  if [[ "$NEED_HELPER" == "1" ]]; then
    echo "=== 4. Installing locked-down root HID reorder helper ==="
    sudo install -o root -g root -m 0755 \
      "${PROJECT_ROOT}/scripts/uzigamepad-hid-reorder" \
      /usr/local/sbin/uzigamepad-hid-reorder
  else
    echo "=== 4. Root HID reorder helper already up-to-date ==="
  fi

  if [[ ! -e /etc/sudoers.d/uzigamepad ]] && ! sudo -n test -f /etc/sudoers.d/uzigamepad 2>/dev/null; then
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
    echo "=== 5. Sudoers rule already present ==="
  fi
else
  echo "=== 4-5. Skipping root HID reorder helper (--skip-sudo / UZIGAMEPAD_SKIP_SUDO=1) ==="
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
echo "Icons dir: ${ICONS_DIR}"
echo "Check live status: uzigamepad status"
