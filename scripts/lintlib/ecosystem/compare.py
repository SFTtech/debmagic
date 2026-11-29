"""Judging one Subject: debmagic's Diagnostics against the oracle's lintian hints, Tag by Tag."""

from __future__ import annotations

import gzip
import re
import subprocess
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from pathlib import Path

from lintlib import catalogue, lintian
from lintlib.ecosystem.model import Diagnostic, Metrics, OracleRow, SubjectKey
from lintlib.ecosystem.tools import OVERRIDDEN_SEVERITY
from lintlib.ecosystem.udd import ORACLE_INFO_LIMIT

# lintian tag types that are visible output, versus ones lintian hides on purpose.
VISIBLE_TYPES = frozenset({"error", "warning", "information", "pedantic", "experimental"})


SUPPRESSED_TYPES = frozenset({"overridden", "masked"})

# Tags whose Extra names one file of the Debian diff, with ` and N more` for the rest. lintian takes the
# first key of a Perl hash, which changes from run to run, so two runs of lintian name different files for
# the same Subject. For these Tags a context pair is equal when the counts match and both named files are
# in the diff's non-debian/ set (see `named_file_equivalent`).
NAMED_FILE_TAGS = frozenset({"direct-changes-in-diff-but-no-patch-system", "patch-system-but-direct-changes-in-diff"})
NAMED_EXTRA = re.compile(r"(.+) and (\d+) more")


@dataclass
class TagStats:
    tag: str
    code: str = ""
    match: int = 0
    missed: int = 0
    extra: int = 0
    unapplied: int = 0  # the `extra` ones where lintian suppresses the Tag by an override
    overridden: int = 0  # both sides suppress the Tag by an override
    instances_oracle: int = 0
    instances_debmagic: int = 0
    instances_matched: int = 0
    severity_mismatch: Counter[tuple[str, str]] = field(default_factory=Counter)
    examples: dict[str, list[str]] = field(default_factory=lambda: defaultdict(list))

    def note(self, bucket: str, text: str, limit: int) -> None:
        if len(self.examples[bucket]) < limit:
            self.examples[bucket].append(text)


@dataclass
class Uncovered:
    tag: str
    tag_type: str
    subjects: int = 0
    instances: int = 0


@dataclass(frozen=True)
class Disagreement:
    """One Tag's disagreement on one Subject, kept in full so a packet can be handed to an agent.

    `examples` on `TagStats` stays a truncated, human-readable sample for `report.md`; this is the
    complete record, with the artifact path needed to reproduce the run.
    """

    tag: str
    code: str
    bucket: str  # missed | extra | context | severity
    subject: str  # SubjectKey.label()
    kind: str
    path: str
    lintian: tuple[str, ...] = ()
    debmagic: tuple[str, ...] = ()
    note: str = ""


@dataclass
class PerfRecord:
    """One Subject measured with every enabled tool; only complete records enter the aggregates."""

    label: str
    kind: str
    input_mb: float
    runs: dict[str, Metrics]


@dataclass
class Comparison:
    stats: dict[str, TagStats] = field(default_factory=dict)
    uncovered: dict[str, Uncovered] = field(default_factory=dict)
    subjects: int = 0
    failures: list[tuple[str, str]] = field(default_factory=list)
    native_diagnostics: int = 0
    seconds: float = 0.0
    perf: list[PerfRecord] = field(default_factory=list)
    perf_failures: list[tuple[str, str, str]] = field(default_factory=list)
    disagreements: list[Disagreement] = field(default_factory=list)

    def note_disagreement(self, record: Disagreement) -> None:
        self.disagreements.append(record)


def canonical_tags(lintian_data: Path) -> dict[str, str]:
    """Old tag name -> current name, from the installed lintian's catalogue (empty if unavailable).

    Name-Spaced Tags (team checks) reach UDD as `<check>/<tag>` while debmagic reports the bare name, so the
    spaced name folds onto the bare one too."""
    if not lintian_data.is_dir():
        return {}
    tags = lintian.load_tags(lintian_data).values()
    renames = {old: tag.tag for tag in tags for old in tag.renamed_from}
    renames.update({tag.lintian_name: tag.tag for tag in tags if tag.lintian_name != tag.tag})
    return renames


def covered_tags(renames: dict[str, str]) -> dict[str, dict[str, str]]:
    """Tag -> Rule code for each Subject kind, from the Rust Rule catalogue.

    Every Applicability is kept, not only the `source` / `binary` Subjects this suite lints: the
    `changes`, `buildinfo` and `group` Rules share Tags with them and must not break the catalogue.
    """
    covered: dict[str, dict[str, str]] = defaultdict(dict)
    for rule in catalogue.load_rules():
        for kind in rule.kinds:
            covered[kind][renames.get(rule.tag, rule.tag)] = rule.code
    return dict(covered)


def subject_oracle(key: SubjectKey, rows: list[OracleRow]) -> list[OracleRow]:
    if key.kind == "source":
        return [r for r in rows if not r.package]
    return [
        r
        for r in rows
        if r.package == key.name and r.package_version == key.version and r.architecture == key.architecture
    ]


def resolve_truncated(oracle: Counter[str], ours: Counter[str], truncated: Counter[str]) -> None:
    """Replace each oracle text that UDD cut at ORACLE_INFO_LIMIT with the debmagic text it is a prefix of.

    The cut lands anywhere, mid-word included, so a prefix match is all the oracle can confirm. Each debmagic
    text absorbs at most as many cut rows as it has copies left over after the exact matches."""
    spare = ours - oracle
    for text, count in truncated.items():
        for _ in range(count):
            full = next((t for t in sorted(spare) if spare[t] > 0 and t.startswith(text)), None)
            if full is None:
                break
            spare[full] -= 1
            oracle[text] -= 1
            oracle[full] += 1
    oracle += Counter()  # drop the zero counts


def compare_subject(
    comparison: Comparison,
    key: SubjectKey,
    oracle_rows: list[OracleRow],
    diagnostics: list[Diagnostic],
    covered: dict[str, str],
    renames: dict[str, str],
    example_limit: int,
    path: Path | None = None,
) -> None:
    visible: dict[str, Counter[str]] = defaultdict(Counter)
    visible_types: dict[str, set[str]] = defaultdict(set)
    suppressed: set[str] = set()
    truncated: dict[str, Counter[str]] = defaultdict(Counter)
    for row in oracle_rows:
        tag = renames.get(row.tag, row.tag)
        if row.tag_type in VISIBLE_TYPES:
            text = " ".join(row.information.split())
            visible[tag][text] += 1
            if len(row.information) >= ORACLE_INFO_LIMIT:
                truncated[tag][text] += 1
            visible_types[tag].add(row.tag_type)
        elif row.tag_type in SUPPRESSED_TYPES:
            suppressed.add(tag)

    actual: dict[str, Counter[str]] = defaultdict(Counter)
    overridden: dict[str, Counter[str]] = defaultdict(Counter)
    actual_severity: dict[str, set[str]] = defaultdict(set)
    codes: dict[str, str] = {}
    for diag in diagnostics:
        if diag.code.startswith("DM"):
            comparison.native_diagnostics += 1
            continue
        tag = renames.get(diag.tag, diag.tag)
        codes[tag] = diag.code
        text = " ".join(diag.context.split())
        if diag.severity == OVERRIDDEN_SEVERITY:
            overridden[tag][text] += 1
        else:
            actual[tag][text] += 1
            actual_severity[tag].add(diag.severity)

    for tag, texts in visible.items():
        resolve_truncated(texts, actual.get(tag, Counter()) + overridden.get(tag, Counter()), truncated[tag])

    judge_tags(
        comparison,
        key,
        str(path) if path is not None else "",
        Tags(visible, visible_types, suppressed, actual, overridden, actual_severity, codes),
        covered,
        example_limit,
    )


@dataclass(frozen=True)
class Tags:
    """One Subject's Tag views: what lintian says (visible and suppressed), what debmagic said (plain and
    overridden), their types and the Rule codes."""

    visible: dict[str, Counter[str]]
    visible_types: dict[str, set[str]]
    suppressed: set[str]
    actual: dict[str, Counter[str]]
    overridden: dict[str, Counter[str]]
    actual_severity: dict[str, set[str]]
    codes: dict[str, str]


def judge_tags(
    comparison: Comparison,
    key: SubjectKey,
    artifact: str,
    tags: Tags,
    covered: dict[str, str],
    example_limit: int,
) -> None:
    """Bucket one Subject's Tags and keep every disagreement in full for the agent packets.

    Each Tag is judged on two questions: does lintian show it, and does debmagic show it (plain) or hide
    it (overridden). Lintian's suppressed hints are the ones an override silenced there.
    """
    visible, visible_types, suppressed = tags.visible, tags.visible_types, tags.suppressed
    actual, overridden, codes = tags.actual, tags.overridden, tags.codes
    for tag in set(visible) | set(actual) | set(overridden) | suppressed:
        if tag not in covered and tag not in actual and tag not in overridden:
            if tag in visible:
                row = comparison.uncovered.setdefault(tag, Uncovered(tag, "/".join(sorted(visible_types[tag]))))
                row.subjects += 1
                row.instances += sum(visible[tag].values())
            continue
        stats = comparison.stats.setdefault(tag, TagStats(tag, covered.get(tag, codes.get(tag, ""))))
        label = key.label()
        in_oracle, in_actual = tag in visible, tag in actual
        hidden_here = tag in overridden
        if in_oracle and in_actual:
            judge_match(comparison, stats, key, artifact, label, tags, tag, example_limit)
        elif in_oracle:
            stats.missed += 1
            stats.instances_oracle += sum(visible[tag].values())
            why = " (debmagic suppressed it with an override)" if hidden_here else ""
            stats.note("missed", f"{label}: {sorted(visible[tag].elements())[:3]}{why}", example_limit)
            comparison.note_disagreement(
                Disagreement(
                    tag,
                    stats.code,
                    "missed",
                    label,
                    key.kind,
                    artifact,
                    lintian=tuple(sorted(visible[tag].elements())),
                    note="debmagic suppressed it with an override" if hidden_here else "",
                )
            )
        elif in_actual:
            stats.extra += 1
            stats.instances_debmagic += sum(actual[tag].values())
            unapplied = tag in suppressed
            if unapplied:
                stats.unapplied += 1
            note = "override not applied: lintian suppresses this Tag here" if unapplied else ""
            stats.note(
                "extra",
                f"{label}: {sorted(actual[tag].elements())[:3]}" + (f" ({note})" if note else ""),
                example_limit,
            )
            comparison.note_disagreement(
                Disagreement(
                    tag,
                    stats.code,
                    "extra",
                    label,
                    key.kind,
                    artifact,
                    debmagic=tuple(sorted(actual[tag].elements())),
                    note=note,
                )
            )
        elif tag in suppressed and hidden_here:
            stats.overridden += 1
        elif hidden_here:
            # Hidden by an override in debmagic, with no hint from lintian at all: a false positive that the
            # override hides from the user, so it still counts against the Rule.
            stats.extra += 1
            stats.instances_debmagic += sum(overridden[tag].values())
            hidden = sorted(overridden[tag].elements())[:3]
            stats.note("extra", f"{label}: {hidden} (hidden by an override)", example_limit)
            comparison.note_disagreement(
                Disagreement(
                    tag,
                    stats.code,
                    "extra",
                    label,
                    key.kind,
                    artifact,
                    debmagic=tuple(sorted(overridden[tag].elements())),
                    note="hidden by an override; lintian has no hint",
                )
            )


def diff_direct_changes(artifact: str, key: SubjectKey) -> set[str]:
    """The files outside debian/ that the Debian diff beside a source Subject changes.

    Read as lintian does: `gunzip` the `<name>_<version>.diff.gz` (epoch dropped) that sits next to the
    `.dsc`, run `diffstat -p1`, and keep the names that are not under debian/. Empty when there is no diff,
    or it cannot be read."""
    if not artifact or key.kind != "source":
        return set()
    diff = Path(artifact).parent / f"{key.name}_{re.sub(r'^[0-9]+:', '', key.version)}.diff.gz"
    if not diff.is_file():
        return set()
    try:
        with gzip.open(diff, "rb") as handle:
            text = handle.read()
    except (OSError, EOFError):
        return set()
    run = subprocess.run(["diffstat", "-p1"], input=text, capture_output=True, check=False)
    if run.returncode != 0:
        return set()
    names = set()
    for line in run.stdout.decode("utf-8", "replace").splitlines():
        if "|" not in line:
            continue
        name = line.rsplit("|", 1)[0].strip()
        if name and not name.startswith("debian/"):
            names.add(name)
    return names


def named_file_equivalent(lintian_texts: Counter[str], debmagic_texts: Counter[str], members: set[str]) -> bool:
    """Whether two Extras of a NAMED_FILE_TAGS Tag differ only in which diff file they name.

    Each text is `<file>` or `<file> and N more`. The pairs are equal when, for every Extra, the count of
    more files matches and the named file is one of `members` on both sides."""
    if not members:
        return False

    def shape(texts: Counter[str]) -> list[int] | None:
        counts = []
        for text, copies in texts.items():
            match = NAMED_EXTRA.fullmatch(text)
            name, more = (match.group(1), int(match.group(2))) if match else (text, 0)
            if name not in members:
                return None
            counts.extend([more] * copies)
        return sorted(counts)

    left, right = shape(lintian_texts), shape(debmagic_texts)
    return left is not None and left == right


def judge_match(
    comparison: Comparison,
    stats: TagStats,
    key: SubjectKey,
    artifact: str,
    label: str,
    tags: Tags,
    tag: str,
    example_limit: int,
) -> None:
    """A Tag both sides show: compare the contexts and the severity."""
    visible, actual = tags.visible, tags.actual
    stats.match += 1
    same = visible[tag] == actual[tag] or (
        tag in NAMED_FILE_TAGS and named_file_equivalent(visible[tag], actual[tag], diff_direct_changes(artifact, key))
    )
    both = visible[tag] if same else visible[tag] & actual[tag]
    stats.instances_oracle += sum(visible[tag].values())
    stats.instances_debmagic += sum(actual[tag].values())
    stats.instances_matched += sum(both.values())
    if not same:
        only_oracle = sorted((visible[tag] - actual[tag]).elements())
        only_debmagic = sorted((actual[tag] - visible[tag]).elements())
        stats.note(
            "context",
            f"{label}: lintian only {only_oracle[:3]}, debmagic only {only_debmagic[:3]}",
            example_limit,
        )
        comparison.note_disagreement(
            Disagreement(
                tag, stats.code, "context", label, key.kind, artifact, tuple(only_oracle), tuple(only_debmagic)
            )
        )
    if not tags.actual_severity[tag] & tags.visible_types[tag] and "experimental" not in tags.visible_types[tag]:
        lintian_type = "/".join(sorted(tags.visible_types[tag]))
        ours = "/".join(sorted(tags.actual_severity[tag]))
        stats.severity_mismatch[(lintian_type, ours)] += 1
        comparison.note_disagreement(
            Disagreement(
                tag,
                stats.code,
                "severity",
                label,
                key.kind,
                artifact,
                note=f"lintian {lintian_type}, debmagic {ours}",
            )
        )
