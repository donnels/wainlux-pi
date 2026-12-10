#!/usr/bin/env bash
set -euo pipefail

source "$(dirname "${BASH_SOURCE[0]}")/../lib/container.sh"
temp_dir="$(mktemp -d)"
trap 'rm -rf "$temp_dir"' EXIT
mkdir -p "$temp_dir/app" "$temp_dir/scanner"
touch "$temp_dir/app/Dockerfile" "$temp_dir/scanner/Dockerfile"
printf 'app|localhost/app:locked|app|||scan\ntrivy|localhost/scanner:locked|scanner|||trust\n' > "$temp_dir/images.map"
CONTAINER_REPO_ROOT="$temp_dir"
CONTAINER_IMAGE_MAP="$temp_dir/images.map"
CONTAINER_ENGINE_SELECTED=mock
export CALLS="$temp_dir/calls"

container_host() {
  printf '%s\n' "$*" >> "$CALLS"
  case "$1 $2" in
    "image inspect")
      case "$3" in
        *:candidate-*) printf 'sha256:%s\n' "${3%%:candidate-*}" ;;
        localhost/scanner:locked) [[ -f "$temp_dir/scanner-ready" ]] ;;
        *) return 1 ;;
      esac ;;
    "tag sha256:localhost/scanner")
      [[ "$3" != localhost/scanner:locked ]] || touch "$temp_dir/scanner-ready" ;;
  esac
}
container_record_scan_evidence() { :; }
container_scan_image() {
  if ! container_host image inspect localhost/scanner:locked; then
    container_update_image trivy || return
  fi
  printf '"record","metric","value"\n"count","vulnerability_high","1"\n' > "$3"
  if [[ "${SECRET_FINDING:-false}" == true ]]; then
    printf '"count","secret_high","1"\n' >> "$3"
  fi
  return 1
}

if container_update_image app "" "" > "$temp_dir/rejected.log" 2>&1; then
  echo "FAIL: findings were accepted without the override" >&2
  exit 1
fi
if grep -q '^tag sha256:localhost/app ' "$CALLS"; then
  echo "FAIL: rejected candidate was promoted" >&2
  exit 1
fi
rm "$temp_dir/scanner-ready"
container_update_image app "" "--allow-findings" > "$temp_dir/accepted.log" 2>&1
grep -Fqx 'tag sha256:localhost/app localhost/app:locked' "$CALLS"
if grep -Fqx 'tag sha256:localhost/app localhost/scanner:locked' "$CALLS"; then
  echo "FAIL: nested scanner setup overwrote the application image selection" >&2
  exit 1
fi
: > "$CALLS"
if SECRET_FINDING=true container_update_image app "" "--allow-findings" > "$temp_dir/secret.log" 2>&1; then
  echo "FAIL: a secret finding was accepted by the vulnerability override" >&2
  exit 1
fi
if grep -q '^tag sha256:localhost/app ' "$CALLS"; then
  echo "FAIL: candidate with a secret finding was promoted" >&2
  exit 1
fi
echo "PASS: findings fail closed; explicit vulnerability acceptance preserves the target and rejects secrets"
