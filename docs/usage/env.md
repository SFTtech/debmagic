# Environments

Every build and test runs in an Environment: a container, VM or chroot that a Driver creates for a package version or a standalone release.
debmagic remembers all Environments on this machine, so you can launch, inspect, reuse, script and clean them up.

```shell
debmagic env launch [options]                                   # create a persistent or leased Environment
debmagic env list [--kind <k>] [--json]                         # what exists, and in what state
debmagic env status [--id <ref>] [--kind <k>] [--json]          # runtime state, IP address and driver details
debmagic env start / stop [--id <ref>] [--kind <k>]             # start or stop a container
debmagic env exec [--id <ref>] [--kind <k>] [--] <command>...   # run a command directly
debmagic env shell [--id <ref>] [--kind <k>]                    # open the selected user's login shell
debmagic env file push/pull [--id <ref>] [--kind <k>] [-r] ...  # transfer files or directories
debmagic env mount add/rm/list [--id <ref>] [--kind <k>] ...    # manage bind mounts
debmagic env publish [--id <ref>] [--kind <k>] <image>          # snapshot an Environment as a Driver image
debmagic env keep [--id <ref>] [--kind <k>] [--json]            # hold exclusive ownership until EOF/signal
debmagic env image build/list/rm ...                            # build and manage reusable Driver images
debmagic env clean                                              # destroy everything Stale
debmagic env rm <id|prefix|name>...                             # destroy specific Environments
```

`env` is short for `debmagic environment`.
`--id` accepts a full id, a custom `--name`, or any unique hex prefix of an id (just like `git` or `docker`).
When `--id` is omitted, debmagic infers the Environment for the current Source tree; pass `--kind <build|test|none>` to disambiguate when a Source tree has multiple Environments (for example both `build` and `test`).

Pass `-v`/`--verbose` globally to stream underlying driver commands live instead of concise progress summaries.

## Working in a package

Launch once, then run commands from anywhere in the package tree:

```shell
debmagic env launch --driver lxd --mount-source=ro
cd debian
debmagic env exec -- pwd                    # /workspace
debmagic env exec -- dpkg-checkbuilddeps
debmagic env shell
```

`env` commands that need a package, `build` and `test` look for the nearest `debian/changelog`, starting in the current directory and walking up.
An explicit `--source-dir` names the exact package root instead.
`env exec` and `env shell` attach to an existing Environment; neither creates one nor installs dependencies.

Launching a package Environment installs dependencies according to `--kind`, but does not stage a copy of your checkout.
Use `--mount-source=ro` to see local edits immediately without allowing writes, or `--mount-source` for a writable checkout.
Before a build, `exec` and `shell` start at the source mount target (`/workspace` by default).
Ordinary `--mount` entries do not change the working directory.
After a build, the staged binary tree takes precedence, then the staged source tree.
A test Environment opens in its staged test tree when available.
Pass `--cwd` to override the starting directory, for example `debmagic env shell --cwd /workspace`.

## launch

`debmagic env launch` creates (or refreshes) an Environment without running a build or test:

```shell
# Inside a Debian package tree: build-deps installed, reused by `debmagic build --persistent`
debmagic env launch --driver lxd --mount-source

# Named standalone container for tooling or AI agents
debmagic env launch --standalone --name my-dev --distro noble --driver lxd \
  --with git --with python3 --with jq/proposed --nesting \
  --startup-ready=boot,network --mount ./repo:/workspace
```

Key options:

| Option | Description |
|---|---|
| `--name <name>` | Custom name for addressing the Environment (`debmagic env shell --id <name>`, `debmagic build --env <name>`) |
| `--standalone` | Launch without a Debian source tree (uses `--distro`, a profile's `distro`, `distro.default`, or `--base-image`) |
| `--kind <none\|build\|test>` | Environment purpose: `none` (clean release container), `build` (installs `build-essential` and `Build-Depends`), `test` (installs `autopkgtest` and `debian/tests/control` deps). Defaults to `build` in a package tree and `none` with `--standalone` |
| `--profile <name>` | Activate a `[environment.profile.<name>]` entry from `debmagic.toml` (repeatable) |
| `--no-default-profiles` | Skip profiles whose `activate` rule matches automatically |
| `--with <pkg>[=<ver>][/<archive>]` | Extra apt package to install during launch (short `-p`, repeatable; supports `=VERSION` and `/ARCHIVE` like `--pin`) |
| `--pin <pattern>[=<ver>][/<archive>]` | Pin a package, `src:<source>`, or glob to a version or archive without force-installing it (repeatable) |
| `--setup-cmd <cmd>` | Shell command run as root via `sh -ec` after apt installation (repeatable) |
| `--mount <host:container[:ro\|rw]>` | Bind-mount a host directory into the container (defaults to `rw`, repeatable). Mounts are overlays and do not change the container fingerprint |
| `--mount-source[=rw\|ro]` | Bind-mount the package root (the current directory or `--source-dir` with `--standalone`), writable by default |
| `--mount-source-target <path>` | Absolute path for the checkout inside the container (default `/workspace`) |
| `--base-image <image>` | Override the Driver base image. If no local image with that name exists yet and `[environment.profile.<image>]` is configured, debmagic auto-builds it first |
| `--nesting[=yes\|no]` | Enable container nesting (`security.nesting=true` on LXD/Incus) |
| `--driver-lxd-profile <name>` | Attach an LXD/Incus profile on creation (repeatable) |
| `--deb-src[=yes\|no]` | Enable `deb-src` apt source entries |
| `--startup-ready <checks>` | Readiness checks waited on after container start: `none`, `boot` (exec + cloud-init), `network` (non-loopback IP + default route). Comma-separated or repeatable; defaults to `environment.startup_ready` (`boot`) |
| `--force` | Recreate the container even if one with the same identity already exists |
| `--persistent <mode>` | Keep the Environment after launch (`always`, the default) or lease it with `--wait` (`no` or `on-failure`) |
| `--wait` | Hold exclusive ownership until stdin closes (EOF) or `SIGINT`/`SIGTERM`, then release or destroy per `--persistent` |
| `--json` | Emit JSON describing the launched Environment on stdout |

An unnamed `debmagic env launch` in a package tree uses the same default Environment identity as `debmagic build --persistent`, so subsequent persistent builds reuse it.
Builds and tests with `--persistent=no` or `--persistent=on-failure` automatically use a separate slot if a launched or `always`-persistent Environment occupies the default slot.

For a temporary Environment, use `debmagic env launch --wait --persistent=no`.
Both `no` and `on-failure` require `--wait` and use a fresh slot, so ending a lease cannot remove a previously launched Environment.
`on-failure` keeps the Environment if provisioning fails.
With the default `always`, ending `--wait` releases ownership without removing the Environment.

Pass `--env <id|prefix|name>` to `debmagic build` or `debmagic test` to run directly inside any existing Environment.

## Profiles

Reusable provisioning presets live under `[environment.profile.<name>]` in [`debmagic.toml`](config.md#environment-profiles).
Profiles merge by name across `~/.config/debmagic/config.toml`, `<source>/debian/debmagic.toml`, and `--config <file>`, and can inherit from other profiles via `base_profiles = [...]`.
The same profiles work both for live `env launch --profile <name>` and for baking reusable Driver images with `env image build <name>`.

## list and status

`debmagic env list [--kind <kind>]` prints every Environment (optionally filtered by kind) after asking each Driver whether its resource still exists.
Pass `--json` for machine-readable output.

| Column | Meaning |
|---|---|
| ID | Environment id, used by `--id` and `rm` (any unique prefix works) |
| NAME | Optional custom name (shown when any Environment is named) |
| PURPOSE | `none`, `build` or `test` |
| DRIVER | Isolation backend |
| PACKAGE | Package name and version (`-` for standalone) |
| DISTRO | Codename |
| PERSIST | Persistence of the run that created it: `no`, `on-failure`, or `always` |
| STATUS | `live`, `stale`, or `unreachable` |
| ATTACH | Number of open `shell` / `exec` sessions |
| SOURCE | Source tree path (`-` for standalone) |

An Environment is **Stale** when its Driver resource or Host root is gone, or when it has Persistence `no` and neither its creating command nor an attachment is still running.
`on-failure` and `always` Environments stay `live` after their command exits.
**Unreachable** means the Driver could not be queried, so debmagic cannot tell whether the Environment still exists.

`debmagic env status [--id <ref>] [--json]` (alias `inspect`) reports full details for one Environment, including whether it is running, its reachable IP address (when running in LXD/Incus or Docker), owner PID, and Driver metadata (such as the underlying container name and LXD project).

## start, stop and keep

```shell
debmagic env start --id my-box --startup-ready=boot,network
debmagic env stop --id my-box
debmagic env keep --id my-box [--json]
```

`start` and `stop` control the underlying container without removing it from the registry.
`start` accepts `--startup-ready` (defaulting to `environment.startup_ready`).
`stop` refuses while an attachment (`shell`/`exec`) is open.

`keep` claims exclusive ownership of an existing Environment for the lifetime of the `keep` process and releases it on stdin EOF, `SIGINT` or `SIGTERM` (just like `env launch --wait`).
If the owning process dies unexpectedly, debmagic detects the dead PID automatically on the next operation.

## shell

```shell
debmagic env shell                         # inside a Source tree: its only Environment
debmagic env shell --kind test             # inside a Source tree: pick the test Environment
debmagic env shell --id my-box             # by name, full id, or unique id prefix
debmagic env shell --id my-box -u 1000 --cwd /workspace
```

The interactive command is the selected user's login shell from the Environment's passwd database.
Runs as `root` in containers by default, or as the invoking user with the bare driver; override with `--user` and `--cwd`.

## exec

```shell
debmagic env exec dpkg -l 'libfoo*'
debmagic env exec --kind build -u 1000 --cwd /workspace git status --short
debmagic env exec --id my-box -e SECRET_TOKEN --env-file ./vars.env -- my-tool
```

The command runs directly, without an implicit shell, and debmagic returns its exit code.
`--` is optional once the executable name is reached (pass `--` if the command name starts with `-`).
It gets a terminal only when debmagic has one, so pipes and redirections work cleanly (driver status messages are written to stderr).
Use `sh -c` explicitly when shell expansion is wanted.

`-e KEY=VALUE` sets an environment variable; `-e KEY` without `=VALUE` forwards the variable from the host environment.
`--env-file <path>` reads `KEY=VALUE` lines from a file (skipping blank lines and `#` comments).
Docker forwards values through the driver subprocess environment rather than command-line arguments; LXD/Incus pass `KEY=VALUE` to `lxc exec --env` (`lxc exec` does not read `--env KEY` from its own process environment).

Without `--id`, debmagic picks the Environment of the current Source tree.
Environments of the version in `debian/changelog` take precedence over those of earlier versions.
If there are none or several (for example a build and a test Environment), it lists them and hints `--kind` or `--id`.

Each call opens a new attachment, so you can run several concurrently.
While an attachment is open, the Environment is kept, even with Persistence `no`, and a build or test that would reuse it refuses to start instead of resetting it under you.

## file

```shell
debmagic env file push --id my-box -r ./skills /tmp/skills
debmagic env file push --id my-box -u debmagic ./cfg.toml /home/debmagic/cfg.toml
debmagic env file pull --id my-box /workspace/output.log ./artifacts/output.log
debmagic env file push ./patch.diff /tmp/patch.diff     # inside a Source tree
```

`file push` and `file pull` transfer files between the host and the Environment across LXD, Incus, Docker and Bare drivers.
Missing parent directories are created automatically on both the container and the host.
Container pushes default to `root` ownership (matching `shell` and `exec`); pass `-u`/`--user` to own pushed files as another container user.
Pass `-r`/`--recursive` to copy directories: directory copies use exact-target semantics (`cp -rT`), placing the contents of `src` directly inside `dst` whether or not `dst` already exists.

## mount

```shell
debmagic env mount add --id my-box repo /path/to/repo /workspace
debmagic env mount add --id my-box cache /path/to/cache /cache --ro
debmagic env mount list --id my-box [--json]
debmagic env mount rm --id my-box repo
```

`mount add` attaches a host directory as a read-write bind mount by default (`--ro` for read-only).
LXD and Incus support adding and removing mounts on existing containers.
Docker sets mounts at creation time; to change one, recreate the container with `debmagic env launch --force`.

## publish and image

To avoid re-installing heavy toolchains or build dependencies on every container launch, build or snapshot reusable Driver images:

```shell
# Build the default build image for noble (`debmagic-noble-build`, auto-discovered by builds!)
debmagic env image build --driver lxd --distro noble

# Build a package-specific build or test image (`debmagic-<pkg>-<distro>-<kind>`)
# baking debian/control Build-Depends or debian/tests/control dependencies
debmagic env image build --for-package --driver lxd
debmagic env image build --for-package --kind test --driver lxd

# Build a clean custom image from a profile (including from an external `-c` config file)
debmagic -c git-ubuntu.toml env image build git-ubuntu-ai --kind none --driver lxd

# Or snapshot an existing Environment directly
debmagic env publish --id my-box my-ai-base --force

# Launch from a local image (or auto-build it if `[environment.profile.git-ubuntu-ai]` exists)
debmagic env launch --standalone --driver lxd --base-image git-ubuntu-ai --wait --json

# Inspect and remove local images
debmagic env image list --driver lxd [--json]
debmagic env image rm my-ai-base --driver lxd
```

`env image build` defaults to `--kind build` (installing `build-essential`), `--kind test` installs `autopkgtest` tooling, and `--kind none` starts from a clean base image.
When `[NAME]` is omitted, it publishes under `debmagic-<distro>-<kind>` (or `debmagic-<pkg>-<distro>-<kind>` with `--for-package`).
Whenever `build`, `test`, or `env launch` creates a container with no explicit `--base-image` or `base_images` entry, debmagic automatically discovers and uses `debmagic-<pkg>-<distro>-<kind>` if present, falling back to `debmagic-<distro>-<kind>`.
When `[NAME]` matches a configured `[environment.profile.<NAME>]`, that profile (and its `base_profiles`) is automatically used as the image recipe.
Mounts from profiles are treated as runtime overlays and skipped during image builds.

On LXD and Incus, images are published with `--compression none` for fast local spawning, and containers launched from a local image inherit its creation timestamp for `apt.update_age` freshness checks.

## clean and rm

Each package version gets its own Environment, so kept ones accumulate.

`debmagic env clean` destroys all **Stale** Environments on the machine and leaves healthy ones alone.
Unreachable Environments are skipped and reported.
An Environment that a concurrent run has just recreated is skipped too.

`debmagic env rm <id|prefix|name>...` (alias `remove`) destroys the given Environments, even healthy ones.
It refuses while an attachment or the owning command is still running, and refuses Unreachable Environments.
The remaining ids are still processed when one fails.

If the Driver fails to destroy its resource (for example `docker rm` fails), the Environment stays listed so the resource is not lost; retry once the Driver works.
`--force` removes the Environment anyway, also when it is Unreachable, and only warns if the Driver resource may have leaked.

## Data directory

The registry and the Host roots live under `$XDG_DATA_HOME/debmagic` (see [`environments_dir`](config.md)).
Keep this on a local filesystem.
With a network-mounted home directory, set `DEBMAGIC_DATA_DIR` to a local path.
