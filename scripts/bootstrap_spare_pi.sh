#!/usr/bin/env bash
set -euo pipefail

TARGET="${1:-}"
if [[ -z "$TARGET" ]]; then
    echo "Usage: $0 USER@PI-HOST" >&2
    exit 2
fi

ssh "$TARGET" 'sudo -n true' || {
    echo "Bootstrap requires SSH access and passwordless sudo on $TARGET." >&2
    exit 1
}

ssh "$TARGET" '
set -euo pipefail
ARCH="$(uname -m)"
case "$ARCH" in
    armv6l|armv7l|armhf|aarch64) ;;
    *) echo "Unsupported Pi architecture: $ARCH" >&2; exit 1 ;;
esac

sudo apt-get update
sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y i2c-tools curl

if [ -f /boot/firmware/config.txt ]; then
    BOOT_CONFIG=/boot/firmware/config.txt
    CMDLINE=/boot/firmware/cmdline.txt
else
    BOOT_CONFIG=/boot/config.txt
    CMDLINE=/boot/cmdline.txt
fi

ensure_setting() {
    key="$1"
    value="$2"
    if grep -Eq "^[[:space:]]*${key}=" "$BOOT_CONFIG"; then
        sudo sed -i "s|^[[:space:]]*${key}=.*|${key}=${value}|" "$BOOT_CONFIG"
    else
        printf "%s=%s\n" "$key" "$value" | sudo tee -a "$BOOT_CONFIG" >/dev/null
    fi
}

ensure_setting enable_uart 1
if grep -Eq "^[[:space:]]*dtparam=i2c_arm=" "$BOOT_CONFIG"; then
    sudo sed -i "s|^[[:space:]]*dtparam=i2c_arm=.*|dtparam=i2c_arm=on|" "$BOOT_CONFIG"
else
    echo "dtparam=i2c_arm=on" | sudo tee -a "$BOOT_CONFIG" >/dev/null
fi

if ! grep -q "console=serial0,115200" "$CMDLINE"; then
    sudo sed -i "s|^|console=serial0,115200 |" "$CMDLINE"
fi
sudo systemctl enable --now serial-getty@ttyS0.service
sudo usermod -aG i2c "$(id -un)"

printf "architecture=%s\n" "$ARCH"
printf "config=%s\n" "$BOOT_CONFIG"
printf "serial_console=enabled\n"
printf "i2c_tools=installed\n"
printf "reboot_recommended=yes\n"
'
