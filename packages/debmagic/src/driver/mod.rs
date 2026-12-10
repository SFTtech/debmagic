use anyhow::Context;
use clap::ValueEnum;
use debmagic_common::distro::DistroVersion;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt::Debug,
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;

use crate::apt::AptPlan;
use crate::driver::{
    config::{DriverConfig, DriverOverrides},
    driver_bare::DriverBare,
    driver_docker::DriverDocker,
    driver_lxd::{DriverLxd, LxdVariant},
};
use crate::subprocess::{self, Capture, CommandResult};
use crate::time::RefreshPolicy;

pub mod config;
pub mod driver_bare;
pub mod driver_docker;
pub mod driver_lxd;
mod readiness;
mod transfer;

pub use config::Persistence;
use readiness::{wait_exec_ready, wait_network_ready_via_exec};
pub(crate) use transfer::{
    probe_remote_is_dir, pull_tar_stream_via_exec, push_tar_stream_via_exec, unpack_local_tar,
    write_local_tar,
};
use transfer::{pull_via_tar, push_via_tar};

/// Path at which the environment root is bind-mounted inside container-based
/// drivers (Docker, LXD, Incus).
pub const ENVIRONMENT_DIR_IN_CONTAINER: &str = "/debmagic";

/// The fields needed from a `getent passwd` entry.
#[derive(Debug, PartialEq, Eq)]
pub struct PasswdEntry {
    pub name: String,
    pub uid: String,
    pub gid: String,
    pub home: String,
    pub shell: String,
}

impl PasswdEntry {
    pub fn parse(user: &str, entry: &str) -> io::Result<Self> {
        let fields: Vec<&str> = entry.trim_end().split(':').collect();
        let [name, _, uid, gid, _, home, shell] = fields.as_slice() else {
            return Err(io::Error::other(format!(
                "no user {user} in the environment"
            )));
        };
        Ok(Self {
            name: (*name).into(),
            uid: (*uid).into(),
            gid: (*gid).into(),
            home: (*home).into(),
            shell: (*shell).into(),
        })
    }
}

/// Rewrite a path inside the host's environment root to the equivalent path
/// inside a container that has it bind-mounted at [`ENVIRONMENT_DIR_IN_CONTAINER`].
pub fn translate_path_in_container(root_dir: &Path, path_in_source: &Path) -> io::Result<PathBuf> {
    path_in_source
        .strip_prefix(root_dir)
        .map(|rel| Path::new(ENVIRONMENT_DIR_IN_CONTAINER).join(rel))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Path is not relative to environment root".to_string(),
            )
        })
}

const MOUNT_PROBE_FILENAME: &str = ".debmagic-mount-probe";

/// Write a probe file into the build root and return its expected path inside
/// the container. A container whose `/debmagic` bind mount still points at the
/// current build-root inode sees the file; one whose mount went stale (the
/// build root was deleted and recreated on the host) does not.
pub fn write_mount_probe(root_dir: &Path) -> io::Result<PathBuf> {
    fs::write(
        root_dir.join(MOUNT_PROBE_FILENAME),
        b"debmagic mount probe\n",
    )?;
    Ok(Path::new(ENVIRONMENT_DIR_IN_CONTAINER).join(MOUNT_PROBE_FILENAME))
}

pub fn remove_mount_probe(root_dir: &Path) {
    let _ = fs::remove_file(root_dir.join(MOUNT_PROBE_FILENAME));
}

/// Write captured output to stderr if non-empty (used to replay merged
/// command output on failure in non-verbose mode).
pub fn replay_stderr(output: Option<&str>) {
    if let Some(output) = output
        && !output.is_empty()
    {
        use std::io::Write;
        let _ = std::io::stderr().lock().write_all(output.as_bytes());
    }
}

/// Capture mode for non-interactive provisioning/internal commands: stream
/// stdout to stderr under `-v`, else capture stdout+stderr merged for
/// replay-on-failure.
pub fn provisioning_capture() -> Capture {
    if crate::output::is_verbose() {
        Capture::ToStderr
    } else {
        Capture::Merged
    }
}

/// Run `action` with a container started, restoring a previously stopped
/// container to the stopped state afterwards.
pub(super) async fn with_running_container<T, StartFut, StopFut, ActionFut>(
    label: &str,
    was_running: bool,
    start: impl FnOnce() -> StartFut,
    stop: impl FnOnce() -> StopFut,
    action: impl FnOnce() -> ActionFut,
) -> io::Result<T>
where
    StartFut: Future<Output = anyhow::Result<()>>,
    StopFut: Future<Output = anyhow::Result<()>>,
    ActionFut: Future<Output = io::Result<T>>,
{
    if !was_running {
        start().await.map_err(io::Error::other)?;
    }
    let result = action().await;
    let stop_result = if was_running { Ok(()) } else { stop().await };
    match (result, stop_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(e), Ok(())) => Err(e),
        (Ok(_), Err(e)) => Err(io::Error::other(e)),
        (Err(e), Err(stop_error)) => Err(io::Error::other(format!(
            "{e}; also failed to stop {label} container: {stop_error}"
        ))),
    }
}

/// Wait for `conditions` on a container driver, sharing validation and
/// `none`/empty short-circuiting across drivers.
pub(super) async fn wait_container_ready<BootFut, NetFut>(
    conditions: &[StartupReadiness],
    timeout: std::time::Duration,
    wait_boot: impl FnOnce(std::time::Duration) -> BootFut,
    wait_network: impl FnOnce(std::time::Duration) -> NetFut,
) -> anyhow::Result<()>
where
    BootFut: Future<Output = anyhow::Result<()>>,
    NetFut: Future<Output = anyhow::Result<()>>,
{
    StartupReadiness::validate(conditions)?;
    if conditions.is_empty() || conditions.contains(&StartupReadiness::None) {
        return Ok(());
    }
    if conditions.contains(&StartupReadiness::Boot) {
        wait_boot(timeout).await?;
    }
    if conditions.contains(&StartupReadiness::Network) {
        wait_network(timeout).await?;
    }
    Ok(())
}

/// Run `cmd`, failing with `context` (and, on a clean but unsuccessful exit,
/// its exit status) if it can't be spawned or exits unsuccessfully.
///
/// Streams stdout to stderr when `-v`/`--verbose` is enabled (preserving
/// inherited stdin for interactive tools). In default non-verbose mode,
/// captures stdout and stderr merged chronologically via a single OS pipe and
/// replays the combined log to stderr only on failure, keeping stdout clean
/// for `--json` and stderr concise.
pub async fn run_checked(cmd: &mut Command, context: &str) -> anyhow::Result<()> {
    if crate::output::is_verbose() {
        let status = cmd
            .stdout(std::io::stderr())
            .status()
            .await
            .with_context(|| format!("Error running {context}"))?;
        if !status.success() {
            anyhow::bail!("{context} failed (exit status: {status})");
        }
        return Ok(());
    }
    let (status, output) = subprocess::run_merged_async(cmd)
        .await
        .with_context(|| format!("Error running {context}"))?;
    if !status.success() {
        use std::io::Write;
        if !output.is_empty() {
            let _ = std::io::stderr().lock().write_all(&output);
        }
        anyhow::bail!("{context} failed (exit status: {status})");
    }
    Ok(())
}

pub fn resource_name(prefix: &str, label: &str, identifier: &str) -> String {
    const MAX_LEN: usize = 63;
    const HASH_LEN: usize = 16;

    let mut hash = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, identifier.as_bytes())
        .simple()
        .to_string();
    hash.truncate(HASH_LEN);
    let max_label_len = MAX_LEN - prefix.len() - hash.len() - 2;
    let label = label
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(max_label_len)
        .collect::<String>();
    format!("{prefix}-{label}-{hash}")
}

pub fn environment_fingerprint(parts: &[&str]) -> String {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, parts.join("\0").as_bytes())
        .simple()
        .to_string()
}

/// Whether a reused environment needs an apt refresh again under `policy`.
/// `last_update` is when its apt index was last refreshed; `None` means
/// never.
pub fn apt_update_needed_on_reuse(policy: RefreshPolicy, last_update: Option<SystemTime>) -> bool {
    match policy {
        RefreshPolicy::Now => true,
        RefreshPolicy::Never => false,
        RefreshPolicy::OlderThan(max_age) => last_update
            .and_then(|last| SystemTime::now().duration_since(last).ok())
            .is_none_or(|age| age > max_age),
    }
}

/// Metadata key recording the container's creation-time setup state (base image,
/// LXD nesting/profiles, apt mirror/sources/archives/pins) so `--env` runs can
/// detect flags that contradict the existing container.
pub const SETUP_STATE_KEY: &str = "setup_state";

/// Persisted snapshot of creation-time container settings stored inside
/// `driver_metadata` under [`SETUP_STATE_KEY`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentSetupState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mount_target: Option<String>,
    #[serde(default)]
    pub base_image: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub nesting: Option<bool>,
    #[serde(default)]
    pub vm: Option<bool>,
    #[serde(default)]
    pub lxd_profiles: Vec<String>,
    #[serde(default)]
    pub apt_mirror: Option<String>,
    #[serde(default)]
    pub apt_sources: bool,
    #[serde(default)]
    pub apt_proposed: bool,
    #[serde(default)]
    pub apt_experimental: bool,
    /// Configured `[apt.packages]` pins (`pattern -> (from, version)`).
    #[serde(default)]
    pub apt_pins: Vec<(String, Option<String>, Option<String>)>,
    /// Configured extra archive names (`name -> spec` or resolved extra archive names).
    #[serde(default)]
    pub apt_archives: Vec<String>,
}

impl EnvironmentSetupState {
    pub fn from_creation(
        environment: &Environment,
        driver_config: &DriverConfig,
        apt: &AptPlan,
        overrides: &DriverOverrides,
    ) -> Self {
        let base_image = match environment.driver {
            DriverType::Docker => Some(overrides.docker.base_image.clone().unwrap_or_else(|| {
                driver_config
                    .docker
                    .base_image_for_distro(&environment.distro)
            })),
            DriverType::Lxd | DriverType::Incus => {
                let variant = match environment.driver {
                    DriverType::Lxd => LxdVariant::Lxd,
                    _ => LxdVariant::Incus,
                };
                Some(overrides.lxd.base_image.clone().unwrap_or_else(|| {
                    driver_config
                        .lxd
                        .base_image_for_distro(variant, &environment.distro)
                }))
            }
            DriverType::Bare => None,
        };
        let (project, nesting, vm, lxd_profiles) = match environment.driver {
            DriverType::Lxd | DriverType::Incus => {
                let project = overrides
                    .lxd
                    .project
                    .clone()
                    .or_else(|| driver_config.lxd.project.clone());
                let nesting = Some(overrides.lxd.nesting.unwrap_or(driver_config.lxd.nesting));
                let vm = Some(DriverLxd::resolve_vm(driver_config, &overrides.lxd));
                let lxd_profiles = if !overrides.lxd.profiles.is_empty() {
                    overrides.lxd.profiles.clone()
                } else {
                    driver_config.lxd.profiles.clone()
                };
                (project, nesting, vm, lxd_profiles)
            }
            DriverType::Docker | DriverType::Bare => (None, None, None, Vec::new()),
        };
        let apt_pins = apt
            .archives
            .packages
            .iter()
            .map(|(pattern, settings)| {
                (
                    pattern.clone(),
                    settings.from.clone(),
                    settings.version.clone(),
                )
            })
            .collect();
        let mut apt_archives: Vec<String> = apt
            .archives
            .extra
            .iter()
            .map(|archive| archive.name.clone())
            .collect();
        apt_archives.sort();
        Self {
            source_mount_target: overrides
                .source_mount
                .as_ref()
                .map(|m| m.container_path.clone()),
            base_image,
            project,
            nesting,
            vm,
            lxd_profiles,
            apt_mirror: apt.mirror.clone(),
            apt_sources: apt.sources,
            apt_proposed: apt.archives.proposed,
            apt_experimental: apt.archives.experimental,
            apt_pins,
            apt_archives,
        }
    }

    pub fn from_metadata(metadata: &HashMap<String, String>) -> Option<Self> {
        let raw = metadata.get(SETUP_STATE_KEY)?;
        serde_json::from_str(raw).ok()
    }

    pub fn to_json(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }
}

/// Metadata key under which container-based drivers store their container's
/// name for later reattachment via `create_driver_from_metadata`.
const CONTAINER_NAME_KEY: &str = "container_name";

pub fn container_name_metadata(name: &str) -> HashMap<String, String> {
    HashMap::from([(CONTAINER_NAME_KEY.to_string(), name.to_string())])
}

/// The container name for reattachment. Falls back to the deterministic name
/// derived from the Environment id when the stored metadata is missing it
/// (e.g. the creating run crashed before `driver_metadata` was recorded) —
/// the id is hex, so the Docker and LXD/Incus name schemes coincide.
pub fn container_name_from_metadata(metadata: &EnvironmentMetadata) -> String {
    metadata
        .driver_metadata
        .get(CONTAINER_NAME_KEY)
        .cloned()
        .unwrap_or_else(|| {
            resource_name(
                "debmagic",
                metadata.environment.resource_label(),
                &metadata.environment.id(),
            )
        })
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverType {
    Docker,
    Bare,
    Lxd,
    Incus,
}

impl std::fmt::Display for DriverType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl DriverType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Bare => "bare",
            Self::Lxd => "lxd",
            Self::Incus => "incus",
        }
    }

    pub fn from_name(name: &str) -> anyhow::Result<Self> {
        match name {
            "docker" => Ok(Self::Docker),
            "bare" => Ok(Self::Bare),
            "lxd" => Ok(Self::Lxd),
            "incus" => Ok(Self::Incus),
            other => anyhow::bail!("unknown Driver '{other}'"),
        }
    }
    /// Binary name invoked on the host for container drivers, `None` for Bare.
    fn host_binary(self) -> Option<&'static str> {
        match self {
            Self::Lxd => Some("lxc"),
            Self::Incus => Some("incus"),
            Self::Docker => Some("docker"),
            Self::Bare => None,
        }
    }
}

/// Container drivers whose CLI binary is found on `PATH`.
pub fn available_container_drivers() -> Vec<DriverType> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    [DriverType::Lxd, DriverType::Incus, DriverType::Docker]
        .into_iter()
        .filter(|driver| {
            driver.host_binary().is_some_and(|bin| {
                dirs.iter().any(|dir| {
                    let candidate = dir.join(bin);
                    candidate.is_file()
                })
            })
        })
        .collect()
}

/// Resolve the selected driver from CLI `--driver` or config `driver.default`,
/// failing with an actionable hint listing detected host drivers and the
/// `debmagic config set --global driver.default ...` one-liner.
pub fn resolve_driver(
    cli: Option<DriverType>,
    config_default: Option<DriverType>,
    allow_bare: bool,
) -> anyhow::Result<DriverType> {
    if let Some(driver) = cli.or(config_default) {
        return Ok(driver);
    }
    let available = available_container_drivers();
    anyhow::bail!("{}", format_no_driver_error(&available, allow_bare))
}

fn format_no_driver_error(available: &[DriverType], allow_bare: bool) -> String {
    let names: Vec<&str> = available.iter().map(|d| d.as_str()).collect();
    if let Some(&first) = available.first() {
        format!(
            "no driver selected (available on this host: {})\n\
             pass --driver <name> or set a default with:\n  \
             debmagic config set --global driver.default {}",
            names.join(", "),
            first.as_str()
        )
    } else if allow_bare {
        "no driver selected (no container driver found on PATH: install lxd, incus, or docker, \
         or pass --driver bare)\n\
         set a default with:\n  \
         debmagic config set --global driver.default <driver>"
            .to_string()
    } else {
        "no driver selected (no container driver found on PATH: install lxd, incus, or docker)\n\
         set a default with:\n  \
         debmagic config set --global driver.default <driver>"
            .to_string()
    }
}

/// What readiness conditions to wait for after starting an Environment.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupReadiness {
    /// Do not wait beyond container start.
    None,
    /// Wait until container init/exec is ready (cloud-init / exec check).
    Boot,
    /// Wait until the container has a non-loopback IP address and a default route.
    Network,
}

impl StartupReadiness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Boot => "boot",
            Self::Network => "network",
        }
    }

    /// Validate a list of readiness checks (`none` cannot be combined with others).
    pub fn validate(conditions: &[Self]) -> anyhow::Result<()> {
        if conditions.contains(&Self::None) && conditions.len() > 1 {
            anyhow::bail!("--startup-ready=none cannot be combined with other readiness checks");
        }
        Ok(())
    }
}

/// Isolation an Environment actually provides for a TestRun.
///
/// A ladder: none, then container, then machine. An Environment advertises
/// its rung and every rung below. The Driver that created the Environment
/// reports the rung; it must not claim a rung it does not provide.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum IsolationCapability {
    #[default]
    None,
    Container,
    Machine,
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentPurpose {
    None,
    #[default]
    Build,
    Test,
}

impl EnvironmentPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Build => "build",
            Self::Test => "test",
        }
    }

    pub fn from_name(name: &str) -> anyhow::Result<Self> {
        match name {
            "none" => Ok(Self::None),
            "build" => Ok(Self::Build),
            "test" => Ok(Self::Test),
            other => anyhow::bail!("unknown EnvironmentPurpose '{other}'"),
        }
    }

    /// Whether services inside the container are allowed to start (no
    /// `policy-rc.d` blocking them). `build` suppresses services because
    /// package builds do not need them; `none` and `test` allow them.
    pub fn allows_services(self) -> bool {
        matches!(self, Self::None | Self::Test)
    }

    /// Extra part for environment fingerprints when purpose is not [`Self::Build`].
    pub fn fingerprint_part(self) -> Option<&'static str> {
        match self {
            Self::None => Some("none"),
            Self::Build => None,
            Self::Test => Some("test"),
        }
    }
}

/// How an Environment was created: managed automatically by `debmagic build`/
/// `test`, or explicitly created by `debmagic env launch`.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentOrigin {
    #[default]
    Managed,
    Launched,
}

impl EnvironmentOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::Launched => "launched",
        }
    }

    pub fn from_name(name: &str) -> anyhow::Result<Self> {
        match name {
            "managed" => Ok(Self::Managed),
            "launched" => Ok(Self::Launched),
            other => anyhow::bail!("unknown EnvironmentOrigin '{other}'"),
        }
    }
}

/// Validate a user-supplied Environment name. Rejects empty strings,
/// whitespace, characters outside `[a-zA-Z0-9._-]`, leading non-alphanumeric
/// characters, and 16-hex strings that could collide with generated ids.
pub fn validate_environment_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > 63 {
        anyhow::bail!("environment name must be 1..=63 characters, got {name:?}");
    }
    let mut chars = name.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        anyhow::bail!("environment name {name:?} must start with an ASCII letter or digit");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        anyhow::bail!(
            "environment name {name:?} may contain only ASCII letters, digits, '.', '_' and '-'"
        );
    }
    if name.len() == 16 && name.chars().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!(
            "environment name {name:?} looks like an auto-generated Environment id; choose a descriptive name"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Environment {
    pub driver: DriverType,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub package_name: String,
    #[serde(default)]
    pub package_identifier: String,
    #[serde(default)]
    pub source_dir: PathBuf,
    pub root_dir: PathBuf,
    pub distro: DistroVersion,
    #[serde(default)]
    pub persistence: Persistence,
    #[serde(default)]
    pub purpose: EnvironmentPurpose,
    #[serde(default)]
    pub origin: EnvironmentOrigin,
    /// Non-empty when isolated from the package's default reusable slot (e.g.
    /// non-persistent builds or runs avoiding an existing launched env).
    #[serde(default)]
    pub slot: String,
}

impl Environment {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        driver: DriverType,
        package_name: &str,
        package_identifier: &str,
        source_dir: &Path,
        distro: DistroVersion,
        persistence: Persistence,
        purpose: EnvironmentPurpose,
        environments_dir: &Path,
    ) -> Self {
        let mut environment = Self {
            driver,
            name: None,
            package_name: package_name.to_string(),
            package_identifier: package_identifier.to_string(),
            source_dir: source_dir.to_path_buf(),
            root_dir: PathBuf::new(),
            distro,
            persistence,
            purpose,
            origin: EnvironmentOrigin::Managed,
            slot: String::new(),
        };
        environment.root_dir = environments_dir.join(environment.id());
        environment
    }

    /// A standalone Environment not bound to a Debian source package tree.
    pub fn standalone(
        driver: DriverType,
        name: Option<String>,
        distro: DistroVersion,
        persistence: Persistence,
        purpose: EnvironmentPurpose,
        environments_dir: &Path,
    ) -> Self {
        let slot = if name.is_none() {
            Self::fresh_slot()
        } else {
            String::new()
        };
        let mut environment = Self {
            driver,
            name,
            package_name: String::new(),
            package_identifier: String::new(),
            source_dir: PathBuf::new(),
            root_dir: PathBuf::new(),
            distro,
            persistence,
            purpose,
            origin: EnvironmentOrigin::Launched,
            slot,
        };
        environment.root_dir = environments_dir.join(environment.id());
        environment
    }

    /// Generate a unique slot nonce so an isolated run never collides with
    /// the default reusable Environment slot.
    pub fn fresh_slot() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    /// Assign a custom name and recompute `root_dir` under `environments_dir`.
    pub fn with_name(mut self, name: String, environments_dir: &Path) -> Self {
        self.name = Some(name);
        self.slot.clear();
        self.root_dir = environments_dir.join(self.id());
        self
    }

    /// Assign an isolated slot nonce and recompute `root_dir` under
    /// `environments_dir`.
    pub fn with_slot(mut self, slot: String, environments_dir: &Path) -> Self {
        self.slot = slot;
        self.root_dir = environments_dir.join(self.id());
        self
    }

    /// Mark the Environment's origin.
    pub fn with_origin(mut self, origin: EnvironmentOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// Whether this Environment is standalone (not associated with a Debian
    /// package source tree).
    pub fn is_standalone(&self) -> bool {
        self.source_dir.as_os_str().is_empty()
    }

    /// Label used to build driver resource names (containers, mounts).
    pub fn resource_label(&self) -> &str {
        if let Some(name) = self.name.as_deref() {
            name
        } else if !self.package_name.is_empty() {
            &self.package_name
        } else {
            &self.distro.codename
        }
    }

    /// Short stable Environment id derived from the identity tuple.
    ///
    /// Default unnamed package envs hash the original 7-tuple unchanged so
    /// existing IDs and `build --persistent` reuse stay bit-identical.
    /// Named envs include `name`; isolated slots include `slot`.
    pub fn id(&self) -> String {
        let source_dir = self.source_dir.to_string_lossy();
        let mut parts: Vec<&str> = vec![
            source_dir.as_ref(),
            &self.package_name,
            &self.package_identifier,
            self.distro.distro.as_str(),
            &self.distro.codename,
            self.purpose.as_str(),
            self.driver.as_str(),
        ];
        if let Some(name) = self.name.as_deref() {
            parts.push("name");
            parts.push(name);
        }
        if !self.slot.is_empty() {
            parts.push("slot");
            parts.push(&self.slot);
        }
        let mut id = environment_fingerprint(&parts);
        id.truncate(16);
        id
    }

    pub fn identifier(&self) -> String {
        let stem = if let Some(name) = self.name.as_deref() {
            name.to_string()
        } else if !self.package_identifier.is_empty() {
            self.package_identifier.clone()
        } else {
            "standalone".to_string()
        };
        let base = format!("{}-{}-{}", stem, self.distro.distro, self.distro.codename);
        match self.purpose {
            EnvironmentPurpose::None => format!("{base}-none"),
            EnvironmentPurpose::Build => base,
            EnvironmentPurpose::Test => format!("{base}-test"),
        }
    }

    /// Only container drivers need to translate host paths relative to `root_dir`.
    pub fn resolve_workdir(&self, workdir: Workdir<'_>) -> io::Result<PathBuf> {
        match workdir {
            Workdir::Container(explicit) => Ok(PathBuf::from(explicit)),
            Workdir::Host(host) if self.driver == DriverType::Bare => Ok(host.to_path_buf()),
            Workdir::Host(host) => translate_path_in_container(&self.root_dir, host)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e)),
        }
    }

    pub fn work_dir(&self) -> PathBuf {
        self.root_dir.join("work")
    }

    /// Driver snapshots do not cover the bind-mounted Host root. Tests need
    /// their own scratch tree even when `--env` selects a build environment.
    pub fn test_dir(&self) -> PathBuf {
        self.root_dir.join("autopkgtest")
    }

    pub fn test_source_dir(&self) -> PathBuf {
        self.test_dir().join("source")
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.root_dir.join("temp")
    }

    /// Directory for an Environment with no build or test tree yet.
    /// Standalone envs have no package identifier and use `work_dir` directly.
    pub fn staged_source_dir(&self) -> PathBuf {
        if self.package_identifier.is_empty() {
            self.work_dir()
        } else {
            self.work_dir().join(&self.package_identifier)
        }
    }

    pub fn create_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(self.work_dir())?;
        fs::create_dir_all(self.temp_dir())?;
        fs::create_dir_all(self.staged_source_dir())?;
        Ok(())
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceStatus {
    Present,
    Absent,
    Unreachable,
}

/// Runtime state reported by a Driver for an existing Environment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceState {
    pub running: bool,
    pub address: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentMetadata {
    pub environment: Environment,
    pub driver_metadata: HashMap<String, String>,
}

/// Run `getent passwd` using a command prepared up to its command arguments.
pub async fn getent_passwd(mut command: Command, user: &str) -> io::Result<PasswdEntry> {
    command
        .args(["getent", "passwd", user])
        .stdin(std::process::Stdio::null());
    let result = subprocess::command_async(command)
        .capture(Capture::STDOUT)
        .run()
        .await?;
    if result.exit_code != 0 {
        return Err(io::Error::other(format!(
            "no user {user} in the environment"
        )));
    }
    PasswdEntry::parse(user, &result.stdout.unwrap_or_default())
}

/// A host-to-container mount currently attached to an Environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedMount {
    pub name: String,
    pub host_path: PathBuf,
    pub container_path: String,
    pub readonly: bool,
}

/// Summary of a prepared image stored in a Driver (LXD/Incus or Docker).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverImageInfo {
    pub driver: DriverType,
    pub name: String,
    pub fingerprint: Option<String>,
    pub created_at: Option<String>,
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Working directory for one command or shell execution inside an Environment.
#[derive(Debug, Copy, Clone)]
pub enum Workdir<'a> {
    /// A host path inside the Environment's `root_dir`, translated to
    /// `/debmagic/...` by container drivers.
    Host(&'a Path),
    /// An absolute path directly inside the container filesystem (e.g. `/workspace`).
    Container(&'a str),
}

/// Options for one direct command execution.
#[derive(Default)]
pub struct CommandOptions<'a> {
    pub requires_root: bool,
    pub user: Option<&'a str>,
    pub env_add: &'a [(&'a str, &'a str)],
    pub capture: Capture,
    /// Optional explicit container working directory overriding `cwd`
    /// translation (e.g. `debmagic env exec --cwd /workspace`).
    pub container_cwd: Option<&'a str>,
    /// Optional stdin bytes written to the command's stdin.
    pub stdin: Option<&'a [u8]>,
    /// Attach the user's terminal, start a stopped container if necessary,
    /// and use the interactive default user (root for containers).
    pub terminal: bool,
}

pub trait EnvironmentDriver: Send + Sync {
    fn driver_metadata(&self) -> HashMap<String, String>;

    /// Run `cmd` in the environment. Streams selected by `capture` are
    /// collected into the returned [`CommandResult`]; the rest pass
    /// through to the user's terminal.
    fn run_command(
        &self,
        cmd: &[&str],
        cwd: &Path,
        options: CommandOptions<'_>,
    ) -> impl Future<Output = io::Result<CommandResult>> + Send;

    fn run_command_checked(
        &self,
        cmd: &[&str],
        cwd: &Path,
        requires_root: bool,
        env_add: &[(&str, &str)],
    ) -> impl Future<Output = io::Result<()>> + Send {
        async move {
            let options = CommandOptions {
                requires_root,
                env_add,
                terminal: false,
                ..Default::default()
            };
            let result = self.run_command(cmd, cwd, options).await?;
            if result.exit_code != 0 {
                return Err(io::Error::other(format!(
                    "Command failed with exit code: {}",
                    result.exit_code
                )));
            }
            Ok(())
        }
    }

    /// Run a checked internal/provisioning command whose output should never
    /// contaminate stdout (for commands like `env launch --json`).
    ///
    /// Streams to stderr when `-v`/`--verbose` is enabled; otherwise captures
    /// stdout and stderr merged chronologically and replays them to stderr
    /// only on failure.
    fn run_provisioning_checked(
        &self,
        cmd: &[&str],
        cwd: &Path,
        requires_root: bool,
        env_add: &[(&str, &str)],
    ) -> impl Future<Output = io::Result<()>> + Send {
        async move {
            let capture = provisioning_capture();
            let options = CommandOptions {
                requires_root,
                env_add,
                terminal: false,
                capture,
                ..Default::default()
            };
            let result = self.run_command(cmd, cwd, options).await?;
            if result.exit_code != 0 {
                if capture == Capture::Merged {
                    replay_stderr(result.stdout.as_deref());
                }
                return Err(io::Error::other(format!(
                    "Command failed with exit code: {}",
                    result.exit_code
                )));
            }
            Ok(())
        }
    }

    /// Start the selected user's login shell on the terminal. Returns its exit code.
    fn interactive_shell(
        &self,
        cwd: Workdir<'_>,
        user: Option<&str>,
    ) -> impl Future<Output = io::Result<i32>> + Send;

    /// Copy a file or directory from the host into the Environment.
    /// `user` selects the owning container user (defaults to `root`).
    fn push_file(
        &self,
        local: &Path,
        remote: &str,
        recursive: bool,
        user: Option<&str>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Copy a file or directory from the Environment to the host.
    fn pull_file(
        &self,
        remote: &str,
        local: &Path,
        recursive: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Extract a tar archive stream into `remote` inside the Environment
    /// (directory when `is_dir` is true, single file otherwise).
    ///
    /// Used by remote controllers to transfer files without touching host disk.
    fn push_tar_stream<R: AsyncRead + Unpin + Send + ?Sized>(
        &self,
        reader: &mut R,
        remote: &str,
        is_dir: bool,
        user: Option<&str>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Archive `remote` inside the Environment as a tar stream written to
    /// `writer` (directory when `is_dir` is true, single file otherwise).
    fn pull_tar_stream<W: AsyncWrite + Unpin + Send + ?Sized>(
        &self,
        remote: &str,
        is_dir: bool,
        writer: &mut W,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Attach a host directory as a bind mount on an existing Environment.
    fn add_mount(
        &self,
        name: &str,
        host: &Path,
        container_path: &str,
        readonly: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Remove a previously attached bind mount by name.
    fn remove_mount(&self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// List bind mounts currently attached to this Environment.
    fn list_mounts(&self) -> impl Future<Output = anyhow::Result<Vec<AttachedMount>>> + Send;

    fn driver_type(&self) -> DriverType;

    /// Isolation this driver's Environment actually provides.
    fn isolation_capability(&self) -> IsolationCapability;

    fn reset_root(&self) -> impl Future<Output = io::Result<()>> + Send;

    fn reused_environment(&self) -> bool {
        true
    }

    /// When the packages of a fresh Environment were last refreshed, if it
    /// comes with refreshed ones (a container from a cached image).
    fn packages_refreshed_at(&self) -> Option<SystemTime> {
        None
    }

    /// Whether the Driver resource for this Environment still exists.
    fn probe_resource(&self) -> impl Future<Output = ResourceStatus> + Send;

    /// Runtime state (running flag and reachable IP address, when applicable).
    fn resource_state(&self) -> impl Future<Output = anyhow::Result<ResourceState>> + Send {
        async { Ok(ResourceState::default()) }
    }

    /// Start a stopped Driver resource (no-op if already running).
    fn start_resource(&self) -> impl Future<Output = anyhow::Result<()>> + Send {
        async { Ok(()) }
    }

    /// Wait until the requested startup readiness conditions hold, bounded by
    /// `timeout`. Default implementation is a no-op (Bare host is always ready).
    fn wait_ready(
        &self,
        conditions: &[StartupReadiness],
        timeout: std::time::Duration,
    ) -> impl Future<Output = anyhow::Result<()>> + Send {
        let _ = (conditions, timeout);
        async { Ok(()) }
    }

    /// Stop a running Driver resource (no-op if already stopped).
    fn stop_resource(&self) -> impl Future<Output = anyhow::Result<()>> + Send {
        async { Ok(()) }
    }

    /// Snapshot this Environment's container into a reusable Driver image
    /// named `image_name`. When `force` is false, fails if `image_name` already
    /// exists.
    fn publish_image(
        &self,
        image_name: &str,
        force: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send {
        let _ = (image_name, force);
        async {
            anyhow::bail!(
                "publishing images is not supported by the {} driver",
                self.driver_type().as_str()
            )
        }
    }

    /// Whether this Driver supports taking and restoring full-system snapshots.
    fn supports_revert(&self) -> bool {
        false
    }

    /// Create (or overwrite) a named snapshot of this Environment.
    fn create_snapshot(&self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send {
        let _ = name;
        async {
            anyhow::bail!(
                "snapshots are not supported by the {} driver",
                self.driver_type().as_str()
            )
        }
    }

    /// Restore a previously created named snapshot and ensure the Environment
    /// is running and ready.
    fn restore_snapshot(&self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send {
        let _ = name;
        async {
            anyhow::bail!(
                "snapshots are not supported by the {} driver",
                self.driver_type().as_str()
            )
        }
    }

    /// Delete a previously created named snapshot. Succeeds if already absent.
    fn delete_snapshot(&self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send {
        let _ = name;
        async { Ok(()) }
    }

    /// Whether this Driver supports rebooting the Environment while preserving
    /// its filesystem.
    fn supports_reboot(&self) -> bool {
        false
    }

    /// Reboot the Environment without reverting filesystem changes and wait
    /// until it is ready again. When `prepare_only` is true, release a guest
    /// test waiting on `/run/autopkgtest-reboot-prepare-mark` and wait for the
    /// guest-initiated reboot to complete instead of issuing a host restart.
    fn reboot_resource(
        &self,
        prepare_only: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send {
        let _ = prepare_only;
        async {
            anyhow::bail!(
                "rebooting is not supported by the {} driver",
                self.driver_type().as_str()
            )
        }
    }

    /// Spawn a command inside the Environment with explicit stdio wiring and
    /// no debmagic status banners, suitable for remote execution / virt-server.
    /// When `tty` is true, allocate a pseudo-terminal if the driver supports it.
    fn spawn_raw_exec(
        &self,
        cmd: &[&str],
        user: Option<&str>,
        tty: bool,
        stdin: std::process::Stdio,
        stdout: std::process::Stdio,
        stderr: std::process::Stdio,
    ) -> impl Future<Output = io::Result<tokio::process::Child>> + Send;

    /// Resolve a non-root normal user present inside the Environment (typically
    /// the UID 1000 user, e.g. `ubuntu` or `debmagic`).
    fn normal_user(&self) -> impl Future<Output = Option<String>> + Send {
        async { None }
    }

    /// Destroy the Driver resource even if this is a Persistent driver.
    /// Succeeds when the resource is already gone.
    fn destroy_resource(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// A live environment driver, created for one build/test run.
pub enum Driver {
    Docker(DriverDocker),
    Bare(DriverBare),
    Lxd(DriverLxd),
}

/// Dispatch a synchronous [`EnvironmentDriver`] method on [`Driver`] to the wrapped driver.
macro_rules! dispatch_driver {
    ($self:expr, $method:ident($($arg:expr),* $(,)?)) => {
        match $self {
            Self::Docker(d) => d.$method($($arg),*),
            Self::Bare(d) => d.$method($($arg),*),
            Self::Lxd(d) => d.$method($($arg),*),
        }
    };
}

/// Dispatch an async [`EnvironmentDriver`] method on [`Driver`] to the wrapped driver.
macro_rules! dispatch_driver_async {
    ($self:expr, $method:ident($($arg:expr),* $(,)?)) => {
        match $self {
            Self::Docker(d) => d.$method($($arg),*).await,
            Self::Bare(d) => d.$method($($arg),*).await,
            Self::Lxd(d) => d.$method($($arg),*).await,
        }
    };
}

impl EnvironmentDriver for Driver {
    fn driver_metadata(&self) -> HashMap<String, String> {
        dispatch_driver!(self, driver_metadata())
    }

    async fn run_command(
        &self,
        cmd: &[&str],
        cwd: &Path,
        options: CommandOptions<'_>,
    ) -> io::Result<CommandResult> {
        dispatch_driver_async!(self, run_command(cmd, cwd, options))
    }

    async fn interactive_shell(&self, cwd: Workdir<'_>, user: Option<&str>) -> io::Result<i32> {
        dispatch_driver_async!(self, interactive_shell(cwd, user))
    }

    async fn push_file(
        &self,
        local: &Path,
        remote: &str,
        recursive: bool,
        user: Option<&str>,
    ) -> anyhow::Result<()> {
        dispatch_driver_async!(self, push_file(local, remote, recursive, user))
    }

    async fn pull_file(&self, remote: &str, local: &Path, recursive: bool) -> anyhow::Result<()> {
        dispatch_driver_async!(self, pull_file(remote, local, recursive))
    }

    async fn push_tar_stream<R: AsyncRead + Unpin + Send + ?Sized>(
        &self,
        reader: &mut R,
        remote: &str,
        is_dir: bool,
        user: Option<&str>,
    ) -> anyhow::Result<()> {
        dispatch_driver_async!(self, push_tar_stream(reader, remote, is_dir, user))
    }

    async fn pull_tar_stream<W: AsyncWrite + Unpin + Send + ?Sized>(
        &self,
        remote: &str,
        is_dir: bool,
        writer: &mut W,
    ) -> anyhow::Result<()> {
        dispatch_driver_async!(self, pull_tar_stream(remote, is_dir, writer))
    }

    async fn add_mount(
        &self,
        name: &str,
        host: &Path,
        container_path: &str,
        readonly: bool,
    ) -> anyhow::Result<()> {
        dispatch_driver_async!(self, add_mount(name, host, container_path, readonly))
    }

    async fn remove_mount(&self, name: &str) -> anyhow::Result<()> {
        dispatch_driver_async!(self, remove_mount(name))
    }

    async fn list_mounts(&self) -> anyhow::Result<Vec<AttachedMount>> {
        dispatch_driver_async!(self, list_mounts())
    }

    fn driver_type(&self) -> DriverType {
        dispatch_driver!(self, driver_type())
    }

    fn isolation_capability(&self) -> IsolationCapability {
        dispatch_driver!(self, isolation_capability())
    }

    async fn reset_root(&self) -> io::Result<()> {
        dispatch_driver_async!(self, reset_root())
    }

    fn reused_environment(&self) -> bool {
        dispatch_driver!(self, reused_environment())
    }

    fn packages_refreshed_at(&self) -> Option<SystemTime> {
        dispatch_driver!(self, packages_refreshed_at())
    }

    async fn probe_resource(&self) -> ResourceStatus {
        dispatch_driver_async!(self, probe_resource())
    }

    async fn resource_state(&self) -> anyhow::Result<ResourceState> {
        dispatch_driver_async!(self, resource_state())
    }

    async fn start_resource(&self) -> anyhow::Result<()> {
        dispatch_driver_async!(self, start_resource())
    }

    async fn wait_ready(
        &self,
        conditions: &[StartupReadiness],
        timeout: std::time::Duration,
    ) -> anyhow::Result<()> {
        dispatch_driver_async!(self, wait_ready(conditions, timeout))
    }

    async fn stop_resource(&self) -> anyhow::Result<()> {
        dispatch_driver_async!(self, stop_resource())
    }

    async fn publish_image(&self, image_name: &str, force: bool) -> anyhow::Result<()> {
        dispatch_driver_async!(self, publish_image(image_name, force))
    }

    fn supports_revert(&self) -> bool {
        dispatch_driver!(self, supports_revert())
    }

    async fn create_snapshot(&self, name: &str) -> anyhow::Result<()> {
        dispatch_driver_async!(self, create_snapshot(name))
    }

    async fn restore_snapshot(&self, name: &str) -> anyhow::Result<()> {
        dispatch_driver_async!(self, restore_snapshot(name))
    }

    async fn delete_snapshot(&self, name: &str) -> anyhow::Result<()> {
        dispatch_driver_async!(self, delete_snapshot(name))
    }

    fn supports_reboot(&self) -> bool {
        dispatch_driver!(self, supports_reboot())
    }

    async fn reboot_resource(&self, prepare_only: bool) -> anyhow::Result<()> {
        dispatch_driver_async!(self, reboot_resource(prepare_only))
    }

    async fn spawn_raw_exec(
        &self,
        cmd: &[&str],
        user: Option<&str>,
        tty: bool,
        stdin: std::process::Stdio,
        stdout: std::process::Stdio,
        stderr: std::process::Stdio,
    ) -> io::Result<tokio::process::Child> {
        dispatch_driver_async!(self, spawn_raw_exec(cmd, user, tty, stdin, stdout, stderr))
    }

    async fn normal_user(&self) -> Option<String> {
        dispatch_driver_async!(self, normal_user())
    }

    async fn destroy_resource(&self) -> anyhow::Result<()> {
        dispatch_driver_async!(self, destroy_resource())
    }
}

pub async fn create_driver(
    environment: &Environment,
    driver_config: &DriverConfig,
    apt: &AptPlan,
    overrides: &DriverOverrides,
) -> anyhow::Result<(Driver, EnvironmentSetupState)> {
    let mut effective_overrides = overrides.clone();
    if let Some(mount) = &overrides.source_mount {
        effective_overrides.mounts.push(mount.clone());
    }
    let pkg = (!environment.package_name.is_empty()).then_some(environment.package_name.as_str());
    if !effective_overrides.skip_base_image_discovery
        && let Some(discovered) = discover_local_base_image(
            environment.driver,
            driver_config,
            &effective_overrides,
            &environment.distro,
            environment.purpose,
            pkg,
        )
        .await
    {
        crate::output::step(&format!("Using local base image '{discovered}'"));
        effective_overrides.set_base_image_for(environment.driver, discovered);
    }
    let overrides = &effective_overrides;
    let setup_state =
        EnvironmentSetupState::from_creation(environment, driver_config, apt, overrides);
    let driver = match environment.driver {
        DriverType::Docker => Driver::Docker(
            DriverDocker::create(
                environment,
                driver_config,
                &overrides.docker,
                apt,
                &overrides.mounts,
                overrides.force_recreate,
            )
            .await?,
        ),
        DriverType::Bare => Driver::Bare(DriverBare::create(
            environment,
            driver_config,
            &overrides.bare,
        )),
        DriverType::Lxd | DriverType::Incus => {
            let variant = match environment.driver {
                DriverType::Lxd => LxdVariant::Lxd,
                _ => LxdVariant::Incus,
            };
            Driver::Lxd(
                DriverLxd::create(
                    variant,
                    environment,
                    driver_config,
                    &overrides.lxd,
                    apt,
                    &overrides.mounts,
                    overrides.force_recreate,
                )
                .await?,
            )
        }
    };
    Ok((driver, setup_state))
}

/// The Driver metadata [`create_driver`] will produce, computed without
/// touching the Driver. Recorded before creation so a run that dies mid-setup
/// still leaves enough in the registry to find and destroy the resource.
pub fn planned_driver_metadata(
    environment: &Environment,
    driver_config: &DriverConfig,
    overrides: &DriverOverrides,
) -> HashMap<String, String> {
    match environment.driver {
        DriverType::Docker => DriverDocker::planned_metadata(environment),
        DriverType::Bare => HashMap::new(),
        DriverType::Lxd | DriverType::Incus => {
            DriverLxd::planned_metadata(environment, driver_config, &overrides.lxd)
        }
    }
}

/// Check whether a Driver image named `image_name` already exists.
pub async fn driver_image_exists(
    driver: DriverType,
    driver_config: &DriverConfig,
    overrides: &DriverOverrides,
    image_name: &str,
) -> anyhow::Result<bool> {
    match driver {
        DriverType::Docker => DriverDocker::image_exists(image_name).await,
        DriverType::Lxd => {
            DriverLxd::image_exists(LxdVariant::Lxd, driver_config, &overrides.lxd, image_name)
                .await
        }
        DriverType::Incus => {
            DriverLxd::image_exists(LxdVariant::Incus, driver_config, &overrides.lxd, image_name)
                .await
        }
        DriverType::Bare => anyhow::bail!("images are not supported by the bare driver"),
    }
}

/// List local images stored by `driver`.
pub async fn list_driver_images(
    driver: DriverType,
    driver_config: &DriverConfig,
    overrides: &DriverOverrides,
) -> anyhow::Result<Vec<DriverImageInfo>> {
    match driver {
        DriverType::Docker => DriverDocker::list_images().await,
        DriverType::Lxd => {
            DriverLxd::list_images(LxdVariant::Lxd, driver_config, &overrides.lxd).await
        }
        DriverType::Incus => {
            DriverLxd::list_images(LxdVariant::Incus, driver_config, &overrides.lxd).await
        }
        DriverType::Bare => anyhow::bail!("images are not supported by the bare driver"),
    }
}

/// Delete a local image from `driver`.
pub async fn delete_driver_image(
    driver: DriverType,
    driver_config: &DriverConfig,
    overrides: &DriverOverrides,
    image_name: &str,
) -> anyhow::Result<()> {
    match driver {
        DriverType::Docker => DriverDocker::delete_image(image_name).await,
        DriverType::Lxd => {
            DriverLxd::delete_image(LxdVariant::Lxd, driver_config, &overrides.lxd, image_name)
                .await
        }
        DriverType::Incus => {
            DriverLxd::delete_image(LxdVariant::Incus, driver_config, &overrides.lxd, image_name)
                .await
        }
        DriverType::Bare => anyhow::bail!("images are not supported by the bare driver"),
    }
}

pub fn create_driver_from_metadata(
    driver_config: &DriverConfig,
    metadata: &EnvironmentMetadata,
) -> anyhow::Result<Driver> {
    match metadata.environment.driver {
        DriverType::Docker => Ok(Driver::Docker(DriverDocker::from_metadata(
            &metadata.environment,
            driver_config,
            metadata,
        )?)),
        DriverType::Bare => Ok(Driver::Bare(DriverBare::from_metadata(
            &metadata.environment,
            driver_config,
            metadata,
        ))),
        DriverType::Lxd | DriverType::Incus => {
            let variant = match metadata.environment.driver {
                DriverType::Lxd => LxdVariant::Lxd,
                _ => LxdVariant::Incus,
            };
            Ok(Driver::Lxd(DriverLxd::from_metadata(
                variant,
                &metadata.environment,
                driver_config,
                metadata,
            )?))
        }
    }
}

/// Canonical local image name for a distro + kind (and optional package name).
///
/// Package-scoped images use `debmagic-<pkg>-<distro>-<kind>`; distro-generic
/// images use `debmagic-<distro>-<kind>`. Characters outside `[a-z0-9._-]`
/// (such as `+` in Debian package names like `g++`) are replaced with `-` so
/// the name is valid as both an LXD/Incus alias and a Docker image tag.
pub fn default_image_name(
    distro: &DistroVersion,
    purpose: EnvironmentPurpose,
    package_name: Option<&str>,
) -> String {
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                let c = c.to_ascii_lowercase();
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    };
    match package_name.filter(|s| !s.is_empty()) {
        Some(pkg) => format!(
            "debmagic-{}-{}-{}",
            sanitize(pkg),
            sanitize(&distro.codename),
            purpose.as_str()
        ),
        None => format!(
            "debmagic-{}-{}",
            sanitize(&distro.codename),
            purpose.as_str()
        ),
    }
}

/// Candidate local image names checked during automatic base-image discovery
/// when no explicit `--base-image` or `base_images[...]` config entry is set:
/// package-scoped first (when `package_name` is non-empty), then distro-generic.
pub async fn discover_local_base_image(
    driver: DriverType,
    driver_config: &DriverConfig,
    overrides: &DriverOverrides,
    distro: &DistroVersion,
    purpose: EnvironmentPurpose,
    package_name: Option<&str>,
) -> Option<String> {
    if driver == DriverType::Bare {
        return None;
    }
    // Never override an explicit CLI `--base-image` or config `base_images[...]` entry.
    let key = format!("{}:{}", distro.distro, distro.codename);
    let has_config_image = match driver {
        DriverType::Docker => driver_config.docker.base_images.contains_key(&key),
        DriverType::Lxd | DriverType::Incus => driver_config.lxd.base_images.contains_key(&key),
        DriverType::Bare => true,
    };
    if overrides.base_image_for(driver).is_some() || has_config_image {
        return None;
    }
    let mut candidates = Vec::new();
    if let Some(pkg) = package_name.filter(|s| !s.is_empty()) {
        candidates.push(default_image_name(distro, purpose, Some(pkg)));
    }
    candidates.push(default_image_name(distro, purpose, None));
    for name in candidates {
        if driver_image_exists(driver, driver_config, overrides, &name)
            .await
            .unwrap_or(false)
        {
            return Some(name);
        }
    }
    None
}

/// Remove `root` from the host. If files are owned by a container user the host
/// cannot delete, delete them from inside that environment first. Never requires
/// host root.
pub async fn remove_environment_root(
    root: &Path,
    driver_config: &DriverConfig,
    metadata: Option<&EnvironmentMetadata>,
) -> anyhow::Result<()> {
    if !root.exists() {
        return Ok(());
    }
    match fs::remove_dir_all(root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let Some(metadata) = metadata else {
                return Err(e).with_context(|| {
                    format!(
                        "failed to remove {} (permission denied) and no Driver metadata is available to delete files from inside the environment",
                        root.display()
                    )
                });
            };
            let driver =
                create_driver_from_metadata(driver_config, metadata).with_context(|| {
                    format!(
                        "failed to reattach to the environment at {} to delete privileged files",
                        root.display()
                    )
                })?;
            driver.reset_root().await.with_context(|| {
                format!(
                    "failed to delete files inside the environment at {}",
                    root.display()
                )
            })?;
            fs::remove_dir_all(root).with_context(|| {
                format!(
                    "failed to remove {} after deleting its contents from inside the environment",
                    root.display()
                )
            })?;
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("failed to remove {}", root.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use debmagic_common::distro::{Distro, DistroVersion};
    use std::path::PathBuf;
    use std::time::Duration;
    use std::time::SystemTime;

    #[test]
    fn passwd_entry_includes_the_login_shell() {
        let entry = PasswdEntry::parse("1000", "ubuntu:x:1000:1000:Ubuntu:/home/ubuntu:/bin/zsh\n")
            .unwrap();
        assert_eq!(entry.shell, "/bin/zsh");
        assert_eq!(entry.name, "ubuntu");
        assert_eq!(entry.uid, "1000");
        assert_eq!(entry.gid, "1000");
        assert_eq!(entry.home, "/home/ubuntu");
        assert!(PasswdEntry::parse("nobodyx", "").is_err());
    }

    #[test]
    fn resource_names_are_valid_stable_and_distinct() {
        let first = resource_name("debmagic", "package", "package-1.0~beta-1:2-debian-forky");
        let second = resource_name("debmagic", "package", "package-1.0-beta-1:2-debian-forky");

        assert_eq!(
            first,
            resource_name("debmagic", "package", "package-1.0~beta-1:2-debian-forky")
        );
        assert_ne!(first, second);
        assert!(first.starts_with("debmagic-package-"));
        assert_eq!(first.len(), "debmagic-package-".len() + 16);
        assert!(first.len() <= 63);
        assert!(first.chars().all(|character| character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || character == '-'));
    }

    fn sample_environment(package_identifier: &str) -> Environment {
        Environment {
            driver: DriverType::Docker,
            name: None,
            package_identifier: package_identifier.to_string(),
            source_dir: PathBuf::from("/src"),
            root_dir: PathBuf::from("/tmp"),
            distro: DistroVersion {
                distro: Distro::Debian,
                codename: "forky".to_string(),
                version: "15".to_string(),
                is_devel: false,
            },
            persistence: Persistence::No,
            package_name: "debmagic".to_string(),
            purpose: EnvironmentPurpose::Build,
            origin: EnvironmentOrigin::Managed,
            slot: String::new(),
        }
    }

    #[test]
    fn identifier_unchanged_for_build_purpose() {
        let environment = sample_environment("debmagic-0.0.1~alpha2");
        assert_eq!(
            environment.identifier(),
            "debmagic-0.0.1~alpha2-debian-forky"
        );
    }

    #[test]
    fn identifier_differs_for_test_purpose() {
        let mut environment = sample_environment("debmagic-0.0.1~alpha2");
        environment.purpose = EnvironmentPurpose::Test;
        assert_eq!(
            environment.identifier(),
            "debmagic-0.0.1~alpha2-debian-forky-test"
        );
        assert_ne!(
            environment.identifier(),
            sample_environment("debmagic-0.0.1~alpha2").identifier()
        );
        assert_ne!(
            environment.id(),
            sample_environment("debmagic-0.0.1~alpha2").id()
        );
    }

    #[test]
    fn environment_without_purpose_deserializes_as_build() {
        let json = r#"{
            "driver": "docker",
            "package_identifier": "pkg-1.0",
            "source_dir": "/src",
            "root_dir": "/tmp/build",
            "distro": { "distro": "Debian", "codename": "forky", "version": "15" }
        }"#;
        let environment: Environment = serde_json::from_str(json).unwrap();
        assert_eq!(environment.purpose, EnvironmentPurpose::Build);
    }

    #[test]
    fn isolation_capability_is_a_ladder() {
        assert!(IsolationCapability::None < IsolationCapability::Container);
        assert!(IsolationCapability::Container < IsolationCapability::Machine);
        assert!(IsolationCapability::None < IsolationCapability::Machine);
    }

    #[test]
    fn apt_update_policy_decides_reuse_updates() {
        let now = SystemTime::now();
        let hour = Duration::from_secs(60 * 60);
        let older_than = RefreshPolicy::OlderThan(hour);

        assert!(apt_update_needed_on_reuse(RefreshPolicy::Now, Some(now)));
        assert!(!apt_update_needed_on_reuse(RefreshPolicy::Never, None));
        assert!(!apt_update_needed_on_reuse(older_than, Some(now)));
        assert!(apt_update_needed_on_reuse(older_than, Some(now - 2 * hour)));
        assert!(apt_update_needed_on_reuse(older_than, None));
    }

    #[test]
    fn validate_environment_name_rules() {
        assert!(validate_environment_name("my-env_1.0").is_ok());
        assert!(validate_environment_name("").is_err());
        assert!(validate_environment_name("-leading-dash").is_err());
        assert!(validate_environment_name("has space").is_err());
        assert!(validate_environment_name("0123456789abcdef").is_err());
        assert!(validate_environment_name(&"a".repeat(64)).is_err());
    }

    #[test]
    fn named_and_slotted_environments_get_distinct_ids() {
        let default = sample_environment("pkg-1.0");
        let named = default.clone().with_name("dev".into(), Path::new("/envs"));
        let slotted = default
            .clone()
            .with_slot("nonce1".into(), Path::new("/envs"));
        assert_ne!(default.id(), named.id());
        assert_ne!(default.id(), slotted.id());
        assert_ne!(named.id(), slotted.id());
        assert_eq!(named.resource_label(), "dev");

        let standalone = Environment::standalone(
            DriverType::Lxd,
            None,
            DistroVersion::new(Distro::Ubuntu, "noble", "24.04"),
            Persistence::Always,
            EnvironmentPurpose::None,
            Path::new("/envs"),
        );
        assert!(standalone.is_standalone());
        assert_eq!(standalone.resource_label(), "noble");
        assert_eq!(standalone.staged_source_dir(), standalone.work_dir());
    }

    #[test]
    fn default_image_name_formats_generic_and_package_scoped_names() {
        let noble = DistroVersion::new(Distro::Ubuntu, "noble", "24.04");
        assert_eq!(
            default_image_name(&noble, EnvironmentPurpose::Build, None),
            "debmagic-noble-build"
        );
        assert_eq!(
            default_image_name(&noble, EnvironmentPurpose::Test, Some("g++")),
            "debmagic-g---noble-test"
        );
        assert_eq!(
            default_image_name(&noble, EnvironmentPurpose::None, Some("")),
            "debmagic-noble-none"
        );
    }

    #[test]
    fn startup_readiness_rejects_none_combined_with_others() {
        assert!(StartupReadiness::validate(&[]).is_ok());
        assert!(StartupReadiness::validate(&[StartupReadiness::None]).is_ok());
        assert!(
            StartupReadiness::validate(&[StartupReadiness::Boot, StartupReadiness::Network])
                .is_ok()
        );
        assert!(
            StartupReadiness::validate(&[StartupReadiness::None, StartupReadiness::Network])
                .is_err()
        );
    }

    #[test]
    fn no_driver_error_mentions_detected_drivers_and_config_command() {
        let msg = format_no_driver_error(&[DriverType::Lxd, DriverType::Docker], true);
        assert!(msg.contains("available on this host: lxd, docker"), "{msg}");
        assert!(
            msg.contains("debmagic config set --global driver.default lxd"),
            "{msg}"
        );

        let none_bare = format_no_driver_error(&[], true);
        assert!(none_bare.contains("--driver bare"), "{none_bare}");

        let none_strict = format_no_driver_error(&[], false);
        assert!(!none_strict.contains("--driver bare"), "{none_strict}");
    }
}
