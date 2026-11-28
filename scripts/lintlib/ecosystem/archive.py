"""Downloading a source package's files and `.deb`s from the archive pool, checked against UDD's sha256 sums."""

from __future__ import annotations

import hashlib
import urllib.request
from concurrent.futures import Future, ThreadPoolExecutor
from pathlib import Path

from tqdm import tqdm

from lintlib.ecosystem.model import ArchiveFile, SourceEntry
from lintlib.ecosystem.progress import bar


def sha256_of(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fetch(file: ArchiveFile, directory: Path) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    dest = directory / file.name
    if dest.exists() and sha256_of(dest) == file.sha256:
        return dest
    part = dest.with_suffix(dest.suffix + ".part")
    request = urllib.request.Request(file.url, headers={"User-Agent": "debmagic-lint-ecosystem"})
    with urllib.request.urlopen(request, timeout=120) as response, part.open("wb") as out:
        while chunk := response.read(1 << 20):
            out.write(chunk)
    if sha256_of(part) != file.sha256:
        part.unlink()
        raise RuntimeError(f"sha256 mismatch for {file.url}")
    part.replace(dest)
    return dest


def subject_dir(work_dir: Path, entry: SourceEntry) -> Path:
    return work_dir / "archive" / entry.slug


def download_entry(entry: SourceEntry, work_dir: Path, progress: tqdm | None = None) -> dict[Path, str]:
    """Fetch the source files and every `.deb` of one source package; returns failures by path.

    `progress` is advanced once per file, whether it came from the cache or the network.
    """
    directory = subject_dir(work_dir, entry)
    failures: dict[Path, str] = {}
    for file in [*entry.files, *(b.file for b in entry.binaries)]:
        try:
            fetch(file, directory)
        except Exception as error:
            failures[directory / file.name] = str(error)
        finally:
            if progress is not None:
                progress.update(1)
                progress.set_postfix_str(entry.source)
    return failures


def start_downloads(
    entries: list[SourceEntry], work_dir: Path, workers: int
) -> tuple[ThreadPoolExecutor, dict[str, Future[dict[Path, str]]], tqdm]:
    """Download in the background, so linting the first package does not wait for the last one."""
    total = sum(len(e.files) + len(e.binaries) for e in entries)
    progress = bar(total, "downloads", unit="file", position=0)
    pool = ThreadPoolExecutor(max_workers=workers)
    return pool, {e.source: pool.submit(download_entry, e, work_dir, progress) for e in entries}, progress
