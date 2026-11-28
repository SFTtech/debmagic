"""Running debmagic and lintian on a Subject: output, exit status and cost (wall, CPU, peak RSS)."""

from __future__ import annotations

import os
import re
import signal
import statistics
import subprocess
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path

from lintlib import lintian
from lintlib.ecosystem.model import Diagnostic, Metrics
from lintlib.paths import ROOT

TOOL_DEBMAGIC = "debmagic"


TOOL_LINTIAN_TAGS = "lintian (same tags)"


TOOL_LINTIAN_FULL = "lintian (default)"


SHORT_NAMES = {TOOL_DEBMAGIC: "debmagic", TOOL_LINTIAN_TAGS: "lintian/tags", TOOL_LINTIAN_FULL: "lintian/default"}


# `classification` hints are lintian bookkeeping, not diagnostics.
# `O` is an overridden Diagnostic, printed by `debmagic lint --show-overrides`.
OVERRIDDEN_SEVERITY = "overridden"


SEVERITY_LETTER = {"E": "error", "W": "warning", "I": "information", "P": "pedantic", "O": OVERRIDDEN_SEVERITY}


DIAGNOSTIC_LINE = re.compile(
    r"^(?P<sev>[EWIPO]): (?P<pkg>\S+) \((?P<kind>source|binary)\): (?P<tag>\S+) "
    r"\((?P<code>[A-Z]{2}\d{4})\)(?: (?P<context>.*))?$"
)


FINISHED_LINE = re.compile(r"^Finished in ", re.MULTILINE)


@dataclass
class Timed:
    returncode: int
    output: str
    metrics: Metrics
    timed_out: bool = False


@dataclass
class RunResult:
    diagnostics: list[Diagnostic]
    ok: bool
    metrics: Metrics
    error: str = ""


def parse_diagnostics(output: str) -> list[Diagnostic]:
    diagnostics = []
    for line in output.splitlines():
        match = DIAGNOSTIC_LINE.match(line)
        if match:
            diagnostics.append(
                Diagnostic(
                    severity=SEVERITY_LETTER[match["sev"]],
                    package=match["pkg"],
                    kind=match["kind"],
                    tag=match["tag"],
                    code=match["code"],
                    context=(match["context"] or "").strip(),
                )
            )
    return diagnostics


def timed_run(cmd: list[str], timeout: float) -> Timed:
    """Run a command, merging stderr into stdout, and measure the whole process tree with `wait4`."""
    with tempfile.TemporaryFile() as sink:
        started = time.monotonic()
        proc = subprocess.Popen(
            cmd, stdout=sink, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, start_new_session=True
        )
        timed_out = threading.Event()

        def kill() -> None:
            timed_out.set()
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

        # Blocking in wait4 (no polling) keeps the wall time free of sleep granularity.
        timer = threading.Timer(timeout, kill)
        timer.start()
        try:
            _, status, usage = os.wait4(proc.pid, 0)
            wall = time.monotonic() - started
        finally:
            timer.cancel()
        proc.returncode = os.waitstatus_to_exitcode(status)
        sink.seek(0)
        output = sink.read().decode(errors="replace")
    metrics = Metrics(wall, usage.ru_utime + usage.ru_stime, usage.ru_maxrss / 1024)  # ru_maxrss is KiB on Linux
    return Timed(proc.returncode, output, metrics, timed_out.is_set())


def run_debmagic(debmagic: Path, subject: Path | list[Path], lint_args: list[str], timeout: int) -> RunResult:
    paths = subject if isinstance(subject, list) else [subject]
    run = timed_run([str(debmagic), "lint", "--color", "never", *lint_args, *(str(path) for path in paths)], timeout)
    if run.timed_out:
        return RunResult([], False, run.metrics, f"timed out after {timeout}s")
    # Exit 1 means "found errors" as well as "crashed"; only the closing summary tells them apart.
    if not FINISHED_LINE.search(run.output):
        return RunResult([], False, run.metrics, run.output.strip()[-600:] or f"exit {run.returncode}, no output")
    return RunResult(parse_diagnostics(run.output), True, run.metrics)


def lintian_command(subject: Path, tags_file: Path | None) -> list[str]:
    # --no-cfg: ignore the user's and system's lintianrc, so every machine runs the same profile.
    # --fail-on none: lintian exits 2 for an error-level finding by default, which is the same code as a real
    # failure; with it off, any non-zero exit is a failure.
    command = ["lintian", "--no-cfg", "--fail-on", "none"]
    if tags_file is not None:
        command += ["--tags-from-file", str(tags_file)]
    return [*command, str(subject)]


def run_lintian(subject: Path, tags_file: Path | None, timeout: int) -> tuple[Metrics | None, str]:
    """Metrics of one lintian run, or (None, why). With `--fail-on none` lintian exits 0 whatever it finds."""
    run = timed_run(lintian_command(subject, tags_file), timeout)
    if run.timed_out:
        return None, f"timed out after {timeout}s"
    if run.returncode != 0:
        return None, run.output.strip()[-300:] or f"exit {run.returncode}"
    return run.metrics, ""


def lintian_tag_files(covered: dict[str, dict[str, str]], lintian_data: Path, directory: Path) -> dict[str, Path]:
    """Per Subject kind, a `--tags-from-file` file with the Tags debmagic implements and this lintian knows.

    An unknown tag name is fatal to lintian, so renamed-away or removed Tags are filtered out.
    """
    # Name-Spaced Tags (team checks) are known to lintian as `<check>/<tag>`, not by their bare name.
    known = {t.tag: t.lintian_name for t in lintian.load_tags(lintian_data).values()} if lintian_data.is_dir() else {}
    directory.mkdir(parents=True, exist_ok=True)
    files = {}
    for kind, tags in covered.items():
        path = directory / f"tags-{kind}.txt"
        path.write_text("".join(f"{known[tag]}\n" for tag in sorted(tags) if tag in known))
        files[kind] = path
    return files


def median_metrics(runs: list[Metrics]) -> Metrics:
    return Metrics(
        statistics.median(r.wall for r in runs),
        statistics.median(r.cpu for r in runs),
        statistics.median(r.rss_mb for r in runs),
    )


def tool_version(argv: list[str], lines: int = 1) -> str:
    """The first `lines` non-empty lines of what a host tool prints for its version, joined by '; ';
    'not found' if it cannot run."""
    try:
        run = subprocess.run(argv, capture_output=True, text=True, check=False, timeout=20)
    except (OSError, subprocess.TimeoutExpired):
        return "not found"
    text = [line.strip() for line in (run.stdout or run.stderr).splitlines() if line.strip()]
    return "; ".join(text[:lines]) or "unknown"


def host_tool_versions() -> dict[str, str]:
    """The host tools whose output can change the hints (LN0270 quotes groff's messages), so a report must say which
    ones produced it. The debmagic commit is the tree the binary was built from."""
    commit = subprocess.run(
        ["git", "-C", str(ROOT), "describe", "--always", "--dirty"], check=False, capture_output=True, text=True
    )
    return {
        "groff": tool_version(["groff", "--version"]),
        "man-db": tool_version(["man", "--version"]),
        "file (libmagic)": tool_version(["file", "--version"], lines=2),
        "lintian (host)": tool_version(["lintian", "--version"]),
        "debmagic commit": commit.stdout.strip() or "unknown",
    }
