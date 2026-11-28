"""The UDD mirror: which source packages to check, pinned package lists, and the lintian oracle snapshots."""

from __future__ import annotations

import argparse
import csv
import io
import json
import os
import re
import subprocess
import sys
import time
from collections import defaultdict
from dataclasses import asdict
from pathlib import Path

from lintlib.ecosystem.model import ArchiveFile, BinaryEntry, OracleRow, SourceEntry
from lintlib.ecosystem.progress import iter_bar, log

# The default package set: these are always checked, together with a sample of the key packages.
DEFAULT_PINNED = ("samba",)


DEFAULT_SAMPLE = 25


QUERY_CHUNK = 100  # (source, version) pairs per UDD query; psql takes the statement as one argv entry


ARCHIVE_URL = "https://deb.debian.org/debian"


UDD_HOST = "udd-mirror.debian.net"


# Public, read-only credentials published at https://udd-mirror.debian.net/.
UDD_USER = "udd-mirror"


UDD_PASSWORD = "udd-mirror"


SAFE_LITERAL = re.compile(r"^[A-Za-z0-9.+:~_-]+$")


def sql_literal(value: str) -> str:
    """Quote a package name, version or release for SQL. Archive identifiers only; anything else is a bug."""
    if not SAFE_LITERAL.match(value):
        raise ValueError(f"refusing to put {value!r} into a query")
    return f"'{value}'"


def udd_query(sql: str) -> list[dict[str, str]]:
    env = {**os.environ, "PGPASSWORD": UDD_PASSWORD, "PGCONNECT_TIMEOUT": "30"}
    try:
        proc = subprocess.run(
            ["psql", "-h", UDD_HOST, "-U", UDD_USER, "-d", "udd", "-X", "-q", "--csv", "-c", sql],
            capture_output=True,
            text=True,
            env=env,
            timeout=600,
            check=False,
        )
    except FileNotFoundError:
        sys.exit("psql not found: install postgresql-client (the UDD mirror is a public Postgres database)")
    if proc.returncode != 0:
        sys.exit(f"UDD query failed:\n{proc.stderr.strip()}\n--\n{sql}")
    return list(csv.DictReader(io.StringIO(proc.stdout)))


def pool_dir(component: str, source: str) -> str:
    prefix = source[:4] if source.startswith("lib") else source[:1]
    return f"{ARCHIVE_URL}/pool/{component}/{prefix}/{source}"


def parse_checksums(sha256_field: str, base_url: str) -> list[ArchiveFile]:
    files = []
    for line in sha256_field.splitlines():
        parts = line.split()
        if len(parts) == 3:
            files.append(ArchiveFile(name=parts[2], size=int(parts[1]), sha256=parts[0], url=f"{base_url}/{parts[2]}"))
    return files


def chunks[T](items: list[T], size: int) -> list[list[T]]:
    return [items[i : i + size] for i in range(0, len(items), size)]


def names_filter(names: list[str] | tuple[str, ...], negate: bool = False) -> str:
    listed = ", ".join(sql_literal(n) for n in names)
    return f"s.source {'not in' if negate else 'in'} ({listed})"


# The oracle's lintian version, read in the same query. `lintian_results_idx` is (lintian_version, source,
# version): without a lintian_version predicate the (source, version) lookups below cannot use it and
# plan as a sequential scan of the 8.7M-row table per package (about 400 full scans). The mirror holds one
# lintian version today; the comparison is against that version only, and rows of other lintian versions
# are deliberately not compared. `max` is an index-only backward probe of one row.
ORACLE_LINTIAN_VERSION = "(select max(lintian_version) from lintian_results)"


def query_sources(release: str, where: list[str], order_limit: str = "") -> list[SourceEntry]:
    """Source packages of the release that have lintian results for their current version."""
    conditions = [
        "s.distribution = 'debian'",
        f"s.release = {sql_literal(release)}",
        "exists (select 1 from lintian_results l where l.lintian_version = "
        f"{ORACLE_LINTIAN_VERSION} and l.source = s.source and l.version = s.version)",
        *where,
    ]
    rows = udd_query(
        "select s.source, s.version, s.component, s.checksums_sha256 from sources s "
        f"where {' and '.join(conditions)} {order_limit}"
    )
    entries = []
    for row in rows:
        files = parse_checksums(row["checksums_sha256"], pool_dir(row["component"], row["source"]))
        if any(f.name.endswith(".dsc") for f in files):
            entries.append(SourceEntry(row["source"], row["version"], row["component"], files))
    return entries


def drop_oversized(entries: list[SourceEntry], max_mb: int) -> list[SourceEntry]:
    kept = []
    for entry in entries:
        if entry.total_size > max_mb * 1_000_000:
            print(f"skip {entry.source}: source is {entry.total_size / 1e6:.0f} MB", file=sys.stderr)
        else:
            kept.append(entry)
    return kept


Pin = tuple[str, str]  # (source, version); an empty version pins whatever sid has for the name


def read_package_list(path: Path) -> list[Pin]:
    """A package list file: `source [version]` per line, `#` starts a comment, blank lines are skipped."""
    pins: dict[Pin, None] = {}
    for number, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        fields = raw.split("#", 1)[0].split()
        if not fields:
            continue
        if len(fields) > 2:
            sys.exit(f"{path}:{number}: expected `source [version]`, got {raw.strip()!r}")
        pin = (fields[0], fields[1] if len(fields) == 2 else "")
        for value in pin:
            if value and not SAFE_LITERAL.match(value):
                sys.exit(f"{path}:{number}: refusing package or version {value!r}")
        pins[pin] = None
    if not pins:
        sys.exit(f"{path}: no packages listed")
    return list(pins)


def pin_matches(pin: Pin, entry: SourceEntry) -> bool:
    return pin[0] == entry.source and pin[1] in ("", entry.version)


def pins_filter(pins: list[Pin]) -> str:
    """SQL for source packages named by a list: by name, and by (name, version) where the list gives one."""
    clauses = []
    named = [source for source, version in pins if not version]
    if named:
        clauses.append(names_filter(named))
    pairs = [(source, version) for source, version in pins if version]
    if pairs:
        listed = ", ".join(f"({sql_literal(source)}, {sql_literal(version)})" for source, version in pairs)
        clauses.append(f"(s.source, s.version) in ({listed})")
    return f"({' or '.join(clauses)})"


def select_pinned(args: argparse.Namespace) -> list[SourceEntry]:
    """The packages of `--package-list`, in file order. A pinned version no longer in sid is reported and skipped."""
    pins = read_package_list(args.package_list)
    log("select", f"resolving {len(pins)} listed source package(s) from {args.package_list} in {args.release} via UDD")
    found = query_sources(args.release, [pins_filter(pins)])
    for pin in pins:
        if not any(pin_matches(pin, entry) for entry in found):
            label = f"{pin[0]} {pin[1]}".strip()
            print(f"skip {label}: not in {args.release} or no lintian results for that version", file=sys.stderr)
    order = {pin: index for index, pin in enumerate(pins)}
    found.sort(key=lambda e: min(order[pin] for pin in pins if pin_matches(pin, e)))
    return drop_oversized(found, args.max_source_mb)


def select_sources(args: argparse.Namespace) -> list[SourceEntry]:
    """The packages to check: `--package-list`, `--packages`, else the pinned ones plus the (sampled) pool."""
    if args.package_list:
        return select_pinned(args)
    if args.packages:
        log("select", f"resolving {len(args.packages)} named source package(s) in {args.release} via UDD")
        entries = query_sources(args.release, [names_filter(args.packages)])
        for name in sorted(set(args.packages) - {e.source for e in entries}):
            print(f"skip {name}: not in {args.release} or no lintian results for its current version", file=sys.stderr)
        return drop_oversized(entries, args.max_source_mb)

    log("select", f"resolving pinned source package(s) {', '.join(DEFAULT_PINNED)} in {args.release} via UDD")
    pinned = query_sources(args.release, [names_filter(DEFAULT_PINNED)])
    for name in sorted(set(DEFAULT_PINNED) - {e.source for e in pinned}):
        print(f"skip {name}: not in {args.release} or no lintian results for its current version", file=sys.stderr)
    where = [names_filter(DEFAULT_PINNED, negate=True)]
    if args.pool == "key":
        where.append("s.source in (select source from key_packages)")
    # Over-fetch when sampling: oversized packages are dropped below. The order is a stable hash of the seed.
    order_limit = (
        ""
        if args.all
        else f"order by md5(s.source || {sql_literal(str(args.seed))}), s.source, s.version limit {args.sample * 4}"
    )
    scope = (
        "the whole key-package pool" if args.all else f"a sample of {args.sample} ({args.pool} pool, seed {args.seed})"
    )
    log("select", f"querying {scope} in {args.release} via UDD")
    pool = drop_oversized(query_sources(args.release, where, order_limit), args.max_source_mb)
    selected = drop_oversized(pinned, args.max_source_mb) + (pool if args.all else pool[: args.sample])
    log("select", f"{len(selected)} source package(s) selected")
    return selected


def describe_selection(args: argparse.Namespace) -> str:
    if args.package_list:
        return f"read from the list {args.package_list.name}"
    if args.packages:
        return f"--packages {' '.join(args.packages)}"
    if args.all:
        return f"--all (the whole {args.pool} pool)"
    return f"--sample {args.sample} --seed {args.seed} --pool {args.pool}"


def write_package_list(args: argparse.Namespace, entries: list[SourceEntry]) -> None:
    """Pin the selection as `source version` lines, with the snapshot it was made from in a header."""
    lintian = ", ".join(oracle_lintian_versions(entries, args.work_dir)) or "unknown"
    header = [
        "# debmagic lint ecosystem package list: one `source version` per line, `#` starts a comment.",
        f"# Selection: {describe_selection(args)}; release {args.release}; "
        f"sources over {args.max_source_mb} MB dropped.",
        f"# UDD snapshot: {time.strftime('%Y-%m-%d', time.gmtime())} (udd-mirror.debian.net, "
        f"release {args.release}); oracle lintian {lintian}.",
        "# Rerun: just lint-ecosystem --package-list <this file>",
        "# Regenerate: just lint-ecosystem --sample N --seed S --list-only --write-package-list <this file>",
        "# A pinned version sid no longer lists is skipped with a message. A bare name takes every version",
        "# sid lists for it (the Sources index can hold two, as for gcc-16).",
    ]
    body = [f"{e.source} {e.version}" for e in sorted(entries, key=lambda e: (e.source, e.version))]
    args.write_package_list.parent.mkdir(parents=True, exist_ok=True)
    args.write_package_list.write_text("\n".join([*header, *body]) + "\n", encoding="utf-8")
    log("select", f"wrote {len(body)} package(s) to {args.write_package_list}")


def attach_binaries(entries: list[SourceEntry], args: argparse.Namespace) -> None:
    archs = ", ".join(sql_literal(a) for a in ["all", *args.arch])
    by_source = {(e.source, e.version): e for e in entries}
    arch_label = ", ".join(["all", *args.arch])
    log("binaries", f"querying .debs of {len(entries)} source package(s) for architecture(s) {arch_label}")
    batches = chunks(entries, QUERY_CHUNK)
    for batch in iter_bar(batches, "binary metadata", unit="batch"):
        pairs = ", ".join(f"({sql_literal(e.source)}, {sql_literal(e.version)})" for e in batch)
        rows = udd_query(
            "select source, source_version, package, version, architecture, filename, size, sha256 from packages "
            f"where distribution = 'debian' and release = {sql_literal(args.release)} "
            f"and (source, source_version) in ({pairs}) and architecture in ({archs}) and filename like '%.deb'"
        )
        for row in rows:
            deb = ArchiveFile(
                name=Path(row["filename"]).name,
                size=int(row["size"]),
                sha256=row["sha256"],
                url=f"{ARCHIVE_URL}/{row['filename']}",
            )
            if deb.size > args.max_deb_mb * 1_000_000:
                print(f"skip {row['package']}: .deb is {deb.size / 1e6:.0f} MB", file=sys.stderr)
                continue
            binary = BinaryEntry(row["package"], row["version"], row["architecture"], deb)
            by_source[(row["source"], row["source_version"])].binaries.append(binary)


ORACLE_INFO_LIMIT = 1000  # UDD cuts lintian_results.information at this many characters


def dedupe_oracle_rows(rows: list[OracleRow]) -> list[OracleRow]:
    """Keep one copy of each exactly repeated row, in order. Lintian emits a hint once per package, so a repeat with
    every field equal is an artefact of the UDD snapshot. A row whose information reached ORACLE_INFO_LIMIT is kept
    however often it repeats: UDD cut the text there, so identical copies may still be distinct hints."""
    seen: set[OracleRow] = set()
    kept: list[OracleRow] = []
    for row in rows:
        if len(row.information) < ORACLE_INFO_LIMIT and row in seen:
            continue
        seen.add(row)
        kept.append(row)
    return kept


def load_oracle(entries: list[SourceEntry], work_dir: Path, refresh: bool) -> dict[tuple[str, str], list[OracleRow]]:
    """Oracle rows per (source, version), snapshotted under the work dir so a run can be redone offline. The
    snapshot keeps UDD's rows as returned; the duplicates are dropped on read (see dedupe_oracle_rows)."""
    snapshot_dir = work_dir / "oracle"
    snapshot_dir.mkdir(parents=True, exist_ok=True)
    oracle: dict[tuple[str, str], list[OracleRow]] = {}
    missing = []
    for entry in entries:
        path = snapshot_dir / f"{entry.slug}.json"
        if path.exists() and not refresh:
            rows = [OracleRow(**row) for row in json.loads(path.read_text())["rows"]]
            oracle[(entry.source, entry.version)] = dedupe_oracle_rows(rows)
        else:
            missing.append(entry)
    cached = len(entries) - len(missing)
    log(
        "oracle",
        f"{cached} of {len(entries)} snapshot(s) cached"
        + (f", querying {len(missing)} via UDD" if missing else "")
        + (", --refresh-oracle forces a re-query" if refresh else ""),
    )
    batches = chunks(missing, QUERY_CHUNK)
    for batch in iter_bar(batches, "oracle snapshots", unit="batch") if missing else batches:
        pairs = ", ".join(f"({sql_literal(e.source)}, {sql_literal(e.version)})" for e in batch)
        rows = udd_query(
            "select source, version, lintian_version, package, package_version, architecture, tag_type, tag, "
            f"information from lintian_results where lintian_version = {ORACLE_LINTIAN_VERSION} "
            f"and (source, version) in ({pairs}) and tag_type <> 'classification'"
        )
        grouped: dict[tuple[str, str], list[dict[str, str]]] = defaultdict(list)
        for row in rows:
            grouped[(row["source"], row["version"])].append(row)
        for entry in batch:
            raw = grouped.get((entry.source, entry.version), [])
            parsed = [
                OracleRow(
                    r["package"], r["package_version"], r["architecture"], r["tag_type"], r["tag"], r["information"]
                )
                for r in raw
            ]
            versions = sorted({r["lintian_version"] for r in raw})
            path = snapshot_dir / f"{entry.slug}.json"
            path.write_text(
                json.dumps(
                    {
                        "fetched": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                        "lintian": versions,
                        "rows": [asdict(r) for r in parsed],
                    }
                )
            )
            oracle[(entry.source, entry.version)] = dedupe_oracle_rows(parsed)
    return oracle


def oracle_lintian_versions(entries: list[SourceEntry], work_dir: Path) -> list[str]:
    versions: set[str] = set()
    for entry in entries:
        path = work_dir / "oracle" / f"{entry.slug}.json"
        if path.exists():
            versions.update(json.loads(path.read_text()).get("lintian", []))
    return sorted(versions)
