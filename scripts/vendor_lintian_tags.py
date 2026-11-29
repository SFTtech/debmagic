#!/usr/bin/env python3
"""Regenerate the lintian Tag catalogue under `packages/debmagic/src/lint/data/tags/`.

Reads `tags/**/*.tag` of a lintian source tree, the pinned one by default, and
writes three tables that back `lintian_tags.rs` and the override pass:

- `known-tags`: the Tag name of every tag file, prefixed with `<Check>/` when
  `Name-Spaced: yes` (lintian's `Lintian::Profile` known_tags_by_name).
- `renamed-tags`: `old => current` for every `Renamed-From` entry, sorted by old
  name (lintian's known_aliases). An old name that two Tags both claim is an
  error, since lintian would keep whichever file it loads first.
- `show-always`: the names of the Tags with `Show-Always: yes`, sorted
  (lintian's durable_tags_by_name; an override cannot suppress them).
- `check-kinds`: the processable kinds (`source`, `binary`, `udeb`, `changes`,
  `buildinfo`) the Check of each Tag runs on, read from the hook subs of its
  Check module as lintian's `Lintian::Check::run` dispatches them. Sorted by Tag.

Each table header records the lintian version. The default version is the one
in `packages/debmagic/tests/lintian-parity/PIN`, and the default source tree is
the clone that `scripts/lintian_tag.py` caches for that version, under
`$XDG_CACHE_HOME/debmagic/lintian/<version>` (or `~/.cache/...`).

Usage:
    python3 scripts/vendor_lintian_tags.py
    python3 scripts/vendor_lintian_tags.py --version 2.144.0 \
        --source /path/to/lintian --out-dir /path/to/output
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

from lintlib import lintian
from lintlib.lintian import LintianTag
from lintlib.paths import LINT_DATA

DEFAULT_OUT_DIR = LINT_DATA / "tags"

KNOWN_FILE = "known-tags"
RENAMED_FILE = "renamed-tags"
SHOW_ALWAYS_FILE = "show-always"
KINDS_FILE = "check-kinds"


def pinned_version() -> str:
    version = lintian.read_pin().version
    if version == "unknown":
        raise SystemExit("no `lintian <version>` line in the PIN file")
    return version


def check_kinds(source: Path, tags: list[LintianTag]) -> dict[str, list[str]]:
    """The processable kinds of each Tag's Check, by lintian Tag name.

    A Tag whose Check has no module has no kinds and is left out: lintian's own
    `unused-override` and `mismatched-override`, issued by `Lintian::Group` rather than a Check.
    The pinned catalogue has a module for every other Tag, which a test checks.
    """
    modules: dict[str, dict[str, set[str]]] = {}
    kinds: dict[str, list[str]] = {}
    for tag in tags:
        if not tag.check or tag.check == "lintian":
            continue
        if tag.check not in modules:
            module = lintian.check_module(source, tag.check)
            subs: set[str] = set()
            if module is not None:
                text = module.read_text(encoding="utf-8", errors="replace")
                subs = lintian.hook_subs(text, lintian.check_package(tag.check))
            modules[tag.check] = {"subs": subs}
        found = lintian.processable_kinds(modules[tag.check]["subs"])
        if found:
            kinds[tag.lintian_name] = found
    return kinds


def compute_tables(source: Path) -> dict[str, object]:
    """The tables as Python data, before formatting."""
    tags: list[LintianTag] = lintian.load_tag_files(source)
    known = {tag.lintian_name for tag in tags}

    renamed: dict[str, str] = {}
    for tag in tags:
        for old in tag.renamed_from:
            if renamed.get(old, tag.lintian_name) != tag.lintian_name:
                raise SystemExit(f"{old} is renamed from two Tags: {renamed[old]} and {tag.lintian_name}")
            renamed[old] = tag.lintian_name

    durable = {tag.lintian_name for tag in tags if tag.show_always}
    return {
        KNOWN_FILE: known,
        RENAMED_FILE: renamed,
        SHOW_ALWAYS_FILE: durable,
        KINDS_FILE: check_kinds(source, tags),
    }


def render(name: str, tables: dict, version: str) -> str:
    """The text of one table, header included."""
    if name == KNOWN_FILE:
        header = [
            f"# Every Tag name lintian {version} knows: the `Tag` field of each",
            "# tags/**/*.tag, prefixed with `<Check>/` when `Name-Spaced: yes`.",
            f"# Generated from the lintian {version} source; sorted.",
        ]
        body = sorted(tables[name])
    elif name == RENAMED_FILE:
        header = [
            f"# Old Tag names lintian {version} still accepts: each `Renamed-From` entry of",
            "# tags/**/*.tag, as `old-name => current-name`.",
            f"# Generated from the lintian {version} source; sorted by old name.",
        ]
        body = [f"{old} => {current}" for old, current in sorted(tables[name].items())]
    elif name == KINDS_FILE:
        header = [
            f"# The processable kinds lintian {version} runs each Tag's Check on: `<tag> <kind>...`,",
            "# from the hook subs of the Check module (lintian's Lintian::Check::run dispatch).",
            "# Tags with no Check of their own (lintian's unused-override) are absent. Sorted by Tag.",
        ]
        body = [f"{tag} {' '.join(kinds)}" for tag, kinds in sorted(tables[name].items())]
    else:
        header = [
            f"# Tags that lintian {version} declares `Show-Always: yes` (`Tag:` of tags/**/*.tag).",
            "# An override cannot suppress them (Lintian::Profile durable_tags_by_name), so",
            "# the override pass ignores their overrides. Sorted.",
        ]
        body = sorted(tables[name])
    return "\n".join(header + ([""] if name != SHOW_ALWAYS_FILE else []) + body) + "\n"


def write_tables(source: Path, out_dir: Path, version: str) -> list[Path]:
    tables = compute_tables(source)
    out_dir.mkdir(parents=True, exist_ok=True)
    written = []
    for name in (KNOWN_FILE, RENAMED_FILE, SHOW_ALWAYS_FILE, KINDS_FILE):
        path = out_dir / name
        path.write_text(render(name, tables, version), encoding="utf-8")
        written.append(path)
    return written


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n")[0])
    parser.add_argument(
        "--version",
        help=f"lintian version recorded in the headers (default: the PIN file, {pinned_version()})",
    )
    parser.add_argument(
        "--source",
        type=Path,
        help="lintian source tree with tags/ (default: the cached clone of the version)",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=DEFAULT_OUT_DIR,
        help=f"output directory (default: {DEFAULT_OUT_DIR})",
    )
    args = parser.parse_args(argv)

    version = args.version or pinned_version()
    source = args.source or lintian.cache_dir(version)
    if not (source / "tags").is_dir():
        raise SystemExit(f"no tags/ directory in {source}; clone lintian {version} there first")
    for path in write_tables(source, args.out_dir, version):
        print(path)
    print(f"lintian {version} from {source}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
