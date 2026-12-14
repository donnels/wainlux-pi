#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
source "$SCRIPT_DIR/lib/container.sh"
container_engine
IMAGE="$(container_require_image asciidoctor)"
container_user_args

mkdir -p "$REPO_ROOT/docs"
cp "$REPO_ROOT/robots.txt" "$REPO_ROOT/docs/robots.txt"

render() {
  local tool="$1" output="$2" source="$3"
  shift 3
  container_host run --rm "${CONTAINER_USER_ARGS[@]}" \
    -v "$REPO_ROOT:/repo" -w /repo \
    --entrypoint "$tool" "$IMAGE" \
    --failure-level=WARN \
    -a allow-uri-read -a data-uri "$@" \
    -o "docs/$output" "$source"
}

# Every repository-root .asciidoc file is a published book.
BOOKS=()
for book in "$REPO_ROOT"/*.asciidoc; do
  BOOKS+=("$(basename "$book" .asciidoc)")
done

for book in "${BOOKS[@]}"; do
  render asciidoctor "$book.html" "$book.asciidoc"
done

for book in "${BOOKS[@]}"; do
  siblings=()
  for other in "${BOOKS[@]}"; do
    [[ "$other" == "$book" ]] || siblings+=(--sibling "$other.html")
  done
  python3 "$SCRIPT_DIR/DOCS_html_check.py" "${siblings[@]}" "$REPO_ROOT/docs/$book.html"
done
cp "$REPO_ROOT/docs/README.html" "$REPO_ROOT/docs/index.html"

for book in "${BOOKS[@]}"; do
  render asciidoctor-pdf "$book.pdf" "$book.asciidoc"
done
