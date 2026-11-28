#!/usr/bin/env python3
"""Import every filled lintian recipe as Parity fixtures.

Clones (or uses) a pinned lintian tree, runs a Prepare.pm-shaped fill (`lintlib.recipe_fill`), and
writes test-package *sources* plus eval/hints + ORIGIN under
packages/debmagic/tests/lintian-parity, then regenerates
packages/debmagic/tests/lintian_parity.rs (`lintlib.parity_tests`): one test per Source-tree,
Binary-package, Source-package or Group recipe whose hints mention a catalogued LN Tag that
the test kind compares.

- upload-* / source-* / upload-builder-only: filled Source tree (orig overlay + debian/)
- deb: filled DEBIAN/, root/, doc/, and builder scripts
- changes: filled test.changes and referenced-files

Does not build .deb / .dsc / .changes products (no dpkg-buildpackage, dpkg-source,
ar, gzip-into-deb, or md5sums). Tests build those artifacts themselves.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

from lintlib import catalogue, lintian, parity_tests, suite
from lintlib.deb822 import read_fields, read_text
from lintlib.paths import PARITY_SUITE
from lintlib.recipe_fill import copy_contents, prepare_work
from lintlib.suite import IMPORTABLE_SKELETONS, SOURCE_TREE_SKELETONS

# Work-directory entries that only drive the fill, not part of the filled sources.
SKIP_FROM_WORK = frozenset(
    {
        "files",
        "fill-values",
        "fill-values.d",
    }
)


def run_hook(hook: Path, *args: Path | str) -> None:
    if not hook.is_file() or not hook.stat().st_mode & stat.S_IXUSR:
        return
    command = [str(hook), *[str(arg) for arg in args]]
    result = subprocess.run(command, check=False)
    if result.returncode != 0:
        print(
            f"warning: {hook.name} exited {result.returncode} for {args[0] if args else hook}",
            file=sys.stderr,
        )


def assemble_source_tree(work: Path, dest: Path, values: dict[str, str]) -> bool:
    """Fill `dest` with the Source tree; true when `pre-upstream` put files under `debian/`.

    That `debian/` is the orig's. The tree carries only the packaged one, so the
    harness has to rebuild the orig's from the vendored hook (`vendor_build_spec`).
    """
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    orig = work / "orig"
    if orig.is_dir():
        copy_contents(orig, dest)
    orig_has_debian = False
    if values.get("type") != "native":
        run_hook(work / "pre-upstream", dest)
        orig_has_debian = (dest / "debian").exists() and not (orig / "debian").exists()
    debian_src = work / "debian"
    if debian_src.is_dir():
        copy_contents(debian_src, dest / "debian")
    run_hook(work / "pre-build", dest)
    return orig_has_debian


# A `pre-build` hook that works on the orig tarballs next to the source
# directory (`${DIR}/../<source>_<version>.orig-component.tar.gz` and the like).
ORIG_TARBALL_HOOK = re.compile(r"\.orig(?:-[\w-]+)?\.tar")


# `DEB_BUILD_OPTIONS='buildinfo=+path'` in a recipe's Build-Command: lintian's
# make passes it to dpkg-buildpackage as an environment variable.
BUILD_COMMAND_OPTIONS = re.compile(r"DEB_BUILD_OPTIONS='([^']*)'")


def vendor_post_build(spec: Path, work: Path, dest: Path, values: dict[str, str]) -> None:
    """Write the filled `post-build` hook as `dest/build-spec/post-build`.

    lintian's Makefile runs it on the built product (`$(post_build) $(product)`,
    in the build directory) after `dpkg-source` or `dpkg-buildpackage`. The filled
    hook names the product as the import host built it (its architecture is in
    an upload's name), so the name becomes the hook's first argument, as for the
    hooks that already read `$1`; `[% $source_path %]` becomes the environment
    variable `LINTIAN_SOURCE_PATH`, which the harness sets to `build-spec/`, where
    the files the hook reads from there (a signing key) are kept.
    """
    hook = work / "post-build"
    text, _ = read_text(hook)
    product = values.get("build_product", "")
    if product:
        text = text.replace(product, "$1")
    source_path = values.get("source_path", "")
    if source_path:
        text = text.replace(source_path, "${LINTIAN_SOURCE_PATH}")
    target = dest / "build-spec" / "post-build"
    target.parent.mkdir(exist_ok=True)
    target.write_text(text, encoding="utf-8")
    target.chmod(0o755)
    for name in re.findall(r"\$\{LINTIAN_SOURCE_PATH\}/([\w.-]+)", text):
        shutil.copy2(spec / name, target.parent / name)


def vendor_build_spec(
    spec: Path,
    dest: Path,
    orig_has_debian: bool,
    work: Path | None = None,
    values: dict[str, str] | None = None,
) -> None:
    """Keep the build-spec pieces a filled tree cannot show, under `dest/build-spec/`.

    `dpkg-overrides` (`-DField=value` words lintian passes to `dpkg-source`) changes
    the `.dsc`. `pre-upstream.in` is kept, unfilled, only when it creates `debian/`
    in the orig. `pre-orig` (the filled one from `work`) is kept for every recipe that
    has one: it makes files in the orig that the tree cannot hold (non-UTF-8 names,
    old time stamps). `pre-build` (the filled one from `work`) is kept only when it makes
    orig tarballs next to the source directory, which the `.dsc` lists as components
    and signatures; what it does to the sources is in the tree already. The harness
    reads all three (`tests/common/mod.rs`). `post-build` (filled, see
    `vendor_post_build`) is kept for every recipe that has one, and `upload-type`
    for a source-only upload.
    """
    kept: list[tuple[str, Path]] = []
    if (spec / "dpkg-overrides").is_file():
        kept.append(("dpkg-overrides", spec / "dpkg-overrides"))
    if orig_has_debian and (spec / "pre-upstream.in").is_file():
        kept.append(("pre-upstream.in", spec / "pre-upstream.in"))
    # `diff/` files are added to the tree after the orig is made (the Debian diff's direct changes).
    if (spec / "diff").is_dir():
        for source in sorted((spec / "diff").iterdir()):
            if source.is_file():
                kept.append((f"diff/{source.name}", source))
    pre_build = work / "pre-build" if work is not None else None
    if pre_build is not None and pre_build.is_file() and ORIG_TARBALL_HOOK.search(read_text(pre_build)[0]):
        kept.append(("pre-build", pre_build))
        # lintian's upload builder signs the orig with `upstream/private-key.asc`
        # before `pre-build` runs; a hook that signs or re-signs the orig needs it.
        key = spec / "upstream" / "private-key.asc"
        if key.is_file():
            kept.append(("upstream/private-key.asc", key))
    pre_orig = work / "pre-orig" if work is not None else None
    if pre_orig is not None and pre_orig.is_file():
        kept.append(("pre-orig", pre_orig))
    post_build_work = work if work is not None and (work / "post-build").is_file() else None
    source_only = (values or {}).get("upload_type") == "source"
    build_options = BUILD_COMMAND_OPTIONS.search((values or {}).get("build_command", ""))
    if not kept and post_build_work is None and not source_only and build_options is None:
        return
    (dest / "build-spec").mkdir(exist_ok=True)
    if source_only:
        # `Upload-Type: source` makes lintian's upload builder run `dpkg-buildpackage -S`.
        (dest / "build-spec" / "upload-type").write_text("source\n", encoding="utf-8")
    if build_options is not None:
        # The `DEB_BUILD_OPTIONS` of the Build-Command, for the upload's dpkg-buildpackage.
        (dest / "build-spec" / "build-options").write_text(build_options.group(1) + "\n", encoding="utf-8")
    for name, source in kept:
        target = dest / "build-spec" / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, target)
    if post_build_work is not None:
        vendor_post_build(spec, post_build_work, dest, values or {})


def copy_filled_work(work: Path, dest: Path) -> None:
    """Copy filled recipe sources; leave package builds to the test runner."""
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    for child in work.iterdir():
        if child.name in SKIP_FROM_WORK:
            continue
        target = dest / child.name
        if child.is_dir():
            copy_contents(child, target)
        else:
            shutil.copy2(child, target)


def write_origin(dest: Path, version: str, commit: str, recipe_rel: str, skeleton: str) -> None:
    dest.write_text(
        "\n".join(
            [
                f"lintian {version} ({commit})",
                f"t/recipes/{recipe_rel}",
                f"Skeleton: {skeleton}",
                "",
                "Filled test-package sources from t/templates + t/skeletons and the",
                "build-spec overlay. Does not build .deb / .dsc / .changes; tests do that.",
                "Source-tree Parity lints a filled tree as-is. Binary-package Parity",
                "assembles deb skeletons. Source-package Parity assembles a .dsc from a",
                "filled Source tree. eval/hints is transcribed verbatim.",
                "",
                "License: GPL-2+ (same as lintian; see lintian debian/copyright).",
                "",
            ]
        ),
        encoding="utf-8",
    )


def copy_eval(recipe: Path, dest: Path) -> None:
    eval_src = recipe / "eval"
    eval_dir = dest / "eval"
    eval_dir.mkdir(parents=True, exist_ok=True)
    if not eval_src.is_dir():
        return
    for path in eval_src.iterdir():
        if path.is_file() and not path.name.endswith(".in"):
            shutil.copy2(path, eval_dir / path.name)


def import_recipe(
    lintian_root: Path,
    recipe_rel: str,
    dest_root: Path,
    version: str,
    commit: str,
) -> Path:
    recipe = lintian_root / "t/recipes" / recipe_rel
    spec = recipe / "build-spec"
    desc = read_fields(spec / "fill-values")
    skeleton = desc.get("Skeleton", "")
    if skeleton not in IMPORTABLE_SKELETONS:
        raise ValueError(f"{recipe_rel}: skeleton {skeleton!r} is not importable")

    dest = dest_root / Path(recipe_rel)
    with tempfile.TemporaryDirectory(prefix="debmagic-lintian-import-") as tmp:
        work = Path(tmp) / "work"
        work.mkdir()
        values = prepare_work(lintian_root, spec, work)
        if skeleton in SOURCE_TREE_SKELETONS:
            orig_has_debian = assemble_source_tree(work, dest, values)
            vendor_build_spec(spec, dest, orig_has_debian, work, values)
        else:
            copy_filled_work(work, dest)

    escape_git_dirs(dest)
    copy_eval(recipe, dest)
    write_origin(dest / "ORIGIN", version, commit, recipe_rel, skeleton)
    return dest


# Git cannot track a directory named `.git`, but `pre-upstream` hooks create
# them as cruft (lintian makes them at build time for the same reason). The
# vendored name is restored to `.git` when the Parity harness copies a recipe.
VENDORED_GIT_DIR = ".git.vendored"


def escape_git_dirs(root: Path) -> None:
    for directory, subdirs, _files in os.walk(root, topdown=False):
        if ".git" in subdirs:
            Path(directory, ".git").rename(Path(directory, VENDORED_GIT_DIR))


def all_importable_recipes(lintian_root: Path) -> list[str]:
    recipes: list[str] = []
    root = lintian_root / "t/recipes"
    for fill_values in root.glob("**/build-spec/fill-values"):
        skeleton = read_fields(fill_values).get("Skeleton", "")
        if skeleton not in IMPORTABLE_SKELETONS:
            continue
        recipe = fill_values.parent.parent
        recipes.append(str(recipe.relative_to(root)))
    recipes.sort()
    return recipes


def write_pin(dest_root: Path, version: str, commit: str) -> None:
    dest_root.mkdir(parents=True, exist_ok=True)
    (dest_root / "PIN").write_text(f"lintian {version}\ncommit {commit}\n", encoding="utf-8")


def write_parity_tests(suite_dir: Path) -> Path:
    """Regenerate `tests/lintian_parity.rs` from the recipes under `suite_dir` and the Rule catalogue."""
    rules = {rule.tag: rule for rule in catalogue.load_rules()}
    return parity_tests.write(parity_tests.select_recipes(suite.load_recipes(suite_dir), rules))


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", nargs="?", help="lintian version tag (for example 2.144.0)")
    parser.add_argument("--lintian-src", type=Path, help="existing lintian source tree (skip clone)")
    parser.add_argument(
        "--output",
        type=Path,
        default=PARITY_SUITE,
        help="Parity suite root (default: packages/debmagic/tests/lintian-parity)",
    )
    parser.add_argument(
        "--recipe",
        action="append",
        default=[],
        help="import only this recipe (path under t/recipes, repeatable); leaves PIN alone",
    )
    parser.add_argument(
        "--write-tests",
        action="store_true",
        help="regenerate tests/lintian_parity.rs from vendored recipes (also runs after import)",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if not args.version:
        if args.write_tests:
            print(write_parity_tests(args.output))
            return 0
        print("pass a lintian version to import, or --write-tests", file=sys.stderr)
        return 2

    with tempfile.TemporaryDirectory(prefix="debmagic-lintian-src-") as tmp:
        if args.lintian_src:
            lintian_root = args.lintian_src.resolve()
            commit = lintian.git_head(lintian_root) if (lintian_root / ".git").exists() else "unknown"
        else:
            lintian_root = Path(tmp) / "lintian"
            commit = lintian.git_clone(args.version, lintian_root)

        selected = args.recipe or all_importable_recipes(lintian_root)
        failed: list[tuple[str, BaseException]] = []
        for recipe_rel in selected:
            dest = args.output / Path(recipe_rel)
            try:
                dest = import_recipe(lintian_root, recipe_rel, args.output, args.version, commit)
                print(dest)
            except (OSError, subprocess.CalledProcessError, UnicodeDecodeError, ValueError) as error:
                failed.append((recipe_rel, error))
                print(f"FAIL {recipe_rel}: {error}", file=sys.stderr)
                if dest.exists() and not (dest / "ORIGIN").is_file():
                    shutil.rmtree(dest)
        if not args.recipe:
            write_pin(args.output, args.version, commit)
        print(write_parity_tests(args.output))
        if failed:
            print(f"{len(failed)} of {len(selected)} recipes failed", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
