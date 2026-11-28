"""Progress on stderr: a timestamped line per stage, and tqdm bars that `--progress` can switch off."""

from __future__ import annotations

import sys
import time
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Any

from tqdm import tqdm


@dataclass
class Progress:
    """How this run renders progress: bars (unless `disable`) and a line per Subject (`verbose`).

    `disable=None` leaves the decision to tqdm (bars only when stderr is a TTY); `main` replaces it
    with a bool from `--progress`.
    """

    disable: bool | None = None
    verbose: bool = False

    def line(self, text: str) -> None:
        """A line above the bars, or a plain line when no bars are drawn."""
        if self.verbose or self.disable is not False:
            tqdm.write(text, file=sys.stderr)


PROGRESS = Progress()


def log(stage: str, message: str) -> None:
    """One progress line per stage, with a wall-clock stamp so a long run is readable after the fact."""
    print(f"[{time.strftime('%H:%M:%S')}] {stage}: {message}", file=sys.stderr, flush=True)


def bar(total: int | None, desc: str, unit: str = "it", **kwargs: Any) -> tqdm:
    """A progress bar on stderr over `total` units, disabled by `--progress off` or a non-TTY under `auto`."""
    return tqdm(
        total=total,
        desc=desc,
        unit=unit,
        file=sys.stderr,
        dynamic_ncols=True,
        **{"disable": PROGRESS.disable, **kwargs},
    )


def iter_bar[T](items: list[T], desc: str, unit: str = "it", **kwargs: Any) -> Iterator[T]:
    """Walk `items` behind a progress bar with the same enablement rules as `bar`."""
    yield from tqdm(
        items,
        desc=desc,
        unit=unit,
        file=sys.stderr,
        dynamic_ncols=True,
        **{"disable": PROGRESS.disable, **kwargs},
    )
