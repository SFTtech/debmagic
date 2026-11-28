"""Shared code of the `debmagic lint` maintenance scripts in `scripts/`.

Each module owns one source of truth, so the scripts read it the same way:

- `paths`         where things live in the repository
- `deb822`        reading the Deb822-shaped files lintian uses
- `lintian`       the pinned lintian version, its source checkout, its tag catalogue
- `catalogue`     the Rust Rule catalogue (`declare_rule!` + Rule trait impls)
- `suite`         the vendored Parity recipes and their expected hints
- `parity_tests`  which recipes become which generated test, and `tests/lintian_parity.rs`
- `recipe_fill`   lintian's recipe template fill (a port of `t/runtests`' Prepare.pm)
- `textfmt`       plain-text tables
- `ecosystem`     the pieces of `scripts/lint_ecosystem.py`
"""
