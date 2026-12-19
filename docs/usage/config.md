# Configuration (`debmagic.toml`)

Persistent build settings live in a `debmagic.toml` file.
Every option has a sensible default, so the file is optional — add only what you want to change.

## Search order

Config files are merged in order of increasing precedence, so later files override earlier ones:

1. `~/.config/debmagic/config.toml` — your machine-wide defaults (e.g. a fast `apt_mirror`).
2. `<source_dir>/debian/debmagic.toml` — per-package settings, committed with the source.
3. An explicit `--config <file>` passed on the command line.

Only files that exist are read; missing ones are skipped.
Command-line flags override whatever the merged config resolves to.

`DEBMAGIC_DATA_DIR` relocates the Environment registry (`db.sqlite`) and the default `environments_dir` together. A relative value is resolved to an absolute path against the current working directory. It is not a config file key.

## Options

All keys are optional.

| Key | Type | Default | CLI flag | Description |
|---|---|---|---|---|
| `driver.default` | enum | — | `--driver` | Build driver (`docker`, `bare`, `lxd`, `incus`) |
| `driver.persistent` | enum | `"on-failure"` | `--persistent` | How long the Environment outlives the claim: `"no"`, `"on-failure"`, or `"always"`. A bare `--persistent` means `always`. |
| `distro.default` | string | — | `--distro` | Default target distro codename used outside a package tree when `--distro` is omitted (e.g. `"noble"`, `"trixie"`). |
| `driver.docker.base_images` | map | — | — | Base image per distro, keyed by `"<distro>:<codename>"` (e.g. `"debian:trixie"`). Falls back to `docker.io/<distro>:<codename>`. For non-Debian/Ubuntu suites (e.g. `"yocto:kirkstone"`), the map entry is what makes the suite a known DistroVersion for Docker builds. |
| `driver.lxd.project` | string | — | `--driver-lxd-project` | LXD/Incus project to use. |
| `driver.lxd.profiles` | list | `[]` | `--driver-lxd-profile` | LXD/Incus profiles attached to newly created containers. |
| `driver.lxd.nesting` | bool | `false` | `--nesting` | Enable `security.nesting=true` on newly created containers. |
| `driver.lxd.vm` | enum / bool | `"auto"` | `--vm` | Virtual machine mode on LXD/Incus: `"auto"` (default: launches a VM in `debmagic test` when `debian/tests/control` requires `isolation-machine`, container otherwise), `"yes"`/`true`, or `"no"`/`false`. |
| `driver.lxd.base_images` | map | — | — | Base image per distro, keyed by `"<distro>:<codename>"`. Falls back to the driver's default remote image. Same custom-suite registry role as Docker's map for LXD/Incus. |
| `apt.mirror` | string | — | `--apt-mirror` | Mirror replacing the image's apt sources. |
| `apt.sources` | bool | `false` | `--deb-src` | Enable `deb-src` source entries alongside binary `deb` entries. |
| `apt.update_age` | string | `"1d"` | `--apt-update-age` | When a persistent environment re-runs `apt-get update && upgrade`: `"now"` (every build), `"never"` (only on creation), or a maximum age like `"1d"`, `"12h"`, `"30m"`. |
| `apt.proposed` | bool | `false` | `--proposed` | All newer packages from the [proposed suite](build.md#proposed-dependencies). |
| `apt.experimental` | bool | `false` | `--experimental` | What nothing else provides from [experimental](build.md#experimental), for unstable and testing. |
| `apt.archives` | map | — | `--archive` | [Extra archives](build.md#extra-archives) by name: a PPA or a `deb` line, e.g. `{ mine = "ppa:me/stuff" }`. |
| `apt.packages` | map | — | `--pin` / `--with` | [Package settings](build.md#package-versions-and-archives) by pattern: `from` (an archive) and `version`, e.g. `{ "src:bar" = { from = "proposed" } }`. |
| `environments_dir` | path | `$XDG_DATA_HOME/debmagic/environments` | — | Parent directory of Environment Host roots. Must be absolute or start with `~/`. The Environment registry is always `$XDG_DATA_HOME/debmagic/db.sqlite` (override both with `DEBMAGIC_DATA_DIR`). |
| `output_dir` | path | `build-area` | `-o`/`--output-dir` | Where build artifacts are exported; relative paths resolve against the package source directory. See [Output dir](build.md#output-dir). |
| `output_dir_fallback` | path | `build-debmagic` | — | Used instead of `output_dir` when upstream owns that directory; relative paths resolve against the package source directory. |
| `output_dir_clash` | enum | `fallback` | — | When upstream owns `output_dir`: `fallback` uses `output_dir_fallback`, `fail` stops. |
| `incremental` | bool | `false` | `--incremental` | Retain the environment and sync only source changes, preserving generated files. Forces Persistence `always`; incompatible with `clean`. |
| `source_sync_mode` | enum | `tracked` | `--source-sync` | Which source files are staged (see below). |
| `build_debug_symbols` | bool | `false` | `--debug-symbols` | Build the automatic `-dbgsym` debug symbol package. |
| `run_test` | bool | `true` | `--test` | Run the package's test suite during the build; `false` exports `DEB_BUILD_OPTIONS=nocheck` and the `nocheck` build profile, so tests and their build dependencies are skipped. |
| `sign.source` | enum | `auto` | `--sign` | How to sign the resulting `.changes`/`.dsc`/`.buildinfo`: `no` never, `keep` keeps any existing signature, `auto` skips what our key already signed, `force` always re-signs (see below). Whether a build signs at all is up to `build.sign_source`/`build.sign_binary`. |
| `sign.key` | string | — | `--sign-key` | GPG key ID/email to sign with; falls back to the Changed-By/Maintainer address. |
| `sign.tool` | enum | `gpg` | `--sign-tool` | OpenPGP implementation: `gpg`, `sequoia` (sq) or `custom` (uses `sign.sign_command`). |
| `sign.sign_command` | string | — | `--sign-command` | Custom signing command for `sign.tool = "custom"`, run without a shell with `{file}`/`{key}`/`{email}` placeholders; writes the clearsigned result to stdout. |
| `sign.notify` | bool | `notify` | `--notify` | Send a desktop notification via `notify-send` just before signing, so a hardware-key touch prompt isn't missed. |
| `clean` | bool | `false` | `--clean` | Run `debian/rules clean` before building. Disabled by default; incompatible with `incremental`. |
| `notify` | bool | `false` | `--notify` | Default for `build.notify`, `test.notify` and `sign.notify`. |
| `build.notify` | bool | `notify` | `--notify` | Desktop notification via `notify-send` and terminal bell when a build finishes; a build that signs notifies once, when signing starts (see [Notifications](build.md#notifications)). |
| `build.sign_source` | bool | `true` | `--sign` | Sign `build source` results without `--sign`, if a signing key is configured (see [Signing](build.md#signing)). |
| `build.sign_binary` | bool | `false` | `--sign` | Sign `build binary` results without `--sign`, if a signing key is configured. |
| `test.controller_location` | enum | `"host"` | `--controller-location` | Where `autopkgtest` runs: `"host"`, `"isolated"`, or `"in-testbed"`. |
| `test.launch_command` | string | `"autopkgtest"` | `--launch-command` | Command launching `autopkgtest` (binary name, path, or `"mount:<host-dir>:<cmd>"` for `"isolated"`). |
| `test.controller_driver` | enum | testbed driver | `--controller-driver` | Container driver for the sibling controller in `"isolated"` mode. |
| `test.controller_image` | string | — | `--controller-image` | Base image alias/tag for the sibling controller in `"isolated"` mode. |
| `test.capabilities` | list | `[]` | `--capability` | Extra autopkgtest capabilities to advertise (useful for `bare` or custom testbeds). |
| `test.notify` | bool | `notify` | `--notify` | Desktop notification via `notify-send` and terminal bell when `debmagic test` finishes. |
| `host_arch_variant` | string | — | `--host-arch-variant` | Build for a dpkg architecture variant (e.g. `"amd64v3"` on Ubuntu) -> `DEB_HOST_ARCH_VARIANT`. |
| `upstream.signature_check` | bool | `true` | `--signature-check` | Verify the upstream tarball's PGP signature against `debian/upstream/signing-key.asc` during `upstream fetch`/`switch` (see [Upstream](upstream.md#signature-verification)). |
| `upstream.repack` | bool | `true` | `--repack` | Strip the `Files-Excluded` paths from upstream and custom tarballs during `upstream fetch`/`switch` (see [Upstream](upstream.md#repacking)). |
| `upload.targets` | map | — | `debmagic upload <target>` | Named upload targets for [uploading](upload.md), merged field-by-field over the builtins (`ppa`, `ubuntu`, `debian`). |
| `environment.startup_ready` | list | `["boot"]` | `--startup-ready` | Readiness checks waited on after container start in `env launch` and `env start`: `"none"`, `"boot"`, `"network"`. |
| `environment.startup_ready_timeout_secs` | integer | `30` | — | Maximum seconds to wait for each startup readiness check. |
| `environment.profile.<name>` | table | — | `--profile <name>` | Named [Environment profiles](#environment-profiles) applied by `debmagic env launch` and `debmagic env image build`. |

### Environment profiles

`[environment.profile.<name>]` defines reusable provisioning layers and image recipes for `debmagic env launch` and `debmagic env image build`.
Profiles merge by name across `~/.config/debmagic/config.toml`, `debian/debmagic.toml` and `--config <file>`.

| Key | Type | Default | Description |
|---|---|---|---|
| `activate` | string or list | `"never"` | When the profile activates automatically: `"never"` (only when requested via `--profile`), `"always"` (every launch), or a list of kinds such as `["none", "build"]` (`none`, `build`, `test`). |
| `base_profiles` | list | `[]` | Other profile names to inherit from before applying this profile (depth-first, cycle-checked). |
| `distro` | string | — | Default target distro codename when building an image or launching standalone with this profile. |
| `base_image` | string | — | Base image override when not set via `--base-image`. |
| `apt_install` | list | `[]` | Apt packages to install into the Environment (supports `<pkg>[=<ver>][/<archive>]` like `--with`). |
| `apt_pin` | list | `[]` | Apt preferences pins without force-installing (supports `<pattern>[=<ver>][/<archive>]` like `--pin`). |
| `setup_commands` | list | `[]` | Shell commands run as root via `sh -ec` after apt installation (supports multi-line TOML strings `'''...'''`). |
| `mounts` | list | `[]` | Host bind mounts in `HOST:CONTAINER[:ro\|rw]` syntax (defaults to `rw`). Applied at launch time; skipped when baking images. |
| `deb_src` | bool | — | Enable or disable `deb-src` apt entries. |
| `nesting` | bool | — | Enable or disable container nesting (`security.nesting=true` on LXD/Incus). |
| `vm` | bool | — | Launch a virtual machine (`--vm` on LXD/Incus) instead of a container. |
| `lxd_profiles` | list | `[]` | LXD/Incus profiles attached to newly created containers. |

```toml
# ~/.config/debmagic/config.toml
[environment.profile.terminal]
activate = "always"
apt_install = ["kitty-terminfo"]

# debian/debmagic.toml or passed via `debmagic -c recipe.toml`
[environment.profile.dev]
activate = "never"
base_profiles = ["terminal"]
distro = "noble"
apt_install = ["ruff", "python3-pytest", "jq/proposed"]
apt_pin = ["src:foo/proposed"]
setup_commands = ['''
set -e
git config --system safe.directory '*'
''']
```

### `source_sync_mode`

| Value | Stages |
|---|---|
| `tracked` (default) | Git-tracked files, including uncommitted modifications. Untracked files are left out and reported as a warning. |
| `committed` | Same files as `tracked`, but fails if the worktree has uncommitted changes or untracked files. |
| `worktree` | Everything that isn't git-ignored, tracked or not. |

### `sign`

| Key | Type | Default | CLI flag | Description |
|---|---|---|---|---|
| `source` | enum | `auto` | `--sign` | How to sign after building: `no` never, `keep` keeps any existing signature, `auto` skips what our key already signed, `force` always re-signs. Whether a build signs at all is up to `build.sign_source`/`build.sign_binary`. |
| `key` | string | — | `--sign-key` | GPG key ID/email to sign with; falls back to the Changed-By/Maintainer address. |
| `tool` | enum | `gpg` | `--sign-tool` | OpenPGP implementation: `gpg` (sequoia's `sq`) or `custom` (uses `sign_command`). |
| `notify` | bool | top-level `notify` | `--notify` | Desktop notification via `notify-send` before signing. |
| `sign_command` | string | — | `--sign-command` | Custom signing command for `tool = "custom"`, like `debsign`'s `-p`. |
| `verify_command` | string | — | `--verify-command` (upstream switch) | Custom verification command for `sign.tool = "custom"`, run without a shell with `{file}`/`{signature}`/`{keyring}` placeholders; without `{signature}` the signature path is appended. Falls back to `sign_command`. |
| `signed_by_command` | string | — | — | Custom same-key check for `tool = "custom"` under `source = "auto"`: exit code 0 means the file's signature is ours (skip), anything else re-signs. Without it, `auto` always re-signs. |
| `fingerprint_command` | string | — | — | Custom key fingerprint reader for `tool = "custom"`, run without a shell with the `{file}` placeholder (or the key path appended): prints the primary key's fingerprint. Checks the signing keys of [PPAs](build.md#extra-archives). |
Signing always runs on the host with your gpg keyring — see [Signing](build.md#signing).

### `orig_tarball`

Where `debmagic build source` fetches the `orig` tarball from when it isn't already in the output dir or next to the source tree — see [Upstream](upstream.md#orig-tarballs-in-builds).

| Key | Type | Default | Description |
|---|---|---|---|
| `method` | enum | `launchpad` | `launchpad` (the distro archives via Launchpad's download URLs: Ubuntu first, then Debian), `debian` (Debian's own archive pool, without Launchpad), `ubuntu` (Ubuntu's own archive pool, without Launchpad), `custom` (requires `command`) or `disabled` (never fetch; build only with tarballs found locally). |
| `command` | string | — | Custom fetch command for `method = "custom"`, run via `sh -c` in the source dir with `{name}`/`{version}`/`{upstream_version}`/`{source_dir}`/`{output_dir}` placeholders. |
| `debian_mirror` | string | `https://deb.debian.org/debian` | Mirror root for `method = "debian"`, like an apt sources entry; `/pool` is appended. |
| `ubuntu_mirror` | string | `http://archive.ubuntu.com/ubuntu` | Mirror root for `method = "ubuntu"`; `/pool` is appended. |

### `upload`

See [Uploading](upload.md) for target resolution, builtins and pre-upload checks.

| Key | Type | Default | Description |
|---|---|---|---|
| `pre_upload_commands` | list | `[]` | Commands run via `sh -c` before uploading to any target, ahead of the target's own. |
| `targets.<name>.method` | enum | `scp` | Upload method: `scp` or `sftp`. |
| `targets.<name>.server` | string | — | Host to upload to. |
| `targets.<name>.incoming` | string | — | Remote directory; supports the `{target}` placeholder. |
| `targets.<name>.login` | string | ssh config | Login on the remote host; falls back to the ssh config user, then the local user. The Launchpad/Debian upload hosts expect your own username with a registered SSH key. |
| `targets.<name>.port` | int | — | Remote port. |
| `targets.<name>.tofu_hostkey` | bool | `true` | Trust the host key on first use (ssh's `StrictHostKeyChecking=accept-new`). The archive upload hosts publish stable keys; disable to require a known_hosts entry. |
| `targets.<name>.pre_upload_commands` | list | `[]` | Commands run via `sh -c` before uploading; non-zero aborts the upload. Run after the global `upload.pre_upload_commands`. |

## Example


```toml
build_debug_symbols = true
clean = false

[build]
sign_binary = true  # source builds sign by default, binary builds don't

[sign]
key = "you@example.com or gpg key id"
notify = true

[driver]
default = "lxd"
persistent = "always"

[apt]
mirror = "http://<mirror-host>/ubuntu"

[driver.docker]
# Optional image overrides for known Debian/Ubuntu releases, and the registry
# for custom apt/dpkg suites (family:codename):
# base_images = { "debian:trixie" = "my-trixie:latest", "yocto:kirkstone" = "my-yocto:latest" }

[driver.lxd]
# project = "my=lxd-project-id"
```
