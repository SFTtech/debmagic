"""Report how far `debmagic lint` is from lintian Parity.

Reads three things, all offline:

- the lintian tag catalogue (`<lintian-data>/tags/**/*.tag`, default `/usr/share/lintian`):
  the denominator of "which Rules could exist";
- the Rust Rule catalogue (`packages/debmagic/src/lint/rules/`): which Tags are LN Rules,
  with which Applicability (`SourceRule` / `BinaryPackageRule` / `ChangesRule` / `BuildinfoRule` /
  `GroupRule`) and default Severity;
- the vendored Parity oracle (`packages/debmagic/tests/lintian-parity/**/eval/hints` plus the
  generated `tests/lintian_parity.rs`): which expected hint lines exist and which recipes are
  wired into tests.

Optionally (`--run`, or `--test-log FILE`) it includes the pass/fail of the generated Parity tests.

Parity is Tag-set parity on the vendored recipes: this report measures that, not
output format, not message text, and not live lintian.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass
from pathlib import Path

from lintlib import catalogue, lintian, parity_tests, suite
from lintlib.catalogue import RustRule
from lintlib.lintian import LintianTag
from lintlib.paths import DM_RULES, ROOT
from lintlib.suite import Hint, Recipe
from lintlib.textfmt import pct, table

TEST_RESULT = re.compile(r"^test (?P<module>\w+)::(?P<name>\w+) \.\.\. (?P<status>ok|FAILED|ignored)")

TestResults = dict[tuple[str, str], str]  # (generated test fn, case name) -> ok | FAILED | ignored


def run_parity_tests() -> str:
    command = ["cargo", "test", "-p", "debmagic", "--test", "lintian_parity"]
    result = subprocess.run(command, cwd=ROOT, check=False, capture_output=True, text=True)
    return result.stdout + result.stderr


def parse_test_log(text: str) -> TestResults:
    results: TestResults = {}
    for line in text.splitlines():
        match = TEST_RESULT.match(line.strip())
        if match:
            results[(match["module"], match["name"])] = match["status"]
    return results


# --- analysis -----------------------------------------------------------------------------------


@dataclass
class RuleRow:
    rule: RustRule
    lintian: LintianTag | None
    hints_by_kind: dict[str, int]
    hints_unsupported: dict[str, int]
    primary_recipes: int
    all_recipes: int
    listed: dict[str, int]
    status: str
    flags: list[str]


def parity_status(cases: list[tuple[str, str]], results: TestResults | None) -> str:
    """Aggregate the generated Parity cases that touch a Rule's Tag."""
    if not cases:
        return "no-parity-case"
    if results is None:
        return f"{len(cases)} case(s)"
    outcomes = {results.get(case, "missing") for case in cases}
    if "FAILED" in outcomes:
        return "FAIL"
    if outcomes == {"ok"}:
        return "pass"
    return "/".join(sorted(outcomes))


def rule_flags(
    rule: RustRule, tag: LintianTag | None, unsupported: dict[str, int], tags: dict[str, LintianTag]
) -> list[str]:
    if tag is None:
        current = lintian.renamed_to(tags, rule.tag)
        return [f"tag-renamed-to:{current}" if current else "tag-not-in-lintian"]
    flags: list[str] = []
    if tag.severity == "classification":
        flags.append("tag-is-classification")
    if rule.severities and tag.severity not in rule.severities:
        flags.append(f"severity:{'/'.join(sorted(rule.severities))}!={tag.severity}")
    if rule.default_selected != tag.default_selected:
        flags.append(f"default-selected:{str(rule.default_selected).lower()}!={str(tag.default_selected).lower()}")
    if rule.experimental != tag.experimental:
        flags.append("experimental-mismatch")
    for ptype, count in sorted(unsupported.items()):
        flags.append(f"applicability-gap:{ptype}x{count}")
    return flags


def recipe_parent(rel: str) -> str:
    return rel.rsplit("/", maxsplit=1)[0] if "/" in rel else ""


def owner_dirs(hints: list[Hint], tag: LintianTag | None) -> set[str]:
    """Recipe directories that are this tag's own test home, not incidental appearances.

    The tag's Check (`checks/<check>/`) names it in the catalogue, but Check names drift between lintian
    releases, so the directory where the tag appears most often counts as well.
    """
    counts = Counter(recipe_parent(hint.recipe) for hint in hints)
    owners: set[str] = set()
    if counts:
        owners.add(max(sorted(counts), key=lambda directory: counts[directory]))
    if tag is not None and tag.check:
        owners.add(f"checks/{tag.check}")
    return owners


def primary_recipe_count(hints: list[Hint], tag: LintianTag | None) -> int:
    """Recipes among `hints` that live in the tag's own test directory."""
    owners = owner_dirs(hints, tag)
    return len({hint.recipe for hint in hints if recipe_parent(hint.recipe) in owners})


def hints_by_tag(recipes: list[Recipe]) -> dict[str, list[Hint]]:
    index: dict[str, list[Hint]] = defaultdict(list)
    for recipe in recipes:
        for hint in recipe.hints:
            index[hint.tag].append(hint)
    return index


def tag_cases(
    listed: dict[str, dict[str, str]], recipes: list[Recipe], rules: dict[str, RustRule]
) -> dict[str, list[tuple[str, str]]]:
    """Tag -> generated Parity cases (test fn, case name) whose recipe test compares that Tag."""
    by_rel = {recipe.rel: recipe for recipe in recipes}
    cases: dict[str, list[tuple[str, str]]] = defaultdict(list)
    for kind_name, recipe_names in listed.items():
        kind = parity_tests.TEST_KINDS[kind_name]
        for rel, name in recipe_names.items():
            recipe = by_rel.get(rel)
            if recipe is None:
                continue
            for tag in parity_tests.compared_tags(kind, recipe, rules):
                cases[tag].append((kind.test_fn, name))
    return cases


def analyse_rules(
    rules: list[RustRule],
    tags: dict[str, LintianTag],
    recipes: list[Recipe],
    listed: dict[str, dict[str, str]],
    results: TestResults | None,
) -> list[RuleRow]:
    index = hints_by_tag(recipes)
    cases = tag_cases(listed, recipes, {rule.tag: rule for rule in rules})
    rows: list[RuleRow] = []
    for rule in rules:
        tag = tags.get(rule.tag)
        hints = index.get(rule.tag, [])
        by_kind: Counter[str] = Counter()
        unsupported: Counter[str] = Counter()
        for hint in hints:
            kind = rule.kind_for(hint.ptype)
            if kind is not None:
                by_kind[kind] += 1
            else:
                unsupported[hint.ptype] += 1
        hint_recipes = {hint.recipe for hint in hints}
        rows.append(
            RuleRow(
                rule=rule,
                lintian=tag,
                hints_by_kind=dict(by_kind),
                hints_unsupported=dict(unsupported),
                primary_recipes=primary_recipe_count(hints, tag),
                all_recipes=len(hint_recipes),
                listed={kind: len(hint_recipes & names.keys()) for kind, names in listed.items()},
                status=parity_status(cases.get(rule.tag, []), results),
                flags=rule_flags(rule, tag, dict(unsupported), tags),
            )
        )
    return rows


@dataclass
class Candidate:
    tag: LintianTag
    primary_recipes: int
    all_recipes: int
    hint_lines: int
    ptypes: dict[str, int]


def find_candidates(
    tags: dict[str, LintianTag], implemented: set[str], recipes: list[Recipe], selected_only: bool
) -> list[Candidate]:
    """Uncatalogued, rule-eligible Tags with oracle recipes, most promising first."""
    index = hints_by_tag(recipes)
    candidates: list[Candidate] = []
    for name, tag in tags.items():
        if name in implemented or not tag.rule_eligible:
            continue
        if selected_only and not tag.default_selected:
            continue
        hints = index.get(name, [])
        if not hints:
            continue
        candidates.append(
            Candidate(
                tag=tag,
                primary_recipes=primary_recipe_count(hints, tag),
                all_recipes=len({hint.recipe for hint in hints}),
                hint_lines=len(hints),
                ptypes=dict(Counter(hint.ptype for hint in hints)),
            )
        )
    candidates.sort(key=lambda c: (-c.primary_recipes, -c.hint_lines, c.tag.tag))
    return candidates


def oracle_totals(recipes: list[Recipe], tags: dict[str, LintianTag], rules: list[RustRule]) -> dict[str, int]:
    by_tag = {rule.tag: rule for rule in rules}

    def covered(hint: Hint) -> bool:
        rule = by_tag.get(hint.tag)
        return rule is not None and rule.kind_for(hint.ptype) is not None

    totals = {
        "recipes": len(recipes),
        "lines": 0,
        "rule_eligible_lines": 0,
        "default_selected_lines": 0,
        "covered_lines": 0,
    }
    for recipe in recipes:
        for hint in recipe.hints:
            totals["lines"] += 1
            tag = tags.get(hint.tag)
            if tag is None or not tag.rule_eligible:
                continue
            totals["rule_eligible_lines"] += 1
            totals["default_selected_lines"] += tag.default_selected
            totals["covered_lines"] += covered(hint)
    totals["recipes_with_covered"] = sum(1 for recipe in recipes if any(covered(hint) for hint in recipe.hints))
    return totals


def tag_totals(tags: dict[str, LintianTag], ln_tags: set[str]) -> dict[str, dict[str, int]]:
    eligible = [t for t in tags.values() if t.rule_eligible]
    groups: dict[str, list[LintianTag]] = {
        "all": eligible,
        "default-selected": [t for t in eligible if t.default_selected],
    }
    for severity in lintian.SEVERITY_ORDER:
        groups[severity] = [t for t in eligible if t.severity == severity]
    return {
        name: {"total": len(members), "implemented": sum(1 for t in members if t.tag in ln_tags)}
        for name, members in groups.items()
    }


def check_totals(tags: dict[str, LintianTag], ln_tags: set[str]) -> list[tuple[str, int, int]]:
    per_check: dict[str, list[LintianTag]] = defaultdict(list)
    for tag in tags.values():
        if tag.rule_eligible:
            per_check[tag.check].append(tag)
    rows = [(check, len(members), sum(1 for t in members if t.tag in ln_tags)) for check, members in per_check.items()]
    rows.sort(key=lambda row: (-row[2], -row[1], row[0]))
    return rows


def collect_issues(rows: list[RuleRow], stale: bool, results: TestResults | None) -> list[str]:
    issues = [f"{row.rule.code} {row.rule.tag}: {flag}" for row in rows for flag in row.flags]
    issues += [
        f"{row.rule.code} {row.rule.tag}: no Parity oracle recipes in vendored suite"
        for row in rows
        if row.all_recipes == 0
    ]
    issues += [
        f"{row.rule.code} {row.rule.tag}: no Parity case exercises its Applicability"
        for row in rows
        if row.status == "no-parity-case" and row.all_recipes > 0
    ]
    issues += [f"{row.rule.code} {row.rule.tag}: Parity FAIL" for row in rows if row.status == "FAIL"]
    if stale:
        issues.append("tests/lintian_parity.rs does not match vendored recipes + catalogued Rules")
    if results is not None and not results:
        issues.append("no Parity test results parsed from the cargo test output")
    return issues


def provenance_issues(meta: dict) -> list[str]:
    commits: dict[str, int] = meta["origin_commits"]
    pin = meta["pin_commit"]
    issues = []
    if len(commits) > 1:
        listing = ", ".join(
            f"{commit[:8]} x{count}" for commit, count in sorted(commits.items(), key=lambda kv: -kv[1])
        )
        issues.append(f"vendored recipes come from {len(commits)} lintian commits ({listing}); PIN says {pin[:8]}")
    elif commits and pin not in commits:
        issues.append(f"vendored recipes come from {next(iter(commits))[:8]} but PIN says {pin[:8]}")
    return issues


# --- the report as JSON-ready data --------------------------------------------------------------


def rule_json(row: RuleRow) -> dict:
    return {
        "code": row.rule.code,
        "tag": row.rule.tag,
        "file": row.rule.path,
        "kinds": sorted(row.rule.kinds),
        "lintian_severity": row.lintian.severity if row.lintian else None,
        "default_selected": row.rule.default_selected,
        "hint_lines": {"covered": sum(row.hints_by_kind.values()), "uncovered": sum(row.hints_unsupported.values())},
        "uncovered_by_type": row.hints_unsupported,
        "primary_recipes": row.primary_recipes,
        "all_recipes": row.all_recipes,
        "listed": row.listed,
        "status": row.status,
        "flags": row.flags,
    }


def candidate_json(candidate: Candidate) -> dict:
    return {
        "tag": candidate.tag.tag,
        "severity": candidate.tag.severity,
        "check": candidate.tag.check,
        "primary_recipes": candidate.primary_recipes,
        "all_recipes": candidate.all_recipes,
        "hint_lines": candidate.hint_lines,
        "ptypes": candidate.ptypes,
    }


def catalogue_version(data_dir: Path, pin_version: str) -> str:
    if data_dir == lintian.INSTALLED_DATA:
        return lintian.installed_version()
    if data_dir == lintian.cached_checkout():
        return pin_version
    return "unknown"


def build_report(args: argparse.Namespace) -> dict:
    tags = lintian.load_tags(args.lintian_data)
    rules = catalogue.load_rules()
    recipes = suite.load_recipes()
    pin = lintian.read_pin()
    listed = parity_tests.read_listed()

    results: TestResults | None = None
    if args.run:
        results = parse_test_log(run_parity_tests())
    elif args.test_log:
        results = parse_test_log(args.test_log.read_text(encoding="utf-8"))

    rows = analyse_rules(rules, tags, recipes, listed, results)
    ln_tags = {rule.tag for rule in rules}
    expected = parity_tests.select_recipes(recipes, {rule.tag: rule for rule in rules})
    stale = any(sorted(listed[kind]) != sorted(expected[kind]) for kind in parity_tests.TEST_KINDS)

    report: dict = {
        "meta": {
            "pin_version": pin.version,
            "pin_commit": pin.commit,
            "lintian_data": str(args.lintian_data),
            "catalogue_version": catalogue_version(args.lintian_data, pin.version),
            "recipes": len(recipes),
            "hint_lines": sum(len(r.hints) for r in recipes),
            "ln_rules": len(rules),
            "dm_rules": len(catalogue.load_rules(DM_RULES)),
            "origin_commits": suite.origin_commits(),
        },
        "tag_coverage": tag_totals(tags, ln_tags),
        "oracle": oracle_totals(recipes, tags, rules),
        "rules": [rule_json(row) for row in rows],
        "checks": [
            {"check": check, "total": total, "implemented": implemented}
            for check, total, implemented in check_totals(tags, ln_tags)
        ],
        "stale_generated_tests": stale,
        "candidates": [
            candidate_json(c)
            for c in find_candidates(tags, ln_tags, recipes, not args.all_severities)[: args.candidates]
        ],
    }
    report["issues"] = collect_issues(rows, stale, results) + provenance_issues(report["meta"])
    return report


# --- rendering ----------------------------------------------------------------------------------


def render_header(report: dict) -> list[str]:
    meta = report["meta"]
    lines = [
        "Lintian Parity report",
        f"  Parity oracle (vendored): lintian {meta['pin_version']} ({meta['pin_commit'][:8]})",
        f"  Tag catalogue:            {meta['lintian_data']} (lintian {meta['catalogue_version']})",
    ]
    if meta["catalogue_version"].split("+")[0].split("-")[0] != meta["pin_version"]:
        lines.append("  note: the tag catalogue differs from the pinned oracle; tag/severity drift is possible.")
    lines.append(
        f"  vendored recipes: {meta['recipes']}  expected hint lines: {meta['hint_lines']}"
        f"  LN Rules: {meta['ln_rules']}  DM Rules: {meta['dm_rules']}"
    )
    return lines


def render_coverage(report: dict) -> list[str]:
    lines = ["", "== Rule coverage (lintian tags that could be Rules; classification tags excluded)"]
    rows = [
        [name, str(v["implemented"]), str(v["total"]), pct(v["implemented"], v["total"])]
        for name, v in report["tag_coverage"].items()
    ]
    lines.append(table(["tags", "LN Rules", "lintian", "%"], rows))
    oracle = report["oracle"]
    eligible = oracle["rule_eligible_lines"]
    lines += ["", "== Oracle coverage (expected hint lines in the vendored lintian test-suite)"]
    lines.append(
        table(
            ["measure", "lines", "% of rule-eligible"],
            [
                ["all hint lines", str(oracle["lines"]), ""],
                ["rule-eligible tags", str(eligible), "100.0%"],
                [
                    "  of default-selected tags",
                    str(oracle["default_selected_lines"]),
                    pct(oracle["default_selected_lines"], eligible),
                ],
                [
                    "  produced by an LN Rule (Applicability matches)",
                    str(oracle["covered_lines"]),
                    pct(oracle["covered_lines"], eligible),
                ],
            ],
        )
    )
    lines.append(
        f"  recipes with at least one covered hint line: {oracle['recipes_with_covered']} of {oracle['recipes']}"
    )
    return lines


def render_checks(report: dict) -> list[str]:
    checks = report["checks"]
    touched = [c for c in checks if c["implemented"] > 0]
    lines = ["", f"== Lintian Checks touched ({len(touched)} of {len(checks)} Checks have an LN Rule)"]
    lines.append(
        table(
            ["check", "tags", "LN Rules", "%"],
            [[c["check"], str(c["total"]), str(c["implemented"]), pct(c["implemented"], c["total"])] for c in touched],
        )
    )
    return lines


def render_fidelity(report: dict) -> list[str]:
    lines = ["", "== Fidelity & infrastructure"]
    issues = report["issues"]
    if not issues:
        lines.append("  no issues")
    lines.extend(f"  - {issue}" for issue in issues)
    freshness = (
        "STALE (run import_lintian_parity.py --write-tests)" if report["stale_generated_tests"] else "up to date"
    )
    lines.append(f"  generated tests/lintian_parity.rs is {freshness}")
    lines.append(
        "  Fixes: debmagic lint has no fix mechanism yet; lintian has none either (lintian-brush is separate)."
    )
    return lines


def render_candidates(report: dict) -> list[str]:
    candidates = report["candidates"]
    if not candidates:
        return []
    lines = [
        "",
        f"== Next-Rule candidates (top {len(candidates)}; default-selected, uncatalogued, with oracle recipes)",
    ]
    rows = [
        [
            c["tag"],
            c["severity"],
            c["check"],
            str(c["primary_recipes"]),
            str(c["all_recipes"]),
            str(c["hint_lines"]),
            ",".join(f"{k}:{v}" for k, v in sorted(c["ptypes"].items())),
        ]
        for c in candidates
    ]
    lines.append(table(["tag", "sev", "check", "prim", "recipes", "lines", "hint types"], rows))
    lines.append("  prim = recipes in the tag's own test directory; the remaining recipes hit the tag incidentally.")
    return lines


def render_text(report: dict) -> str:
    sections = [
        render_header(report),
        render_coverage(report),
        render_checks(report),
        render_fidelity(report),
        render_candidates(report),
    ]
    return "\n".join(line for section in sections for line in section) + "\n"


def render_rules(report: dict, selectors: list[str]) -> tuple[str, bool]:
    """The rows of the selected Rules (by Code or Tag) and whether any has an issue."""
    rules = [rule for rule in report["rules"] if rule["code"] in selectors or rule["tag"] in selectors]
    found = {rule["code"] for rule in rules} | {rule["tag"] for rule in rules}
    lines = [f"no Rule {selector!r}" for selector in selectors if selector not in found]
    bad = bool(lines)
    for rule in rules:
        prefix = f"{rule['code']} {rule['tag']}: "
        issues = [issue[len(prefix) :] for issue in report["issues"] if issue.startswith(prefix)]
        hints = rule["hint_lines"]
        lines.append(
            f"{rule['code']} {rule['tag']}  lintian {rule['lintian_severity']}"
            f"  default-selected={str(rule['default_selected']).lower()}  applicability={'+'.join(rule['kinds'])}"
        )
        lines.append(
            f"  oracle: {rule['all_recipes']} recipes ({rule['primary_recipes']} own), hint lines "
            f"{hints['covered']} covered / {hints['uncovered']} uncovered {rule['uncovered_by_type'] or ''}".rstrip()
        )
        lines.append(f"  Parity cases: {rule['listed']}  status: {rule['status']}")
        lines.append("  issues: " + ("; ".join(issues) if issues else "none"))
        bad = bad or bool(issues)
    return "\n".join(lines) + "\n", bad


# --- driver -------------------------------------------------------------------------------------


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument(
        "--lintian-data",
        type=Path,
        default=None,
        help="lintian data dir with tags/ (default: the pinned clone from `just lintian-tag`, else /usr/share/lintian)",
    )
    parser.add_argument("--json", action="store_true", help="machine-readable output")
    parser.add_argument("--run", action="store_true", help="run `cargo test --test lintian_parity` and include results")
    parser.add_argument("--test-log", type=Path, help="include results from a saved `cargo test` log")
    parser.add_argument("--candidates", type=int, default=0, metavar="N", help="list the top N next-Rule candidates")
    parser.add_argument(
        "--all-severities",
        action="store_true",
        help="candidates: include info/pedantic/experimental tags (default: default-selected only)",
    )
    parser.add_argument("--strict", action="store_true", help="exit 1 when the report lists any issue")
    parser.add_argument(
        "--rule",
        action="append",
        default=[],
        metavar="CODE|TAG",
        help="print only this Rule's row and its issues (repeatable); exit 1 if it has any",
    )
    args = parser.parse_args(argv)
    if args.lintian_data is None:
        args.lintian_data = lintian.cached_checkout() or lintian.INSTALLED_DATA
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    report = build_report(args)
    if args.rule:
        text, bad = render_rules(report, args.rule)
        sys.stdout.write(text)
        return 1 if bad else 0
    sys.stdout.write(json.dumps(report, indent=2) + "\n" if args.json else render_text(report))
    return 1 if args.strict and report["issues"] else 0


if __name__ == "__main__":
    sys.exit(main())
