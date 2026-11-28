"""The vendored Parity suite: lintian's test recipes under `tests/lintian-parity/` and their expected hints."""

from __future__ import annotations

import re
from collections import Counter
from dataclasses import dataclass
from pathlib import Path

from lintlib.deb822 import read_fields, read_text
from lintlib.paths import PARITY_SUITE

SOURCE_TREE_SKELETONS = frozenset(
    {"upload-native", "upload-non-native", "source-native", "source-non-native", "upload-builder-only"}
)
DEB_SKELETON = "deb"
CHANGES_SKELETON = "changes"
IMPORTABLE_SKELETONS = SOURCE_TREE_SKELETONS | {DEB_SKELETON, CHANGES_SKELETON}
# Skeletons whose build product is a `.changes`, which lintian lints as a Group.
GROUP_SKELETONS = frozenset({"upload-native", "upload-non-native", "upload-builder-only", CHANGES_SKELETON})

# `<package> (<processable type>): <tag> [<extra>]`, as in `eval/hints`.
HINT_LINE = re.compile(r"^\S+\s+\((?P<ptype>[^)]+)\):\s+(?P<tag>\S+)(?:\s+(?P<extra>.*))?$")
CROSS_COMPILERS = ("arm-linux-gnueabihf-gcc", "x86_64-linux-gnu-gcc")


@dataclass(frozen=True)
class Hint:
    recipe: str  # suite-relative recipe path
    ptype: str  # lintian's processable type: source, binary, udeb, changes, buildinfo
    tag: str
    extra: str  # the hint's context, without its `[path:line]` pointer


@dataclass
class Recipe:
    rel: str
    path: Path
    hints: list[Hint]

    @property
    def is_source_tree(self) -> bool:
        return (self.path / "debian").is_dir()

    @property
    def skeleton(self) -> str:
        return recipe_skeleton(self.path)

    @property
    def needs_cross_compiler(self) -> bool:
        makefile = self.path / "Makefile"
        if not makefile.is_file():
            return False
        text, _encoding = read_text(makefile)
        return any(
            line.strip().startswith("CC :=") and any(cc in line for cc in CROSS_COMPILERS) for line in text.splitlines()
        )


def strip_location_pointer(extra: str) -> str:
    before, sep, pointer = extra.rpartition(" [")
    if sep and pointer.endswith("]"):
        return before
    return extra


def parse_hint_line(line: str) -> tuple[str, str, str] | None:
    """(processable type, tag, extra) of one `eval/hints` line; None for blanks, comments and other lines."""
    line = line.strip()
    if not line or line.startswith("#"):
        return None
    match = HINT_LINE.match(line)
    if not match:
        return None
    extra = strip_location_pointer((match.group("extra") or "").strip())
    return match.group("ptype"), match.group("tag"), extra


def read_hints(recipe_dir: Path, rel: str) -> list[Hint]:
    hints_file = recipe_dir / "eval" / "hints"
    if not hints_file.is_file():
        return []
    text, _encoding = read_text(hints_file)
    return [Hint(rel, *parsed) for line in text.splitlines() if (parsed := parse_hint_line(line)) is not None]


def recipe_skeleton(recipe_dir: Path) -> str:
    """The lintian skeleton of a recipe: from a vendored recipe's ORIGIN, else from lintian's `fill-values`."""
    origin = recipe_dir / "ORIGIN"
    if origin.is_file():
        text, _encoding = read_text(origin)
        for line in text.splitlines():
            if line.startswith("Skeleton:"):
                return line.partition(":")[2].strip()
        return ""
    fill = recipe_dir / "build-spec/fill-values"
    if fill.is_file():
        return read_fields(fill).get("Skeleton", "")
    return ""


def recipe_dirs(suite: Path = PARITY_SUITE) -> list[Path]:
    """Every vendored recipe (a directory with an ORIGIN), in path order."""
    return sorted(origin.parent for origin in suite.glob("**/ORIGIN")) if suite.is_dir() else []


def load_recipes(suite: Path = PARITY_SUITE) -> list[Recipe]:
    recipes = []
    for recipe_dir in recipe_dirs(suite):
        rel = recipe_dir.relative_to(suite).as_posix()
        recipes.append(Recipe(rel, recipe_dir, read_hints(recipe_dir, rel)))
    return recipes


def recipe_path_order(rel: str) -> tuple[str, ...]:
    """Match Rust `Path` ordering, which compares components.

    A raw string sort puts `files/debug-packages` before `files/debug`
    because `-` sorts before `/`. `Path` compares `debug` with
    `debug-packages` as sibling names, so `debug` comes first.
    """
    return tuple(rel.split("/"))


def origin_commits(suite: Path = PARITY_SUITE) -> dict[str, int]:
    """Lintian commit named by each vendored recipe's ORIGIN, with recipe counts."""
    commits: Counter[str] = Counter()
    for recipe_dir in recipe_dirs(suite):
        first = (recipe_dir / "ORIGIN").read_text(encoding="utf-8", errors="replace").splitlines()[:1]
        match = re.search(r"\(([0-9a-f]{7,40})\)", first[0]) if first else None
        commits[match[1] if match else "unknown"] += 1
    return dict(commits)


def lintian_recipes_with_tag(lintian_dir: Path, tag: str) -> list[str]:
    """Recipes of a lintian source tree (`t/recipes/`) whose `eval/hints` name `tag`."""
    recipes = lintian_dir / "t/recipes"
    rels = []
    for hints in recipes.glob("**/eval/hints"):
        text = hints.read_text(encoding="utf-8", errors="replace")
        if any((parsed := parse_hint_line(line)) and parsed[1] == tag for line in text.splitlines()):
            rels.append(hints.parent.parent.relative_to(recipes).as_posix())
    return sorted(rels)
