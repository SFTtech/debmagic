use std::path::PathBuf;

use crate::apt::AptOverrides;
use crate::build::source::SourceSyncMode;
use crate::driver::DriverType;
use crate::driver::config::DriverOverrides;
use crate::driver::driver_bare::DriverBareConfigOverrides;
use crate::driver::driver_docker::DriverDockerConfigOverrides;
use crate::driver::driver_lxd::DriverLxdConfigOverrides;
use crate::sign::{SignMode, SignOverrides, SignTool};
use crate::time::RefreshPolicy;
use crate::upload::UploadMethod;
use crate::upload::orig::IncludeOrig;
use crate::upstream::fetch::FetchFrom;
use clap::builder::BoolishValueParser;
use clap::{Args, Parser, Subcommand};
use debmagic_common::apt::{
    PackageInstallSpec, PackageSettings, Selection, parse_install_package, parse_package,
};

/// When to use colored output. Mirrors common CLI conventions; `auto` is the
/// default and respects the `NO_COLOR` environment variable.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorChoice {
    /// enable when stderr is a terminal and NO_COLOR is unset
    #[default]
    Auto,
    /// force enable colors
    Always,
    /// disable colors
    Never,
}

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Cli {
    #[arg(short, long, help = "Path to config file")]
    pub config: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = ColorChoice::Auto,
        help_heading = "Global",
        help = "configure output coloring"
    )]
    pub color: ColorChoice,

    #[arg(
        short,
        long,
        global = true,
        action = clap::ArgAction::SetTrue,
        help_heading = "Global",
        help = "Stream verbose driver and provisioning command output"
    )]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    #[command(about = "Build a debian package: 'binary' (.deb) or 'source' (.dsc) packages")]
    Build(Box<BuildSubcommandArgs>),
    #[command(
        name = "environment",
        alias = "env",
        about = "Launch and manage environments, open a shell, or execute commands"
    )]
    Environment(EnvSubcommandArgs),
    #[command(about = "Run the package's declared Debian autopkgtest tests against a prior build")]
    Test(Box<TestSubcommandArgs>),
    #[command(
        name = "autopkgtest-virt",
        hide = true,
        about = "Autopkgtest virtualisation server backed by debmagic Environments"
    )]
    AutopkgtestVirt(Box<AutopkgtestVirtArgs>),
    #[command(
        about = "Lint a package: source tree, binary package (.deb/.udeb/.ddeb), or source package (.dsc)"
    )]
    Lint(LintSubcommandArgs),
    #[command(about = "GPG-sign a .changes file (and its .dsc/.buildinfo) on the host")]
    Sign(SignSubcommandArgs),
    #[command(
        about = "Upload a .changes file (and everything it references) to an upload target, dput-style"
    )]
    Upload(UploadSubcommandArgs),
    #[command(about = "Inspect the debmagic configuration")]
    Config(ConfigSubcommandArgs),
    #[command(about = "Query and switch upstream versions")]
    Upstream(UpstreamSubcommandArgs),
    #[command(about = "Add entries to debian/changelog")]
    Changelog(ChangelogSubcommandArgs),
    #[command(about = "Show version information")]
    Version {},
}

#[derive(Args, Debug)]
pub struct ChangelogSubcommandArgs {
    #[command(subcommand)]
    pub command: ChangelogCommands,
}

#[derive(Subcommand, Debug)]
pub enum ChangelogCommands {
    #[command(
        about = "Add an UNRELEASED entry on top of debian/changelog, keeping the current version"
    )]
    New(ChangelogNewArgs),
}

#[derive(Args, Debug)]
pub struct ChangelogNewArgs {
    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Args, Debug)]
pub struct UpstreamSubcommandArgs {
    #[command(subcommand)]
    pub command: UpstreamCommands,
}

#[derive(Subcommand, Debug)]
pub enum UpstreamCommands {
    #[command(
        about = "List available upstream versions from debian/watch, newest eligible by default"
    )]
    List(UpstreamListArgs),
    #[command(about = "Fetch the orig tarball of an upstream version into the output dir")]
    Fetch(UpstreamFetchCliArgs),
    #[command(
        about = "Switch the package tree to an upstream version: fetch its orig tarball, replace the tree (keeping debian/)"
    )]
    Switch(UpstreamSwitchArgs),
}

#[derive(Args, Debug)]
pub struct UpstreamListArgs {
    #[arg(
        long,
        help = "Show all candidate versions, not just the newest newer than the changelog's"
    )]
    pub all: bool,

    #[arg(
        long,
        help = "Show the N versions newer than the changelog's, not just the newest"
    )]
    pub previous: Option<usize>,

    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Args, Debug)]
pub struct UpstreamFetchCliArgs {
    #[arg(
        help = "The upstream version to fetch, or 'latest' for the newest. Defaults to the changelog's upstream version"
    )]
    pub version: Option<String>,

    #[command(flatten)]
    pub fetch: UpstreamFetchArgs,
}

#[derive(Args, Debug)]
pub struct UpstreamSwitchArgs {
    #[arg(help = "The upstream version to switch to, or 'latest' for the newest")]
    pub version: String,

    #[command(flatten)]
    pub fetch: UpstreamFetchArgs,
}

/// Flags shared between `debmagic upstream fetch` and `debmagic upstream switch`.
#[derive(Args, Debug)]
pub struct UpstreamFetchArgs {
    #[arg(
        short,
        long,
        value_enum,
        default_value_t = FetchFrom::Auto,
        help = "Where to get the orig tarball: 'auto' (default) tries the 'orig_tarball.method' setting, then upstream; 'upstream' downloads the release from debian/watch; 'launchpad', 'ubuntu' and 'debian' fetch it from the distro archives; 'custom' runs 'orig_tarball.command'"
    )]
    pub from: FetchFrom,

    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        help = "Strip the Files-Excluded paths of debian/copyright from upstream and custom tarballs, re-creating them as xz with the watch file's repack suffix. --repack=no keeps the tarball as-is and lists the excluded files it still contains. Distro archive tarballs are never repacked. Defaults to the 'upstream.repack' setting in the config file (yes if unset)"
    )]
    pub repack: Option<bool>,

    #[arg(
        long = "signature-check",
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        help = "Verify the upstream tarball signature against debian/upstream/signing-key.asc. Defaults to the 'upstream.signature_check' setting in the config file (yes if unset)"
    )]
    pub signature_check: Option<bool>,

    #[arg(
        long = "verify-command",
        help = "Custom verification command for sign.tool = 'custom', run without a shell. Supports {file}, {signature} and {keyring} placeholders; without {signature} the signature path is appended. Defaults to the 'sign.verify_command' setting, falling back to 'sign.sign_command'."
    )]
    pub verify_command: Option<String>,

    #[arg(
        long,
        help = "Replace an existing orig tarball for the version instead of keeping it"
    )]
    pub force: bool,

    #[arg(
        long,
        help = "Only report what would happen, without touching anything"
    )]
    pub dry_run: bool,

    #[arg(short, long, help = "Output directory for the orig tarball")]
    pub output_dir: Option<PathBuf>,

    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Args, Debug)]
pub struct ConfigSubcommandArgs {
    #[command(subcommand)]
    pub command: ConfigCommands,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCommands {
    #[command(
        about = "Print the effective config as TOML, and which config file paths were considered"
    )]
    Show(ConfigShowSubcommandArgs),
    #[command(about = "Print a single config value, addressed by dotted key (e.g. 'sign.key')")]
    Get(ConfigGetSubcommandArgs),
    #[command(about = "Set a single config value, addressed by dotted key (e.g. 'sign.key ROFL')")]
    Set(ConfigSetSubcommandArgs),
}

#[derive(Args, Debug)]
pub struct ConfigShowSubcommandArgs {
    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Args, Debug)]
pub struct ConfigGetSubcommandArgs {
    #[arg(help = "Config key, dotted path like 'sign.key' or 'driver.default'")]
    pub key: String,

    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Args, Debug)]
pub struct ConfigSetSubcommandArgs {
    #[arg(help = "Config key, dotted path like 'sign.key' or 'driver.default'")]
    pub key: String,

    #[arg(
        help = "Value to set; parsed as TOML when valid (true, 3, [\"a\"]), else treated as a string"
    )]
    pub value: String,

    #[arg(
        long,
        help = "Write to the user-wide config file instead of the project's debian/debmagic.toml"
    )]
    pub global: bool,

    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Args, Debug, Clone)]
pub struct CommonCli {
    #[arg(
        short,
        long,
        help = "Source directory containing debian/. Build, test and package environment commands search the current directory and its parents by default"
    )]
    pub source_dir: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct DockerArgs {
    #[arg(
        id = "docker-base-image",
        long = "driver-docker-base-image",
        help_heading = "Environment & Driver",
        help = "If passed will override the base image for the current build"
    )]
    pub base_image: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct LxdArgs {
    #[arg(
        id = "lxd-base-image",
        long = "driver-lxd-base-image",
        help_heading = "Environment & Driver",
        help = "Override the base image (image alias) for the LXD/Incus container"
    )]
    pub base_image: Option<String>,

    #[arg(
        long = "driver-lxd-project",
        help_heading = "Environment & Driver",
        help = "LXD/Incus project to register the container in"
    )]
    pub project: Option<String>,

    #[arg(
        id = "lxd-profiles",
        long = "driver-lxd-profile",
        value_name = "PROFILE",
        help_heading = "Environment & Driver",
        help = "LXD/Incus profile to attach to the container (repeatable)"
    )]
    pub profiles: Vec<String>,
}

/// Flags shared by the commands that run in a driver environment
/// (`debmagic build`, `debmagic test`, `debmagic env launch`).
#[derive(Args, Debug, Clone, Default)]
pub struct EnvironmentArgs {
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "always",
        action = clap::ArgAction::Set,
        help_heading = "Environment & Driver",
        help = "Keep the environment 'always' (default for launch), 'on-failure' (default for build/test), or 'no'. A bare --persistent means 'always'. Launch requires --wait unless the environment is kept always."
    )]
    pub persistent: Option<crate::driver::Persistence>,

    #[arg(
        long = "base-image",
        help_heading = "Environment & Driver",
        help = "Override the base image for the selected container driver (shorthand for --driver-<driver>-base-image)"
    )]
    pub base_image: Option<String>,

    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        help_heading = "Environment & Driver",
        help = "Enable nested container support (security.nesting=true on LXD/Incus). Bare --nesting means yes"
    )]
    pub nesting: Option<bool>,

    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "yes",
        action = clap::ArgAction::Set,
        value_name = "AUTO|YES|NO",
        help_heading = "Environment & Driver",
        help = "Virtual machine mode on LXD/Incus: 'auto' (default: launches a VM in `debmagic test` when debian/tests/control requires isolation-machine, container otherwise), 'yes' (bare --vm), or 'no'"
    )]
    pub vm: Option<crate::driver::driver_lxd::VmMode>,

    #[command(flatten)]
    pub docker: DockerArgs,

    #[command(flatten)]
    pub lxd: LxdArgs,

    #[arg(
        long = "apt-mirror",
        help_heading = "Apt & Packages",
        help = "Apt mirror URL to use inside the environment instead of the default archive.ubuntu.com/security.ubuntu.com/deb.debian.org, e.g. http://my-mirror.example/ubuntu. Ignored by the bare driver."
    )]
    pub apt_mirror: Option<String>,

    #[arg(
        long = "deb-src",
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        help_heading = "Apt & Packages",
        help = "Enable deb-src apt sources inside the environment. Bare --deb-src means yes. Ignored by the bare driver."
    )]
    pub deb_src: Option<bool>,

    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
        value_name = "PACKAGES",
        help_heading = "Apt & Packages",
        help = "Take packages from the suite the release's updates migrate from (e.g. '<release>-proposed'): all newer ones, or only the comma-separated PACKAGES (binary names, 'src:<source>' or globs), like --pin <package>/proposed. 'no' disables it. Ignored by the bare driver."
    )]
    pub proposed: Option<Selection>,

    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
        value_name = "PACKAGES",
        help_heading = "Apt & Packages",
        help = "Take packages from Debian experimental for an unstable or testing environment: those nothing else provides, or only the comma-separated PACKAGES, like --pin <package>/experimental. 'no' disables it. Ignored by the bare driver."
    )]
    pub experimental: Option<Selection>,

    #[arg(
        long = "with",
        short = 'p',
        value_name = "PACKAGE[=VERSION][/ARCHIVE]",
        value_parser = parse_install_package,
        help_heading = "Apt & Packages",
        help = "Install an extra binary PACKAGE (optional =VERSION and/or /ARCHIVE: 'archive', 'release', 'updates', 'security', 'proposed', 'experimental', or an extra --archive / ppa:<owner>/<name>). Repeatable. Ignored by the bare driver."
    )]
    pub with_packages: Vec<PackageInstallSpec>,

    #[arg(
        long = "pin",
        value_name = "PATTERN[=VERSION][/ARCHIVE]",
        value_parser = parse_package,
        help_heading = "Apt & Packages",
        help = "Pin PATTERN (a binary package, 'src:<source>' for all its binaries, or a glob) to VERSION or ARCHIVE ('archive', 'release', 'updates', 'security', 'proposed', 'experimental', or an extra --archive) without force-installing it. In `debmagic test`, naming this package tests that archive build instead of local .debs. Repeatable. Ignored by the bare driver."
    )]
    pub pins: Vec<(String, PackageSettings)>,

    #[arg(
        long = "archive",
        value_name = "[NAME=]SPEC",
        value_parser = crate::apt::parse_archive_arg,
        help_heading = "Apt & Packages",
        help = "Add an archive: a PPA as 'ppa:<owner>/<name>[@<suite>]', the suite defaulting to the target Ubuntu release. NAME (by default SPEC) is the ARCHIVE of --with/--pin; without packages picked from it, apt takes all newer ones from it. Repeatable. Ignored by the bare driver."
    )]
    pub archives: Vec<(String, String)>,

    #[arg(
        long = "apt-update-age",
        help_heading = "Apt & Packages",
        help = "When a persistent environment runs 'apt-get update/upgrade' again: 'now' (every run), 'never' (only on first creation), or a maximum age of the last upgrade like '1d' (the default), '12h', '30m'. Defaults to the 'apt_update_age' setting in the config file. Ignored by the bare driver."
    )]
    pub apt_update_age: Option<RefreshPolicy>,
}

/// Signing flags shared by `debmagic build` and `debmagic sign`.
#[derive(Args, Debug)]
pub struct SignArgs {
    #[arg(
        long = "sign-key",
        help_heading = "Signing",
        help = "GPG key ID/email to sign with. Defaults to the 'sign.key' setting in the config file, or the Changed-By/Maintainer address of the file being signed if unset."
    )]
    pub sign_key: Option<String>,

    #[arg(
        long = "sign-tool",
        value_enum,
        help_heading = "Signing",
        help = "OpenPGP implementation to sign with: 'gpg' (default), 'sequoia' (sq), or 'custom' (uses --sign-command). Defaults to the 'sign.tool' setting in the config file."
    )]
    pub sign_tool: Option<SignTool>,

    #[arg(
        long = "sign-command",
        help_heading = "Signing",
        help = "Custom signing command for --sign-tool custom, run without a shell. Supports {file}, {key} and {email} placeholders; writes the clearsigned result to stdout. Defaults to the 'sign.sign_command' setting in the config file."
    )]
    pub sign_command: Option<String>,
}

impl SignArgs {
    pub fn overrides(&self) -> SignOverrides {
        SignOverrides {
            key: self.sign_key.clone(),
            tool: self.sign_tool,
            command: self.sign_command.clone(),
        }
    }
}

/// `--notify`, shared by the commands that take long or need attention.
#[derive(Args, Debug)]
pub struct NotifyArgs {
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = BoolishValueParser::new(),
        help = "Send a desktop notification via notify-send and ring the terminal bell when the command finishes or signing needs a key touch, overriding the 'notify', 'build.notify', 'test.notify' and 'sign.notify' settings. A finished build that signs notifies once, when signing starts."
    )]
    pub notify: Option<bool>,
}

/// Flags shared between `debmagic build binary` and `debmagic build source`.
#[derive(Args, Debug)]
pub struct CommonBuildArgs {
    #[arg(
        short,
        long,
        help = "Output directory for the package artifacts (relative paths resolve against the current working directory)"
    )]
    pub output_dir: Option<PathBuf>,

    #[arg(
        short,
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        help = "Synchronize changed source inputs to preserve build outputs. Forces --persistent=always"
    )]
    pub incremental: Option<bool>,

    #[arg(
        long = "source-sync",
        help = "Which source files are staged into the build tree: 'tracked' stages git-tracked files including uncommitted changes and warns about untracked files (default), 'committed' additionally fails if the worktree is dirty, 'worktree' stages everything that is not git-ignored. Defaults to the 'source_sync_mode' setting in the config file."
    )]
    pub source_sync: Option<SourceSyncMode>,

    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = BoolishValueParser::new(),
        help = "Run 'debian/rules clean' before building, like plain dpkg-buildpackage does unless passed -nc. Defaults to the 'clean' setting in the config file (false if unset); non-incremental builds already stage a clean source tree, while incremental builds preserve outputs by design. For source builds this also installs build-dependencies first, since a clean target usually needs its own tooling."
    )]
    pub clean: Option<bool>,

    #[arg(
        long = "host-arch-variant",
        help = "Build for a dpkg architecture variant (e.g. 'amd64v3' on Ubuntu), like dpkg-buildpackage's --host-arch-variant. Sets DEB_HOST_ARCH_VARIANT for the build, which makes the Ubuntu vendor hook append the variant's -march= flags and names the .changes file after the variant. Defaults to the 'host_arch_variant' setting in the config file."
    )]
    pub host_arch_variant: Option<String>,

    #[arg(
        long = "changes-option",
        help = "Extra field for the .changes file, passed to dpkg-buildpackage as-is, e.g. --changes-option=-DVcs-Git=https://... (repeatable)"
    )]
    pub changes_options: Vec<String>,

    #[arg(
        long,
        help = "After building (and signing, if enabled), upload the resulting .changes to this upload target ('name' or 'name:parameter', e.g. 'ppa:user/repo')"
    )]
    pub upload: Option<String>,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Emit machine-readable build summary JSON on stdout (routes build logs to stderr)"
    )]
    pub json: bool,

    #[arg(
        long,
        value_enum,
        num_args = 0..=1,
        default_missing_value = "auto",
        help_heading = "Signing",
        help = "Sign the resulting .changes/.dsc/.buildinfo after building: 'auto' (the default when passed without a value) signs what is unsigned and skips what our key already signed, 'keep' keeps any existing signature, 'force' always re-signs, 'no' never signs. Without --sign, source builds sign if 'build.sign_source' (default yes) and binary builds if 'build.sign_binary' (default no) is set, with the 'sign.source' mode (auto if unset), but only when a signing key is configured."
    )]
    pub sign: Option<SignMode>,

    #[command(flatten)]
    pub signing: SignArgs,

    #[arg(
        short,
        long,
        help_heading = "Environment & Driver",
        help = "Build driver type. Defaults to the 'driver' key in debmagic.toml; without either, source-only builds use 'bare', since those need no build-deps or compilation."
    )]
    pub driver: Option<DriverType>,

    #[arg(
        long,
        help_heading = "Environment & Driver",
        help = "Target distribution to build for, overriding the changelog's (e.g. 'trixie', 'noble', or a suite declared in base_images). If not provided, use the single distro from changelog."
    )]
    pub distro: Option<String>,

    #[arg(
        long = "env",
        value_name = "ID_OR_NAME",
        help_heading = "Environment & Driver",
        help = "Run the build inside an existing named or identified Environment (see `debmagic env list`)"
    )]
    pub env: Option<String>,

    #[arg(
        long = "bare-ignore-release",
        help_heading = "Environment & Driver",
        help = "With the bare driver, build even though the target distro differs from the host's os-release. The host must still provide the build dependencies itself."
    )]
    pub bare_ignore_release: bool,

    #[command(flatten)]
    pub environment: EnvironmentArgs,

    #[command(flatten)]
    pub notify: NotifyArgs,

    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Args, Debug)]
pub struct BuildSubcommandArgs {
    #[command(subcommand)]
    pub target: BuildTarget,
}

#[derive(Subcommand, Debug)]
pub enum BuildTarget {
    #[command(about = "Build binary .deb packages")]
    Binary(BinaryTargetArgs),
    #[command(
        about = "Build a source package only (.dsc + tarball, plus .buildinfo/.changes), no build-deps or compilation required"
    )]
    Source(SourceTargetArgs),
}

#[derive(Args, Debug)]
pub struct BinaryTargetArgs {
    #[arg(
        long = "debug-symbols",
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        help = "Also build the automatic '-dbgsym' debug symbol package"
    )]
    pub debug_symbols: Option<bool>,

    #[arg(
        long = "test",
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = BoolishValueParser::new(),
        help = "Run the package's test suite during the build. Defaults to the 'run_test' setting in the config file (true if unset); --test=no exports DEB_BUILD_OPTIONS=nocheck and the nocheck build profile, so tests and test-only build dependencies are skipped."
    )]
    pub test: Option<bool>,

    #[command(flatten)]
    pub build: CommonBuildArgs,
}

#[derive(Args, Debug)]
pub struct SourceTargetArgs {
    #[arg(
        long = "include-orig",
        value_enum,
        default_value_t = IncludeOrig::Auto,
        help = "Include the orig tarball in the source upload: 'auto' (default) includes it only when the archive cannot have it yet (a new upstream version or a deltarebase onto Debian), 'yes' always, 'no' never"
    )]
    pub include_orig: IncludeOrig,

    #[command(flatten)]
    pub build: CommonBuildArgs,
}

#[derive(Args, Debug, Clone, Default)]
pub struct EnvTargetArgs {
    #[arg(
        long,
        value_name = "ID|NAME",
        help = "Target Environment by id, unique id prefix, or name; when omitted, inferred from the current Source tree"
    )]
    pub id: Option<String>,

    #[arg(
        long,
        value_enum,
        help = "Environment kind ('none', 'build', 'test'); narrows Source-tree inference when --id is omitted"
    )]
    pub kind: Option<crate::driver::EnvironmentPurpose>,
}

#[derive(Args, Debug)]
pub struct EnvSubcommandArgs {
    #[command(subcommand)]
    pub command: EnvCommands,
}

/// Mode for `--mount-source[=ro|rw]`: bare `--mount-source` means `rw`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, clap::ValueEnum)]
pub enum MountMode {
    Rw,
    Ro,
}

/// Provisioning flags shared by `debmagic env launch` and `debmagic env image build`.
#[derive(Args, Debug, Clone, Default)]
pub struct EnvProvisionArgs {
    #[arg(
        short,
        long,
        help = "Environment driver type (docker, lxd, incus, bare). Defaults to 'driver.default' in debmagic.toml"
    )]
    pub driver: Option<DriverType>,

    #[arg(
        long,
        help = "Target distribution (e.g. 'trixie', 'noble', 'resolute'). Defaults to debian/changelog in a package tree, or distro.default"
    )]
    pub distro: Option<String>,

    #[arg(
        long = "profile",
        value_name = "NAME",
        help = "Activate a named [environment.profile.<NAME>] profile from debmagic.toml (repeatable)"
    )]
    pub profiles: Vec<String>,

    #[arg(
        long = "no-default-profiles",
        action = clap::ArgAction::SetTrue,
        help = "Skip profiles that activate automatically from debmagic.toml"
    )]
    pub no_default_profiles: bool,

    #[arg(
        long = "setup-cmd",
        value_name = "COMMAND",
        help = "Shell command to run as root via `sh -ec` after apt provisioning (repeatable)"
    )]
    pub setup_cmds: Vec<String>,

    #[command(flatten)]
    pub environment: EnvironmentArgs,
}

#[derive(Args, Debug, Clone)]
pub struct EnvLaunchArgs {
    #[arg(
        long,
        help = "Assign a custom unique name to the Environment (instead of the package's default slot)"
    )]
    pub name: Option<String>,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Create a standalone Environment not tied to a Debian source package tree"
    )]
    pub standalone: bool,

    #[arg(
        long,
        value_enum,
        help = "Environment purpose/kind: 'none' (clean release container), 'build' (installs package build-deps), 'test' (installs autopkgtest). Defaults to 'build' in a package tree, 'none' with --standalone"
    )]
    pub kind: Option<crate::driver::EnvironmentPurpose>,

    #[command(flatten)]
    pub provision: EnvProvisionArgs,

    #[arg(
        long = "mount",
        value_name = "HOST:CONTAINER[:ro|rw]",
        help = "Bind-mount a host directory into the container (defaults to rw; repeatable)"
    )]
    pub mounts: Vec<String>,

    #[arg(
        long = "mount-source",
        value_enum,
        num_args = 0..=1,
        default_missing_value = "rw",
        action = clap::ArgAction::Set,
        help = "Bind-mount the package/project directory (default /workspace, rw) and start shell/exec there unless a build or test tree is staged"
    )]
    pub mount_source: Option<MountMode>,

    #[arg(
        long = "mount-source-target",
        default_value = "/workspace",
        help = "Container path used by --mount-source"
    )]
    pub mount_source_target: String,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Recreate the Environment container even if one with the same identity already exists"
    )]
    pub force: bool,

    #[arg(
        long = "startup-ready",
        value_enum,
        value_delimiter = ',',
        action = clap::ArgAction::Append,
        help = "Readiness conditions to wait for after container start: 'none', 'boot', 'network' (comma-separated or repeatable; defaults to environment.startup_ready, i.e. 'boot')"
    )]
    pub startup_ready: Vec<crate::driver::StartupReadiness>,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Hold exclusive ownership until stdin closes (EOF) or SIGINT/SIGTERM, then release or destroy per --persistent"
    )]
    pub wait: bool,

    #[arg(long, help = "Emit the launched Environment details as JSON on stdout")]
    pub json: bool,

    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Subcommand, Debug)]
pub enum EnvCommands {
    #[command(about = "Launch a fresh or reusable Environment")]
    Launch(Box<EnvLaunchArgs>),
    #[command(
        about = "List Environments in the machine-local registry",
        visible_alias = "ls"
    )]
    List {
        #[arg(
            long,
            value_enum,
            help = "Filter listed Environments by kind ('none', 'build', 'test')"
        )]
        kind: Option<crate::driver::EnvironmentPurpose>,
        #[arg(long, help = "Emit machine-readable JSON")]
        json: bool,
    },
    #[command(
        about = "Inspect one Environment's status, runtime state, address and driver metadata",
        visible_alias = "inspect"
    )]
    Status {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(long, help = "Emit machine-readable JSON")]
        json: bool,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(about = "Start a stopped Environment")]
    Start {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(
            long = "startup-ready",
            value_enum,
            value_delimiter = ',',
            action = clap::ArgAction::Append,
            help = "Readiness conditions to wait for after starting: 'none', 'boot', 'network' (comma-separated or repeatable; defaults to environment.startup_ready, i.e. 'boot')"
        )]
        startup_ready: Vec<crate::driver::StartupReadiness>,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(about = "Stop a running Environment")]
    Stop {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(
        about = "Hold exclusive ownership of an Environment until stdin EOF or SIGINT/SIGTERM"
    )]
    Keep {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(long, help = "Emit Environment details as JSON once claimed")]
        json: bool,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(about = "Destroy all Stale Environments")]
    Clean,
    #[command(
        about = "Destroy Environments, even healthy ones",
        visible_alias = "remove"
    )]
    Rm {
        #[arg(
            required = true,
            help = "Environment ids, unique prefixes, or names (see `debmagic env list`)"
        )]
        ids: Vec<String>,
        #[arg(
            long,
            help = "Destroy even when the Environment is Unreachable, without Driver cooperation"
        )]
        force: bool,
    },
    #[command(about = "Open the selected user's login shell in an Environment")]
    Shell {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(
            short,
            long,
            help = "User (name or uid); defaults to root in containers"
        )]
        user: Option<String>,
        #[arg(
            long,
            help = "Working directory inside the container (e.g. /workspace)"
        )]
        cwd: Option<String>,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(about = "Run a command directly in an Environment, without a shell")]
    Exec {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(
            short,
            long,
            help = "User (name or uid); defaults to root in containers"
        )]
        user: Option<String>,
        #[arg(
            long,
            help = "Working directory inside the container (e.g. /workspace)"
        )]
        cwd: Option<String>,
        #[arg(
            short = 'e',
            long = "env",
            value_name = "KEY[=VALUE]",
            help = "Set an environment variable inside the command (omit =VALUE to forward from the host environment; repeatable)"
        )]
        env: Vec<String>,
        #[arg(
            long = "env-file",
            value_name = "PATH",
            help = "Read KEY=VALUE environment variables from a file (repeatable)"
        )]
        env_files: Vec<PathBuf>,
        #[command(flatten)]
        common: CommonCli,
        #[arg(
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            help = "Command and arguments to execute directly (`--` is optional)"
        )]
        command: Vec<String>,
    },
    #[command(about = "Transfer files between the host and an Environment")]
    File(EnvFileSubcommandArgs),
    #[command(about = "Manage host bind mounts attached to an Environment")]
    Mount(EnvMountSubcommandArgs),
    #[command(about = "Snapshot an existing Environment into a reusable Driver image")]
    Publish {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(help = "Target Driver image alias/tag name")]
        image_name: String,
        #[arg(
            long,
            action = clap::ArgAction::SetTrue,
            help = "Overwrite an existing image with the same name"
        )]
        force: bool,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(about = "Build, list and remove reusable Driver images")]
    Image(EnvImageSubcommandArgs),
}

#[derive(Args, Debug)]
pub struct EnvFileSubcommandArgs {
    #[command(subcommand)]
    pub command: EnvFileCommands,
}

#[derive(Subcommand, Debug)]
pub enum EnvFileCommands {
    #[command(about = "Copy a file or directory from the host into an Environment")]
    Push {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(help = "Local host source path")]
        local: PathBuf,
        #[arg(help = "Absolute destination path inside the Environment")]
        remote: String,
        #[arg(
            short,
            long,
            action = clap::ArgAction::SetTrue,
            help = "Copy directories recursively"
        )]
        recursive: bool,
        #[arg(
            short,
            long,
            help = "Owner user inside the Environment (defaults to root)"
        )]
        user: Option<String>,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(about = "Copy a file or directory from an Environment to the host")]
    Pull {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(help = "Absolute source path inside the Environment")]
        remote: String,
        #[arg(help = "Local host destination path")]
        local: PathBuf,
        #[arg(
            short,
            long,
            action = clap::ArgAction::SetTrue,
            help = "Copy directories recursively"
        )]
        recursive: bool,
        #[command(flatten)]
        common: CommonCli,
    },
}

#[derive(Args, Debug)]
pub struct EnvMountSubcommandArgs {
    #[command(subcommand)]
    pub command: EnvMountCommands,
}

#[derive(Subcommand, Debug)]
pub enum EnvMountCommands {
    #[command(about = "Attach a host directory as a bind mount (defaults to rw)")]
    Add {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(help = "Mount device name")]
        name: String,
        #[arg(help = "Host directory path")]
        host_path: PathBuf,
        #[arg(help = "Absolute target path inside the Environment")]
        container_path: String,
        #[arg(
            long,
            action = clap::ArgAction::SetTrue,
            help = "Mount read-only (default is read-write)"
        )]
        ro: bool,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(about = "Remove an attached bind mount", visible_alias = "remove")]
    Rm {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(help = "Mount device name")]
        name: String,
        #[command(flatten)]
        common: CommonCli,
    },
    #[command(about = "List bind mounts attached to an Environment")]
    List {
        #[command(flatten)]
        target: EnvTargetArgs,
        #[arg(long, help = "Emit machine-readable JSON")]
        json: bool,
        #[command(flatten)]
        common: CommonCli,
    },
}

#[derive(Args, Debug)]
pub struct EnvImageSubcommandArgs {
    #[command(subcommand)]
    pub command: EnvImageCommands,
}

#[derive(Subcommand, Debug)]
pub enum EnvImageCommands {
    #[command(about = "Build and publish a reusable Driver image from a temporary Environment")]
    Build(Box<EnvImageBuildArgs>),
    #[command(about = "List local images stored by a Driver")]
    List {
        #[arg(
            short,
            long,
            help = "Driver type (docker, lxd, incus). Defaults to 'driver.default' in debmagic.toml"
        )]
        driver: Option<DriverType>,
        #[arg(long, help = "Emit machine-readable JSON")]
        json: bool,
        #[command(flatten)]
        lxd: LxdArgs,
    },
    #[command(
        about = "Delete a local image stored by a Driver",
        visible_alias = "remove"
    )]
    Rm {
        #[arg(help = "Image alias/tag name to delete")]
        name: String,
        #[arg(
            short,
            long,
            help = "Driver type (docker, lxd, incus). Defaults to 'driver.default' in debmagic.toml"
        )]
        driver: Option<DriverType>,
        #[command(flatten)]
        lxd: LxdArgs,
    },
}

#[derive(Args, Debug)]
pub struct EnvImageBuildArgs {
    #[arg(
        help = "Image alias/tag name to publish; defaults to debmagic-<distro>-<kind> (or debmagic-<pkg>-<distro>-<kind> with --for-package). If a [environment.profile.<NAME>] profile exists, it is used as the recipe"
    )]
    pub name: Option<String>,

    #[arg(
        long,
        value_enum,
        help = "Image purpose/kind: 'build' (default; installs build-essential, and package Build-Depends with --for-package), 'test' (installs autopkgtest, and debian/tests/control deps with --for-package), or 'none' (clean base + profiles/--with/--setup-cmd only)"
    )]
    pub kind: Option<crate::driver::EnvironmentPurpose>,

    #[arg(
        long = "for-package",
        action = clap::ArgAction::SetTrue,
        help = "Read the current Debian source tree (debian/changelog, debian/control, debian/tests/control, debian/debmagic.toml), bake its build/test deps into the image, and default the image name to debmagic-<pkg>-<distro>-<kind>"
    )]
    pub for_package: bool,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Overwrite an existing image with the same name"
    )]
    pub force: bool,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Keep the temporary builder Environment instead of deleting it after publishing"
    )]
    pub keep: bool,

    #[command(flatten)]
    pub provision: EnvProvisionArgs,

    #[command(flatten)]
    pub common: CommonCli,
}

#[derive(Args, Debug)]
pub struct TestSubcommandArgs {
    #[arg(
        long = "test-name",
        value_name = "NAME",
        help = "Run only the named autopkgtest test from debian/tests/control (repeatable)"
    )]
    pub test_names: Vec<String>,

    #[arg(
        long,
        help = "Path to a .changes file whose directory supplies the built .debs (for pipeline use)"
    )]
    pub changes: Option<PathBuf>,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Treat skipped tests and 'no tests declared' as failures (exit code 2)"
    )]
    pub strict: bool,

    #[arg(
        long = "shell-fail",
        action = clap::ArgAction::SetTrue,
        help = "Run an interactive shell in the testbed immediately when a test or setup step fails"
    )]
    pub shell_fail: bool,

    #[arg(
        long = "shell",
        action = clap::ArgAction::SetTrue,
        help = "Run an interactive shell in the testbed after every test"
    )]
    pub shell: bool,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Emit machine-readable test summary JSON on stdout (routes autopkgtest output to stderr)"
    )]
    pub json: bool,

    #[arg(
        long = "controller-location",
        value_enum,
        help_heading = "Controller",
        help = "Where the autopkgtest controller runs: 'host' (default), 'isolated' (sibling controller container), or 'in-testbed' (null backend inside the testbed). Defaults to 'test.controller_location' in debmagic.toml"
    )]
    pub controller_location: Option<crate::config::ControllerLocation>,

    #[arg(
        long = "launch-command",
        value_name = "CMD",
        help_heading = "Controller",
        help = "Command to invoke autopkgtest (binary name, path to a git checkout's runner/autopkgtest, or 'mount:<host-dir>:<cmd>' for --controller-location=isolated). Defaults to 'test.launch_command'"
    )]
    pub launch_command: Option<String>,

    #[arg(
        long = "controller-driver",
        help_heading = "Controller",
        help = "Driver for the sibling controller container when --controller-location=isolated. Defaults to 'test.controller_driver' or the testbed driver"
    )]
    pub controller_driver: Option<DriverType>,

    #[arg(
        long = "controller-image",
        help_heading = "Controller",
        help = "Base image for the sibling controller container when --controller-location=isolated. Defaults to 'test.controller_image'"
    )]
    pub controller_image: Option<String>,

    #[arg(
        long = "capability",
        value_name = "CAP",
        help_heading = "Controller",
        help = "Declare an additional autopkgtest capability (e.g. 'isolation-container', 'reboot'; repeatable). Useful with --driver bare inside an externally managed container/VM"
    )]
    pub capabilities: Vec<String>,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help_heading = "Controller",
        help = "Allow running tests with the bare driver, which executes autopkgtest as root on the host"
    )]
    pub allow_host_test: bool,

    #[arg(
        short,
        long,
        help_heading = "Environment & Driver",
        help = "Driver type for the test environment. Defaults to the driver recorded on the prior binary-build Invocation."
    )]
    pub driver: Option<DriverType>,

    #[arg(
        long,
        help_heading = "Environment & Driver",
        help = "Override the target distribution for the test environment. Defaults to the distro of the prior binary-build Invocation, not the changelog."
    )]
    pub distro: Option<String>,

    #[arg(
        long = "env",
        value_name = "ID_OR_NAME",
        help_heading = "Environment & Driver",
        help = "Run in an existing Environment and select binaries for its distro, keeping its build trees intact (see `debmagic env list`)"
    )]
    pub env: Option<String>,

    #[command(flatten)]
    pub environment: EnvironmentArgs,

    #[command(flatten)]
    pub notify: NotifyArgs,

    #[command(flatten)]
    pub common: CommonCli,

    #[arg(
        last = true,
        value_name = "AUTOPKGTEST_ARG",
        help = "Extra arguments forwarded verbatim to autopkgtest (after '--')"
    )]
    pub extra_args: Vec<String>,
}

#[derive(Args, Debug)]
pub struct AutopkgtestVirtArgs {
    #[arg(
        long = "env-controller",
        value_name = "SOCKET",
        help = "Connect to an existing debmagic environment remote controller Unix socket"
    )]
    pub env_controller: Option<PathBuf>,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Preserve the testbed on 'close' instead of reverting/destroying it"
    )]
    pub preserve_on_close: bool,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Internal print-execute-command helper: execute COMMAND over --env-controller"
    )]
    pub exec: bool,

    #[arg(
        short,
        long,
        help = "Driver type for standalone mode (when --env-controller is omitted)"
    )]
    pub driver: Option<DriverType>,

    #[arg(
        long,
        help = "Target distribution for standalone mode (when --env-controller is omitted)"
    )]
    pub distro: Option<String>,

    #[arg(
        long = "capability",
        value_name = "CAP",
        help = "Extra autopkgtest capability to advertise (repeatable)"
    )]
    pub capabilities: Vec<String>,

    #[command(flatten)]
    pub environment: EnvironmentArgs,

    #[arg(
        last = true,
        value_name = "COMMAND",
        help = "Command and arguments executed when --exec is set"
    )]
    pub command: Vec<String>,
}

#[derive(Args, Debug)]
pub struct LintSubcommandArgs {
    /// What to lint: a source tree directory, or any number of artifacts (`.deb`, `.udeb`,
    /// `.ddeb`, `.dsc`, `.changes`, `.buildinfo`). Artifacts of the same source package and
    /// version are linted together as a group; a `.changes`, `.dsc` or `.buildinfo` also pulls in
    /// the files it names from its directory. Without a path, lints the current directory.
    pub subjects: Vec<PathBuf>,

    #[command(flatten)]
    pub common: CommonCli,

    #[arg(
        long,
        action = clap::ArgAction::Append,
        value_delimiter = ',',
        help = "Select Rules by Code, Tag, or Code prefix, replaces the default set"
    )]
    pub select: Vec<String>,

    #[arg(
        long,
        action = clap::ArgAction::Append,
        value_delimiter = ',',
        help = "Subtract Rules from the current set by Code, Tag, or Code prefix"
    )]
    pub ignore: Vec<String>,

    #[arg(
        long = "fail-on",
        value_delimiter = ',',
        help = "Severity rungs that make lint exit non-zero (error, warning, info, pedantic). Warning does not imply error; default is error only when unset"
    )]
    pub fail_on: Vec<crate::lint::Severity>,

    #[arg(
        long,
        short = 'j',
        value_parser = clap::value_parser!(usize),
        help = "Worker threads for running Rules (default: available parallelism, at most one per Rule)"
    )]
    pub threads: Option<usize>,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Print bringup time, initialization shared across Rules, and time spent on each Rule"
    )]
    pub timings: bool,

    #[arg(
        long = "include-dir",
        value_name = "DIR",
        hide = true,
        help = "Lintian-style directory whose vendors/*/*/data files replace the vendored data tables they name (test harness only)"
    )]
    pub include_dir: Option<PathBuf>,

    #[arg(
        long = "show-overrides",
        action = clap::ArgAction::SetTrue,
        conflicts_with = "no_override",
        help = "Also print Diagnostics suppressed by a Lintian override file, as 'O:' lines after their 'N:' justification"
    )]
    pub show_overrides: bool,

    #[arg(
        long = "no-override",
        action = clap::ArgAction::SetTrue,
        conflicts_with = "show_overrides",
        help = "Do not apply Lintian override files, so no Diagnostic is suppressed and unused-override is not reported"
    )]
    pub no_override: bool,
}

impl LintSubcommandArgs {
    /// How the Lintian override files are applied, from `--show-overrides` and `--no-override`.
    pub fn override_mode(&self) -> crate::lint::OverrideMode {
        if self.no_override {
            crate::lint::OverrideMode::Off
        } else if self.show_overrides {
            crate::lint::OverrideMode::Show
        } else {
            crate::lint::OverrideMode::Hide
        }
    }
}

#[derive(Args, Debug)]
pub struct SignSubcommandArgs {
    #[arg(
        long,
        value_enum,
        default_value = "auto",
        help = "'auto' skips files our key already signed, 'force' always re-signs."
    )]
    pub mode: SignMode,

    #[command(flatten)]
    pub signing: SignArgs,

    #[command(flatten)]
    pub notify: NotifyArgs,

    #[arg(
        short,
        long,
        help = "Directory holding the .changes file when no file is given (default 'build-area' under the package source directory)."
    )]
    pub output_dir: Option<PathBuf>,

    #[command(flatten)]
    pub common: CommonCli,

    #[arg(
        help = "The .changes, .buildinfo or .dsc file to sign; when omitted, located via debian/changelog and --output"
    )]
    pub file: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct UploadSubcommandArgs {
    #[arg(
        help = "Upload target: 'name' or 'name:parameter' (e.g. 'ppa:user/repo'), resolved from [upload.targets] in the config, merging over the builtins (ppa, ubuntu, debian)"
    )]
    pub target: String,

    #[arg(
        long,
        value_enum,
        help = "Upload method: 'scp' or 'sftp'. Overrides the target's 'method'"
    )]
    pub method: Option<UploadMethod>,

    #[arg(long, help = "Server to upload to. Overrides the target's 'server'")]
    pub server: Option<String>,

    #[arg(
        long,
        help = "Remote directory to upload into. Overrides the target's 'incoming'"
    )]
    pub incoming: Option<String>,

    #[arg(
        long,
        help = "Login on the remote server. Overrides the target's 'login'"
    )]
    pub login: Option<String>,

    #[arg(long, help = "Remote port. Overrides the target's 'port'")]
    pub port: Option<u16>,

    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = true,
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        help = "Run the target's pre_upload_commands; --hooks=no skips them"
    )]
    pub hooks: bool,

    #[arg(
        long,
        action = clap::ArgAction::SetTrue,
        help = "Upload even if a successful upload to this target is already recorded"
    )]
    pub force: bool,

    #[arg(
        long,
        value_enum,
        num_args = 0..=1,
        default_missing_value = "auto",
        help = "Sign the .changes right before uploading: 'auto' (the default when passed without a value) signs what is unsigned and skips what our key already signed, 'force' always re-signs. Defaults to the 'sign.source' setting in the config file (no if unset)."
    )]
    pub sign: Option<SignMode>,

    #[arg(
        long = "include-orig",
        value_enum,
        help = "Include the orig tarball in the upload: 'auto' includes it only when the archive cannot have it yet (a new upstream version or a deltarebase onto Debian), 'yes' always, 'no' never. Rewrites and re-signs the .changes when it disagrees"
    )]
    pub include_orig: Option<IncludeOrig>,

    #[command(flatten)]
    pub notify: NotifyArgs,

    #[command(flatten)]
    pub common: CommonCli,

    #[arg(
        help = "The .changes file to upload; when omitted, located via debian/changelog and the output dir"
    )]
    pub changes: Option<PathBuf>,
}

impl EnvironmentArgs {
    /// Collect the `[apt]` overrides from the CLI flags.
    pub fn apt_overrides(&self) -> AptOverrides {
        let mut packages = Vec::new();
        let mut install = Vec::new();
        let mut whole = |selection: &Option<Selection>, archive: &str| match selection {
            None => None,
            Some(Selection::All) => Some(true),
            Some(Selection::Off) => Some(false),
            Some(Selection::Only(patterns)) => {
                packages.extend(patterns.iter().map(|pattern| {
                    let from = Some(archive.to_string());
                    let settings = PackageSettings {
                        from,
                        version: None,
                    };
                    (pattern.clone(), settings)
                }));
                None
            }
        };
        let proposed = whole(&self.proposed, "proposed");
        let experimental = whole(&self.experimental, "experimental");
        packages.extend(self.pins.iter().cloned());
        for spec in &self.with_packages {
            if !install.contains(&spec.package) {
                install.push(spec.package.clone());
            }
            if spec.has_pin() {
                packages.push((spec.package.clone(), spec.settings.clone()));
            }
        }
        AptOverrides {
            mirror: self.apt_mirror.clone(),
            update_age: self.apt_update_age,
            sources: self.deb_src,
            proposed,
            experimental,
            packages,
            install,
            archives: self.archives.clone(),
        }
    }

    /// Collect the driver-specific overrides from the CLI flags.
    pub fn driver_overrides(&self) -> DriverOverrides {
        DriverOverrides {
            docker: DriverDockerConfigOverrides {
                base_image: self
                    .docker
                    .base_image
                    .clone()
                    .or_else(|| self.base_image.clone()),
            },
            bare: DriverBareConfigOverrides {},
            lxd: DriverLxdConfigOverrides {
                base_image: self
                    .lxd
                    .base_image
                    .clone()
                    .or_else(|| self.base_image.clone()),
                project: self.lxd.project.clone(),
                profiles: self.lxd.profiles.clone(),
                nesting: self.nesting,
                vm: self.vm,
            },
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Persistence;
    use test_case::test_case;

    fn parse_test(args: &[&str]) -> TestSubcommandArgs {
        let cli = Cli::try_parse_from([&["debmagic", "test"], args].concat()).unwrap();
        match cli.command {
            Commands::Test(args) => *args,
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test_case(&[], None; "absent")]
    #[test_case(&["--vm"], Some(crate::driver::driver_lxd::VmMode::Yes); "bare flag")]
    #[test_case(&["--vm=auto"], Some(crate::driver::driver_lxd::VmMode::Auto); "auto")]
    #[test_case(&["--vm=yes"], Some(crate::driver::driver_lxd::VmMode::Yes); "yes")]
    #[test_case(&["--vm=no"], Some(crate::driver::driver_lxd::VmMode::No); "no")]
    fn vm_flag(args: &[&str], expected: Option<crate::driver::driver_lxd::VmMode>) {
        let parsed = parse_test(args);
        assert_eq!(parsed.environment.vm, expected);
        assert_eq!(parsed.environment.driver_overrides().lxd.vm, expected);
    }

    #[test_case(&[], None; "absent")]
    #[test_case(&["--persistent"], Some(Persistence::Always); "bare flag")]
    #[test_case(&["--persistent=always"], Some(Persistence::Always); "always")]
    #[test_case(&["--persistent=on-failure"], Some(Persistence::OnFailure); "on failure")]
    #[test_case(&["--persistent=no"], Some(Persistence::No); "no")]
    fn persistent_flag(args: &[&str], expected: Option<Persistence>) {
        let args = parse_test(args);
        assert_eq!(args.environment.persistent, expected);
    }

    #[test_case(&[], None; "absent")]
    #[test_case(&["--proposed"], Some(Selection::All); "bare flag")]
    #[test_case(&["--proposed=no"], Some(Selection::Off); "no")]
    #[test_case(&["--proposed=libfoo,src:bar"], Some(Selection::Only(vec!["libfoo".into(), "src:bar".into()])); "packages")]
    fn proposed_flag(args: &[&str], expected: Option<Selection>) {
        assert_eq!(parse_test(args).environment.proposed, expected);
    }

    #[test]
    fn package_lists_become_package_settings() {
        let args = parse_test(&[
            "--proposed=libfoo1",
            "--experimental",
            "--pin",
            "src:bar=1.0/release",
            "--with",
            "jq/proposed",
            "-p",
            "curl",
        ]);
        let overrides = args.environment.apt_overrides();
        assert_eq!(overrides.proposed, None);
        assert_eq!(overrides.experimental, Some(true));
        let packages: Vec<_> = overrides
            .packages
            .iter()
            .map(|(p, s)| (p.as_str(), s))
            .collect();
        assert_eq!(
            packages,
            [
                ("libfoo1", &parse_package("x/proposed").unwrap().1),
                ("src:bar", &parse_package("x=1.0/release").unwrap().1),
                ("jq", &parse_package("x/proposed").unwrap().1),
            ]
        );
        assert_eq!(overrides.install, ["jq", "curl"]);
    }

    #[test]
    fn experimental_flag_is_a_selection() {
        let args = parse_test(&["--experimental"]).environment;
        assert_eq!(args.experimental, Some(Selection::All));
        assert!(Cli::try_parse_from(["debmagic", "test", "--experimental=a b"]).is_err());
    }

    #[test_case(&["shell"], None, None, None; "inferred environment")]
    #[test_case(&["shell", "--id", "bld-abc", "-u", "1000"], Some("bld-abc"), None, Some("1000"); "id and user")]
    #[test_case(&["shell", "--kind", "test"], None, Some(crate::driver::EnvironmentPurpose::Test), None; "kind filter")]
    fn env_shell(
        args: &[&str],
        id: Option<&str>,
        kind: Option<crate::driver::EnvironmentPurpose>,
        user: Option<&str>,
    ) {
        let cli = Cli::try_parse_from([&["debmagic", "env"], args].concat()).unwrap();
        let Commands::Environment(args) = cli.command else {
            panic!("unexpected command {:?}", cli.command);
        };
        let EnvCommands::Shell {
            target,
            user: parsed_user,
            ..
        } = args.command
        else {
            panic!("unexpected env command {:?}", args.command);
        };
        assert_eq!(target.id.as_deref(), id);
        assert_eq!(target.kind, kind);
        assert_eq!(parsed_user.as_deref(), user);
    }

    #[test]
    fn env_exec_parses_with_and_without_double_dash() {
        let with_sep = Cli::try_parse_from([
            "debmagic", "env", "exec", "--id", "bld-abc", "-u", "1000", "--", "echo", "-n", "hello",
        ])
        .unwrap();
        let Commands::Environment(args) = with_sep.command else {
            panic!("unexpected command {:?}", with_sep.command);
        };
        let EnvCommands::Exec {
            target,
            user,
            command,
            ..
        } = args.command
        else {
            panic!("unexpected env command {:?}", args.command);
        };
        assert_eq!(target.id.as_deref(), Some("bld-abc"));
        assert_eq!(user.as_deref(), Some("1000"));
        assert_eq!(command, ["echo", "-n", "hello"]);

        let without_sep = Cli::try_parse_from([
            "debmagic", "env", "exec", "--id", "bld-abc", "-u", "1000", "echo", "-n", "hello",
        ])
        .unwrap();
        let Commands::Environment(args) = without_sep.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Exec {
            target,
            user,
            command,
            ..
        } = args.command
        else {
            panic!("unexpected env command");
        };
        assert_eq!(target.id.as_deref(), Some("bld-abc"));
        assert_eq!(user.as_deref(), Some("1000"));
        assert_eq!(command, ["echo", "-n", "hello"]);
    }

    #[test]
    fn env_exec_requires_command() {
        assert!(Cli::try_parse_from(["debmagic", "env", "exec"]).is_err());
        assert!(Cli::try_parse_from(["debmagic", "env", "shell", "--", "echo", "hi"]).is_err());
    }

    #[test]
    fn env_target_flags_only_apply_to_target_subcommands() {
        // `--id` is rejected at parse time on non-target subcommands.
        assert!(Cli::try_parse_from(["debmagic", "env", "launch", "--id", "x"]).is_err());
        assert!(Cli::try_parse_from(["debmagic", "env", "list", "--id", "x"]).is_err());
        assert!(Cli::try_parse_from(["debmagic", "env", "clean", "--id", "x"]).is_err());
        assert!(Cli::try_parse_from(["debmagic", "env", "rm"]).is_err());
        assert!(Cli::try_parse_from(["debmagic", "env", "image", "build", "--id", "x"]).is_err());

        // `--kind` works on `list` and is rejected on `clean` / `rm` / `image list`.
        let list = Cli::try_parse_from(["debmagic", "env", "list", "--kind", "test"]).unwrap();
        let Commands::Environment(args) = list.command else {
            panic!("unexpected command");
        };
        assert!(matches!(
            args.command,
            EnvCommands::List {
                kind: Some(crate::driver::EnvironmentPurpose::Test),
                json: false,
            }
        ));
        assert!(Cli::try_parse_from(["debmagic", "env", "clean", "--kind", "build"]).is_err());
        assert!(Cli::try_parse_from(["debmagic", "env", "rm", "--kind", "build", "x"]).is_err());
    }

    fn parse_lint(args: &[&str]) -> Result<LintSubcommandArgs, clap::Error> {
        Cli::try_parse_from([&["debmagic", "lint"], args].concat()).map(|cli| match cli.command {
            Commands::Lint(args) => args,
            other => panic!("unexpected command {other:?}"),
        })
    }

    #[test]
    fn lint_override_mode_defaults_to_hide() {
        let args = parse_lint(&[]).unwrap();
        assert!(!args.show_overrides && !args.no_override);
        assert_eq!(args.override_mode(), crate::lint::OverrideMode::Hide);
    }

    #[test]
    fn lint_show_overrides_selects_show() {
        let args = parse_lint(&["--show-overrides"]).unwrap();
        assert_eq!(args.override_mode(), crate::lint::OverrideMode::Show);
    }

    #[test]
    fn lint_no_override_selects_off() {
        let args = parse_lint(&["--no-override"]).unwrap();
        assert_eq!(args.override_mode(), crate::lint::OverrideMode::Off);
    }

    #[test]
    fn lint_override_flags_conflict() {
        let error = parse_lint(&["--show-overrides", "--no-override"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn persistent_rejects_a_boolean() {
        let error = Cli::try_parse_from(["debmagic", "test", "--persistent=true"]).unwrap_err();
        assert!(error.to_string().contains("always"), "{error}");
    }

    #[test]
    fn env_launch_parses_standalone_profiles_mounts_nesting_and_wait() {
        let cli = Cli::try_parse_from([
            "debmagic",
            "env",
            "launch",
            "--standalone",
            "--name",
            "ai-box",
            "--kind",
            "none",
            "--driver",
            "lxd",
            "--distro",
            "noble",
            "--base-image",
            "git-ubuntu-ai",
            "--nesting",
            "--deb-src",
            "--driver-lxd-profile",
            "default",
            "--driver-lxd-profile",
            "gpu",
            "--profile",
            "dev",
            "--with",
            "git",
            "-p",
            "jq/proposed",
            "--setup-cmd",
            "echo ready",
            "--mount-source",
            "--mount",
            "/tmp/a:/mnt/a:ro",
            "--persistent=no",
            "--wait",
            "--json",
        ])
        .unwrap();
        let Commands::Environment(args) = cli.command else {
            panic!("unexpected command {:?}", cli.command);
        };
        let EnvCommands::Launch(launch) = args.command else {
            panic!("unexpected env command {:?}", args.command);
        };
        assert!(launch.standalone);
        assert_eq!(launch.name.as_deref(), Some("ai-box"));
        assert_eq!(launch.kind, Some(crate::driver::EnvironmentPurpose::None));
        assert_eq!(launch.provision.driver, Some(DriverType::Lxd));
        assert_eq!(launch.provision.distro.as_deref(), Some("noble"));
        assert_eq!(
            launch.provision.environment.base_image.as_deref(),
            Some("git-ubuntu-ai")
        );
        assert_eq!(launch.provision.environment.nesting, Some(true));
        assert_eq!(launch.provision.environment.deb_src, Some(true));
        assert_eq!(
            launch.provision.environment.lxd.profiles,
            ["default", "gpu"]
        );
        assert_eq!(launch.provision.profiles, ["dev"]);
        assert_eq!(
            launch.provision.environment.apt_overrides().install,
            ["git", "jq"]
        );
        assert_eq!(launch.provision.setup_cmds, ["echo ready"]);
        assert_eq!(launch.mount_source, Some(MountMode::Rw));
        assert_eq!(launch.mounts, ["/tmp/a:/mnt/a:ro"]);
        assert_eq!(
            launch.provision.environment.persistent,
            Some(Persistence::No)
        );
        assert!(launch.wait);
        assert!(launch.json);
    }

    #[test]
    fn env_launch_mount_source_ro_and_nesting_false() {
        let cli = Cli::try_parse_from([
            "debmagic",
            "env",
            "launch",
            "--mount-source=ro",
            "--nesting=no",
        ])
        .unwrap();
        let Commands::Environment(args) = cli.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Launch(launch) = args.command else {
            panic!("unexpected env command");
        };
        assert_eq!(launch.mount_source, Some(MountMode::Ro));
        assert_eq!(launch.provision.environment.nesting, Some(false));
    }

    #[test]
    fn env_launch_and_start_parse_startup_ready_list() {
        let launch_cli =
            Cli::try_parse_from(["debmagic", "env", "launch", "--startup-ready=boot,network"])
                .unwrap();
        let Commands::Environment(args) = launch_cli.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Launch(launch) = args.command else {
            panic!("unexpected env command");
        };
        assert_eq!(
            launch.startup_ready,
            [
                crate::driver::StartupReadiness::Boot,
                crate::driver::StartupReadiness::Network,
            ]
        );

        let start_cli = Cli::try_parse_from([
            "debmagic",
            "env",
            "start",
            "--id",
            "my-box",
            "--startup-ready",
            "network",
        ])
        .unwrap();
        let Commands::Environment(args) = start_cli.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Start {
            target,
            startup_ready,
            ..
        } = args.command
        else {
            panic!("unexpected env command");
        };
        assert_eq!(target.id.as_deref(), Some("my-box"));
        assert_eq!(startup_ready, [crate::driver::StartupReadiness::Network]);
    }

    #[test]
    fn env_file_and_mount_subcommands_parse() {
        let push = Cli::try_parse_from([
            "debmagic",
            "env",
            "file",
            "push",
            "--id",
            "ai-box",
            "-r",
            "./skills",
            "/tmp/skills",
        ])
        .unwrap();
        let Commands::Environment(args) = push.command else {
            panic!("unexpected command");
        };
        let EnvCommands::File(file) = args.command else {
            panic!("unexpected env command");
        };
        let EnvFileCommands::Push {
            target,
            local,
            remote,
            recursive,
            ..
        } = file.command
        else {
            panic!("unexpected file command");
        };
        assert_eq!(target.id.as_deref(), Some("ai-box"));
        assert_eq!(local, PathBuf::from("./skills"));
        assert_eq!(remote, "/tmp/skills");
        assert!(recursive);

        let mount = Cli::try_parse_from([
            "debmagic",
            "env",
            "mount",
            "add",
            "--id",
            "ai-box",
            "repo",
            "/tmp/clone",
            "/workspace",
        ])
        .unwrap();
        let Commands::Environment(args) = mount.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Mount(m) = args.command else {
            panic!("unexpected env command");
        };
        let EnvMountCommands::Add {
            target,
            name,
            host_path,
            container_path,
            ro,
            ..
        } = m.command
        else {
            panic!("unexpected mount command");
        };
        assert_eq!(target.id.as_deref(), Some("ai-box"));
        assert_eq!(name, "repo");
        assert_eq!(host_path, PathBuf::from("/tmp/clone"));
        assert_eq!(container_path, "/workspace");
        assert!(!ro);
    }

    #[test]
    fn env_exec_parses_cwd_and_env_flags() {
        let cli = Cli::try_parse_from([
            "debmagic",
            "env",
            "exec",
            "--id",
            "ai-box",
            "--cwd",
            "/workspace",
            "-e",
            "COPILOT_GITHUB_TOKEN",
            "-e",
            "FOO=bar",
            "--env-file",
            "/tmp/e.env",
            "git",
            "status",
            "--short",
        ])
        .unwrap();
        let Commands::Environment(args) = cli.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Exec {
            target,
            cwd,
            env,
            env_files,
            command,
            ..
        } = args.command
        else {
            panic!("unexpected env command");
        };
        assert_eq!(target.id.as_deref(), Some("ai-box"));
        assert_eq!(cwd.as_deref(), Some("/workspace"));
        assert_eq!(env, ["COPILOT_GITHUB_TOKEN", "FOO=bar"]);
        assert_eq!(env_files, [PathBuf::from("/tmp/e.env")]);
        assert_eq!(command, ["git", "status", "--short"]);
    }

    #[test]
    fn env_publish_and_image_subcommands_parse() {
        let publish = Cli::try_parse_from([
            "debmagic",
            "env",
            "publish",
            "--id",
            "my-box",
            "git-ubuntu-ai",
            "--force",
        ])
        .unwrap();
        let Commands::Environment(args) = publish.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Publish {
            target,
            image_name,
            force,
            ..
        } = args.command
        else {
            panic!("unexpected env command");
        };
        assert_eq!(target.id.as_deref(), Some("my-box"));
        assert_eq!(image_name, "git-ubuntu-ai");
        assert!(force);

        let build = Cli::try_parse_from([
            "debmagic",
            "env",
            "image",
            "build",
            "git-ubuntu-ai",
            "--kind",
            "none",
            "--driver",
            "lxd",
            "--distro",
            "noble",
            "--profile",
            "git-ubuntu-ai",
            "--with",
            "git",
            "--setup-cmd",
            "echo ready",
            "--deb-src",
            "--nesting",
            "--force",
        ])
        .unwrap();
        let Commands::Environment(args) = build.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Image(img) = args.command else {
            panic!("unexpected env command");
        };
        let EnvImageCommands::Build(b) = img.command else {
            panic!("unexpected image command");
        };
        assert_eq!(b.name.as_deref(), Some("git-ubuntu-ai"));
        assert_eq!(b.kind, Some(crate::driver::EnvironmentPurpose::None));
        assert!(!b.for_package);
        assert_eq!(b.provision.driver, Some(DriverType::Lxd));
        assert_eq!(b.provision.distro.as_deref(), Some("noble"));
        assert_eq!(b.provision.profiles, ["git-ubuntu-ai"]);
        assert_eq!(b.provision.environment.apt_overrides().install, ["git"]);
        assert_eq!(b.provision.setup_cmds, ["echo ready"]);
        assert_eq!(b.provision.environment.deb_src, Some(true));
        assert_eq!(b.provision.environment.nesting, Some(true));
        assert!(b.force);
        assert!(!b.keep);

        let unnamed_pkg_build = Cli::try_parse_from([
            "debmagic",
            "env",
            "image",
            "build",
            "--for-package",
            "--kind",
            "test",
            "--driver",
            "lxd",
        ])
        .unwrap();
        let Commands::Environment(args) = unnamed_pkg_build.command else {
            panic!("unexpected command");
        };
        let EnvCommands::Image(img) = args.command else {
            panic!("unexpected env command");
        };
        let EnvImageCommands::Build(b) = img.command else {
            panic!("unexpected image command");
        };
        assert_eq!(b.name, None);
        assert!(b.for_package);
        assert_eq!(b.kind, Some(crate::driver::EnvironmentPurpose::Test));

        let list = Cli::try_parse_from([
            "debmagic", "env", "image", "list", "--driver", "lxd", "--json",
        ])
        .unwrap();
        assert!(matches!(
            list.command,
            Commands::Environment(EnvSubcommandArgs {
                command: EnvCommands::Image(EnvImageSubcommandArgs {
                    command: EnvImageCommands::List { json: true, .. }
                }),
                ..
            })
        ));
    }
}
