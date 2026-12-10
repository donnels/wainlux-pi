#!/usr/bin/env bash
set -euo pipefail

DRY_RUN=false
ENABLE_OPERATOR_SHUTDOWN=false
while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run)
            DRY_RUN=true
            shift
            ;;
        --enable-operator-shutdown)
            ENABLE_OPERATOR_SHUTDOWN=true
            shift
            ;;
        *)
            break
            ;;
    esac
done

TARGET="${1:-}"
if [[ -z "$TARGET" ]]; then
    echo "Usage: $0 [--dry-run] [--enable-operator-shutdown] USER@PI-HOST [PROFILE]" >&2
    exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROFILE="${2:-generic}"
case "$PROFILE" in
    generic|ups-lite-auto) ;;
    x1202) ;;
    *) echo "Unknown SPARE profile '$PROFILE'. Use generic, ups-lite-auto or x1202." >&2; exit 2 ;;
esac
ARCH="$(ssh "$TARGET" 'uname -m')"
case "$ARCH" in
    armv6l) TARGET_TRIPLE=arm-unknown-linux-musleabihf ;;
    armv7l|armhf) TARGET_TRIPLE=arm-unknown-linux-musleabihf ;;
    aarch64) TARGET_TRIPLE=aarch64-unknown-linux-musl ;;
    *) echo "Unsupported Raspberry Pi architecture '$ARCH'." >&2; exit 1 ;;
esac
BINARY="$SCRIPT_DIR/../pi-health/target/$TARGET_TRIPLE/release/spare"
BRIDGE_ADDRESS="$(ssh "$TARGET" "ip -4 -o addr show docker0 | sed -n 's@.*inet \\([^/]*\\)/.*@\\1@p'")"
if [[ ! -x "$BINARY" ]]; then
    echo "Build $BINARY first with ./scripts/SPARE_build.sh." >&2
    exit 1
fi
if [[ -z "$BRIDGE_ADDRESS" ]]; then
    BRIDGE_ADDRESS=127.0.0.1
fi
ssh "$TARGET" 'sudo -n true' || {
    echo "SPARE requires SSH access and passwordless sudo on $TARGET." >&2
    exit 1
}

if $DRY_RUN; then
    CW2015_WAKE_DROPIN=disabled
    if [[ "$PROFILE" == "ups-lite-auto" ]]; then
        CW2015_WAKE_DROPIN=enabled
    fi
    cat <<EOF
SPARE dry-run manifest
target=$TARGET
architecture=$ARCH
target_triple=$TARGET_TRIPLE
profile=$PROFILE
binary=$BINARY
bind=$BRIDGE_ADDRESS:8093
config=/etc/wainlux-pi/pi-health.toml
service=/etc/systemd/system/wainlux-spare.service
cw2015_wake_dropin=$CW2015_WAKE_DROPIN
operator_shutdown=$ENABLE_OPERATOR_SHUTDOWN
backup_root=/var/backups/wainlux-spare
actions=preserve-config, migrate-thresholds, install-binary, disable-conflicting-legacy-units, enable-spare
rollback=copy timestamped backup artifacts back with scripts/SPARE_rollback.sh
EOF
    ssh "$TARGET" '
printf "remote_config=%s\n" "$(test -f /etc/wainlux-pi/pi-health.toml && echo present || echo missing)"
printf "remote_binary=%s\n" "$(test -x /usr/local/lib/wainlux-pi/spare && echo present || echo missing)"
for unit in wainlux-spare.service wainlux-pi-power-health.service ups-lite.service; do
    printf "%s enabled=%s active=%s\n" "$unit" "$(systemctl is-enabled "$unit" 2>/dev/null || true)" "$(systemctl is-active "$unit" 2>/dev/null || true)"
done
'
    exit 0
fi

ssh "$TARGET" 'sudo install -d -m 0755 /usr/local/lib/wainlux-pi /etc/wainlux-pi'
CONFIG_SOURCE="$SCRIPT_DIR/../pi-health/config.example.toml"
# Stage in a private directory: a shared /tmp path could be swapped before the root install.
STAGE="$(ssh "$TARGET" 'mktemp -d')"
[[ "$STAGE" =~ ^/[A-Za-z0-9._/-]+$ ]] || { echo "Could not create a private staging directory on $TARGET." >&2; exit 1; }
scp "$BINARY" "$CONFIG_SOURCE" "$TARGET:$STAGE/"
ssh "$TARGET" "BACKUP_DIR=\"/var/backups/wainlux-spare/\$(date -u +%Y%m%dT%H%M%SZ)\"
sudo install -d -m 0700 \"\$BACKUP_DIR\"
for source in /usr/local/lib/wainlux-pi/spare /etc/wainlux-pi/pi-health.toml /etc/systemd/system/wainlux-spare.service /etc/systemd/system/wainlux-spare.service.d/cw2015-wake.conf; do
    if [ -e \"\$source\" ]; then sudo cp -a \"\$source\" \"\$BACKUP_DIR/\"; fi
done
for unit in wainlux-spare.service wainlux-pi-power-health.service ups-lite.service; do
    printf '%s\t%s\t%s\n' \"\$unit\" \"\$(systemctl is-enabled \"\$unit\" 2>/dev/null || true)\" \"\$(systemctl is-active \"\$unit\" 2>/dev/null || true)\"
done | sudo tee \"\$BACKUP_DIR/service-state.tsv\" >/dev/null
sudo install -m 0755 $STAGE/spare /usr/local/lib/wainlux-pi/spare
if [ ! -f /etc/wainlux-pi/pi-health.toml ]; then
    sudo install -m 0644 $STAGE/config.example.toml /etc/wainlux-pi/pi-health.toml
    sudo sed -i \"s/172\\.17\\.0\\.1/$BRIDGE_ADDRESS/\" /etc/wainlux-pi/pi-health.toml
else
    sudo sed -i 's/^detectors = \\[\"cw2015\", \"max17040\"\\]$/detectors = [\"cw2015\", \"max17040\", \"ina219\"]/' /etc/wainlux-pi/pi-health.toml
fi
if [ '$PROFILE' = x1202 ]; then
    sudo sed -i 's/^detectors = .*/detectors = [\"x1202\"]/' /etc/wainlux-pi/pi-health.toml
    sudo sed -i 's/^pin = .*/pin = 6/' /etc/wainlux-pi/pi-health.toml
fi
if grep -q '^profile = ' /etc/wainlux-pi/pi-health.toml; then
    sudo sed -i \"s/^profile = .*/profile = \\\"$PROFILE\\\"/\" /etc/wainlux-pi/pi-health.toml
else
    sudo sed -i \"1i profile = \\\"$PROFILE\\\"\" /etc/wainlux-pi/pi-health.toml
fi
sudo sed -i 's/^low_battery_percent = .*/low_battery_percent = 25.0/' /etc/wainlux-pi/pi-health.toml
if ! grep -q '^application_quiesce_percent =' /etc/wainlux-pi/pi-health.toml; then
    sudo sed -i '/^grace_secs =/a application_quiesce_percent = 50.0' /etc/wainlux-pi/pi-health.toml
fi
if ! grep -q '^warning_percent =' /etc/wainlux-pi/pi-health.toml; then
    sudo sed -i '/^application_quiesce_percent =/a warning_percent = 60.0' /etc/wainlux-pi/pi-health.toml
fi
if ! grep -q '^operator_enabled =' /etc/wainlux-pi/pi-health.toml; then
    sudo sed -i '/^grace_secs =/i operator_enabled = false\noperator_token_file = \"\"\ndry_run = false' /etc/wainlux-pi/pi-health.toml
fi
if [ '$ENABLE_OPERATOR_SHUTDOWN' = true ]; then
    if [ ! -s /etc/wainlux-pi/shutdown.token ]; then
        head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' | sudo tee /etc/wainlux-pi/shutdown.token >/dev/null
        echo '' | sudo tee -a /etc/wainlux-pi/shutdown.token >/dev/null
        sudo chmod 0600 /etc/wainlux-pi/shutdown.token
    fi
    sudo sed -i 's/^operator_enabled = .*/operator_enabled = true/' /etc/wainlux-pi/pi-health.toml
    sudo sed -i 's|^operator_token_file = .*|operator_token_file = \"/etc/wainlux-pi/shutdown.token\"|' /etc/wainlux-pi/pi-health.toml
    sudo sed -i 's|^command = .*|command = \"/usr/bin/systemctl poweroff\"|' /etc/wainlux-pi/pi-health.toml
fi
if ! grep -q '^\\[mqtt\\]' /etc/wainlux-pi/pi-health.toml; then
    printf '%s\n' '' '[mqtt]' 'enabled = false' 'broker_url = \"\"' 'topic_prefix = \"enterprise/spare\"' | sudo tee -a /etc/wainlux-pi/pi-health.toml >/dev/null
fi
sudo /usr/local/lib/wainlux-pi/spare --config /etc/wainlux-pi/pi-health.toml status >/dev/null
sudo tee /etc/systemd/system/wainlux-spare.service >/dev/null <<EOF
[Unit]
Description=SPARE read-only Pi power health API
After=network-online.target docker.service
Wants=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/lib/wainlux-pi/spare --config /etc/wainlux-pi/pi-health.toml serve
Restart=on-failure
NoNewPrivileges=true
PrivateTmp=true
ProtectHome=true
ProtectSystem=strict
DeviceAllow=/dev/i2c-1 rw
DeviceAllow=/dev/gpiochip0 rw
DeviceAllow=/dev/gpiochip4 rw
ProtectKernelTunables=true
ProtectControlGroups=true

[Install]
WantedBy=multi-user.target
EOF
if [ '$PROFILE' = ups-lite-auto ]; then
    sudo install -d -m 0755 /etc/systemd/system/wainlux-spare.service.d
    sudo tee /etc/systemd/system/wainlux-spare.service.d/cw2015-wake.conf >/dev/null <<'DROPIN'
[Service]
# CW2015 (UPS-Lite v1.3 at I2C 0x62) powers up in sleep mode (reg 0x0A = 0xC0).
# Wake it to normal mode (0x00) only if present and sleeping; SPARE itself stays read-only.
ExecStartPre=-/bin/sh -c 'PATH=/usr/sbin:/sbin:/usr/bin:/bin; if command -v i2cget >/dev/null 2>&1 && [ \"\$(i2cget -y 1 0x62 0x0a 2>/dev/null)\" = \"0xc0\" ]; then i2cset -y 1 0x62 0x0a 0x00 && sleep 1; fi'
DROPIN
else
    sudo rm -f /etc/systemd/system/wainlux-spare.service.d/cw2015-wake.conf
fi
rm -rf $STAGE
sudo systemctl daemon-reload
sudo systemctl disable --now wainlux-pi-power-health.service 2>/dev/null || true
sudo systemctl disable --now ups-lite.service 2>/dev/null || true
sudo systemctl enable --now wainlux-spare.service
sudo systemctl restart wainlux-spare.service
for attempt in \$(seq 1 10); do
    if curl --noproxy '*' -fsS 'http://$BRIDGE_ADDRESS:8093/health'; then
        printf 'SPARE rollback backup: %s\\n' \"\$BACKUP_DIR\"
        exit 0
    fi
    sleep 1
done
exit 1"
