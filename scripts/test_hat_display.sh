#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
IMAGE=""
TARGET="${LASER_SSH_TARGET:-}"
CONFIRM=false

source "$SCRIPT_DIR/lib/container.sh"
IMAGE="$(container_image_ref laser-app)"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --help)
      printf 'Usage: %s --target USER@PI-HOST --confirm\n\nRuns a display-only ARM container on an idle Pi. The container receives SPI and GPIO devices only; it never receives or opens /dev/ttyUSB0 and it does not restart the laser service.\n' "${BASH_SOURCE[0]##*/}"
      exit 0
      ;;
    --target)
      if [[ $# -lt 2 || -z "$2" ]]; then echo "--target requires USER@PI-HOST." >&2; exit 2; fi
      TARGET="$2"
      shift 2
      ;;
    --confirm)
      CONFIRM=true
      shift
      ;;
    *) echo "Unknown argument: $1 (use --help)." >&2; exit 2 ;;
  esac
done

if [[ -z "$TARGET" ]]; then
  echo "Set LASER_SSH_TARGET or pass --target USER@PI-HOST." >&2
  exit 2
fi
if [[ "$CONFIRM" != true ]]; then
  echo "This accesses the HAT SPI and GPIO devices. Verify the laser is off, then pass --confirm." >&2
  exit 2
fi

container_engine || { echo "Start Docker or Podman on the host." >&2; exit 1; }
IMAGE="$(container_require_image laser-app)"
LOCAL_IMAGE_ID="$(container_host image inspect "$IMAGE" --format '{{.Id}}')"
LOCAL_IMAGE_ID="${LOCAL_IMAGE_ID#sha256:}"

ssh_host "$TARGET" '
set -eu
test -c /dev/spidev0.0
test -c /dev/gpiochip0
test -c /dev/gpiomem
curl -fsS http://127.0.0.1:8081/api/state | python3 -c "import json,sys; s=json.load(sys.stdin); assert s.get(\"running\") is False, \"laser service reports a running job\"; print(\"laser service reports no running job\")"
'

REMOTE_IMAGE_ID="$(ssh_host "$TARGET" "docker image inspect --format '{{.Id}}' '$IMAGE' 2>/dev/null || true")"
REMOTE_IMAGE_ID="${REMOTE_IMAGE_ID#sha256:}"
if [[ "$REMOTE_IMAGE_ID" != "$LOCAL_IMAGE_ID" ]]; then
  echo "Streaming display-test image to $TARGET without recreating laser-app..."
  container_host save "$IMAGE" | gzip -1 | ssh_host "$TARGET" 'gunzip | docker load'
fi

ssh_host "$TARGET" "docker run --rm \
  --device /dev/spidev0.0:/dev/spidev0.0 \
  --device /dev/gpiochip0:/dev/gpiochip0 \
  --device /dev/gpiomem:/dev/gpiomem \
  '$IMAGE' hat-display-smoke --url 'http://piz-k6.fritz.box:8081' --hold-secs 5"
