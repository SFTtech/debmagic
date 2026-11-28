"""Archive packages, Subjects, oracle rows and Diagnostics: the plain data the comparison works on."""

from __future__ import annotations

from dataclasses import dataclass, field


@dataclass(frozen=True)
class ArchiveFile:
    name: str
    size: int
    sha256: str
    url: str


@dataclass
class SourceEntry:
    source: str
    version: str
    component: str
    files: list[ArchiveFile]
    binaries: list[BinaryEntry] = field(default_factory=list)

    @property
    def dsc(self) -> ArchiveFile:
        return next(f for f in self.files if f.name.endswith(".dsc"))

    @property
    def slug(self) -> str:
        """`source_version`, safe as a file name (`:` of an epoch escaped)."""
        return f"{self.source}_{self.version.replace(':', '%3a')}"

    @property
    def total_size(self) -> int:
        return sum(f.size for f in self.files)


@dataclass
class BinaryEntry:
    package: str
    version: str
    architecture: str
    file: ArchiveFile


@dataclass(frozen=True)
class OracleRow:
    package: str  # empty for source-level hints
    package_version: str
    architecture: str
    tag_type: str
    tag: str
    information: str


@dataclass(frozen=True)
class Diagnostic:
    severity: str  # error/warning/information/pedantic
    package: str
    kind: str
    tag: str
    code: str
    context: str


@dataclass(frozen=True)
class Metrics:
    """What one tool run cost: wall seconds, CPU seconds of the whole process tree, peak RSS in MB."""

    wall: float
    cpu: float
    rss_mb: float


@dataclass(frozen=True)
class SubjectKey:
    kind: str  # source | binary
    name: str
    version: str
    architecture: str = ""

    def label(self) -> str:
        arch = f":{self.architecture}" if self.architecture else ""
        return f"{self.kind} {self.name}{arch} {self.version}"
