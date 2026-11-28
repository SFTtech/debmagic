"""Everything deterministic about one lintian Tag, for porting it to an LN Rule.

One command instead of exploring the lintian source and the Parity suite by hand:

- the `.tag` file and what follows from it (default Selection, Diagnostic constructor);
- catalogue state: the LN Code if catalogued, else the next free Code and the file to create;
- the Check module (whole when short, otherwise the sub index and every emission site);
- the lintian API the Check uses, mapped to debmagic (`docs/develop/lintian-api-map.md`);
- the `data/` tables it loads and whether they are vendored;
- vendored recipes whose `eval/hints` name the Tag, with their hint lines, and the Subjects
  (Rule traits) those imply; recipes lintian has that are not vendored;
- the other Tags of the same Check and their state;
- the exact native and Parity test commands.

The lintian source is the pinned version (`tests/lintian-parity/PIN`), cloned once into
`~/.cache/debmagic/lintian/<version>` (or `--lintian-src`, or `$DEBMAGIC_LINTIAN_SRC`).

    just lintian-tag statically-linked-binary
    just lintian-tag statically-linked-binary --full     # whole Check module
    just lintian-tag statically-linked-binary --run      # also run the Tag's Parity cases
"""

from __future__ import annotations

import argparse
import difflib
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

from lintlib import catalogue, lintian, parity_tests, suite
from lintlib.catalogue import OVERRIDE_PASS_TAGS, RustRule, rule_file_stem, rule_struct_name
from lintlib.lintian import LintianTag
from lintlib.paths import API_MAP, LINT_DATA, LN_RULES, PARITY_SUITE, ROOT, repo_relative
from lintlib.suite import Recipe

SHORT_CHECK_LINES = 250
EMISSION_CONTEXT = 30

SUBJECTS = {
    "source": "SourceRule (Source tree + Source package), or GroupRule if the Check emits it via $self->group",
    "binary": "BinaryPackageRule",
    "udeb": "BinaryPackageRule (udeb)",
    "changes": "ChangesRule (the Group's .changes; just new-rule --kind changes)",
    "buildinfo": "BuildinfoRule (the Group's .buildinfo; just new-rule --kind buildinfo)",
    "override": "OverrideRule (the override pass; just new-rule --kind override)",
}


# --- lintian side -------------------------------------------------------------------------------


def strip_perl(text: str) -> list[str]:
    """The module without its license header and trailing POD/editor settings."""
    lines = text.splitlines()
    start = next((i for i, line in enumerate(lines) if line.startswith("package ")), 0)
    end = next((i for i, line in enumerate(lines) if line.strip() == "1;" and i > start), len(lines))
    return lines[start : end + 1]


def emission_windows(lines: list[str], tag: str) -> list[tuple[int, int]]:
    """Line ranges around every quoted mention of `tag`, overlapping ones merged."""
    hits = [i for i, line in enumerate(lines) if re.search(rf"['\"]{re.escape(tag)}['\"]", line)]
    windows: list[tuple[int, int]] = []
    for hit in hits:
        start, end = max(0, hit - EMISSION_CONTEXT), min(len(lines), hit + 6)
        if windows and start <= windows[-1][1]:
            windows[-1] = (windows[-1][0], end)
        else:
            windows.append((start, end))
    return windows


def api_rows(check_text: str) -> list[tuple[str, str, str]]:
    """Rows of the API map whose lintian name the Check uses."""
    rows: list[tuple[str, str, str]] = []
    if not API_MAP.is_file():
        return rows
    for line in API_MAP.read_text(encoding="utf-8").splitlines():
        cells = [cell.strip() for cell in re.split(r"(?<!\\)\|", line.strip())[1:-1]]
        if len(cells) != 3 or cells[0] in {"lintian", "---"}:
            continue
        token = re.search(r"`([^`]+)`", cells[0])
        if token is None:
            continue
        name = token[1]
        if name.startswith("sub "):
            pattern = rf"^sub {re.escape(name[4:])}\b"
        elif "->" in name:
            pattern = re.escape(name.split("->", 1)[1] if name.startswith("$") else name) + r"\b"
            pattern = rf"->{pattern}" if name.startswith("$item") or name.startswith("fields") else pattern
        else:
            pattern = rf"\b{re.escape(name)}\b"
        if re.search(pattern, check_text, re.MULTILINE):
            rows.append((name, cells[1].replace("\\|", "|"), cells[2]))
    return rows


def data_usage(check_text: str) -> tuple[list[str], list[str]]:
    """The `data/` files the Check loads by name, and the other `data->` accessors it calls."""
    loads = sorted(set(re.findall(r"data->load\(\s*'([^']+)'", check_text)))
    accessors = sorted(set(re.findall(r"data->(\w+)", check_text)) - {"load", "value", "all_entries", "recognizes"})
    return loads, accessors


# --- debmagic side ------------------------------------------------------------------------------


def check_siblings(tag: LintianTag, tags: dict[str, LintianTag], rules: list[RustRule]) -> list[RustRule]:
    """The catalogued Rules of the other Tags of the same Check."""
    by_tag = {rule.tag: rule for rule in rules}
    return [by_tag[t.tag] for t in tags.values() if t.check == tag.check and t.tag in by_tag]


def module_dir(check: str, siblings: list[RustRule]) -> Path:
    """Where a new Rule of `check` goes: next to its siblings, else the closest existing module directory."""
    if siblings:
        dirs = Counter(Path(rule.path).parent.as_posix() for rule in siblings)
        return ROOT / dirs.most_common(1)[0][0]
    parts = check.split("/")
    for length in range(len(parts), 0, -1):
        candidate = LN_RULES / re.sub(r"[^a-z0-9]", "_", "_".join(parts[:length]).lower())
        if candidate.is_dir():
            return candidate
    return LN_RULES / re.sub(r"[^a-z0-9]", "_", check.replace("/", "_").lower())


# --- output -------------------------------------------------------------------------------------


def section(title: str) -> None:
    print(f"\n## {title}")


def print_tag(tag: LintianTag, tag_file: Path | None) -> None:
    section("Tag file")
    if tag_file is not None:
        print(tag_file.read_text(encoding="utf-8", errors="replace").rstrip())
    constructor = "Diagnostic::error" if tag.severity == "error" else "Diagnostic::warn"
    if tag.severity not in {"error", "warning"}:
        constructor += f" + .with_severity(Severity::{tag.severity.capitalize()})"
    print(
        f"\n=> default_selected = {str(tag.default_selected).lower()}, "
        f"experimental = {str(tag.experimental).lower()}, constructor: {constructor}"
    )


def print_catalogue(tag: LintianTag, tags: dict[str, LintianTag], rules: list[RustRule]) -> str:
    """Print catalogue state; return the Rule's Code (assigned or next free)."""
    section("Catalogue")
    existing = next((rule for rule in rules if rule.tag == tag.tag), None)
    if existing is not None:
        print(f"catalogued: {existing.code} {existing.struct} ({', '.join(sorted(existing.kinds))}) {existing.path}")
        return existing.code
    code = catalogue.next_free_code(rules)
    directory = repo_relative(module_dir(tag.check, check_siblings(tag, tags, rules)))
    print(f"not catalogued. Next free Code: {code} (a batch orchestrator assigns Codes instead)")
    print(f"struct {rule_struct_name(tag.tag)}; file {directory}/{rule_file_stem(code, tag.tag)}.rs")
    if not (ROOT / directory).is_dir():
        print(f"new module directory {directory}/ (add `mod` + `pub(crate) use` in rules/lintian/mod.rs)")
    return code


def print_check(lintian_dir: Path, tag: LintianTag, full: bool) -> str:
    """Print the Check module (or its emission sites); return its source."""
    section(f"Check {tag.check}")
    module = lintian.check_module(lintian_dir, tag.check)
    if module is None:
        print("Check module not found")
        return ""
    rel = module.relative_to(lintian_dir).as_posix()
    check_text = module.read_text(encoding="utf-8", errors="replace")
    lines = strip_perl(check_text)
    if full or len(lines) <= SHORT_CHECK_LINES:
        print(f"{rel} ({len(lines)} lines)\n```perl\n" + "\n".join(lines) + "\n```")
        return check_text
    subs = [f"{i + 1}:{line.split('{')[0].strip()}" for i, line in enumerate(lines) if line.startswith("sub ")]
    print(f"{rel} ({len(lines)} lines; --full for all). subs: " + ", ".join(subs))
    for start, end in emission_windows(lines, tag.tag):
        print(f"```perl\n# lines {start + 1}-{end}\n" + "\n".join(lines[start:end]) + "\n```")
    return check_text


def print_api(check_text: str) -> None:
    rows = api_rows(check_text)
    if rows:
        section("lintian API used -> debmagic (docs/develop/lintian-api-map.md)")
        for name, debmagic, notes in rows:
            print(f"- {name} -> {debmagic}" + (f"  [{notes}]" if notes else ""))
    loads, accessors = data_usage(check_text)
    if loads or accessors:
        section("data/ tables")
        for load in loads:
            vendored = (LINT_DATA / load).exists()
            print(f"- {load}: {'vendored' if vendored else 'NOT vendored: copy from the pinned clone data/'}")
        for accessor in accessors:
            print(f"- data->{accessor} (lib/Lintian/Data accessor; see which file it reads)")


def print_recipes(lintian_dir: Path, tag: LintianTag, recipes: list[Recipe]) -> set[str]:
    """Print the oracle recipes for the Tag; return the vendored recipe rels."""
    section("Recipes (oracle)")
    with_tag = [(recipe, [h for h in recipe.hints if h.tag == tag.tag]) for recipe in recipes]
    with_tag = [(recipe, hints) for recipe, hints in with_tag if hints]
    ptypes: Counter[str] = Counter()
    for recipe, hints in with_tag:
        print(f"- {recipe.rel} [{recipe.skeleton or '?'}]")
        for hint in hints:
            ptypes[hint.ptype] += 1
            print(f"    ({hint.ptype}) {hint.extra}")
    if not with_tag:
        print("no vendored recipe names this Tag: no Parity possible without importing one")
    vendored = {recipe.rel for recipe, _ in with_tag}
    missing = [rel for rel in suite.lintian_recipes_with_tag(lintian_dir, tag.tag) if rel not in vendored]
    if missing:
        print("not vendored (import needed for Parity):")
        for rel in missing:
            print(f"- {rel} [{suite.recipe_skeleton(lintian_dir / 't/recipes' / rel) or '?'}]")
    if tag.tag in OVERRIDE_PASS_TAGS:
        print("\n=> implement: " + SUBJECTS["override"])
    elif ptypes:
        print("\n=> implement: " + "; ".join(f"{SUBJECTS.get(p, p)} ({n} lines)" for p, n in sorted(ptypes.items())))
    return vendored


def print_siblings(tag: LintianTag, tags: dict[str, LintianTag], rules: list[RustRule], recipes: list[Recipe]) -> None:
    section(f"Tags of Check {tag.check}")
    by_tag = {rule.tag: rule for rule in rules}
    recipe_counts = Counter(name for recipe in recipes for name in {h.tag for h in recipe.hints})
    for other in sorted((t for t in tags.values() if t.check == tag.check), key=lambda t: t.tag):
        state = by_tag[other.tag].code if other.tag in by_tag else "-"
        mark = " <-" if other.tag == tag.tag else ""
        print(f"- {state:6} {other.severity:14} {recipe_counts[other.tag]:3} recipes  {other.tag}{mark}")


def print_commands(tag: LintianTag, code: str, vendored: set[str]) -> list[str]:
    """Print the test commands; return the generated Parity case filters."""
    section("Commands")
    cases = sorted(
        f"{parity_tests.TEST_KINDS[kind].test_fn}::{name}"
        for kind, rels in parity_tests.read_listed().items()
        for rel, name in rels.items()
        if rel in vendored
    )
    module = rule_file_stem(code, tag.tag)
    print(f"native:  cargo test -p debmagic --bin debmagic {module}")
    print(f"snapshots: just snap-accept {module}")
    print("list new Parity cases: python3 scripts/import_lintian_parity.py --write-tests")
    if cases:
        print("parity:  cargo test -p debmagic --test lintian_parity -- " + " ".join(cases))
    elif vendored:
        print("parity:  no generated case yet (catalogue the Rule, then --write-tests)")
    print("finally: just fmt lint test")
    return cases


def run_parity(cases: list[str]) -> int:
    section("Parity run")
    command = ["cargo", "test", "-p", "debmagic", "--test", "lintian_parity", "--", *cases]
    result = subprocess.run(command, cwd=ROOT, check=False, capture_output=True, text=True)
    for line in (result.stdout + result.stderr).splitlines():
        if line.startswith(("test ", "test result", "  left", " right")) or "panicked" in line:
            print(line)
    return result.returncode


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tag", help="lintian Tag name")
    parser.add_argument("--lintian-src", type=Path, help="lintian source tree at the PIN version")
    parser.add_argument("--full", action="store_true", help="print the whole Check module")
    parser.add_argument("--run", action="store_true", help="run this Tag's generated Parity cases")
    args = parser.parse_args(argv)

    lintian_dir = lintian.checkout(args.lintian_src)
    tags = lintian.load_tags(lintian_dir)
    version = lintian.read_pin().version
    tag = tags.get(args.tag)
    if tag is None:
        current = lintian.renamed_to(tags, args.tag)
        close = ", ".join(difflib.get_close_matches(args.tag, tags, 5))
        print(f"no Tag {args.tag!r} in lintian {version} ({f'renamed to {current}' if current else f'close: {close}'})")
        return 2

    print(f"# {tag.tag} (lintian {version})")
    print_tag(tag, lintian.find_tag_file(lintian_dir, tag.tag))
    if not tag.rule_eligible:
        print("\nClassification tag: not a Rule. Stop.")
        return 0
    rules = catalogue.load_rules()
    code = print_catalogue(tag, tags, rules)
    print_api(print_check(lintian_dir, tag, args.full))
    recipes = suite.load_recipes(PARITY_SUITE)
    vendored = print_recipes(lintian_dir, tag, recipes)
    print_siblings(tag, tags, rules, recipes)
    cases = print_commands(tag, code, vendored)
    if args.run and cases:
        return run_parity(cases)
    return 0


if __name__ == "__main__":
    sys.exit(main())
