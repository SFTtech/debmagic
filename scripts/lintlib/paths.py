"""Where things live in the repository. Every path is absolute, so no script depends on the cwd."""

from __future__ import annotations

from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

LINT_SRC = ROOT / "packages/debmagic/src/lint"
COMMON_SRC = ROOT / "packages/debmagic-common/src"
LINT_DATA = LINT_SRC / "data"
REGISTRY = LINT_SRC / "registry.rs"
LN_RULES = LINT_SRC / "rules/lintian"
LN_RULES_MOD = LN_RULES / "mod.rs"
DM_RULES = LINT_SRC / "rules/native"

PARITY_SUITE = ROOT / "packages/debmagic/tests/lintian-parity"
PIN_FILE = PARITY_SUITE / "PIN"
PARITY_TESTS_RS = ROOT / "packages/debmagic/tests/lintian_parity.rs"

API_MAP = ROOT / "docs/develop/lintian-api-map.md"


def repo_relative(path: Path) -> str:
    """`path` relative to the repository root, with `/` separators."""
    return path.relative_to(ROOT).as_posix()
