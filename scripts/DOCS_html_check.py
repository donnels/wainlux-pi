#!/usr/bin/env python3
"""Check navigation and embedded assets in published single-page HTML."""

from __future__ import annotations

import argparse
from collections import Counter
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote


class HandbookParser(HTMLParser):
    def __init__(self, siblings: dict[str, set[str]] | None = None) -> None:
        super().__init__()
        self.ids: Counter[str] = Counter()
        self.fragments: set[str] = set()
        self.siblings = siblings or {}
        self.sibling_fragments: set[tuple[str, str]] = set()
        self.errors: list[str] = []

    def handle_starttag(
        self, tag: str, attrs: list[tuple[str, str | None]]
    ) -> None:
        attributes = dict(attrs)
        identifier = attributes.get("id")
        if identifier:
            self.ids[identifier] += 1
        for key in ("href", "src"):
            target = attributes.get(key)
            if target is None:
                continue
            page, _, fragment = target.partition("#")
            if target.startswith("#"):
                if target != "#":
                    self.fragments.add(unquote(target[1:]))
            elif tag == "a" and key == "href" and page in self.siblings:
                if fragment:
                    self.sibling_fragments.add((page, unquote(fragment)))
            elif not target.startswith(("data:", "https://", "http://", "mailto:", "tel:")):
                self.errors.append(f"Non-self-contained {tag} {key}: {target}")
        if tag == "img" and not (attributes.get("src") or "").startswith("data:image/"):
            self.errors.append("Image is not embedded as a data URI")

    def problems(self) -> list[str]:
        return (
            self.errors
            + [f"Missing fragment: #{name}" for name in sorted(self.fragments - self.ids.keys())]
            + [
                f"Missing fragment: {page}#{name}"
                for page, name in sorted(self.sibling_fragments)
                if name not in self.siblings[page]
            ]
            + [f"Duplicate ID: {name}" for name, count in sorted(self.ids.items()) if count > 1]
        )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("html", type=Path)
    parser.add_argument(
        "--sibling",
        action="append",
        default=[],
        metavar="PAGE",
        help="published page next to HTML that links may target; fragments are checked",
    )
    args = parser.parse_args()
    siblings = {}
    for page in args.sibling:
        sibling = HandbookParser()
        sibling.feed((args.html.parent / page).read_text(encoding="utf-8"))
        siblings[page] = set(sibling.ids)
    document = HandbookParser(siblings)
    document.feed(args.html.read_text(encoding="utf-8"))
    errors = document.problems()
    for error in errors:
        print(f"ERROR: {error}")
    if errors:
        return 1
    print(f"Rendered HTML: {len(document.fragments)} fragment targets resolve; assets self-contained")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
