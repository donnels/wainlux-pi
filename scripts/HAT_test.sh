#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET="${LASER_SSH_TARGET:-}"
CONFIRM=false
DEVICE=""

source "$SCRIPT_DIR/lib/container.sh"

usage() {
  printf 'Usage: %s display|audio-in|audio-out --target USER@PI-HOST --confirm\n\n' "${BASH_SOURCE[0]##*/}"
  printf 'Runs one HAT diagnostic in an ARM container on an idle Pi. The container never receives /dev/ttyUSB0 and the laser service is not restarted.\n'
  printf '  display    SPI/GPIO display smoke test (5 s)\n'
  printf '  audio-in   two-second WM8960 capture; only /dev/snd is mapped\n'
  printf '  audio-out  one-second 1 kHz-centred warble; only /dev/snd is mapped\n'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --help) usage; exit 0 ;;
    --target)
      if [[ $# -lt 2 || -z "$2" ]]; then echo "--target requires USER@PI-HOST." >&2; exit 2; fi
      TARGET="$2"
      shift 2
      ;;
    --confirm) CONFIRM=true; shift ;;
    display|audio-in|audio-out) DEVICE="$1"; shift ;;
    *) echo "Unknown argument: $1 (use --help)." >&2; exit 2 ;;
  esac
done

[[ -n "$DEVICE" ]] || { usage >&2; exit 2; }
[[ -n "$TARGET" ]] || { echo "Set LASER_SSH_TARGET or pass --target USER@PI-HOST." >&2; exit 2; }
if [[ "$CONFIRM" != true ]]; then
  case "$DEVICE" in
    audio-out) echo "Verify the laser is off and the speaker volume is safe, then pass --confirm." >&2 ;;
    *) echo "Verify the laser is off, then pass --confirm." >&2 ;;
  esac
  exit 2
fi

case "$DEVICE" in
  display)
    PREFLIGHT='test -c /dev/spidev0.0; test -c /dev/gpiochip0; test -c /dev/gpiomem'
    DEVICES='--device /dev/spidev0.0:/dev/spidev0.0 --device /dev/gpiochip0:/dev/gpiochip0 --device /dev/gpiomem:/dev/gpiomem'
    COMMAND="hat-display-smoke --url 'http://${TARGET#*@}:8081' --hold-secs 5"
    ;;
  audio-in)
    PREFLIGHT='arecord -l | grep -F wm8960soundcard'
    DEVICES='--device /dev/snd:/dev/snd'
    COMMAND='hat-audio-capture --seconds 2'
    ;;
  audio-out)
    PREFLIGHT='aplay -l | grep -F wm8960soundcard'
    DEVICES='--device /dev/snd:/dev/snd'
    COMMAND='hat-audio-beep --hz 1000 --millis 1000'
    ;;
esac

container_engine || { echo "Start Docker or Podman on the host." >&2; exit 1; }
IMAGE="$(container_require_image laser-app)"
LOCAL_IMAGE_ID="$(container_host image inspect "$IMAGE" --format '{{.Id}}')"
LOCAL_IMAGE_ID="${LOCAL_IMAGE_ID#sha256:}"

ssh_host "$TARGET" "
set -eu
$PREFLIGHT
curl -fsS http://127.0.0.1:8081/api/state | python3 -c 'import json,sys; s=json.load(sys.stdin); assert s.get(\"running\") is False, \"laser service reports a running job\"; print(\"laser service reports no running job\")'
"

REMOTE_IMAGE_ID="$(ssh_host "$TARGET" "docker image inspect --format '{{.Id}}' '$IMAGE' 2>/dev/null || true")"
REMOTE_IMAGE_ID="${REMOTE_IMAGE_ID#sha256:}"
if [[ "$REMOTE_IMAGE_ID" != "$LOCAL_IMAGE_ID" ]]; then
  echo "Streaming test image to $TARGET without recreating laser-app..."
  container_host save "$IMAGE" | gzip -1 | ssh_host "$TARGET" 'gunzip | docker load'
fi

ssh_host "$TARGET" "docker run --rm $DEVICES '$IMAGE' $COMMAND"
