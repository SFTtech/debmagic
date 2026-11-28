"""The generated Parity tests: which vendored recipe becomes which test, and `tests/lintian_parity.rs`.

There are four test kinds, one per way the harness (`tests/common/mod.rs`) lints a recipe. A
recipe is listed under a kind when its shape fits (`accepts`) and one of its expected hints
is compared by that kind for a catalogued Rule (`compares`). The Rust harness re-derives the
same lists (`common::catalogued_*_recipe_rels`) and a generated test asserts they agree, so
both sides must stay in step.
"""

from __future__ import annotations

import re
import subprocess
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

from lintlib.catalogue import RustRule
from lintlib.paths import PARITY_TESTS_RS
from lintlib.suite import DEB_SKELETON, GROUP_SKELETONS, Hint, Recipe, recipe_path_order

UPSTREAM_SIGNATURE_TAGS = frozenset(
    {
        "concatenated-upstream-signatures",
        "doubly-armored-upstream-signature",
        "explicitly-armored-upstream-signature",
        "orig-tarball-missing-upstream-signature",
        "spurious-fields-in-upstream-signature",
    }
)


def source_tree_hint_matches_filled_tree(recipe: Path, tag: str) -> bool:
    """See `source_tree_hint_matches_filled_tree` in `tests/common/mod.rs`."""
    if tag == "no-debian-changes":
        return False
    # `add-component-copyright` reads the orig tarball names of the `.dsc`; a
    # Source tree has none, so only the Source package can report it.
    if tag == "add-component-copyright":
        return False
    # `upstream-file-without-utf8-name` walks the Orig files, which a Source tree
    # does not have, and the files a `pre-orig` hook makes are not in the tree.
    if tag == "upstream-file-without-utf8-name":
        return False
    # The `upstream-signature` Tags read the signature files next to the `.dsc`;
    # a Source tree has none, so only the Source package can report them.
    if tag in UPSTREAM_SIGNATURE_TAGS:
        return False
    if tag not in {"package-uses-deprecated-debhelper-compat-version", "debhelper-base-compat-level-is-missing"}:
        return True
    return not (recipe.name == "debhelper-compat-missing" and recipe.parent.name == "debhelper")


def applies_to_source_tree(ptype: str, extra: str) -> bool:
    """A `source` hint that is not about the `.dsc` itself."""
    if ptype != "source":
        return False
    parts = extra.split()
    return not parts or not parts[0].endswith(".dsc")


def _source_tree_compares(hint: Hint, rule: RustRule, recipe: Recipe) -> bool:
    """Tags a Source-tree lint can show: Rules of the Source and Binary kinds (not Group artifacts)."""
    return (
        bool(rule.impls & {"source", "binary", "override"})
        and applies_to_source_tree(hint.ptype, hint.extra)
        and source_tree_hint_matches_filled_tree(recipe.path, hint.tag)
    )


def _binary_package_compares(hint: Hint, rule: RustRule, _recipe: Recipe) -> bool:
    """Binary-package Rules, and Group Rules that run on a lone `.deb` (`runs_without_dsc`)."""
    return ("binary" in rule.impls or rule.runs_without_dsc) and hint.ptype in {"binary", "udeb"}


def _source_package_compares(hint: Hint, rule: RustRule, _recipe: Recipe) -> bool:
    """Source Rules, and OverrideRules (the override pass runs on the Source package)."""
    return bool(rule.impls & {"source", "override"}) and hint.ptype == "source"


def _group_compares(hint: Hint, rule: RustRule, _recipe: Recipe) -> bool:
    """A hint a Group lint shows: per processable type, a Tag of the Rule kind that produces it.

    Changes and Buildinfo Rules produce `changes` and `buildinfo` hints; a Group Rule produces `source`
    hints (its Diagnostics attach to the Source package) or `binary`/`udeb` hints (it reports on
    an installable) or `changes` hints (it needs the `.dsc` to judge the `.changes`). See `applies_to_group` in
    `tests/common/mod.rs`.
    """
    impls = rule.impls
    return (
        (hint.ptype == "changes" and bool(impls & {"changes", "group"}))
        or (hint.ptype == "buildinfo" and "buildinfo" in impls)
        or (hint.ptype in ("source", "binary", "udeb") and "group" in impls)
    )


@dataclass(frozen=True)
class TestKind:
    name: str
    const: str  # the Rust slice listing the recipes
    test_fn: str  # the generated `#[test_case]` function
    helper: str  # the `common::` function it calls
    accepts: Callable[[Recipe], bool]
    compares: Callable[[Hint, RustRule, Recipe], bool]


# In the order they appear in the generated file.
TEST_KINDS: dict[str, TestKind] = {
    kind.name: kind
    for kind in (
        TestKind(
            "source_tree",
            "SOURCE_TREE_RECIPES",
            "lintian_parity_source_tree",
            "assert_source_tree_parity",
            accepts=lambda recipe: recipe.is_source_tree,
            compares=_source_tree_compares,
        ),
        TestKind(
            "binary_package",
            "BINARY_PACKAGE_RECIPES",
            "lintian_parity_binary_package",
            "assert_binary_package_parity",
            accepts=lambda recipe: (recipe.skeleton == DEB_SKELETON or recipe.is_source_tree)
            and not recipe.needs_cross_compiler,
            compares=_binary_package_compares,
        ),
        TestKind(
            "source_package",
            "SOURCE_PACKAGE_RECIPES",
            "lintian_parity_source_package",
            "assert_source_package_parity",
            accepts=lambda recipe: recipe.is_source_tree,
            compares=_source_package_compares,
        ),
        TestKind(
            "group",
            "GROUP_RECIPES",
            "lintian_parity_group",
            "assert_group_parity",
            accepts=lambda recipe: recipe.skeleton in GROUP_SKELETONS,
            compares=_group_compares,
        ),
    )
}


def compared_tags(kind: TestKind, recipe: Recipe, rules: dict[str, RustRule]) -> set[str]:
    """The catalogued Tags of `recipe`'s hints that a test of `kind` compares."""
    return {hint.tag for hint in recipe.hints if hint.tag in rules and kind.compares(hint, rules[hint.tag], recipe)}


def select_recipes(recipes: list[Recipe], rules: dict[str, RustRule]) -> dict[str, list[str]]:
    """Test kind -> the recipe rels it lists, in Rust `Path` order. `rules` is keyed by Tag."""
    selected: dict[str, list[str]] = {}
    for kind in TEST_KINDS.values():
        rels = [
            recipe.rel
            for recipe in recipes
            if kind.accepts(recipe)
            and any(hint.tag in rules and kind.compares(hint, rules[hint.tag], recipe) for hint in recipe.hints)
        ]
        selected[kind.name] = sorted(rels, key=recipe_path_order)
    return selected


# --- tests/lintian_parity.rs --------------------------------------------------------------------


def recipe_test_name(rel: str) -> str:
    # test_case turns every run of non-identifier characters into one `_`
    # (`foo++` -> `foo_`, `1.0` -> `1_0`); match it so the report finds results.
    return re.sub(r"[^0-9A-Za-z]+", "_", rel)


def _const_slice(name: str, recipes: list[str]) -> str:
    recipe_lits = ",\n".join(f'    "{rel}"' for rel in recipes)
    if recipes:
        recipe_lits += ","
    return f"const {name}: &[&str] = &[\n{recipe_lits}\n];"


def _listing_test(kind: TestKind) -> str:
    return f"""#[test]
fn listed_{kind.name}_recipes_match_vendored_catalogued() {{
    let listed: Vec<String> = {kind.const}.iter().map(|rel| (*rel).to_string()).collect();
    assert_eq!(common::catalogued_{kind.name}_recipe_rels(), listed);
}}"""


def _test_cases(kind: TestKind, recipes: list[str]) -> str:
    if not recipes:
        return ""
    cases = "\n".join(f'#[test_case("{rel}"; "{recipe_test_name(rel)}")]' for rel in recipes)
    return f"""
{cases}
fn {kind.test_fn}(recipe: &str) {{
    common::{kind.helper}(recipe);
}}
"""


def render(selected: dict[str, list[str]]) -> str:
    kinds = TEST_KINDS.values()
    consts = "\n\n".join(_const_slice(kind.const, selected[kind.name]) for kind in kinds)
    listing_tests = "\n\n".join(_listing_test(kind) for kind in kinds)
    cases = "".join(_test_cases(kind, selected[kind.name]) for kind in kinds)
    return f"""//! Generated by `scripts/import_lintian_parity.py`. Do not edit.
//!
//! Source-tree, Binary-package, Source-package, and Group Parity recipes whose
//! `eval/hints` mention a catalogued LN Tag.

mod common;

use test_case::test_case;

{consts}

{listing_tests}
{cases}
"""


def write(selected: dict[str, list[str]], path: Path = PARITY_TESTS_RS) -> Path:
    path.write_text(render(selected), encoding="utf-8")
    subprocess.run(["rustfmt", "--edition", "2024", str(path)], check=False)
    return path


TEST_CASE = re.compile(r'#\[test_case\("(?P<rel>[^"]+)";\s*"(?P<name>[^"]+)"\)\]')
TEST_FN = re.compile(r"fn\s+(?P<fn>\w+)\(")


def read_listed(path: Path = PARITY_TESTS_RS) -> dict[str, dict[str, str]]:
    """Test kind -> {recipe rel -> test case name}, as the generated file lists them now."""
    listed: dict[str, dict[str, str]] = {kind: {} for kind in TEST_KINDS}
    if not path.is_file():
        return listed
    kind_of_fn = {kind.test_fn: kind.name for kind in TEST_KINDS.values()}
    pending: list[tuple[str, str]] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        case = TEST_CASE.search(line)
        if case:
            pending.append((case["rel"], case["name"]))
            continue
        function = TEST_FN.search(line)
        if function:
            kind = kind_of_fn.get(function["fn"])
            if kind is not None:
                listed[kind].update(pending)
            pending = []
    return listed
