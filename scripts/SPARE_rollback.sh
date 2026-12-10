#!/usr/bin/env bash
set -euo pipefail

TARGET="${1:-}"
BACKUP_DIR="${2:-}"
if [[ -z "$TARGET" || -z "$BACKUP_DIR" ]]; then
    echo "Usage: $0 USER@PI-HOST /var/backups/wainlux-spare/TIMESTAMP" >&2
    exit 2
fi

ssh "$TARGET" "sudo test -d '$BACKUP_DIR'"
ssh "$TARGET" "set -eu
for pair in \
    '$BACKUP_DIR/spare:/usr/local/lib/wainlux-pi/spare' \
    '$BACKUP_DIR/pi-health.toml:/etc/wainlux-pi/pi-health.toml' \
    '$BACKUP_DIR/wainlux-spare.service:/etc/systemd/system/wainlux-spare.service' \
    '$BACKUP_DIR/cw2015-wake.conf:/etc/systemd/system/wainlux-spare.service.d/cw2015-wake.conf'; do
    source=\${pair%%:*}
    target=\${pair#*:}
    if [ -e \"\$source\" ]; then
        sudo install -d -m 0755 \"\$(dirname \"\$target\")\"
        sudo cp -a \"\$source\" \"\$target\"
    else
        sudo rm -f \"\$target\"
    fi
done
sudo systemctl daemon-reload
while IFS=\"\$(printf '\\t')\" read -r unit enabled active; do
    [ -n \"\$unit\" ] || continue
    case \"\$enabled\" in
        enabled|enabled-runtime) sudo systemctl enable \"\$unit\" 2>/dev/null || true ;;
        *) sudo systemctl disable \"\$unit\" 2>/dev/null || true ;;
    esac
    case \"\$active\" in
        active|activating) sudo systemctl start \"\$unit\" 2>/dev/null || true ;;
        *) sudo systemctl stop \"\$unit\" 2>/dev/null || true ;;
    esac
done < '$BACKUP_DIR/service-state.tsv'
"
