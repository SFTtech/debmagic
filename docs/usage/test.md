# Running package tests

Quick reference for running a package's declared Debian autopkgtest tests with `debmagic test`.

## TL;DR

Run `debmagic test` from the package root or any subdirectory to run the tests in `debian/tests/control`.
Use a [local binary build](#choosing-a-local-build) or [test the archive's build](#testing-the-archives-build).

```shell
cd your-package
debmagic build binary --driver docker
debmagic test --driver docker
```

## What it does

By default, `debmagic test` uses a separate test Environment and installs the binaries from a prior build.
Each run stages fresh sources and test inputs, even when reusing a container.

Pass `--env <id|name>` to use an [existing Environment](env.md#launch) instead:

```shell
debmagic env launch --name dev --driver lxd
debmagic build binary --env dev
debmagic test --env dev --test-name smoke
```

`--env` selects the driver and distro and keeps the Environment after the run.
Tests reset only their own workspace, leaving staged build trees, incremental manifests and build outputs intact.
With a snapshot-capable driver and a `host` or `isolated` controller, debmagic restores the pre-test snapshot after successful tests and keeps the failing state for inspection.
`in-testbed` has no snapshot support: installed packages and other test changes can persist.
Snapshots never undo writes to bind mounts.

By default (`--controller-location host`), `autopkgtest` runs outside the testbed on the host and drives the testbed through `debmagic autopkgtest-virt`, giving full `revert` / `revert-full-system` snapshot restoration between tests, `reboot` support on LXD/Incus, and clean separation without installing `autopkgtest` inside the testbed.
Switch to `--controller-location isolated` on hosts without `autopkgtest` (runs `autopkgtest` in a cached sibling controller container connected via Unix socket), or `--controller-location in-testbed` to run `autopkgtest -- null` directly inside the testbed.

## Controller locations

Configure where `autopkgtest` runs with `--controller-location` (or `test.controller_location` in [`debmagic.toml`](config.md)):

| Location | How it runs | Snapshots / reboot | Notes |
|---|---|---|---|
| `host` (default) | Runs `test.launch_command` (`autopkgtest`) on the host against `debmagic autopkgtest-virt` | Yes (LXD/Incus/Docker revert; LXD/Incus reboot) | Set `test.launch_command` to point at a local `autopkgtest` git checkout (`runner/autopkgtest`) if desired |
| `isolated` | Runs `autopkgtest` inside a cached sibling controller container wired to the host over a Unix socket | Yes | Ideal on non-Debian hosts; use `mount:<host-dir>:<cmd>` in `test.launch_command` to run a host git checkout inside the controller |
| `in-testbed` | Installs and runs `autopkgtest -- null` directly inside the testbed | No | Minimal overhead; also works with `--driver bare --allow-host-test` |

You can also invoke `autopkgtest` directly against a debmagic-managed testbed:

```shell
autopkgtest pkg.dsc -- debmagic autopkgtest-virt --driver lxd --vm --distro resolute
```

## Testing the archive's build

By default, `debmagic test` tests your **locally built `.debs`** (from the last `debmagic build binary` or `--changes`).
To test the package directly from the **archive** instead (without a prior local build), pin the tested package (`src:<source>` or one of its binaries) via [`--pin`](build.md#package-versions-and-archives), `--proposed`, or `--experimental` — `autopkgtest` then installs the package under test from apt according to that pin when resolving `debian/tests/control` dependencies:

```shell
debmagic test --driver lxd --proposed=libfoo1       # proposed's build
debmagic test --driver lxd --pin src:foo/archive    # release + updates + security
debmagic test --driver lxd --pin src:foo/release    # GA release pocket only
debmagic test --driver lxd --pin src:foo/updates    # -updates pocket only
debmagic test --driver lxd --pin src:foo/security   # -security pocket only
debmagic test --driver lxd --pin src:foo=1.2-3      # a specific version
```

All binaries of the source get the same pin so their versions match; `--with` is only needed for *extra* packages not already pulled in by the test's `Depends:`.
The distro comes from `--env`, `--distro` or the changelog, and the test output goes to `<output dir>/<source>_<version>.test`.

## Available options

| Option | Description |
|---|---|
| `--env <id\|name>` | Run in an existing Environment and select a local build for its distro |
| `--driver <...>` | Test environment driver (defaults to the driver recorded on the prior binary-build Invocation) |
| `--vm[=auto\|yes\|no]` | Virtual machine mode on `lxd`/`incus`: `auto` (default: launches a VM automatically when any selected test in `debian/tests/control` declares `isolation-machine`, container otherwise), `yes` (bare `--vm`), or `no` |
| `--controller-location <where>` | Where `autopkgtest` runs: `host` (default), `isolated` (sibling controller container), or `in-testbed` (`null` backend inside the testbed) |
| `--launch-command <cmd>` | Command launching `autopkgtest` (binary name, path to a git checkout's `runner/autopkgtest`, or `mount:<host-dir>:<cmd>` for `isolated`) |
| `--controller-driver <...>` | Driver for the sibling controller container in `isolated` mode (defaults to the testbed driver) |
| `--controller-image <name>` | Base image for the sibling controller container in `isolated` mode |
| `--capability <cap>` | Declare an extra autopkgtest capability (repeatable; useful with `--driver bare` inside an externally managed container/VM) |
| `--test-name <name>` | Run only the named test from `debian/tests/control` (repeatable) |
| `--shell-fail` | Open an interactive shell in the testbed immediately when a test or setup step fails |
| `--shell` | Open an interactive shell in the testbed after every test |
| `--json` | Emit a structured JSON test report on stdout (routes autopkgtest output to stderr) |
| `-- <args...>` | Forward extra arguments verbatim to `autopkgtest` |
| `--persistent <mode>` | How long the test environment outlives this run: `on-failure` (default) keeps it when the tests fail, `always` keeps it after every run, `no` tears it down. A bare `--persistent` means `always` |
| `--strict` | Treat skipped tests and "no tests declared" as failures (exit code 2) |
| `--changes <path>` | Path to a `.changes` file whose directory supplies the built `.debs` (for pipeline use). Overrides the artifact path only; driver and distro still default to the prior binary-build Invocation |
| `--distro <name>` | Override the target distro for the test environment (defaults to the prior binary-build Invocation's distro, not the changelog) |
| `--proposed[=<packages>]` | Test against packages from the [proposed suite](build.md#proposed-dependencies): all newer ones, or only the listed ones. Naming this package [tests the archive's build](#testing-the-archives-build) |
| `--experimental[=<packages>]` | Test against the listed packages from [experimental](build.md#experimental); without a list, only what nothing else provides. Naming this package [tests the archive's build](#testing-the-archives-build) |
| `--with <package>[=<version>][/<archive>]` | Install an extra [package, optionally in a version or from an archive](build.md#package-versions-and-archives) (short `-p`) |
| `--pin <pattern>[=<version>][/<archive>]` | Pin a [package, `src:<source>`, or glob to a version or archive](build.md#package-versions-and-archives). Naming this package [tests the archive's build](#testing-the-archives-build) |
| `--archive [<name>=]<spec>` | Add an [archive like a PPA](build.md#extra-archives), e.g. to test a PPA's build with `--pin src:<source>/<name>` |
| `--apt-mirror <url>` | Mirror URL (same as [`debmagic build`](build.md)) |
| `--apt-update-age <when>` | Configure when to run `apt-get update` (same as [`debmagic build`](build.md#apt-update-age)) |
| `--source-dir <dir>` | Use this exact package root instead of searching the current directory and its parents |
| `--allow-host-test` | Allow the bare driver, which runs autopkgtest as root on the host |
| `--notify` | Desktop notification and terminal bell when the run finishes |

Driver-specific flags (`--driver-docker-base-image`, `--driver-lxd-*`) mirror `debmagic build`.

## Picking a driver

Use the same drivers as for builds. Pass `--driver` explicitly (or rely on the driver recorded on the prior binary-build Invocation):

| Driver | Isolation the Environment provides |
|---|---|
| `lxd` / `incus` (`--vm`) | Machine (`isolation-machine`, `isolation-container`, `reboot`, `revert-full-system`, `snapshot`) |
| `lxd` / `incus` | Container (`isolation-container`, `reboot`, `revert-full-system`, `snapshot`) |
| `docker` | Container (`isolation-container`, `revert-full-system`, `snapshot`) |
| `bare` | None by default — tests run as root on the host; requires `--allow-host-test` (use `--capability` to advertise externally provided isolation) |

In `host` and `isolated` controller modes, `debmagic autopkgtest-virt` advertises the driver's real capabilities directly.
In `in-testbed` mode, `autopkgtest` runs with the `null` backend and ignores only the isolation restrictions the environment satisfies.
The JSON report lists the capabilities available to that controller, not every feature of the underlying driver.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | All tests passed, or skips/no-tests were allowed |
| `1` | Test failure, erroneous package, or other autopkgtest error |
| `2` | Strict-only failure: skipped tests or no tests declared under `--strict` |
| `16` | Testbed / infrastructure failure (preserves autopkgtest's exit 16) |

autopkgtest skips tests whose `Restrictions:` the Environment cannot satisfy (for example `isolation-machine` on a container driver). Skips are reported loudly; use `--strict` to escalate them to exit code 2.

If no `debian/tests/control` exists (or it declares no tests), the run exits 0 with a notice — or exit 2 under `--strict`.

## Inspecting a failed test run

When tests fail with `--env`, `--persistent=on-failure` (the default) or `--persistent=always`, debmagic preserves the testbed.
The printed shell command opens the staged test sources, even when a build tree or checkout is present.
It includes a direct re-run hint for the last failing test from `debian/tests/control`.
If an earlier test failed before a subsequent test reverted the testbed, debmagic notes that and suggests `--test-name <name>` or `--shell-fail`.
A strict skip alone does not trigger `on-failure` retention.
`--persistent=no` always tears down the testbed and cannot be combined with `--env`.

Test output and logs are exported to a `<changes name>.test/` directory next to the `.changes` file (for `pkg_1.0-1_amd64.changes`, that is `pkg_1.0-1_amd64.test/`); the path is printed at the end of the run. A later run replaces that directory only if debmagic wrote it; otherwise the run fails rather than deleting it.

```shell
debmagic env shell --id <id> --cwd /debmagic/autopkgtest/source
```

## Choosing a local build

`debmagic test` looks up the latest successful binary build for this source tree whose exported `.changes` file still exists.
`--env` restricts that lookup to the selected Environment's distro, just like `--distro`.
If several releases match, select one with `--distro` or `--env`.
If none match, run `debmagic build binary` first or supply `--changes <path>`.

`--changes` overrides only the artifact path.
Without a matching prior build, supply `--env` or specify the driver and distro explicitly.

## Bare driver

The bare driver runs autopkgtest as root directly on the host.
This violates the no-leak principle for normal use — pass `--allow-host-test` to opt in explicitly.
