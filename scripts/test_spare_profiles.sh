#!/usr/bin/env bash
set -euo pipefail

TARGET="${1:-}"
if [[ -z "$TARGET" ]]; then
    echo "Usage: $0 USER@PI-HOST" >&2
    exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
for profile in generic ups-lite-auto x1202; do
    "$SCRIPT_DIR/install_spare.sh" --dry-run "$TARGET" "$profile" |
        grep -F "profile=$profile" >/dev/null
done

if "$SCRIPT_DIR/install_spare.sh" --dry-run "$TARGET" invalid-profile >/dev/null 2>&1; then
    echo "invalid profile was accepted" >&2
    exit 1
fi

echo "SPARE installer profiles validated"
