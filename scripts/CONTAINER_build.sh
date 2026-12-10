#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/lib/container.sh"

if [[ "${1:-}" == "--help" || $# -eq 0 ]]; then
  printf 'Usage: %s IMAGE-NAME [IMAGE-NAME ...]\n\nBuild each Dockerfile in docker/IMAGES.map directly to its selected local tag. Does not scan, version, or deploy.\n' "${BASH_SOURCE[0]##*/}"
  if [[ "${1:-}" == "--help" ]]; then exit 0; else exit 2; fi
fi

for name in "$@"; do
  container_build_local "$name"
done
