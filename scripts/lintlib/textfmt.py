"""Plain-text report formatting."""

from __future__ import annotations


def table(headers: list[str], rows: list[list[str]]) -> str:
    """Left-aligned columns, two spaces apart, no trailing whitespace."""
    widths = [max(len(str(cell)) for cell in column) for column in zip(headers, *rows, strict=True)]
    lines = ["  ".join(header.ljust(width) for header, width in zip(headers, widths, strict=True)).rstrip()]
    for row in rows:
        lines.append("  ".join(str(cell).ljust(width) for cell, width in zip(row, widths, strict=True)).rstrip())
    return "\n".join(lines)


def pct(part: int, whole: int) -> str:
    """`part` as a percentage of `whole` with one decimal; `-` when there is no whole."""
    return f"{(100 * part / whole):.1f}%" if whole else "-"
