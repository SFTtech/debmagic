"""Reading the Deb822-shaped files of lintian's source tree.

lintian reads two flavours, and the scripts need both:

- `read_fields`: a recipe's `fill-values`, skeletons and whitelists, as lintian's test
  runner reads them (`Section->value`): wrapped values keep their line breaks.
- `read_first_paragraph`: a `.tag` file, as `Lintian::Deb822::Section` reads it for the
  profile: case-insensitive field names, wrapped values joined by a space.
"""

from __future__ import annotations

from pathlib import Path


def read_text(path: Path) -> tuple[str, str]:
    """The file's text and the encoding that decoded it: UTF-8, else Latin-1 (which never fails)."""
    raw = path.read_bytes()
    try:
        return raw.decode("utf-8"), "utf-8"
    except UnicodeDecodeError:
        return raw.decode("latin-1"), "latin-1"


def read_fields(path: Path) -> dict[str, str]:
    """Fields of a one-paragraph Deb822 file, as lintian's `Section->value` reads them.

    A continuation line keeps its leading whitespace and joins the value with a
    newline, so a wrapped field (a multi-line `Description`) stays wrapped when the
    value is filled into a template. Trailing whitespace of each line goes, and
    leading and trailing whitespace of the whole value. Comment lines (`#` in
    column 0) and blank lines are skipped.
    """
    fields: dict[str, str] = {}
    current: str | None = None
    text, _encoding = read_text(path)
    for raw_line in text.splitlines():
        if not raw_line.strip() or raw_line.startswith("#"):
            continue
        if raw_line[0] in " \t":
            if current is None:
                raise ValueError(f"{path}: continuation without a field")
            fields[current] = f"{fields[current]}\n{raw_line.rstrip()}"
            continue
        name, sep, value = raw_line.partition(":")
        if not sep:
            raise ValueError(f"{path}: not a Deb822 field: {raw_line!r}")
        current = name
        fields[current] = value.strip()
    return {name: value.strip() for name, value in fields.items()}


def read_first_paragraph(path: Path) -> dict[str, str]:
    """The fields of the first Deb822 paragraph, keyed lowercase.

    Field names are matched case-insensitively, as `Lintian::Deb822::Section`
    does: `Renamed-from:` is a `Renamed-From` field. Continuation lines
    (leading whitespace) join the value of the field before them with a space.
    """
    fields: dict[str, str] = {}
    current: str | None = None
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not raw.strip():
            if fields:
                break
            continue
        if raw.startswith("#"):
            continue
        if raw[0] in " \t":
            if current is not None:
                fields[current] = f"{fields[current]} {raw.strip()}".strip()
            continue
        key, _, value = raw.partition(":")
        current = key.strip().lower()
        fields[current] = value.strip()
    return fields
