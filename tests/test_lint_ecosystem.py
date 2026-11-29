"""Offline tests for the ecosystem comparison: `O:` parsing, the override buckets, and pinned package lists.

No network, no UDD, no lintian: the oracle rows and debmagic output are synthetic. They pin the rules the
comparison is judged by, so a change to the override pass's output format shows up here first.
"""

import gzip
import json
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))

from lintlib.ecosystem import compare, model, report, tools, udd

KEY = model.SubjectKey("source", "hello", "2.10-5")
NAMED_TAG = "direct-changes-in-diff-but-no-patch-system"


def oracle(tag: str, tag_type: str, information: str = "[debian/control:3]") -> model.OracleRow:
    return model.OracleRow("", "", "", tag_type, tag, information)


def diag(
    tag: str, severity: str = "warning", context: str = "[debian/control:3]", code: str = "LN0001"
) -> model.Diagnostic:
    return model.Diagnostic(severity, "", "source", tag, code, context)


def judge(
    rows: list[model.OracleRow], diags: list[model.Diagnostic], covered: dict[str, str] | None = None
) -> compare.Comparison:
    comparison = compare.Comparison()
    compare.compare_subject(
        comparison,
        KEY,
        rows,
        diags,
        covered if covered is not None else {"a-tag": "LN0001", "b-tag": "LN0002", "c-tag": "LN0003"},
        {},
        example_limit=3,
    )
    return comparison


def test_parse_diagnostics_reads_overridden_lines_and_skips_justification() -> None:
    output = (
        "E: hello (source): a-tag (LN0001) [debian/control:3]\n"
        "N: Justification: this is a known false positive\n"
        "O: hello (source): b-tag (LN0002) [debian/rules]\n"
        "I: hello (source): c-tag (LN0003)\n"
        "\n"
        "Finished in 0.10 seconds\n"
    )
    found = tools.parse_diagnostics(output)
    assert [(d.severity, d.tag) for d in found] == [
        ("error", "a-tag"),
        ("overridden", "b-tag"),
        ("information", "c-tag"),
    ]
    assert found[1].context == "[debian/rules]"


def test_overridden_on_both_sides_is_counted_not_judged() -> None:
    comparison = judge([oracle("a-tag", "overridden")], [diag("a-tag", "overridden", code="LN0001")])
    stats = comparison.stats["a-tag"]
    assert (stats.overridden, stats.match, stats.missed, stats.extra, stats.unapplied) == (1, 0, 0, 0, 0)
    assert not comparison.disagreements


def test_lintian_overrides_but_debmagic_reports_normally_is_unapplied() -> None:
    comparison = judge([oracle("a-tag", "masked")], [diag("a-tag")])
    stats = comparison.stats["a-tag"]
    assert (stats.extra, stats.unapplied, stats.overridden) == (1, 1, 0)
    [record] = comparison.disagreements
    assert (record.bucket, record.note) == ("extra", "override not applied: lintian suppresses this Tag here")


def test_debmagic_overrides_what_lintian_reports_is_missed() -> None:
    comparison = judge([oracle("a-tag", "warning")], [diag("a-tag", "overridden")])
    stats = comparison.stats["a-tag"]
    assert (stats.missed, stats.match, stats.extra) == (1, 0, 0)
    [record] = comparison.disagreements
    assert record.bucket == "missed"
    assert "suppressed" in record.note


def test_hidden_only_by_debmagic_without_lintian_hint_is_an_extra() -> None:
    comparison = judge([], [diag("a-tag", "overridden")])
    stats = comparison.stats["a-tag"]
    assert (stats.extra, stats.unapplied, stats.overridden) == (1, 0, 0)
    assert comparison.disagreements[0].note == "hidden by an override; lintian has no hint"


def test_both_visible_is_a_match_with_context_check() -> None:
    comparison = judge([oracle("a-tag", "warning", "[debian/control:3]")], [diag("a-tag", "warning", "[debian/rules]")])
    stats = comparison.stats["a-tag"]
    assert (stats.match, stats.missed, stats.extra) == (1, 0, 0)
    assert [r.bucket for r in comparison.disagreements] == ["context"]


def test_plain_extra_without_any_override_is_not_unapplied() -> None:
    comparison = judge([], [diag("a-tag")])
    stats = comparison.stats["a-tag"]
    assert (stats.extra, stats.unapplied) == (1, 0)
    assert comparison.disagreements[0].note == ""


def test_uncovered_suppressed_tag_stays_out_of_the_comparison() -> None:
    comparison = judge([oracle("z-tag", "overridden")], [], covered={"a-tag": "LN0001"})
    assert not comparison.stats
    assert not comparison.uncovered


def test_debmagic_overridden_uncovered_tag_is_still_judged() -> None:
    comparison = judge([], [diag("z-tag", "overridden", code="LN9999")], covered={"a-tag": "LN0001"})
    assert comparison.stats["z-tag"].extra == 1


def test_read_package_list_skips_comments_and_keeps_versions(tmp_path: Path) -> None:
    listing = tmp_path / "list.txt"
    listing.write_text("# header\n\nsamba 2:4.25.1+dfsg-1  # pinned\nhello\nhello\n", encoding="utf-8")
    assert udd.read_package_list(listing) == [("samba", "2:4.25.1+dfsg-1"), ("hello", "")]


@pytest.mark.parametrize("body", ["a b c\n", "bad;name 1.0\n", "# only a comment\n"])
def test_read_package_list_refuses_malformed_lines(tmp_path: Path, body: str) -> None:
    listing = tmp_path / "list.txt"
    listing.write_text(body, encoding="utf-8")
    with pytest.raises(SystemExit):
        udd.read_package_list(listing)


def test_pins_filter_mixes_names_and_pairs() -> None:
    sql = udd.pins_filter([("hello", ""), ("samba", "2:4.25.1+dfsg-1")])
    assert sql == "(s.source in ('hello') or (s.source, s.version) in (('samba', '2:4.25.1+dfsg-1')))"


def test_udd_lookups_pin_the_oracle_lintian_version(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    # Without the lintian_version predicate the (source, version) probes cannot use lintian_results_idx.
    sent: list[str] = []
    monkeypatch.setattr(udd, "udd_query", lambda sql: sent.append(sql) or [])
    udd.query_sources("sid", [udd.pins_filter([("samba", "2:4.25.1+dfsg-1")])])
    assert "l.lintian_version = (select max(lintian_version) from lintian_results) and l.source = s.source" in sent[0]
    assert "and ((s.source, s.version) in (('samba', '2:4.25.1+dfsg-1')))" in sent[0]

    entries = [model.SourceEntry("samba", "2:4.25.1+dfsg-1", "main", [])]
    udd.load_oracle(entries, tmp_path, refresh=True)
    assert "from lintian_results where lintian_version = (select max(lintian_version) from lintian_results)" in sent[1]
    assert "(source, version) in (('samba', '2:4.25.1+dfsg-1'))" in sent[1]


def test_pin_matches_by_version_or_any_version() -> None:
    entry = model.SourceEntry("samba", "2:4.25.1+dfsg-1", "main", [])
    assert udd.pin_matches(("samba", ""), entry)
    assert udd.pin_matches(("samba", "2:4.25.1+dfsg-1"), entry)
    assert not udd.pin_matches(("samba", "2:4.24.0-1"), entry)


def test_write_package_list_round_trips_with_header(tmp_path: Path) -> None:
    work = tmp_path / "work"
    (work / "oracle").mkdir(parents=True)
    (work / "oracle" / "hello_2.10-5.json").write_text('{"lintian": ["2.144.0"], "rows": []}', encoding="utf-8")
    entries = [
        model.SourceEntry("samba", "2:4.25.1+dfsg-1", "main", []),
        model.SourceEntry("hello", "2.10-5", "main", []),
    ]
    target = tmp_path / "pinned.txt"
    args = type(
        "Args",
        (),
        {
            "work_dir": work,
            "write_package_list": target,
            "release": "sid",
            "max_source_mb": 30,
            "packages": None,
            "all": False,
            "package_list": None,
            "sample": 2,
            "seed": "20261123",
            "pool": "key",
        },
    )()
    udd.write_package_list(args, entries)
    text = target.read_text(encoding="utf-8")
    assert "oracle lintian 2.144.0" in text
    assert "--sample 2 --seed 20261123 --pool key" in text
    assert udd.read_package_list(target) == [("hello", "2.10-5"), ("samba", "2:4.25.1+dfsg-1")]


def row(tag: str, information: str = "[debian/control:3]", **fields: str) -> model.OracleRow:
    base = {"package": "", "package_version": "", "architecture": "source", "tag_type": "warning", **fields}
    return model.OracleRow(
        base["package"], base["package_version"], base["architecture"], base["tag_type"], tag, information
    )


def test_exact_repeated_oracle_rows_count_once_and_keep_order() -> None:
    # Lintian emits each hint once per package; a repeated row with every field equal is a snapshot artefact.
    first, second = row("a-tag"), row("b-tag")
    assert udd.dedupe_oracle_rows([first, first, second, first]) == [first, second]


def test_repeated_tag_with_different_information_is_kept() -> None:
    # One Tag may legitimately fire several times, each time about another file.
    rows = [row("a-tag", "[usr/bin/one]"), row("a-tag", "[usr/bin/two]")]
    assert udd.dedupe_oracle_rows(rows) == rows


def test_rows_differing_in_one_field_are_not_duplicates() -> None:
    # The same Tag and text on another package, version, architecture or tag type is another hint.
    binary = {"package": "pkg", "package_version": "1.0", "architecture": "amd64", "tag_type": "warning"}
    base = row("a-tag", "[usr/bin/one]", **binary)
    others = [
        row("a-tag", "[usr/bin/one]", **{**binary, "package": "other"}),
        row("a-tag", "[usr/bin/one]", **{**binary, "package_version": "1.0+b1"}),
        row("a-tag", "[usr/bin/one]", **{**binary, "architecture": "arm64"}),
        row("a-tag", "[usr/bin/one]", **{**binary, "tag_type": "error"}),
    ]
    assert udd.dedupe_oracle_rows([base, *others]) == [base, *others]


def test_copies_of_truncated_information_are_kept() -> None:
    # UDD cuts information at ORACLE_INFO_LIMIT characters, and with it the pointer that tells hints apart:
    # identical cut copies may be distinct hints, so they all stay.
    cut = row("a-tag", "(" + "x.o " * 400)
    assert len(cut.information) >= udd.ORACLE_INFO_LIMIT
    assert udd.dedupe_oracle_rows([cut, cut, cut]) == [cut, cut, cut]


def test_repeats_of_untruncated_rows_are_removed_next_to_truncated_ones() -> None:
    cut = row("a-tag", "(" + "x.o " * 400)
    short = row("b-tag", "[usr/bin/one]")
    assert udd.dedupe_oracle_rows([short, cut, short, cut]) == [short, cut, cut]


def test_load_oracle_dedupes_the_snapshot_on_read(tmp_path: Path) -> None:
    # The snapshot keeps the UDD rows as they came; the reader dedupes, so the rule can change without a re-query.
    entry = model.SourceEntry("hello", "2.10-5", "main", [])
    once = row("a-tag")
    snapshot = tmp_path / "oracle"
    snapshot.mkdir()
    rows = [dict(vars(once)), dict(vars(once))]
    (snapshot / "hello_2.10-5.json").write_text(json.dumps({"rows": rows}), encoding="utf-8")
    assert udd.load_oracle([entry], tmp_path, refresh=False)[("hello", "2.10-5")] == [once]


def test_tool_version_reports_a_missing_tool_instead_of_failing() -> None:
    # The report header records host tools; one that is not installed must not abort the run.
    assert tools.tool_version(["debmagic-no-such-tool-for-tests", "--version"]) == "not found"


def test_tool_version_keeps_only_the_asked_for_leading_lines(monkeypatch: pytest.MonkeyPatch) -> None:
    # A long banner is cut to its first line; `file --version` needs two lines (program and magic database).
    answer = subprocess.CompletedProcess(["tool"], 0, stdout="file-5.47\nmagic file from /usr/share/misc/magic\nmore\n")
    monkeypatch.setattr(tools.subprocess, "run", lambda *args, **kwargs: answer)
    assert tools.tool_version(["tool"]) == "file-5.47"
    assert tools.tool_version(["tool"], lines=2) == "file-5.47; magic file from /usr/share/misc/magic"


def test_report_json_carries_the_host_tool_versions() -> None:
    # Hints quote host tools (groff in LN0270), so a report must say which ones produced it.
    comparison = compare.Comparison()
    host = {"groff": "GNU groff version 1.25.0"}
    assert report.report_json(comparison, host)["host_tools"] == host


def write_debian_diff(directory: Path, paths: list[str]) -> str:
    """A gzipped `hello_2.10-5.diff.gz` changing `paths`, beside the `.dsc` path it returns."""
    text = "".join(f"--- hello-2.10/{p}\n+++ hello-2.10/{p}\n@@ -1 +1 @@\n-a\n+b\n" for p in paths)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "hello_2.10-5.diff.gz").write_bytes(gzip.compress(text.encode()))
    return str(directory / "hello_2.10-5.dsc")


def judge_named(tmp_path: Path, lintian_extra: str, debmagic_extra: str, paths: list[str], tag: str = NAMED_TAG):
    comparison = compare.Comparison()
    compare.compare_subject(
        comparison,
        KEY,
        [oracle(tag, "pedantic", lintian_extra)],
        [diag(tag, "pedantic", debmagic_extra, code="LN1706")],
        {tag: "LN1706"},
        {},
        example_limit=3,
        path=Path(write_debian_diff(tmp_path, paths)),
    )
    return comparison


DIFF_PATHS = ["debian/changelog", "README", "src/main.c", "lib/x.c"]


@pytest.mark.skipif(shutil.which("diffstat") is None, reason="diffstat is not installed")
def test_named_file_tags_tolerate_another_file_of_the_same_diff(tmp_path: Path) -> None:
    # lintian names the first of its hash order; any file of the diff with the same count is the same finding.
    comparison = judge_named(tmp_path, "src/main.c and 2 more", "README and 2 more", DIFF_PATHS)
    assert comparison.stats[NAMED_TAG].match == 1
    assert comparison.stats[NAMED_TAG].instances_matched == 1
    assert [d for d in comparison.disagreements if d.bucket == "context"] == []


@pytest.mark.skipif(shutil.which("diffstat") is None, reason="diffstat is not installed")
@pytest.mark.parametrize(
    ("lintian_extra", "debmagic_extra"),
    [
        # The named file is not in the diff's non-debian/ set.
        ("src/main.c and 2 more", "missing.c and 2 more"),
        # debian/ is not a direct change, even when it is in the diff.
        ("src/main.c and 2 more", "debian/changelog and 2 more"),
        # The counts of more files differ.
        ("src/main.c and 2 more", "README and 1 more"),
        ("src/main.c and 2 more", "README"),
    ],
)
def test_named_file_tags_still_report_a_context_difference(
    tmp_path: Path, lintian_extra: str, debmagic_extra: str
) -> None:
    comparison = judge_named(tmp_path, lintian_extra, debmagic_extra, DIFF_PATHS)
    assert [d.bucket for d in comparison.disagreements] == ["context"]


@pytest.mark.skipif(shutil.which("diffstat") is None, reason="diffstat is not installed")
def test_other_tags_keep_their_context_check(tmp_path: Path) -> None:
    # The tolerance is per Tag: any other Tag still compares its contexts exactly.
    comparison = judge_named(tmp_path, "src/main.c and 2 more", "README and 2 more", DIFF_PATHS, tag="a-tag")
    assert [d.bucket for d in comparison.disagreements] == ["context"]
