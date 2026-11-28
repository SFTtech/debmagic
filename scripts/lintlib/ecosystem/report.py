"""The run's output: `report.md`, `report.json`, and one Markdown work packet per disagreeing Rule."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
from collections import Counter, defaultdict
from dataclasses import asdict
from pathlib import Path
from typing import Any

from lintlib import catalogue
from lintlib.ecosystem.compare import Comparison, Disagreement, PerfRecord
from lintlib.ecosystem.model import SourceEntry
from lintlib.ecosystem.tools import TOOL_DEBMAGIC, TOOL_LINTIAN_FULL, TOOL_LINTIAN_TAGS, host_tool_versions
from lintlib.ecosystem.udd import UDD_HOST, oracle_lintian_versions


def ratio_stats(values: list[float]) -> dict[str, float]:
    return {"median": statistics.median(values), "min": min(values), "max": max(values)}


def perf_summary(records: list[PerfRecord]) -> dict[str, dict[str, Any]]:
    """Aggregates per Subject kind and overall, over Subjects that every present tool measured.

    `speedup` is lintian's cost divided by debmagic's: 10 means debmagic needs a tenth of lintian's time.
    """
    summary: dict[str, dict[str, Any]] = {}
    for group in ("source", "binary", "all"):
        pool = [r for r in records if group in ("all", r.kind)]
        tools = [
            t for t in (TOOL_DEBMAGIC, TOOL_LINTIAN_TAGS, TOOL_LINTIAN_FULL) if pool and all(t in r.runs for r in pool)
        ]
        if not pool or TOOL_DEBMAGIC not in tools:
            continue
        per_tool: dict[str, dict[str, float]] = {}
        for tool in tools:
            runs = [r.runs[tool] for r in pool]
            per_tool[tool] = {
                "wall_total": sum(m.wall for m in runs),
                "wall_median": statistics.median(m.wall for m in runs),
                "cpu_total": sum(m.cpu for m in runs),
                "rss_median": statistics.median(m.rss_mb for m in runs),
                "rss_max": max(m.rss_mb for m in runs),
            }
        speedups: dict[str, dict[str, object]] = {}
        for tool in tools:
            if tool == TOOL_DEBMAGIC:
                continue
            ratios = [r.runs[tool].wall / max(r.runs[TOOL_DEBMAGIC].wall, 1e-9) for r in pool]
            speedups[tool] = {
                "wall_total": per_tool[tool]["wall_total"] / max(per_tool[TOOL_DEBMAGIC]["wall_total"], 1e-9),
                "cpu_total": per_tool[tool]["cpu_total"] / max(per_tool[TOOL_DEBMAGIC]["cpu_total"], 1e-9),
                "per_subject": ratio_stats(ratios),
            }
        summary[group] = {"subjects": len(pool), "tools": per_tool, "speedup": speedups}
    return summary


def render_perf(comparison: Comparison, summary: dict[str, dict[str, Any]], worst: int) -> list[str]:
    if not summary:
        return []
    lines = ["", "## Performance: debmagic vs lintian", ""]
    for group, data in summary.items():
        lines += [
            f"### {group} Subjects ({data['subjects']})",
            "",
            "| tool | wall total | wall median | CPU total | peak RSS median / max |",
            "| --- | ---: | ---: | ---: | ---: |",
        ]
        tools: dict[str, dict[str, float]] = data["tools"]
        for tool, m in tools.items():
            lines.append(
                f"| {tool} | {m['wall_total']:.1f}s | {m['wall_median']:.2f}s | {m['cpu_total']:.1f}s | "
                f"{m['rss_median']:.0f} / {m['rss_max']:.0f} MB |"
            )
        speedups: dict[str, dict[str, object]] = data["speedup"]
        lines.append("")
        for tool, sp in speedups.items():
            per: dict[str, float] = sp["per_subject"]
            lines.append(
                f"- debmagic vs {tool}: {sp['wall_total']:.1f}x less wall time in total, "
                f"{sp['cpu_total']:.1f}x less CPU; per Subject median {per['median']:.1f}x "
                f"(range {per['min']:.1f}x to {per['max']:.1f}x)"
            )
        lines.append("")

    # The Subjects where debmagic is relatively slowest: where a regression or a missing fast path would hide.
    reference = TOOL_LINTIAN_TAGS if any(TOOL_LINTIAN_TAGS in r.runs for r in comparison.perf) else TOOL_LINTIAN_FULL
    complete = [r for r in comparison.perf if TOOL_DEBMAGIC in r.runs and reference in r.runs]
    ranked = sorted(complete, key=lambda r: r.runs[reference].wall / max(r.runs[TOOL_DEBMAGIC].wall, 1e-9))
    if ranked:
        lines += [
            f"### Subjects where debmagic is relatively slowest (vs {reference})",
            "",
            "| Subject | input | debmagic | lintian | speedup |",
            "| --- | ---: | ---: | ---: | ---: |",
        ]
        for r in ranked[:worst]:
            d, other = r.runs[TOOL_DEBMAGIC], r.runs[reference]
            lines.append(
                f"| {r.label} | {r.input_mb:.1f} MB | {d.wall:.2f}s | {other.wall:.2f}s | "
                f"{other.wall / max(d.wall, 1e-9):.1f}x |"
            )
    if comparison.perf_failures:
        lines += ["", "### Perf runs excluded (tool failed)", ""]
        lines += [f"- {label} [{tool}]: {message}" for label, tool, message in comparison.perf_failures]
    return lines


def pct(part: int, whole: int) -> str:
    return "n/a" if whole == 0 else f"{100 * part / whole:.0f}%"


def render(comparison: Comparison, meta: dict[str, object], top_uncovered: int, top_slow: int = 5) -> str:
    lines = ["# debmagic lint ecosystem report", ""]
    lines += [f"- {key}: {value}" for key, value in meta.items()]
    stats = sorted(comparison.stats.values(), key=lambda s: (-(s.missed + s.extra), s.tag))
    total = Counter()
    for s in stats:
        total.update(match=s.match, missed=s.missed, extra=s.extra, unapplied=s.unapplied, overridden=s.overridden)
    lines += [
        "",
        f"Subjects compared: {comparison.subjects}; debmagic time {comparison.seconds:.0f}s; "
        f"native (DM) diagnostics ignored: {comparison.native_diagnostics}",
        f"Covered Tag x Subject hits: match {total['match']}, missed {total['missed']}, extra {total['extra']} "
        f"(override not applied {total['unapplied']}), overridden on both sides {total['overridden']}",
        f"Recall {pct(total['match'], total['match'] + total['missed'])}, "
        f"precision {pct(total['match'], total['match'] + total['extra'])}",
        "",
        "## Covered Tags",
        "",
        "| Tag | Code | match | missed | extra | unapplied | overridden (both) | contexts matched |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for s in stats:
        lines.append(
            f"| {s.tag} | {s.code} | {s.match} | {s.missed} | {s.extra} | {s.unapplied} | {s.overridden} | "
            f"{s.instances_matched}/{s.instances_oracle} (debmagic {s.instances_debmagic}) |"
        )

    disagreements = [s for s in stats if s.examples or s.severity_mismatch]
    if disagreements:
        lines += ["", "## Disagreements", ""]
        for s in disagreements:
            lines.append(f"### {s.tag} ({s.code})")
            for bucket, items in s.examples.items():
                lines += [f"- {bucket}:"] + [f"  - {item}" for item in items]
            for (oracle_type, ours), count in s.severity_mismatch.items():
                lines.append(f"- severity: lintian {oracle_type}, debmagic {ours} ({count} Subjects)")

    ranked = sorted(comparison.uncovered.values(), key=lambda u: (-u.subjects, u.tag))
    lines += [
        "",
        f"## Uncovered Tags (top {top_uncovered} by Subjects carrying them)",
        "",
        "| Tag | lintian type | Subjects | hints |",
        "| --- | --- | ---: | ---: |",
    ]
    lines += [f"| {u.tag} | {u.tag_type} | {u.subjects} | {u.instances} |" for u in ranked[:top_uncovered]]
    lines.append(f"\n{len(ranked)} distinct uncovered Tags in total.")

    lines += render_perf(comparison, perf_summary(comparison.perf), top_slow)

    if comparison.failures:
        lines += ["", "## debmagic failures (excluded from the numbers above)", ""]
        lines += [f"- {label}: {message}" for label, message in comparison.failures]
    return "\n".join(lines) + "\n"


def report_json(comparison: Comparison, host_tools: dict[str, str]) -> dict[str, Any]:
    return {
        "host_tools": host_tools,
        "subjects": comparison.subjects,
        "failures": comparison.failures,
        "tags": {
            s.tag: {
                "code": s.code,
                "match": s.match,
                "missed": s.missed,
                "extra": s.extra,
                "unapplied": s.unapplied,
                "overridden": s.overridden,
                "contexts": [s.instances_matched, s.instances_oracle, s.instances_debmagic],
                "examples": s.examples,
            }
            for s in comparison.stats.values()
        },
        "uncovered": [asdict(u) for u in comparison.uncovered.values()],
        "disagreements": [asdict(d) for d in comparison.disagreements],
        "perf": {
            "summary": perf_summary(comparison.perf),
            "subjects": [asdict(r) for r in comparison.perf],
            "failures": comparison.perf_failures,
        },
    }


def rule_paths(renames: dict[str, str]) -> dict[str, str]:
    """Tag -> Rule source path, from the Rust Rule catalogue (empty when lintian does not know the Tag)."""
    return {renames.get(rule.tag, rule.tag): rule.path for rule in catalogue.load_rules()}


def disagreement_packets(comparison: Comparison, renames: dict[str, str]) -> dict[str, str]:
    """One Markdown packet per Tag with a disagreement, plus an `index.md` ranking them.

    A packet is self-contained: what the Rule is, how much it disagrees, and every affected Subject
    with the artifact path and hint lines, so an agent needs no other file to reproduce and fix it.
    """
    paths = rule_paths(renames)
    by_tag: dict[str, list[Disagreement]] = defaultdict(list)
    for record in comparison.disagreements:
        by_tag[record.tag].append(record)
    ordered = sorted(
        by_tag.items(),
        key=lambda item: (-len({(r.subject, r.bucket) for r in item[1]}), item[0]),
    )
    packets: dict[str, str] = {}
    index = [
        "# Ecosystem work packets",
        "",
        "One packet per Rule with a disagreement against the UDD lintian oracle. Fix the Rule,",
        "rerun its Subject with the command in the packet, then re-run the ecosystem suite.",
        "",
        "| Tag | Code | Rule | Subjects | missed | extra | context | severity |",
        "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for tag, records in ordered:
        code = next((r.code for r in records if r.code), "")
        subjects = {r.subject for r in records}
        buckets = Counter(r.bucket for r in records)
        name = f"{code or 'no-code'}_{tag}.md"
        rel = f"rules/{name}"
        packets[name] = render_packet(tag, code, records, paths.get(tag, ""), rel)
        index.append(
            f"| {tag} | {code or '?'} | {f'`{paths[tag]}`' if tag in paths else '?'} | {len(subjects)} | "
            f"{buckets['missed']} | {buckets['extra']} | {buckets['context']} | {buckets['severity']} |"
        )
    if packets:
        packets["index.md"] = "\n".join(index) + "\n"
    return packets


def source_of(path: str) -> str:
    """The source package of an archive Subject path (`<work-dir>/archive/<source>_<version>/<file>`)."""
    return Path(path).parent.name.split("_", 1)[0] if path else ""


def render_packet(tag: str, code: str, records: list[Disagreement], rule_path: str, rel: str) -> str:
    subjects = {r.subject for r in records}
    buckets = Counter(r.bucket for r in records)
    sources = sorted({source for r in records if (source := source_of(r.path))})
    lines = [
        f"# {tag} ({code or 'no code'})",
        "",
        f"- Rule: {f'`{rule_path}`' if rule_path else 'not in the Rule catalogue'}",
        f"- Disagreements: {len(subjects)} Subjects; missed {buckets['missed']}, extra {buckets['extra']} "
        f"(override not applied {sum(r.note.startswith('override not applied') for r in records)}), "
        f"context {buckets['context']}, severity {buckets['severity']}",
        "- Oracle: UDD `lintian_results` (what tracker.debian.org reports); see the parent `report.md`",
        f"- Packet: `{rel}`",
        "- Closure: the Rule's native tests cover the new behaviour, `just lint-parity` is unchanged, "
        "and the Subject below no longer disagrees (an `override not applied` extra is the override pass, "
        "not the Rule)",
        "",
        "## Reproduce",
        "",
    ]
    for subject, path in sorted({(r.subject, r.path) for r in records if r.path}):
        lines.append(f"- `{subject}`: `debmagic lint --select {code or 'LN'} {path}`")
    if sources:
        lines += [
            "",
            "Re-run the comparison after the fix (its cache is warm):",
            "",
            "```shell",
            f"just lint-ecosystem --packages {' '.join(sources)} --perf off",
            "```",
        ]
    lines += ["", "## Subjects", ""]
    grouped: dict[str, list[Disagreement]] = defaultdict(list)
    for record in records:
        grouped[record.subject].append(record)
    for subject in sorted(grouped):
        lines += [f"### {subject}", ""]
        for record in grouped[subject]:
            if record.path:
                lines.append(f"- artifact: `{record.path}`")
            if record.bucket == "severity":
                lines.append(f"- severity: {record.note}")
                continue
            if record.note and record.bucket != "severity":
                lines.append(f"- note: {record.note}")
            if record.lintian:
                label = "lintian only" if record.bucket == "context" else "lintian"
                lines.append(f"- {label}:")
                lines += [f"  - {hint}" for hint in record.lintian]
            if record.debmagic:
                label = "debmagic only" if record.bucket == "context" else "debmagic"
                lines.append(f"- {label}:")
                lines += [f"  - {hint}" for hint in record.debmagic]
        lines.append("")
    return "\n".join(lines) + "\n"


def write_report(
    args: argparse.Namespace,
    comparison: Comparison,
    entries: list[SourceEntry],
    debmagic: Path,
    lint_args: list[str],
    renames: dict[str, str],
) -> str:
    meta: dict[str, object] = {
        "release": args.release,
        "lintian (oracle)": ", ".join(oracle_lintian_versions(entries, args.work_dir)) or "unknown",
        "oracle": f"UDD lintian_results via {UDD_HOST} (what tracker.debian.org links to)",
        "debmagic lint args": " ".join(lint_args),
        "debmagic binary": f"{debmagic} ({args.profile} profile)",
        "source packages": ", ".join(e.source for e in entries) if len(entries) <= 40 else len(entries),
    }
    host_tools = host_tool_versions()
    meta.update({f"host {name}": version for name, version in host_tools.items()})
    if args.perf != "off":
        installed = subprocess.run(["lintian", "--version"], capture_output=True, text=True, check=False).stdout.strip()
        meta["perf"] = f"{args.perf}, {args.perf_repeat} run(s) per tool, {os.cpu_count()} CPUs, {installed}"
        if args.profile == "debug":
            meta["perf warning"] = "debug build: debmagic timings are not representative"
    packets = disagreement_packets(comparison, renames)
    if packets:
        meta["work packets (agents)"] = f"{len(packets) - 1} Rules, see rules/index.md"
    args.work_dir.mkdir(parents=True, exist_ok=True)
    (args.work_dir / "report.json").write_text(json.dumps(report_json(comparison, host_tools), indent=2))
    text = render(comparison, meta, args.top_uncovered, args.top_slow)
    (args.work_dir / "report.md").write_text(text)
    packet_dir = args.work_dir / "rules"
    if packet_dir.is_dir():
        shutil.rmtree(packet_dir)  # stale packets from an earlier run would look like current failures
    for name, body in packets.items():
        destination = packet_dir / name
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_text(body)
    return text
