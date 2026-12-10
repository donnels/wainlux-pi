#!/usr/bin/env bash
set -euo pipefail

TARGET="${1:-}"
if [[ -z "$TARGET" ]]; then
    echo "Usage: $0 USER@PI-HOST" >&2
    exit 2
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
for profile in generic ups-lite-auto x1202; do
    output="$("$SCRIPT_DIR/SPARE_install.sh" --dry-run "$TARGET" "$profile")"
    printf '%s\n' "$output" | grep -F "profile=$profile" >/dev/null
    expected_wake=disabled
    if [[ "$profile" == "ups-lite-auto" ]]; then
        expected_wake=enabled
    fi
    printf '%s\n' "$output" | grep -F "cw2015_wake_dropin=$expected_wake" >/dev/null
done

if "$SCRIPT_DIR/SPARE_install.sh" --dry-run "$TARGET" invalid-profile >/dev/null 2>&1; then
    echo "invalid profile was accepted" >&2
    exit 1
fi

echo "SPARE installer profiles validated"
