"""The lintian side: the pinned version, its source checkout, its tag catalogue and its Check modules."""

from __future__ import annotations

import os
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

from lintlib.deb822 import read_first_paragraph
from lintlib.paths import PIN_FILE

LINTIAN_GIT = "https://salsa.debian.org/lintian/lintian.git"
INSTALLED_DATA = Path("/usr/share/lintian")
DEFAULT_SELECTED_SEVERITIES = frozenset({"error", "warning"})
SEVERITY_ORDER = ("error", "warning", "info", "pedantic")


# --- the pinned version and its checkout --------------------------------------------------------


@dataclass(frozen=True)
class Pin:
    """The lintian release the Parity suite was imported from (`tests/lintian-parity/PIN`)."""

    version: str = "unknown"
    commit: str = "unknown"


def read_pin(path: Path = PIN_FILE) -> Pin:
    """The PIN file's `lintian <version>` and `commit <sha>` lines; `unknown` for what is missing."""
    values: dict[str, str] = {}
    if path.is_file():
        for line in path.read_text(encoding="utf-8").splitlines():
            key, _, value = line.strip().partition(" ")
            values[key] = value.strip()
    return Pin(values.get("lintian") or "unknown", values.get("commit") or "unknown")


def cache_dir(version: str) -> Path:
    """Where the scripts keep a lintian clone of `version`: `$XDG_CACHE_HOME/debmagic/lintian/<version>`."""
    return Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "debmagic/lintian" / version


def cached_checkout() -> Path | None:
    """The cached clone of the pinned version, when one exists."""
    cache = cache_dir(read_pin().version)
    return cache if (cache / "tags").is_dir() else None


def checkout(explicit: Path | None = None) -> Path:
    """A lintian source tree at the pinned version: `explicit`, else `$DEBMAGIC_LINTIAN_SRC`, else the cache.

    The cache is cloned on first use. A cache at a different commit than the PIN only warns.
    """
    if explicit is None and os.environ.get("DEBMAGIC_LINTIAN_SRC"):
        explicit = Path(os.environ["DEBMAGIC_LINTIAN_SRC"])
    if explicit is not None:
        return explicit.resolve()
    pin = read_pin()
    cache = cache_dir(pin.version)
    if not (cache / "lib/Lintian").is_dir():
        cache.parent.mkdir(parents=True, exist_ok=True)
        print(f"cloning lintian {pin.version} into {cache} (once)", file=sys.stderr)
        git_clone(pin.version, cache)
    head = git_head(cache) if (cache / ".git").exists() else "unknown"
    if pin.commit != "unknown" and not head.startswith(pin.commit[:12]):
        print(f"warning: {cache} is at {head[:12]}, PIN says {pin.commit[:12]}", file=sys.stderr)
    return cache


def git_clone(version: str, dest: Path) -> str:
    """Shallow-clone lintian's `version` tag into `dest`; returns the commit."""
    subprocess.run(["git", "clone", "--depth", "1", "--branch", version, LINTIAN_GIT, str(dest)], check=True)
    return git_head(dest)


def git_head(path: Path) -> str:
    result = subprocess.run(["git", "-C", str(path), "rev-parse", "HEAD"], check=True, capture_output=True, text=True)
    return result.stdout.strip()


def installed_version() -> str:
    """The version of the host's lintian package, or `unknown`."""
    result = subprocess.run(
        ["dpkg-query", "-W", "-f", "${Version}", "lintian"], check=False, capture_output=True, text=True
    )
    return result.stdout.strip() if result.returncode == 0 and result.stdout.strip() else "unknown"


# --- the tag catalogue --------------------------------------------------------------------------


@dataclass
class LintianTag:
    """One `tags/**/*.tag` file."""

    tag: str
    severity: str
    check: str
    experimental: bool
    renamed_from: list[str] = field(default_factory=list)
    name_spaced: bool = False
    show_always: bool = False

    @property
    def lintian_name(self) -> str:
        """The name lintian itself uses: Name-Spaced tags (team checks) are `<check>/<tag>`."""
        return f"{self.check}/{self.tag}" if self.name_spaced else self.tag

    @property
    def rule_eligible(self) -> bool:
        """Classification tags are not Rules."""
        return self.severity != "classification"

    @property
    def default_selected(self) -> bool:
        return self.severity in DEFAULT_SELECTED_SEVERITIES and not self.experimental


def read_tag_file(path: Path) -> LintianTag:
    fields = read_first_paragraph(path)
    if "tag" not in fields:
        raise SystemExit(f"no Tag field in {path}")
    return LintianTag(
        tag=fields["tag"],
        severity=fields.get("severity", ""),
        check=fields.get("check", ""),
        experimental=fields.get("experimental") == "yes",
        renamed_from=fields.get("renamed-from", "").split(),
        name_spaced=fields.get("name-spaced") == "yes",
        show_always=fields.get("show-always") == "yes",
    )


def load_tag_files(lintian_dir: Path) -> list[LintianTag]:
    """Every tag file of a lintian tree (source checkout or `/usr/share/lintian`), in path order."""
    tags_dir = lintian_dir / "tags"
    if not tags_dir.is_dir():
        raise SystemExit(f"no lintian tag catalogue at {tags_dir}; pass --lintian-data")
    return [read_tag_file(path) for path in sorted(tags_dir.rglob("*.tag"))]


def load_tags(lintian_dir: Path) -> dict[str, LintianTag]:
    """The tag catalogue by bare Tag name."""
    return {tag.tag: tag for tag in load_tag_files(lintian_dir)}


def renamed_to(tags: dict[str, LintianTag], old: str) -> str | None:
    """The current name of a Tag lintian renamed away from `old`."""
    return next((tag.tag for tag in tags.values() if old in tag.renamed_from), None)


def find_tag_file(lintian_dir: Path, tag: str) -> Path | None:
    tags_dir = lintian_dir / "tags"
    matches = list(tags_dir.glob(f"*/{tag}.tag")) or list(tags_dir.rglob(f"{tag}.tag"))
    return matches[0] if matches else None


# --- Check modules ------------------------------------------------------------------------------


def check_module(lintian_dir: Path, check: str) -> Path | None:
    """The Perl module of a Check (`files/names` -> `lib/Lintian/Check/Files/Names.pm`)."""
    parts = ["".join(word[:1].upper() + word[1:] for word in part.split("-")) for part in check.split("/")]
    checks = lintian_dir / "lib/Lintian/Check"
    path = checks / ("/".join(parts) + ".pm")
    if path.is_file():
        return path
    # The file name does not always follow the Check name; the `package` line does.
    package = "Lintian::Check::" + "::".join(parts)
    for candidate in checks.rglob("*.pm"):
        text = candidate.read_text(encoding="utf-8", errors="replace")
        if re.search(rf"^package {re.escape(package)};", text, re.MULTILINE | re.IGNORECASE):
            return candidate
    return None


# --- processable kinds --------------------------------------------------------------------------

# The processable kinds a Check runs on, as lintian's `Lintian::Check::run` dispatches them: a
# hook sub of the Check's package runs it on the kinds listed for it. `always` runs on every kind.
PROCESSABLE_KINDS = ("source", "binary", "udeb", "changes", "buildinfo")
RUN_HOOKS = {
    "source": ("source", "visit_orig_files", "visit_patched_files"),
    "binary": ("installable", "visit_control_files", "visit_installed_files", "binary"),
    "udeb": ("installable", "visit_control_files", "visit_installed_files", "udeb"),
    "changes": ("changes",),
    "buildinfo": ("buildinfo",),
}
HOOK_SUBS = frozenset(hook for hooks in RUN_HOOKS.values() for hook in hooks) | {"always"}


def check_package(check: str) -> str:
    """The Perl package of a Check: `documentation/manual` -> `Lintian::Check::Documentation::Manual`."""
    parts = ["".join(word[:1].upper() + word[1:] for word in part.split("-")) for part in check.split("/")]
    return "Lintian::Check::" + "::".join(parts)


def hook_subs(text: str, package: str) -> set[str]:
    """The hook subs (`sub source {`, ...) defined in `package`, in a Check module's text.

    The text is split at `package` lines, so a module with helper packages (GroupChecks has a
    `Graph` package) contributes only the hooks of the Check's own package.
    """
    subs: set[str] = set()
    for section in re.split(r"^(?=package\s+\S+;)", text, flags=re.MULTILINE):
        header = re.match(r"package\s+(\S+);", section)
        if header and header.group(1) == package:
            subs.update(name for name in re.findall(r"^sub\s+(\w+)\b", section, re.MULTILINE) if name in HOOK_SUBS)
    return subs


def processable_kinds(subs: set[str]) -> list[str]:
    """The processable kinds a Check with these hook subs runs on, in `PROCESSABLE_KINDS` order."""
    return [kind for kind in PROCESSABLE_KINDS if subs & (set(RUN_HOOKS[kind]) | {"always"})]
