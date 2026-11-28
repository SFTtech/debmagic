"""Ecosystem test for `debmagic lint`: run it on real Debian archive packages and diff it against the
lintian results the Debian infrastructure currently reports for the same package versions.

PROTOTYPE. Needs network access and `psql`; it is a measurement, not a CI gate (the
vendored lintian test-suite stays the CI oracle; this complements it with real-world volume).

Oracle
    UDD's `lintian_results` table (public read-only mirror, udd-mirror.debian.net). It is the data
    behind the lintian link on tracker.debian.org (https://udd.debian.org/lintian/). Every row is one
    lintian hint for a (source, version), with the lintian version that produced it (`--report` prints it).
    Source-level hints have an empty `package`; binary hints carry package, version and architecture.

Packages
    The default set is `samba` (always) plus Debian's key packages (UDD `key_packages`, ~6.5k sources),
    of which a seeded sample of `--sample N` (default 25) is checked. `--all` checks the whole set
    (about 23k Subjects and 24 GB of downloads: a long run); `--pool archive` samples from every
    source package instead of the key ones; `--packages a b c` replaces the set.

    A sample is reproducible only while UDD's tables stay the same (new uploads change versions, key
    packages come and go), so a set to rerun later is pinned: `--write-package-list FILE` writes the
    selection (`--list-only` stops after it, with no downloads or lint), and `--package-list FILE`
    runs exactly that file. Lines are `source version` (a bare `source` takes whatever sid has now);
    the header records the UDD release, the date and the oracle's lintian version.
    `tests/ecosystem/packages-400-seed20261123.txt` is the committed 400-package sample.

Subjects (one Subject per lint run)
    For each selected source package of the chosen release: the `.dsc` (Source package) and every
    `.deb` of the chosen architectures (Binary package), all fetched from the archive pool and
    checked against UDD's sha256 sums. Downloads overlap with linting; downloads and oracle
    snapshots are cached, so reruns only re-lint.

Comparison
    Only Tags debmagic implements (a Rule on the matching Subject kind) can be judged; every other
    oracle Tag is listed as *uncovered*, ranked by how many Subjects carry it. On covered Tags:

    - match       both sides report the Tag on the Subject
    - missed      lintian reports it, debmagic does not (false negative); includes a hint debmagic
                  suppressed with an override that lintian does not suppress
    - extra       debmagic reports it, lintian does not (false positive)
    - unapplied   an extra where lintian suppresses the Tag by an override and debmagic reports it as
                  a normal hint: "override not applied", a real finding of the override pass
    - overridden  both sides suppress the Tag by an override (debmagic's `O:` line, lintian's
                  `overridden`/`masked` row)

    debmagic runs with `--show-overrides` (see `--lint-arg`), so its overridden Diagnostics arrive as
    `O:` lines. `mismatched-override` and `unused-override` (LN1779, LN1780) come from the override pass;
    they are judged like any covered Tag once the Rust catalogue lists them (until then, uncovered).

    On matched Tags the hint contexts (`[path:line]`, ...) are compared as multisets, and the
    severity debmagic assigns is compared with lintian's tag type. Tag renames between lintian
    releases are folded onto the current name using the installed lintian's tag catalogue.

Agent work packets
    Besides the aggregate `report.md` / `report.json`, every Tag with a disagreement gets its own
    Markdown packet under `<work-dir>/rules/`: the Rule file, the counts, every affected Subject
    (not a truncated sample) with the artifact path, the differing hint lines and a copy-paste
    `debmagic lint --select <code>` command. `rules/index.md` ranks the packets by how many
    Subjects they affect, so a large run can be split across agents one packet per Rule.

Performance (`--perf`, on by default; `--perf off` skips it)
    Every Subject is also linted by the installed lintian, and wall time, CPU time (user+system of the
    process tree) and peak RSS are recorded per tool with `wait4`. Two lintian variants:

    - `lintian (same tags)`  `--tags-from-file` with exactly the Tags debmagic implements for that
                             Subject kind: comparable work, the headline number
    - `lintian (default)`    lintian's default profile, what users run today (more checks, so slower)

    Everything is downloaded before it is linted, so both tools read warm page-cache files. Each run
    starts a fresh process (cold lintian lab, no daemon). `--perf-repeat N` takes the median of N runs.
    Timings are only meaningful for a release build, which is the default build profile.

Groups (`--group on`; off by default)
    The UDD oracle lints every file alone: each `.deb` as a group of one installable, the `.dsc` with no
    installables. Evidence: lintian 2.144 cannot emit cannot-check-whether-usr-share-doc-symlink-points-
    to-foreign-package when the link target is in the group, yet UDD reports it for binaries whose
    target is a sibling .deb of the same source. So the default lints each Subject in its own run too.
    `--group on` lints each source package's `.dsc` and `.deb`s in one run and splits the
    output per Subject by `package (kind)`; its disagreements against UDD are expected for Group Rules,
    whose reference is lintian run on the same full group. A group over `--max-group-mb` falls back
    to one run per Subject.

Progress
    Each stage logs a line, and downloads and linting show a tqdm bar on stderr (`--progress off`
    for plain logs; a non-TTY disables the bars automatically). `-v` keeps a line per Subject.

Usage
    just lint-ecosystem                                   # samba + 25 key packages, correctness and perf
    just lint-ecosystem --packages hello dgit --perf off
    just lint-ecosystem --sample 100 --seed 7 --perf tags
    just lint-ecosystem --all --perf off                    # whole key-package pool, work packets for agents
    just lint-ecosystem --package-list tests/ecosystem/packages-400-seed20261123.txt --perf off
    just lint-ecosystem --sample 400 --seed 20261123 --list-only --write-package-list FILE
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
import time
from concurrent.futures import Future
from dataclasses import dataclass
from pathlib import Path

from lintlib import lintian
from lintlib.ecosystem.archive import start_downloads, subject_dir
from lintlib.ecosystem.compare import (
    Comparison,
    PerfRecord,
    canonical_tags,
    compare_subject,
    covered_tags,
    subject_oracle,
)
from lintlib.ecosystem.model import Metrics, OracleRow, SourceEntry, SubjectKey
from lintlib.ecosystem.progress import PROGRESS, bar, log
from lintlib.ecosystem.report import write_report
from lintlib.ecosystem.tools import (
    SHORT_NAMES,
    TOOL_DEBMAGIC,
    TOOL_LINTIAN_FULL,
    TOOL_LINTIAN_TAGS,
    RunResult,
    lintian_tag_files,
    median_metrics,
    run_debmagic,
    run_lintian,
)
from lintlib.ecosystem.udd import (
    DEFAULT_PINNED,
    DEFAULT_SAMPLE,
    attach_binaries,
    load_oracle,
    select_sources,
    write_package_list,
)
from lintlib.paths import ROOT

DEFAULT_WORK_DIR = ROOT / "target" / "lint-ecosystem"
PROFILE_DIRS = {"release": "release", "debug": "debug"}


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(__doc__ or "").split("\n\n")[0], formatter_class=argparse.RawTextHelpFormatter
    )
    choice = parser.add_argument_group(
        "package selection", f"default: {', '.join(DEFAULT_PINNED)} plus a sample of {DEFAULT_SAMPLE} key packages"
    )
    choice.add_argument("--packages", nargs="+", metavar="SOURCE", help="check exactly these source packages")
    choice.add_argument("--sample", type=int, metavar="N", help=f"sample size from the pool (default {DEFAULT_SAMPLE})")
    choice.add_argument("--all", action="store_true", help="check the whole pool, not a sample (a long run)")
    choice.add_argument(
        "--pool", choices=["key", "archive"], default="key", help="where the sample comes from (default key packages)"
    )
    choice.add_argument("--seed", default="0", help="sample seed (default 0)")
    choice.add_argument(
        "--package-list",
        type=Path,
        metavar="FILE",
        help="check exactly the `source [version]` lines of FILE (a pinned set, see --write-package-list)",
    )
    choice.add_argument(
        "--write-package-list",
        type=Path,
        metavar="FILE",
        help="write the selected packages to FILE as a pinned `source version` list",
    )
    choice.add_argument(
        "--list-only",
        action="store_true",
        help="select (and write --write-package-list) without downloading or linting",
    )
    parser.add_argument("--release", default="sid", help="archive release to take packages from (default sid)")
    parser.add_argument(
        "--arch", nargs="+", default=["amd64"], help="binary architectures besides `all` (default amd64)"
    )
    parser.add_argument("--kinds", nargs="+", choices=["source", "binary"], default=["source", "binary"])
    parser.add_argument("--max-source-mb", type=int, default=30, help="skip sources larger than this (default 30)")
    parser.add_argument("--max-deb-mb", type=int, default=30, help="skip .debs larger than this (default 30)")
    parser.add_argument("--work-dir", type=Path, default=DEFAULT_WORK_DIR, help="cache and output directory")
    parser.add_argument("--refresh-oracle", action="store_true", help="re-query UDD instead of using the snapshot")
    parser.add_argument(
        "--profile",
        choices=list(PROFILE_DIRS),
        default="release",
        help="cargo profile to build and run (default release: debug timings are not representative)",
    )
    parser.add_argument("--debmagic", type=Path, help="debmagic binary (default target/<profile>/debmagic)")
    parser.add_argument("--no-build", action="store_true", help="do not `cargo build -p debmagic` first")
    parser.add_argument(
        "--lint-arg",
        action="append",
        default=None,
        help="extra argument for `debmagic lint`, repeatable (default: --select LN --show-overrides)",
    )
    parser.add_argument(
        "--lintian-data", type=Path, default=lintian.INSTALLED_DATA, help="lintian tag catalogue, for renames"
    )
    perf = parser.add_argument_group("performance comparison with lintian")
    perf.add_argument(
        "--perf",
        choices=["off", "tags", "all"],
        default="all",
        help="off: skip; tags: lintian restricted to the Tags debmagic implements; all: also lintian's default profile",
    )
    parser.add_argument(
        "--group",
        choices=["on", "off"],
        default="off",
        help=(
            "off (default): one debmagic run per Subject, as the UDD oracle runs lintian; on: one run per\n"
            "source package, compared against the same per-file oracle (see Groups above)"
        ),
    )
    parser.add_argument(
        "--max-group-mb",
        type=int,
        default=200,
        help="with --group, lint a source package one Subject per run above this input size (default 200)",
    )
    perf.add_argument("--perf-repeat", type=int, default=1, metavar="N", help="runs per tool and Subject (median)")
    perf.add_argument("--lintian-timeout", type=int, default=1800, help="seconds per lintian run")
    perf.add_argument("--top-slow", type=int, default=5, help="Subjects listed where debmagic is relatively slowest")
    parser.add_argument("--timeout", type=int, default=300, help="seconds per debmagic run")
    parser.add_argument("--workers", type=int, default=4, help="parallel downloads")
    parser.add_argument("--examples", type=int, default=3, help="disagreement examples per Tag and kind")
    parser.add_argument("--top-uncovered", type=int, default=20)
    parser.add_argument(
        "--progress",
        choices=["auto", "off", "on"],
        default="auto",
        help="tqdm progress bars on stderr: auto draws them only on a TTY (default), off plain logs, on always",
    )
    parser.add_argument("-v", "--verbose", action="store_true", help="also log a line per Subject")
    parser.add_argument("--fail-on-diff", action="store_true", help="exit 1 when any covered Tag is missed or extra")
    args = parser.parse_args(argv)
    if args.packages and (args.all or args.sample is not None):
        parser.error("--packages replaces the default set; it cannot be combined with --all or --sample")
    if args.package_list and (args.packages or args.all or args.sample is not None):
        parser.error("--package-list replaces the default set; it cannot be combined with the other selections")
    if args.all and args.sample is not None:
        parser.error("--all and --sample are alternatives")
    if args.sample is None:
        args.sample = DEFAULT_SAMPLE
    if args.group == "on" and args.perf != "off":
        parser.error("--group on needs --perf off: performance is measured one Subject per run")
    args.group = args.group == "on"
    return args


def print_plan(entries: list[SourceEntry], kinds: list[str]) -> None:
    subjects = (len(entries) if "source" in kinds else 0) + sum(len(e.binaries) for e in entries)
    megabytes = sum(e.total_size + sum(b.file.size for b in e.binaries) for e in entries) / 1e6
    print(
        f"{len(entries)} source packages, {subjects} Subjects, {megabytes:.0f} MB in the archive "
        "(cached files are reused)",
        file=sys.stderr,
    )


def measure_perf(
    args: argparse.Namespace,
    debmagic: Path,
    lint_args: list[str],
    key: SubjectKey,
    path: Path,
    first: RunResult,
    tag_files: dict[str, Path],
    input_mb: float,
    comparison: Comparison,
) -> str:
    """Time lintian on the Subject (and debmagic again when repeating); returns a short progress note."""
    label = key.label()
    debmagic_runs = [first.metrics]
    for _ in range(args.perf_repeat - 1):
        again = run_debmagic(debmagic, path, lint_args, args.timeout)
        if again.ok:
            debmagic_runs.append(again.metrics)
    runs = {TOOL_DEBMAGIC: median_metrics(debmagic_runs)}
    variants: list[tuple[str, Path | None]] = [(TOOL_LINTIAN_TAGS, tag_files[key.kind])]
    if args.perf == "all":
        variants.append((TOOL_LINTIAN_FULL, None))
    for tool, tags_file in variants:
        collected: list[Metrics] = []
        for _ in range(args.perf_repeat):
            metrics, why = run_lintian(path, tags_file, args.lintian_timeout)
            if metrics is None:
                comparison.perf_failures.append((label, tool, why))
                break
            collected.append(metrics)
        else:
            runs[tool] = median_metrics(collected)
    if len(runs) == len(variants) + 1:
        comparison.perf.append(PerfRecord(label, key.kind, input_mb, runs))
    return ", ".join(f"{SHORT_NAMES[tool]} {m.wall:.2f}s" for tool, m in runs.items())


def subjects_of(entry: SourceEntry, kinds: list[str], work_dir: Path) -> list[tuple[SubjectKey, Path, float]]:
    """The Subjects of a source package: (key, file to lint, input size in MB)."""
    directory = subject_dir(work_dir, entry)
    subjects: list[tuple[SubjectKey, Path, float]] = []
    if "source" in kinds:
        subjects.append(
            (SubjectKey("source", entry.source, entry.version), directory / entry.dsc.name, entry.total_size / 1e6)
        )
    subjects += [
        (SubjectKey("binary", b.package, b.version, b.architecture), directory / b.file.name, b.file.size / 1e6)
        for b in entry.binaries
    ]
    return subjects


@dataclass
class Run:
    """What every Subject of this run needs: the tool, its arguments, and the Rule catalogue views."""

    args: argparse.Namespace
    debmagic: Path
    lint_args: list[str]
    renames: dict[str, str]
    covered: dict[str, dict[str, str]]
    tag_files: dict[str, Path]
    perf_on: bool


def build_debmagic(args: argparse.Namespace) -> Path:
    """Build (unless `--no-build`) and locate the debmagic binary; fail early on a missing tool."""
    if not args.no_build:
        log("build", f"cargo build -p debmagic ({args.profile})")
        cargo = ["cargo", "build", "-q", "-p", "debmagic", *(["--release"] if args.profile == "release" else [])]
        subprocess.run(cargo, cwd=ROOT, check=True)
        log("build", "done")
    debmagic = args.debmagic or ROOT / "target" / PROFILE_DIRS[args.profile] / "debmagic"
    if not debmagic.exists():
        sys.exit(f"{debmagic} not found; build it or pass --debmagic")
    if args.perf != "off" and shutil.which("lintian") is None:
        sys.exit("lintian not found: install it, or pass --perf off")
    return debmagic


GROUP_FAILED = SubjectKey("group", "", "")


def lint_group(
    run: Run, entry: SourceEntry, failures: dict[Path, str], comparison: Comparison
) -> dict[SubjectKey, RunResult] | None:
    """One debmagic run over the downloaded Subjects of `entry`, split back into a result per Subject by the
    `package (kind)` of each line. A failed run is returned under GROUP_FAILED for every Subject. None for a
    group over `--max-group-mb`: debmagic holds a whole group in memory (gcc-16-cross, 1.6 GB of .debs, needs
    more than 10 GB), so such a group is linted one Subject per run."""
    sized = subjects_of(entry, run.args.kinds, run.args.work_dir)
    if sum(mb for _, _, mb in sized) > run.args.max_group_mb:
        PROGRESS.line(f"{entry.source}: group over {run.args.max_group_mb} MB, linting one Subject per run")
        return None
    subjects = [(key, path) for key, path, _ in sized]
    paths = [path for _, path in subjects if path not in failures]
    if not paths:
        return {GROUP_FAILED: RunResult([], False, Metrics(0, 0, 0), "download failed")}
    result = run_debmagic(run.debmagic, paths, run.lint_args, run.args.timeout)
    comparison.seconds += result.metrics.wall
    if not result.ok:
        return {GROUP_FAILED: result}
    split: dict[SubjectKey, RunResult] = {GROUP_FAILED: RunResult([], False, result.metrics, "not in group output")}
    for key, _ in subjects:
        diagnostics = [d for d in result.diagnostics if d.kind == key.kind and d.package == key.name]
        split[key] = RunResult(diagnostics, True, result.metrics)
    return split


def lint_subjects(
    run: Run,
    entries: list[SourceEntry],
    oracle: dict[tuple[str, str], list[OracleRow]],
    pending: dict[str, Future[dict[Path, str]]],
) -> Comparison:
    """Lint every Subject, compare it with its oracle rows, and report progress as it goes."""
    args = run.args
    subjects = (len(entries) if "source" in args.kinds else 0) + sum(len(e.binaries) for e in entries)
    perf_note = " and lintian (perf)" if run.perf_on else ""
    log("lint", f"linting {subjects} Subject(s) with {' '.join(run.lint_args)}{perf_note}")
    comparison = Comparison()
    lint_bar = bar(subjects, "lint", unit="subject", position=1)
    for entry in entries:
        failures = pending[entry.source].result()
        rows = oracle[(entry.source, entry.version)]
        grouped = lint_group(run, entry, failures, comparison) if args.group else None
        for key, path, input_mb in subjects_of(entry, args.kinds, args.work_dir):
            lint_bar.set_postfix_str(key.label()[:60])
            try:
                if path in failures:
                    comparison.failures.append((key.label(), f"download: {failures[path]}"))
                    PROGRESS.line(f"skip {key.label()}: download failed")
                    continue
                if grouped is not None:
                    result = grouped.get(key) or grouped[GROUP_FAILED]
                else:
                    result = run_debmagic(run.debmagic, path, run.lint_args, args.timeout)
                    comparison.seconds += result.metrics.wall
                if not result.ok:
                    comparison.failures.append((key.label(), result.error))
                    PROGRESS.line(f"FAILED {key.label()}: {result.error.splitlines()[0][:120]}")
                    continue
                comparison.subjects += 1
                compare_subject(
                    comparison,
                    key,
                    subject_oracle(key, rows),
                    result.diagnostics,
                    run.covered[key.kind],
                    run.renames,
                    args.examples,
                    path,
                )
                note = f"debmagic {result.metrics.wall:.2f}s"
                if run.perf_on:
                    note = measure_perf(
                        args, run.debmagic, run.lint_args, key, path, result, run.tag_files, input_mb, comparison
                    )
                summary = f"{key.label()}: {len(result.diagnostics)} diagnostics, {note}"
                if PROGRESS.verbose or PROGRESS.disable is not False:
                    PROGRESS.line(summary)
                else:
                    lint_bar.set_postfix_str(summary[:80])
            finally:
                lint_bar.update(1)
    lint_bar.close()
    log(
        "lint",
        f"done: {comparison.subjects} Subject(s) compared, {len(comparison.failures)} failure(s), "
        f"debmagic {comparison.seconds:.0f}s, {len(comparison.disagreements)} disagreement(s) across "
        f"{len({d.tag for d in comparison.disagreements})} Tag(s)",
    )
    return comparison


def main(argv: list[str] | None = None) -> int:
    started = time.monotonic()
    args = parse_args(argv)
    PROGRESS.disable = args.progress == "off" or (args.progress == "auto" and not sys.stderr.isatty())
    PROGRESS.verbose = args.verbose
    log("start", f"lint ecosystem run into {args.work_dir} (progress: {args.progress})")
    debmagic = build_debmagic(args)
    lint_args = args.lint_arg if args.lint_arg is not None else ["--select", "LN", "--show-overrides"]

    entries = select_sources(args)
    if "binary" in args.kinds:
        attach_binaries(entries, args)
    print_plan(entries, args.kinds)
    oracle = load_oracle(entries, args.work_dir, args.refresh_oracle)
    if args.write_package_list:
        write_package_list(args, entries)
    if args.list_only:
        return 0
    downloads, pending, download_bar = start_downloads(entries, args.work_dir, args.workers)
    log("downloads", f"{download_bar.total} file(s) queued with {args.workers} worker(s)")

    renames = canonical_tags(args.lintian_data)
    covered = covered_tags(renames)
    tag_files = lintian_tag_files(covered, args.lintian_data, args.work_dir / "perf") if args.perf != "off" else {}
    run = Run(args, debmagic, lint_args, renames, covered, tag_files, args.perf != "off")
    try:
        comparison = lint_subjects(run, entries, oracle, pending)
    finally:
        downloads.shutdown()
        download_bar.close()

    log("report", "writing report.md, report.json and the agent work packets")
    text = write_report(args, comparison, entries, debmagic, lint_args, renames)
    print(text)
    log("report", f"wrote {args.work_dir}/report.md and report.json")
    if (args.work_dir / "rules" / "index.md").exists():
        log("report", f"work packets for agents: {args.work_dir}/rules/index.md")
    log("done", f"finished in {time.monotonic() - started:.0f}s")
    differs = any(s.missed or s.extra for s in comparison.stats.values())
    return 1 if args.fail_on_diff and differs else 0


if __name__ == "__main__":
    sys.exit(main())
