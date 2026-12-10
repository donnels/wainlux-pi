#!/usr/bin/env python3
"""Analyze the repository documentation graph and generate a PlantUML view."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from collections import Counter, defaultdict
from pathlib import Path
from typing import Iterable


ROOT = Path(__file__).resolve().parents[1]
DOC_SUFFIXES = {".adoc", ".asciidoc"}
SOURCE_SUFFIXES = DOC_SUFFIXES | {".plantuml", ".puml", ".edn"}
ASSET_SUFFIXES = {".png", ".svg", ".jpg", ".jpeg", ".webp"}
IGNORED_DIRS = {".git", ".venv", "backup", "history", "docs", "target"}
# Every repository-root .asciidoc file is a published book.
ENTRYPOINTS = sorted(path.name for path in ROOT.glob("*.asciidoc"))

PATTERNS = {
    "include": re.compile(r"(?<![!])include::([^\[]+)\["),
    "image": re.compile(r"(?m)^\s*image::?([^\[]+)\["),
    "xref": re.compile(r"xref:([^\[]+)\["),
    "link": re.compile(r"(?<!\w)link:([^\[]+)\["),
    "markdown": re.compile(r"\[[^\]]*\]\(([^)]+)\)"),
    "plantuml_include": re.compile(r"^\s*!include(?:\s+)([^\s]+)", re.MULTILINE),
}
ANCHOR_PATTERN = re.compile(r"(?m)^\[\[([^\]]+)\]\]")


def relative(path: Path) -> str:
    return path.resolve().relative_to(ROOT).as_posix()


def discover() -> list[Path]:
    result = subprocess.run(
        [
            "git",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        cwd=ROOT,
        check=True,
        capture_output=True,
    )
    discovered = []
    for raw in result.stdout.split(b"\0"):
        if not raw:
            continue
        path = (ROOT / raw.decode("utf-8")).resolve()
        if not path.is_file() or any(part in IGNORED_DIRS for part in path.parts):
            continue
        if path.suffix.lower() in SOURCE_SUFFIXES or (
            path.suffix.lower() in ASSET_SUFFIXES
            and "documentation" in path.parts
            and "images" in path.parts
        ):
            discovered.append(path)
    return sorted(discovered)


def strip_target(raw: str) -> str:
    return raw.strip().strip("<>").split("#", 1)[0].split("?", 1)[0]


def resolve_target(source: Path, raw: str, image: bool = False) -> Path | None:
    value = strip_target(raw)
    if not value or value.startswith(("http://", "https://", "mailto:", "tel:", "data:")):
        return None
    if "{" in value or "}" in value or value.startswith("<"):
        return None
    candidate = Path(value)
    if candidate.is_absolute():
        return candidate.resolve()

    candidates = [source.parent / candidate]
    if image:
        candidates.extend(
            [
                source.parent / "images" / candidate,
                ROOT / "documentation" / "images" / candidate,
                ROOT / candidate,
            ]
        )
    else:
        candidates.append(ROOT / candidate)
    existing = [item.resolve() for item in candidates if item.exists()]
    if not existing and candidate.name:
        matches = list(ROOT.rglob(candidate.name))
        if len(matches) == 1:
            existing = [matches[0].resolve()]
    return existing[0] if existing else (source.parent / candidate).resolve()


def mask_verbatim_blocks(text: str) -> str:
    lines = text.splitlines(keepends=True)
    masked: list[str] = []
    pending = False
    in_block = False
    for line in lines:
        if not in_block and re.match(r"^\[(source|listing)(,|\])", line):
            pending = True
            masked.append(line)
        elif in_block and line.rstrip("\n") == "----":
            in_block = False
            pending = False
            masked.append("\n" if line.endswith("\n") else "")
        elif pending and line.rstrip("\n") == "----":
            in_block = True
            masked.append("\n" if line.endswith("\n") else "")
        elif in_block:
            masked.append("\n" if line.endswith("\n") else "")
        else:
            masked.append(line)
    return "".join(masked)


def conditional_lines(text: str) -> dict[int, tuple[str, ...]]:
    result: dict[int, tuple[str, ...]] = {}
    stack: list[str] = []
    for line_number, line in enumerate(text.splitlines(), start=1):
        condition = re.match(r"^\s*(ifdef|ifndef)::([^[]+)\[\]\s*$", line)
        if condition:
            stack.append(f"{condition.group(1)}:{condition.group(2)}")
        if re.match(r"^\s*endif::[^[]+\[\]\s*$", line) and stack:
            stack.pop()
        result[line_number] = tuple(stack)
    return result


def collect_edges(
    paths: Iterable[Path],
) -> tuple[list[dict], dict[str, set[str]], list[dict], set[str]]:
    nodes = {relative(path): path for path in paths}
    edges: list[dict] = []
    anchors: dict[str, set[str]] = defaultdict(set)
    missing = []

    for source in paths:
        if source.suffix.lower() not in SOURCE_SUFFIXES:
            continue
        text = mask_verbatim_blocks(source.read_text(encoding="utf-8"))
        conditions = conditional_lines(text)
        source_id = relative(source)
        for anchor in ANCHOR_PATTERN.findall(text):
            anchors[anchor].add(source_id)

        for kind, pattern in PATTERNS.items():
            if kind == "plantuml_include" and source.suffix.lower() not in {".plantuml", ".puml"}:
                continue
            if kind != "plantuml_include" and source.suffix.lower() not in DOC_SUFFIXES:
                continue
            for match in pattern.finditer(text):
                raw = match.group(1).strip()
                edge_kind = "include" if kind in {"include", "plantuml_include"} else kind
                target_path = resolve_target(source, raw, image=edge_kind == "image")
                if target_path is None:
                    continue
                target_id = str(target_path.relative_to(ROOT).as_posix()) if target_path.is_relative_to(ROOT) else str(target_path)
                line = text.count("\n", 0, match.start()) + 1
                if not target_path.exists():
                    missing.append(
                        {
                            "source": source_id,
                            "line": line,
                            "kind": edge_kind,
                            "target": target_id,
                            "raw": raw,
                        }
                    )
                    continue
                nodes[target_id] = target_path
                edge = {
                    "source": source_id,
                    "target": target_id,
                    "kind": edge_kind,
                    "line": line,
                    "conditions": conditions.get(line, ()),
                }
                if edge_kind == "include":
                    attributes = text[match.end() : text.find("]", match.end())]
                    if re.search(r"\btags?=", attributes):
                        edge["tagged"] = True
                edges.append(edge)

    for source in paths:
        if source.suffix.lower() not in {".plantuml", ".puml", ".edn"}:
            continue
        for suffix in (".svg", ".png"):
            generated = source.with_suffix(suffix)
            if generated.resolve() in nodes.values():
                edges.append(
                    {
                        "source": relative(source),
                        "target": relative(generated),
                        "kind": "generated",
                        "line": None,
                    }
                )
    for svg in (path for path in paths if path.suffix.lower() == ".svg"):
        paired = svg.with_suffix(".png")
        if paired.resolve() in nodes.values():
            edges.append(
                {
                    "source": relative(svg),
                    "target": relative(paired),
                    "kind": "asset_pair",
                    "line": None,
                }
            )
    return edges, anchors, missing, set(nodes)


def dependency_level(node: str) -> int | None:
    if "/REQ/" in f"/{node}" or "/ADR/" in f"/{node}":
        return 0
    if node.endswith((".plantuml", ".puml", ".edn")) or any(
        marker in node
        for marker in (
            "documentation-map.adoc",
            "spare-enterprise-context.adoc",
            "documentation/images/",
        )
    ):
        return 1
    if any(
        marker in node
        for marker in (
            "software-design.adoc",
            "api.adoc",
            "openapi.yaml",
            "docker/",
            "pi-health/README.adoc",
        )
    ):
        return 2
    return None


def cycles(nodes: set[str], adjacency: dict[str, set[str]]) -> list[list[str]]:
    found: list[list[str]] = []
    state: dict[str, int] = {}
    stack: list[str] = []
    stack_index: dict[str, int] = {}

    def visit(node: str) -> None:
        state[node] = 1
        stack_index[node] = len(stack)
        stack.append(node)
        for target in adjacency.get(node, set()):
            if target not in nodes:
                continue
            if state.get(target, 0) == 0:
                visit(target)
            elif state.get(target) == 1:
                found.append(stack[stack_index[target] :] + [target])
        stack.pop()
        stack_index.pop(node, None)
        state[node] = 2

    for node in sorted(nodes):
        if state.get(node, 0) == 0:
            visit(node)
    return found


def sanitize_id(node: str) -> str:
    safe = re.sub(r"[^A-Za-z0-9_]", "_", node)
    digest = hashlib.sha1(node.encode("utf-8")).hexdigest()[:12]
    return f"n_{digest}_{safe[:28]}"


def write_plantuml(path: Path, report: dict) -> None:
    nodes = report["nodes"]
    duplicates = {item["target"] for item in report["duplicates"]}
    disconnected = set(report["disconnected"])
    lines = [
        "@startuml",
        "!include style-plantuml.puml",
        "title Documentation dependency graph",
        "left to right direction",
        "skinparam componentStyle rectangle",
        "skinparam ArrowColor<<doc_include>> #1565c0",
        "skinparam ArrowColor<<image_ref>> #2e7d32",
        "skinparam ArrowColor<<generated_pair>> #757575",
        "skinparam ArrowColor<<xref>> #6a1b9a",
        "skinparam ArrowColor<<link>> #ef6c00",
        "skinparam ArrowColor<<markdown_link>> #00838f",
        "",
    ]
    tree: dict = {"files": [], "dirs": {}}
    for node in nodes:
        parts = Path(node).parts
        branch = tree
        for directory in parts[:-1]:
            branch = branch["dirs"].setdefault(
                directory, {"files": [], "dirs": {}}
            )
        branch["files"].append(node)

    def write_tree(branch: dict, indent: int = 0) -> None:
        padding = "  " * indent
        for node in sorted(branch["files"]):
            node_id = sanitize_id(node)
            suffix = Path(node).suffix.lower()
            style = "#dfe7ef"
            if node in disconnected:
                style = "#ffb3b3"
            elif node in duplicates:
                style = "#ffd79a"
            stereotype = "document" if suffix in DOC_SUFFIXES else "source"
            label = Path(node).name.replace('"', "'")
            lines.append(
                f'{padding}rectangle "{label}" as {node_id} '
                f"<<{stereotype}>> {style}"
            )
        for directory, child in sorted(branch["dirs"].items()):
            lines.append(f'{padding}package "{directory}" {{')
            write_tree(child, indent + 1)
            lines.append(f"{padding}}}")

    if len(tree["dirs"]) > 1 or tree["files"]:
        lines.append('package "repository" {')
        write_tree(tree, 1)
        lines.append("}")
    else:
        write_tree(tree)

    edge_styles = {
        "include": ("-->", "doc_include", "include"),
        "image": ("..>", "image_ref", "image-ref"),
        "generated": ("..>", "generated_pair", "generated"),
        "asset_pair": ("..>", "generated_pair", "asset-pair"),
        "xref": ("-->", "xref", "xref"),
        "link": ("-->", "link", "link"),
        "markdown": ("-->", "markdown_link", "markdown-link"),
    }
    shown = Counter()
    for edge in sorted(report["edges"], key=lambda item: (item["source"], item["target"], item["kind"])):
        pair = (edge["source"], edge["target"], edge["kind"])
        if shown[pair]:
            continue
        shown[pair] += 1
        arrow, stereotype, label = edge_styles[edge["kind"]]
        lines.append(
            f'  {sanitize_id(edge["source"])} {arrow} '
            f'{sanitize_id(edge["target"])} <<{stereotype}>> : {label}'
        )

    lines.extend(
        [
            "",
            "legend bottom",
            "  red = disconnected from entrypoint",
            "  orange = referenced by multiple files",
            "  blue = include, green = image, grey = generated pair",
            "  purple = xref, orange = link, cyan = Markdown link",
            "end legend",
            "@enduml",
            "",
        ]
    )
    path.write_text("\n".join(lines), encoding="utf-8")


def visit_include_paths(
    adjacency: dict[str, set[tuple[str, bool]]],
    found: dict[str, set[tuple[tuple[str, ...], bool]]],
    node: str,
    path: tuple[str, ...],
    conditional: bool = False,
) -> None:
    found[node].add((path, conditional))
    for target, edge_conditional in adjacency.get(node, set()):
        if target not in path:
            visit_include_paths(
                adjacency, found, target, path + (target,), conditional or edge_conditional
            )


def analyze() -> dict:
    paths = discover()
    nodes = {relative(path) for path in paths}
    edges, anchors, missing, nodes = collect_edges(paths)

    include_adjacency: dict[str, set[tuple[str, bool]]] = defaultdict(set)
    undirected: dict[str, set[str]] = defaultdict(set)
    inbound: dict[str, set[tuple[str, str]]] = defaultdict(set)
    duplicates_by_source: dict[tuple[str, str, str], list[int | None]] = defaultdict(list)
    for edge in edges:
        undirected[edge["source"]].add(edge["target"])
        undirected[edge["target"]].add(edge["source"])
        if edge["kind"] not in {"generated", "asset_pair"}:
            inbound[edge["target"]].add((edge["source"], edge["kind"]))
        # Tagged includes are excerpts: they do not pull in the whole target.
        if edge["kind"] in {"include"} and not edge.get("tagged"):
            include_adjacency[edge["source"]].add(
                (edge["target"], bool(edge.get("conditions")))
            )
        duplicates_by_source[(edge["source"], edge["target"], edge["kind"])].append(edge["line"])

    include_cycles = cycles(
        nodes,
        {
            source: {target for target, _ in targets}
            for source, targets in include_adjacency.items()
        },
    )

    reached = set()
    queue = [entry for entry in ENTRYPOINTS if entry in nodes]
    while queue:
        node = queue.pop()
        if node in reached:
            continue
        reached.add(node)
        queue.extend(undirected.get(node, set()) - reached)

    duplicate_in_source = [
        {"source": source, "target": target, "kind": kind, "lines": lines}
        for (source, target, kind), lines in duplicates_by_source.items()
        if len(lines) > 1
    ]
    duplicate_targets = [
        {
            "target": target,
            "references": [
                {"source": source, "kind": kind}
                for source, kind in sorted(references, key=lambda item: (item[0], item[1]))
            ],
        }
        for target, references in inbound.items()
        if len({source for source, _ in references}) > 1
    ]
    duplicate_anchors = [
        {"anchor": anchor, "files": sorted(files)}
        for anchor, files in anchors.items()
        if len(files) > 1
    ]

    reverse_level = []
    reference_adjacency: dict[str, set[str]] = defaultdict(set)
    for edge in edges:
        if edge["kind"] in {"include", "generated", "asset_pair"}:
            continue
        if (edge["source"].endswith("README.adoc") or edge["source"] in ENTRYPOINTS) and not edge["source"].endswith(
            "pi-health/README.adoc"
        ):
            continue
        source_level = dependency_level(edge["source"])
        target_level = dependency_level(edge["target"])
        if source_level is not None and target_level is not None:
            if source_level < target_level:
                reverse_level.append(
                    {
                        **edge,
                        "source_level": source_level,
                        "target_level": target_level,
                    }
                )
            elif source_level >= target_level:
                reference_adjacency[edge["source"]].add(edge["target"])

    # Shared includes may appear in several books, so repetition is checked per book.
    multiple_include_paths = []
    conditional_include_reuse = []
    for entrypoint in ENTRYPOINTS:
        if entrypoint not in nodes:
            continue
        include_paths: dict[str, set[tuple[tuple[str, ...], bool]]] = defaultdict(set)

        visit_include_paths(include_adjacency, include_paths, entrypoint, (entrypoint,))
        for target, paths in include_paths.items():
            if len({path for path, _ in paths}) <= 1:
                continue
            if all(not conditional for _, conditional in paths):
                multiple_include_paths.append(
                    {"target": target, "paths": [list(path) for path, _ in sorted(paths)]}
                )
            elif not any(item["target"] == target for item in conditional_include_reuse):
                conditional_include_reuse.append(
                    {
                        "target": target,
                        "paths": [
                            {"path": list(path), "conditional": conditional}
                            for path, conditional in sorted(paths)
                        ],
                    }
                )
    normative_cycles = cycles(nodes, reference_adjacency)

    duplicates = sorted(
        duplicate_in_source + duplicate_targets,
        key=lambda item: (item.get("target", ""), item.get("source", "")),
    )
    disconnected = sorted(nodes - reached)

    return {
        "entrypoints": ENTRYPOINTS,
        "node_count": len(nodes),
        "edge_count": len(edges),
        "nodes": sorted(nodes),
        "edges": edges,
        "missing_targets": sorted(missing, key=lambda item: (item["source"], item["line"])),
        "include_cycles": include_cycles,
        "normative_reference_cycles": normative_cycles,
        "multiple_include_paths": sorted(multiple_include_paths, key=lambda item: item["target"]),
        "conditional_include_reuse": sorted(
            conditional_include_reuse, key=lambda item: item["target"]
        ),
        "duplicate_references": sorted(duplicate_in_source, key=lambda item: (item["source"], item["target"])),
        "duplicate_targets": sorted(duplicate_targets, key=lambda item: item["target"]),
        "duplicate_anchors": duplicate_anchors,
        "duplicates": duplicates,
        "reverse_level_references": sorted(
            reverse_level, key=lambda item: (item["source"], item["target"])
        ),
        "disconnected": disconnected,
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--write-graph", action="store_true", help="write JSON and PlantUML graph artifacts")
    parser.add_argument(
        "--check-generated",
        action="store_true",
        help="fail when committed JSON/PlantUML graph artifacts are stale",
    )
    parser.add_argument("--strict-warnings", action="store_true", help="fail on duplicate/orphan/layer warnings")
    args = parser.parse_args()

    report = analyze()
    if args.write_graph:
        report_path = ROOT / "documentation" / "doc-graph.json"
        diagram_path = ROOT / "documentation" / "images" / "doc-structure.plantuml"
        report_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        write_plantuml(diagram_path, report)
    stale_generated = False
    if args.check_generated:
        report_path = ROOT / "documentation" / "doc-graph.json"
        diagram_path = ROOT / "documentation" / "images" / "doc-structure.plantuml"
        expected_json = json.dumps(report, indent=2, sort_keys=True) + "\n"
        with tempfile.TemporaryDirectory() as temp_dir:
            expected_diagram = Path(temp_dir) / "doc-structure.plantuml"
            write_plantuml(expected_diagram, report)
            if (
                not report_path.exists()
                or report_path.read_text(encoding="utf-8") != expected_json
                or not diagram_path.exists()
                or diagram_path.read_text(encoding="utf-8")
                != expected_diagram.read_text(encoding="utf-8")
            ):
                stale_generated = True
                print(
                    "ERROR generated documentation graph artifacts are stale; "
                    "run ./scripts/DOCS_graph_check.py --write-graph",
                    file=sys.stderr,
                )

    print(
        f"Documentation graph: {report['node_count']} nodes, {report['edge_count']} edges, "
        f"{len(report['disconnected'])} disconnected"
    )
    errors = (
        len(report["missing_targets"])
        + len(report["include_cycles"])
        + len(report["normative_reference_cycles"])
        + len(report["multiple_include_paths"])
        + len(report["duplicate_anchors"])
    )
    warnings = (
        len(report["duplicate_references"])
        + len(report["duplicate_targets"])
        + len(report["reverse_level_references"])
        + len(report["disconnected"])
        + len(report["multiple_include_paths"])
        + len(report["conditional_include_reuse"])
    )
    for missing in report["missing_targets"][:20]:
        print(f"ERROR {missing['source']}:{missing['line']} missing {missing['kind']} target {missing['target']}", file=sys.stderr)
    for cycle in report["include_cycles"]:
        print(f"ERROR include cycle: {' -> '.join(cycle)}", file=sys.stderr)
    for cycle in report["normative_reference_cycles"]:
        print(f"ERROR normative reference cycle: {' -> '.join(cycle)}", file=sys.stderr)
    for repeated in report["multiple_include_paths"]:
        print(
            f"ERROR repeated include target {repeated['target']}: "
            f"{len(repeated['paths'])} paths",
            file=sys.stderr,
        )
    for duplicate in report["duplicate_anchors"]:
        print(f"ERROR duplicate anchor {duplicate['anchor']}: {', '.join(duplicate['files'])}", file=sys.stderr)
    print(f"Graph warnings: {warnings}")

    if args.write_graph:
        print("Wrote documentation/doc-graph.json and documentation/images/doc-structure.plantuml")
    if errors or stale_generated or (args.strict_warnings and warnings):
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
