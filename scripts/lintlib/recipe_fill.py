"""lintian's recipe fill: turn a test recipe's `build-spec` into filled test-package sources.

A port of what lintian's test runner does before it builds a recipe (`t/runtests`,
`Test::Lintian::Prepare`): lay the skeleton's template sets into a work directory, overlay
the recipe's own files, merge the fill values (defaults, skeleton, `fill-values.d`, the recipe's
`fill-values`, derived values), and expand the `[% $name %]` templates the skeleton names.
"""

from __future__ import annotations

import json
import locale
import re
import shutil
import subprocess
import time
from collections.abc import Iterable
from pathlib import Path

from lintlib.deb822 import read_fields, read_text

TEMPLATE_VAR = re.compile(r"\[%\s*\$([A-Za-z_][A-Za-z0-9_]*)\s*%\]")


TEMPLATE_SET = re.compile(r"^\s*([^()\s]+)\s*\(([^()\s]+)\)\s*$")


def field_to_key(name: str) -> str:
    return name.lower().replace("-", "_")


def merge_fields(base: dict[str, str], overlay: dict[str, str]) -> dict[str, str]:
    merged = dict(base)
    merged.update(overlay)
    return merged


def to_hash(fields: dict[str, str]) -> dict[str, str]:
    return {field_to_key(name): value for name, value in fields.items()}


def fill_text(template: str, values: dict[str, str], *, allow_leftover: bool = False) -> str:
    """Expand `[% $name %]`; an unknown name expands to nothing, a leftover `[%` is an error unless allowed."""

    def replace(match: re.Match[str]) -> str:
        return values.get(match.group(1), "")

    filled = TEMPLATE_VAR.sub(replace, template)
    if not allow_leftover and "[%" in filled:
        raise ValueError(f"unexpanded template leftover: {filled[:120]!r}")
    return filled


def fill_hash(values: dict[str, str]) -> dict[str, str]:
    """Expand the templates inside the fill values themselves: two passes, so one level of nesting resolves."""
    filled = dict(values)
    for index in range(2):
        allow_leftover = index == 0
        filled = {key: fill_text(value, filled, allow_leftover=allow_leftover) for key, value in filled.items()}
    return filled


def parse_placements(instructions: str) -> list[tuple[str, str | None]]:
    placements: list[tuple[str, str | None]] = []
    for raw_chunk in instructions.split(","):
        chunk = raw_chunk.strip()
        if not chunk:
            continue
        matched = TEMPLATE_SET.match(chunk)
        if matched:
            placements.append((matched.group(1), matched.group(2)))
        else:
            placements.append((chunk, None))
    return placements


def copy_contents(source: Path, destination: Path) -> None:
    destination.mkdir(parents=True, exist_ok=True)
    if not any(source.iterdir()):
        return
    shutil.copytree(source, destination, dirs_exist_ok=True, symlinks=False)


def iter_files(root: Path) -> Iterable[Path]:
    for path in root.rglob("*"):
        if path.is_file():
            yield path


def remove_surplus_templates(spec: Path, work: Path) -> None:
    for original in iter_files(spec):
        relative = original.relative_to(spec)
        template = work / f"{relative}.in"
        if template.is_file():
            template.unlink()


def fill_template_file(template: Path, generated: Path, values: dict[str, str]) -> None:
    generated.parent.mkdir(parents=True, exist_ok=True)
    text, encoding = read_text(template)
    generated.write_text(fill_text(text, values), encoding=encoding)
    shutil.copymode(template, generated)
    template.unlink()


def fill_whitelisted(work: Path, relative: str, whitelist: Path, values: dict[str, str]) -> None:
    names = read_fields(whitelist).get("May-Generate", "").split()
    destination = work if relative == "." else work / relative
    for name in names:
        generated = destination / name
        template = Path(str(generated) + ".in")
        if template.is_file():
            fill_template_file(template, generated, values)


def fill_single(work: Path, relative: str, values: dict[str, str]) -> None:
    generated = work / relative
    template = Path(str(generated) + ".in")
    if template.is_file():
        fill_template_file(template, generated, values)


def rfc822date(epoch: int) -> str:
    previous = locale.setlocale(locale.LC_TIME, "C")
    try:
        return time.strftime("%a, %d %b %Y %H:%M:%S %z", time.localtime(epoch))
    finally:
        locale.setlocale(locale.LC_TIME, previous)


def latest_policy(lintian_root: Path) -> tuple[str, int]:
    releases = json.loads((lintian_root / "data/debian-policy/releases.json").read_text(encoding="utf-8"))
    latest = releases["releases"][0]
    return str(latest["version"]), int(latest["epoch"])


def recommended_debhelper_compat(lintian_root: Path) -> str:
    for line in (lintian_root / "data/debhelper/compat-level").read_text(encoding="utf-8").splitlines():
        if line.startswith("recommended="):
            return line.split("=", 1)[1].strip()
    raise ValueError(f"no recommended= in {lintian_root / 'data/debhelper/compat-level'}")


def host_architecture() -> str:
    result = subprocess.run(
        ["dpkg-architecture", "-qDEB_HOST_ARCH"],
        check=False,
        capture_output=True,
        text=True,
    )
    if result.returncode == 0 and result.stdout.strip():
        return result.stdout.strip()
    return "amd64"


def derive_versions(fields: dict[str, str]) -> None:
    version = fields.get("Version")
    if not version:
        return
    upstream = re.sub(r"-[^-]+$", "", version)
    upstream = re.sub(r"(-|^)(\d+):", r"\1", upstream)
    fields.setdefault("Upstream-Version", upstream)
    fields.setdefault("No-Epoch", re.sub(r"^\d+:", "", version))
    if "Prev-Version" not in fields:
        prev = "0.0.1"
        if fields.get("Type") != "native":
            prev += "-1"
        fields["Prev-Version"] = prev


def combine_build_fields(fields: dict[str, str]) -> None:
    parts = [fields.pop("Default-Build-Depends", ""), fields.pop("Extra-Build-Depends", "")]
    combined = ", ".join(part for part in parts if part)
    if combined:
        fields["Build-Depends"] = combined
    parts = [fields.pop("Default-Build-Conflicts", ""), fields.pop("Extra-Build-Conflicts", "")]
    combined = ", ".join(part for part in parts if part)
    if combined:
        fields["Build-Conflicts"] = combined


def load_fill_values_folder(work: Path, folder_name: str) -> dict[str, str]:
    folder = work / folder_name
    merged: dict[str, str] = {}
    if not folder.is_dir():
        return merged
    for path in sorted(folder.glob("*.values")):
        merged = merge_fields(merged, read_fields(path))
    return merged


def prepare_work(lintian_root: Path, spec: Path, work: Path) -> dict[str, str]:
    """Fill the recipe `spec` (its `build-spec/`) into `work`; returns the fill values, keyed lowercase."""
    testset = lintian_root / "t"
    defaults = read_fields(testset / "defaults/fill-values")
    desc = read_fields(spec / "fill-values")
    skeleton_name = desc["Skeleton"]
    skeleton = read_fields(testset / "skeletons" / skeleton_name)
    fields = merge_fields(defaults, skeleton)

    for relative, name in parse_placements(fields.get("Template-Sets", "")):
        if name is None:
            raise ValueError(f"template set without a name: {relative}")
        source = testset / "templates" / name
        destination = work if relative == "." else work / relative
        copy_contents(source, destination)

    remove_surplus_templates(spec, work)
    copy_contents(spec, work)

    fields = merge_fields(fields, load_fill_values_folder(work, fields.get("Fill-Values-Folder", "")))
    fields = merge_fields(fields, desc)
    fields.setdefault("Source", fields["Testname"])
    fields.setdefault("Source-Path", str(work.resolve()))
    fields.setdefault("Spec-Path", str(spec.resolve()))

    policy_version, policy_epoch = latest_policy(lintian_root)
    fields.setdefault("Date", rfc822date(policy_epoch))
    fields.setdefault("Host-Architecture", host_architecture())
    fields.setdefault("Standards-Version", policy_version)
    fields.setdefault("Dh-Compat-Level", recommended_debhelper_compat(lintian_root))
    derive_versions(fields)
    combine_build_fields(fields)

    values = fill_hash(to_hash(fields))
    for relative, name in parse_placements(fields.get("Fill-Targets", "")):
        if name is None:
            fill_single(work, relative, values)
            continue
        fill_whitelisted(work, relative, testset / "whitelists" / name, values)
    return values
