#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET="${LASER_SSH_TARGET:-}"
CONFIRM=false

source "$SCRIPT_DIR/lib/container.sh"
IMAGE="$(container_image_ref laser-app)"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --help)
      printf 'Usage: %s --target USER@PI-HOST --confirm\n\nPlays a 250 ms generated tone through the LAFVIN WM8960 in an ARM container. Only /dev/snd is mapped; no USB or GPIO device is exposed.\n' "${BASH_SOURCE[0]##*/}"
      exit 0
      ;;
    --target)
      [[ $# -ge 2 && -n "$2" ]] || { echo "--target requires USER@PI-HOST." >&2; exit 2; }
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

[[ -n "$TARGET" ]] || { echo "Set LASER_SSH_TARGET or pass --target USER@PI-HOST." >&2; exit 2; }
[[ "$CONFIRM" == true ]] || { echo "Verify the laser is off and the speaker volume is safe, then pass --confirm." >&2; exit 2; }

container_engine || { echo "Start Docker or Podman on the host." >&2; exit 1; }
IMAGE="$(container_require_image laser-app)"
LOCAL_IMAGE_ID="$(container_host image inspect "$IMAGE" --format '{{.Id}}')"
LOCAL_IMAGE_ID="${LOCAL_IMAGE_ID#sha256:}"

ssh_host "$TARGET" '
set -eu
curl -fsS http://127.0.0.1:8081/api/state | python3 -c "import json,sys; s=json.load(sys.stdin); assert s.get(\"running\") is False, \"laser service reports a running job\""
aplay -l | grep -F "wm8960soundcard"
'

REMOTE_IMAGE_ID="$(ssh_host "$TARGET" "docker image inspect --format '{{.Id}}' '$IMAGE' 2>/dev/null || true")"
REMOTE_IMAGE_ID="${REMOTE_IMAGE_ID#sha256:}"
if [[ "$REMOTE_IMAGE_ID" != "$LOCAL_IMAGE_ID" ]]; then
  container_host save "$IMAGE" | gzip -1 | ssh_host "$TARGET" 'gunzip | docker load'
fi

ssh_host "$TARGET" "docker run --rm --device /dev/snd:/dev/snd '$IMAGE' hat-audio-beep --hz 1000 --millis 250"
