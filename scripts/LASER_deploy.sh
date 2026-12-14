#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
IMAGE=""
TARGET="${LASER_SSH_TARGET:-}"
CONFIRM=false
ROLLBACK=false

source "$SCRIPT_DIR/lib/container.sh"
IMAGE="$(container_image_ref laser-app)"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --help)
      printf 'Usage: %s --target USER@PI-HOST --confirm [--rollback]\n\nTransfers %s from this host and recreates the idle Pi Zero W service.\nThe image the Pi ran before is kept as :previous; --rollback recreates the service from it without a transfer.\nSet LASER_SSH_TARGET instead of --target to configure a default destination.\nSet CONTAINER_ENGINE=docker or podman to override engine detection.\n' "${BASH_SOURCE[0]##*/}" "$IMAGE"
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
    --rollback)
      ROLLBACK=true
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
  echo "Deployment restarts the laser service. Review it first, then pass --confirm." >&2
  exit 2
fi
PREVIOUS_IMAGE="${IMAGE%:*}:previous"
IDLE_CHECK='curl -fsS http://127.0.0.1:8081/api/state | python3 -c "import json,sys; s=json.load(sys.stdin); m=s.get(\"mode\") or {}; ok=s.get(\"running\") is False and s.get(\"attempt\") is None and s.get(\"outcome\") is None and s.get(\"review_id\") is None and m.get(\"real\") is False; print(\"API idle; Simulator mode; no attempt, outcome, or review\" if ok else \"Service is not idle in Simulator mode with no attempt, outcome, or review\", file=sys.stdout if ok else sys.stderr); sys.exit(0 if ok else 1)"'

compose_args() {
  local files path args=""
  files="$(ssh_host "$TARGET" 'docker inspect --format "{{index .Config.Labels \"com.docker.compose.project.config_files\"}}" laser-app')"
  IFS=',' read -r -a paths <<< "$files"
  for path in "${paths[@]}"; do
    [[ -n "$path" ]] && args+=" -f ~/laser-app/${path##*/}"
  done
  printf '%s' "${args:- -f ~/laser-app/compose.yaml}"
}

if [[ "$ROLLBACK" == true ]]; then
  echo "Checking $TARGET before rollback..."
  ssh_host "$TARGET" "set -eu; docker image inspect '$PREVIOUS_IMAGE' >/dev/null; $IDLE_CHECK"
  COMPOSE_ARGS="$(compose_args)"
  echo "Recreating the Pi service from $PREVIOUS_IMAGE with:$COMPOSE_ARGS"
  ssh_host "$TARGET" "cd ~/laser-app && LASER_APP_IMAGE='$PREVIOUS_IMAGE' docker compose$COMPOSE_ARGS up -d --force-recreate laser-app"
  ssh_host "$TARGET" "docker inspect --format 'Container={{.Name}} Image={{.Image}} Running={{.State.Running}}' laser-app; sleep 5; $IDLE_CHECK; curl -fsS http://127.0.0.1:8081/api/health | python3 -c 'import json,sys; h=json.load(sys.stdin); print(\"Revision\", h.get(\"revision\", \"not reported\"))'"
  echo "Rollback verified. The compose files on the Pi were not changed. No laser job was started."
  exit 0
fi

container_engine || { echo "Start Docker or Podman on the host before deploying." >&2; exit 1; }
IMAGE="$(container_require_image laser-app)"
REVISION="$(container_host image inspect "$IMAGE" --format '{{index .Labels "org.opencontainers.image.revision"}}' 2>/dev/null || true)"
case "$REVISION" in
  ""|"<no value>"|unknown) echo "Warning: $IMAGE has no source revision label. Rebuild with ./scripts/LASER_build.sh." >&2 ;;
  *-dirty) echo "Warning: $IMAGE was built from uncommitted changes ($REVISION). Commit and rebuild for a traceable deployment." >&2 ;;
  *) echo "Source revision: $REVISION" ;;
esac

LOCAL_IMAGE_ID="$(container_host image inspect "$IMAGE" --format '{{.Id}}')"
LOCAL_IMAGE_ID="${LOCAL_IMAGE_ID#sha256:}"
LOCAL_PLATFORM="$(container_host image inspect "$IMAGE" --format '{{.Os}}/{{.Architecture}}')"
if [[ "$LOCAL_PLATFORM" != "linux/arm" ]]; then
  echo "Expected an ARM image, found $LOCAL_PLATFORM. Run ./scripts/LASER_build.sh first." >&2
  exit 1
fi

echo "Checking $TARGET before deployment..."
ssh_host "$TARGET" '
set -eu
model=$(tr -d "\000" </proc/device-tree/model)
if [ "$model" != "Raspberry Pi Zero W Rev 1.1" ] || [ "$(uname -m)" != "armv6l" ]; then
  echo "Refusing deployment: expected Raspberry Pi Zero W Rev 1.1 (armv6l), found $model ($(uname -m))." >&2
  exit 1
fi
test -f ~/laser-app/compose.yaml
docker inspect laser-app >/dev/null
'"$IDLE_CHECK"

REMOTE_IMAGE_ID="$(ssh_host "$TARGET" "docker image inspect --format '{{.Id}}' '$IMAGE' 2>/dev/null || true")"
REMOTE_IMAGE_ID="${REMOTE_IMAGE_ID#sha256:}"
CONTAINER_IMAGE_ID="$(ssh_host "$TARGET" 'docker inspect --format "{{.Image}}" laser-app')"
CONTAINER_IMAGE_ID="${CONTAINER_IMAGE_ID#sha256:}"
if [[ "$CONTAINER_IMAGE_ID" != "$LOCAL_IMAGE_ID" ]]; then
  RETAINED_IMAGE="${IMAGE%:*}:retained-sha-$CONTAINER_IMAGE_ID"
  echo "Retaining the Pi's current image as $RETAINED_IMAGE..."
  ssh_host "$TARGET" "docker tag '$CONTAINER_IMAGE_ID' '$RETAINED_IMAGE' && docker tag '$CONTAINER_IMAGE_ID' '$PREVIOUS_IMAGE'"
fi
if [[ "$REMOTE_IMAGE_ID" != "$LOCAL_IMAGE_ID" ]]; then
  echo "Streaming the workstation-built image to $TARGET..."
  container_host save "$IMAGE" | gzip -1 | ssh_host "$TARGET" 'gunzip | docker load'
  REMOTE_IMAGE_ID="$(ssh_host "$TARGET" "docker image inspect --format '{{.Id}}' '$IMAGE'")"
  REMOTE_IMAGE_ID="${REMOTE_IMAGE_ID#sha256:}"
  if [[ "$REMOTE_IMAGE_ID" != "$LOCAL_IMAGE_ID" ]]; then
    echo "Loaded image ID does not match the Deck build; refusing to restart." >&2
    exit 1
  fi
fi
# Keep the optional overrides (HAT, power) the service was started with.
COMPOSE_ARGS="$(compose_args)"

COMPOSE_CHANGED=false
for file in "$REPO_ROOT"/docker/docker-wainlux-rs/compose*.yaml; do
  name="${file##*/}"
  if ! ssh_host "$TARGET" "cmp -s - ~/laser-app/$name" < "$file"; then
    echo "Updating $name on $TARGET..."
    ssh_host "$TARGET" "cat > ~/laser-app/$name.new && mv ~/laser-app/$name.new ~/laser-app/$name" < "$file"
    COMPOSE_CHANGED=true
  fi
done

if [[ "$CONTAINER_IMAGE_ID" != "$LOCAL_IMAGE_ID" || "$COMPOSE_CHANGED" == true ]]; then
  echo "Recreating the Pi service with:$COMPOSE_ARGS"
  ssh_host "$TARGET" "cd ~/laser-app && LASER_APP_IMAGE='$IMAGE' docker compose$COMPOSE_ARGS up -d --force-recreate laser-app"
else
  echo "The verified image and compose files are already in place; no restart needed."
fi

ssh_host "$TARGET" 'docker inspect --format "Container={{.Name}} Image={{.Image}} Running={{.State.Running}}" laser-app; curl -fsS http://127.0.0.1:8081/api/state | python3 -c "import json,sys; s=json.load(sys.stdin); m=s.get(\"mode\") or {}; ok=s.get(\"running\") is False and s.get(\"attempt\") is None and s.get(\"outcome\") is None and s.get(\"review_id\") is None and m.get(\"real\") is False; print(\"Service ready in Simulator mode; no attempt or review\" if ok else \"Unexpected service state after deploy\", file=sys.stdout if ok else sys.stderr); sys.exit(0 if ok else 1)"'
echo "Deployment verified. No laser job was started."
