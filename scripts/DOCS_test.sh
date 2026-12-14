#!/usr/bin/env bash
# Test all AsciiDoc files for rendering consistency
# Validates standalone and included rendering contexts
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
TEMP_DIR="${PROJECT_ROOT}/.test-docs-tmp"
source "${SCRIPT_DIR}/lib/container.sh"
mkdir -p "${TEMP_DIR}"
trap 'rm -rf "${TEMP_DIR}"' EXIT

if ! container_engine; then
  echo "ERROR: start a Docker or Podman engine on the host before running documentation checks." >&2
  exit 1
fi

DOCS_IMAGE="$(container_require_image asciidoctor)"
container_user_args

# Asciidoctor wrapper using container
asciidoctor() {
  container_host run --rm "${CONTAINER_USER_ARGS[@]}" \
    -v "${PROJECT_ROOT}:${PROJECT_ROOT}" \
    -w "${PROJECT_ROOT}" \
    --entrypoint asciidoctor "$DOCS_IMAGE" \
    --failure-level=WARN "$@"
}

echo "=== AsciiDoc Consistency Test ==="
echo "Project: ${PROJECT_ROOT}"
echo "Container engine: ${CONTAINER_ENGINE_SELECTED}"
echo

TOTAL=0
PASSED=0
FAILED=0
SKIPPED=0

# Find tracked and unignored .adoc and .asciidoc files. Ignored local review
# notes must not affect the publication build.
DOCS=()
while IFS= read -r -d '' rel_doc; do
  if [[ "$rel_doc" == *.adoc || "$rel_doc" == *.asciidoc ]]; then
    DOCS[${#DOCS[@]}]="${PROJECT_ROOT}/${rel_doc}"
  fi
done < <(git -C "${PROJECT_ROOT}" ls-files -z --cached --others --exclude-standard | sort -z)

echo "Found ${#DOCS[@]} AsciiDoc files"
echo

# Test each document standalone
for doc in "${DOCS[@]}"; do
  TOTAL=$((TOTAL + 1))
  rel_path="${doc#${PROJECT_ROOT}/}"
  
  # Try to render with minimal attributes
  # data-uri embeds images, safe mode allows includes
  if [[ "${rel_path}" != */* && "${rel_path}" == *.asciidoc ]]; then
    echo "[ SKIP ] ${rel_path} (validated as a book below)"
    SKIPPED=$((SKIPPED + 1))
    continue
  fi

  if asciidoctor \
    -a data-uri \
    -a allow-uri-read \
    -a env-github \
    -o "${TEMP_DIR}/test.html" \
    "${doc}" 2>"${TEMP_DIR}/errors.txt"; then
    
    # Check if output was created
    if [[ -f "${TEMP_DIR}/test.html" && -s "${TEMP_DIR}/test.html" ]]; then
      echo "[ PASS ] ${rel_path}"
      PASSED=$((PASSED + 1))
    else
      echo "[ FAIL ] ${rel_path} (empty output)"
      FAILED=$((FAILED + 1))
      cat "${TEMP_DIR}/errors.txt" 2>/dev/null || true
    fi
  else
    echo "[ FAIL ] ${rel_path} (asciidoctor error)"
    FAILED=$((FAILED + 1))
    cat "${TEMP_DIR}/errors.txt" 2>/dev/null || true
  fi
  
  rm -f "${TEMP_DIR}/test.html" "${TEMP_DIR}/errors.txt"
done

echo
echo "=== Block Caption Test ==="
for doc in "${DOCS[@]}"; do
  rel_path="${doc#${PROJECT_ROOT}/}"
  missing_captions=$(awk 'FNR == 1 { previous = "" } /^(image::|\[source|\[listing\])/ && previous !~ /^\./ { print FNR ": " $0 } { previous = $0 }' "${doc}")
  if [[ -n "${missing_captions}" ]]; then
    echo "[ FAIL ] ${rel_path} has uncaptained image/source/listing blocks"
    printf '%s\n' "${missing_captions}"
    FAILED=$((FAILED + 1))
  fi
done
if [[ "${FAILED}" -eq 0 ]]; then
  echo "[ PASS ] Every image, source block, and listing has a block caption"
fi

PLANTUML_FILES=()
while IFS= read -r source; do PLANTUML_FILES[${#PLANTUML_FILES[@]}]="$source"; done < <(find "${PROJECT_ROOT}" \( -name .git -o -name target -o -name .venv \) -prune -o -type f -name "*.plantuml" -print | sort)
echo
echo "=== PlantUML Shared Style Test ==="
PLANTUML_STYLE="${PROJECT_ROOT}/documentation/images/style-plantuml.puml"
if grep -Fqx 'footer ©2026 Sean Donnellan' "${PLANTUML_STYLE}"; then
  echo "[ PASS ] Shared PlantUML footer"
else
  echo "[ FAIL ] Shared PlantUML footer missing"
  FAILED=$((FAILED + 1))
fi
for source in "${PLANTUML_FILES[@]}"; do
  rel_path="${source#${PROJECT_ROOT}/}"
  if grep -Eq '^!include .*style-plantuml\.puml$' "${source}"; then
    echo "[ PASS ] ${rel_path}"
  else
    echo "[ FAIL ] ${rel_path} (missing shared style include)"
    FAILED=$((FAILED + 1))
  fi
done

echo
echo "=== Documentation Graph Test ==="
if /usr/bin/env python3 "${SCRIPT_DIR}/DOCS_graph_check.py" --check-generated; then
  echo "[ PASS ] Documentation graph is acyclic, complete and current"
else
  echo "[ FAIL ] Documentation graph check failed"
  FAILED=$((FAILED + 1))
fi

echo
echo "=== Summary ==="
echo "Total:   ${TOTAL}"
echo "Passed:  ${PASSED}"
echo "Failed:  ${FAILED}"
echo "Skipped: ${SKIPPED}"
echo

# Every repository-root .asciidoc file is a book; books link to each other,
# so render all of them before checking cross-book fragments.
echo "=== Testing Books ==="
BOOKS=()
for book in "${PROJECT_ROOT}"/*.asciidoc; do
  BOOKS+=("$(basename "${book}" .asciidoc)")
done

for book in "${BOOKS[@]}"; do
  if asciidoctor -a data-uri -a allow-uri-read --failure-level=WARN \
      -o "${TEMP_DIR}/${book}.html" "${PROJECT_ROOT}/${book}.asciidoc" 2>"${TEMP_DIR}/${book}-errors.txt" \
      && [[ -s "${TEMP_DIR}/${book}.html" ]]; then
    echo "[ PASS ] ${book} builds without warnings"
  else
    echo "[ FAIL ] ${book} failed to build"
    cat "${TEMP_DIR}/${book}-errors.txt" 2>/dev/null || true
    FAILED=$((FAILED + 1))
  fi
done

sibling_pattern=$(printf '%s\\.html|' "${BOOKS[@]}")
sibling_pattern="${sibling_pattern%|}"
for book in "${BOOKS[@]}"; do
  html="${TEMP_DIR}/${book}.html"
  [[ -s "${html}" ]] || continue
  siblings=()
  for other in "${BOOKS[@]}"; do
    [[ "${other}" == "${book}" ]] || siblings+=(--sibling "${other}.html")
  done
  if python3 "${SCRIPT_DIR}/DOCS_html_check.py" "${siblings[@]}" "${html}" >/dev/null; then
    echo "[ PASS ] ${book}: every fragment and cross-book link resolves; IDs are unique"
  else
    python3 "${SCRIPT_DIR}/DOCS_html_check.py" "${siblings[@]}" "${html}" || true
    FAILED=$((FAILED + 1))
  fi

  non_self_contained_urls=$(grep -Eo '(href|src)="[^"]*"' "${html}" | sed -E 's/^(href|src)="([^"]*)"$/\2/' | grep -Ev "^(#|data:|https?://|mailto:|tel:|(${sibling_pattern})(#.*)?$)" || true)
  image_count=$(grep -o '<img[[:space:]][^>]*>' "${html}" | wc -l)
  inline_image_count=$(grep -o '<img[[:space:]][^>]*src="data:image/[^\"]*"[^>]*>' "${html}" | wc -l)
  if [[ -n "${non_self_contained_urls}" || "${image_count}" -ne "${inline_image_count}" ]]; then
    echo "[ FAIL ] ${book}: relative links or non-embedded images"
    printf '%s\n' "${non_self_contained_urls}" | head -n 10
    FAILED=$((FAILED + 1))
  fi

  if ! grep -q '<meta name="robots" content="noindex, nofollow, noarchive">' "${html}"; then
    echo "[ FAIL ] ${book}: robots metadata missing"
    FAILED=$((FAILED + 1))
  fi
done

check_book() {
  local book="$1" message="$2"
  shift 2
  local pattern
  for pattern in "$@"; do
    if ! grep -q "${pattern}" "${TEMP_DIR}/${book}.html" 2>/dev/null; then
      echo "[ FAIL ] ${book}: ${message} (missing ${pattern})"
      FAILED=$((FAILED + 1))
      return
    fi
  done
  echo "[ PASS ] ${book}: ${message}"
}

check_book Architecture "ADR and REQ appendices keep their hierarchy" \
  '<h2 id="adr-index">' '<h2 id="req-index">' '<h4 id="nfr-005-run-history">'
check_book DeveloperGuide "API contract cross-reference resolves" 'href="#api-contract"' 'id="api-contract"'
check_book Reference "project license is embedded" \
  'Wainlux Pi Personal Non-Commercial and No-AI-Training License' 'id="project-license"'
check_book UserManual "laser safety is included" 'id="laser-safety"'
check_book README "laser safety and book index are present" 'id="laser-safety"' 'LLMs with Lasers'

if grep -Fqx 'User-agent: *' "${PROJECT_ROOT}/robots.txt" && grep -Fqx 'Disallow: /' "${PROJECT_ROOT}/robots.txt"; then
  echo "[ PASS ] robots.txt asks all crawlers to stay out"
else
  echo "[ FAIL ] robots.txt is missing or incomplete"
  FAILED=$((FAILED + 1))
fi

echo

if [[ $FAILED -gt 0 ]]; then
  echo "RESULT: FAILED (${FAILED} failures)"
  exit 1
else
  echo "RESULT: PASSED (all tests successful)"
  exit 0
fi
