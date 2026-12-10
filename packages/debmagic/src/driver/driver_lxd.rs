use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    time::SystemTime,
};

use anyhow::Context;
use debmagic_common::distro::{Distro, DistroVersion};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;

use crate::apt;
use crate::driver::{
    AttachedMount, CommandOptions, DriverImageInfo, DriverType, ENVIRONMENT_DIR_IN_CONTAINER,
    Environment, EnvironmentDriver, EnvironmentMetadata, IsolationCapability, ResourceState,
    ResourceStatus, StartupReadiness, Workdir, config::DriverConfig, container_name_from_metadata,
    container_name_metadata, environment_fingerprint, getent_passwd, provisioning_capture,
    replay_stderr, resource_name, run_checked, translate_path_in_container, wait_container_ready,
    wait_exec_ready, wait_network_ready_via_exec, with_running_container,
};
use crate::subprocess::{self, Capture, CommandResult};

// The binary name differs between LXD and Incus, but everything else is shared.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum LxdVariant {
    Lxd,
    Incus,
}

impl LxdVariant {
    pub fn binary(self) -> &'static str {
        match self {
            LxdVariant::Lxd => "lxc",
            LxdVariant::Incus => "incus",
        }
    }
}

// The host user is mapped to BUILD_USER_UID/GID via raw.idmap so that the
// bind-mounted source tree is writable from within the container.
const BUILD_USER_UID: u32 = 1000;
const BUILD_USER_GID: u32 = 1000;
const ENVIRONMENT_CONFIG_KEY: &str = "user.debmagic.environment";
const PROJECT_KEY: &str = "project";
const VM_KEY: &str = "vm";
const ENVIRONMENT_SETUP_VERSION: &str = "build-user-v1; raw.idmap-v1";
const CONTAINER_BOOT_TIMEOUT_SECS: u64 = 30;
const VM_BOOT_TIMEOUT_SECS: u64 = 120;

// ── Config ────────────────────────────────────────────────────────────────────

/// Whether LXD/Incus launches a virtual machine instead of a system container.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VmMode {
    /// Automatically promote `debmagic test` to a VM when `debian/tests/control`
    /// declares `isolation-machine` (for any selected test); containers elsewhere.
    #[default]
    Auto,
    /// Always launch a VM (`--vm` / `vm = true` / `vm = "yes"`).
    Yes,
    /// Always launch a container (`--vm=no` / `vm = false` / `vm = "no"`).
    No,
}

impl VmMode {
    pub fn resolve(self, auto_wants_vm: bool) -> bool {
        match self {
            Self::Yes => true,
            Self::No => false,
            Self::Auto => auto_wants_vm,
        }
    }
}

impl std::str::FromStr for VmMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        match debmagic_common::parse_boolish(s) {
            Some(true) => Ok(Self::Yes),
            Some(false) => Ok(Self::No),
            None => Err(format!(
                "invalid --vm value '{s}': expected 'auto', 'yes', or 'no'"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for VmMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Bool(bool),
            Str(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Bool(true) => Ok(Self::Yes),
            Raw::Bool(false) => Ok(Self::No),
            Raw::Str(s) => s.parse().map_err(serde::de::Error::custom),
        }
    }
}

/// Persistent configuration for both LXD and Incus drivers (from `debmagic.toml`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DriverLxdConfig {
    /// LXD/Incus project to use. `None` means use the default project.
    pub project: Option<String>,
    /// LXD/Incus profiles attached to newly created containers (`--profile`).
    pub profiles: Vec<String>,
    /// Enable `security.nesting=true` on newly created containers.
    pub nesting: bool,
    /// Virtual machine mode (`"auto"` | `"yes"` | `"no"`, or boolean): `"auto"`
    /// (default) promotes `debmagic test` to a VM when `debian/tests/control`
    /// requires `isolation-machine`.
    pub vm: VmMode,
    /// Override base image per distro, keyed by `"<distro>:<codename>"`.
    /// If absent, falls back to `"images:<distro>/<codename>"`.
    pub base_images: std::collections::HashMap<String, String>,
}

impl DriverLxdConfig {
    pub fn base_image_for_distro(&self, variant: LxdVariant, distro: &DistroVersion) -> String {
        self.base_images
            .get(&format!("{}:{}", distro.distro, distro.codename))
            .cloned()
            .unwrap_or_else(|| default_base_image(variant, distro))
    }
}

fn default_base_image(variant: LxdVariant, distro: &DistroVersion) -> String {
    match (&distro.distro, variant, distro.is_devel) {
        // LXD ships a dedicated ubuntu: remote; daily builds are on ubuntu-daily:.
        (Distro::Ubuntu, LxdVariant::Lxd, false) => format!("ubuntu:{}", distro.version),
        (Distro::Ubuntu, LxdVariant::Lxd, true) => format!("ubuntu-daily:{}", distro.version),
        // Incus uses the images: remote for everything; daily via /daily variant.
        (Distro::Ubuntu, LxdVariant::Incus, false) => format!("images:ubuntu/{}", distro.version),
        (Distro::Ubuntu, LxdVariant::Incus, true) => {
            format!("images:ubuntu/{}/daily", distro.codename)
        }
        // Debian images live on images: for both variants, released and devel alike.
        (Distro::Debian, _, _) => {
            format!("images:debian/{}", debian_image_codename(&distro.codename))
        }
        // Custom families must be declared in base_images; this is only a last-resort fallback.
        (Distro::Custom(family), _, _) => format!("images:{family}/{}", distro.codename),
    }
}

// The images remote uses real codenames; changelog aliases like "unstable"
// have no dedicated image and map to sid.
fn debian_image_codename(codename: &str) -> &str {
    match codename {
        "unstable" => "sid",
        other => other,
    }
}

/// Per-invocation overrides (CLI flags).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DriverLxdConfigOverrides {
    pub base_image: Option<String>,
    pub project: Option<String>,
    pub profiles: Vec<String>,
    pub nesting: Option<bool>,
    pub vm: Option<VmMode>,
}

// ── Shared implementation ─────────────────────────────────────────────────────

pub struct DriverLxd {
    variant: LxdVariant,
    environment: Environment,
    container_name: String,
    /// Resolved project name (None → omit `--project` flag).
    project: Option<String>,
    /// Whether this instance is a virtual machine (`--vm`).
    vm: bool,
    reused_environment: bool,
    /// Creation time of the local base image when freshly launched from one,
    /// so `apt::refresh` can skip redundant upgrades while the image is fresh.
    image_created: Option<SystemTime>,
}

impl DriverLxd {
    fn lxd_cmd_for(variant: LxdVariant, project: Option<&str>, subcommand: &str) -> Command {
        let mut cmd = Command::new(variant.binary());
        if let Some(p) = project {
            cmd.args(["--project", p]);
        }
        cmd.arg(subcommand);
        cmd
    }

    fn lxd_cmd(&self, subcommand: &str) -> Command {
        Self::lxd_cmd_for(self.variant, self.project.as_deref(), subcommand)
    }

    /// Query local LXD/Incus images as JSON array.
    async fn local_image_entries(
        variant: LxdVariant,
        project: Option<&str>,
    ) -> anyhow::Result<Vec<serde_json::Value>> {
        let output = Self::lxd_cmd_for(variant, project, "image")
            .args(["list", "--format", "json"])
            .stdout(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("listing {} images failed", variant.binary()))?;
        if !output.status.success() {
            anyhow::bail!(
                "listing {} images failed: {}",
                variant.binary(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        serde_json::from_slice(&output.stdout)
            .with_context(|| format!("parsing {} image list JSON failed", variant.binary()))
    }

    async fn find_local_image(
        variant: LxdVariant,
        project: Option<&str>,
        alias: &str,
    ) -> anyhow::Result<Option<serde_json::Value>> {
        if alias.contains(':') {
            // Remote image reference (e.g. `ubuntu:24.04`, `images:debian/sid`).
            return Ok(None);
        }
        let entries = Self::local_image_entries(variant, project).await?;
        Ok(entries.into_iter().find(|entry| {
            entry
                .get("aliases")
                .and_then(|v| v.as_array())
                .is_some_and(|aliases| {
                    aliases
                        .iter()
                        .any(|a| a.get("name").and_then(|n| n.as_str()) == Some(alias))
                })
        }))
    }

    fn entry_created_at(entry: &serde_json::Value) -> Option<SystemTime> {
        let raw = entry.get("created_at").and_then(|v| v.as_str())?;
        let parsed = chrono::DateTime::parse_from_rfc3339(raw.trim()).ok()?;
        Some(parsed.into())
    }

    pub async fn image_exists(
        variant: LxdVariant,
        driver_config: &DriverConfig,
        overrides: &DriverLxdConfigOverrides,
        image_name: &str,
    ) -> anyhow::Result<bool> {
        let project = Self::resolve_project(driver_config, overrides);
        Ok(
            Self::find_local_image(variant, project.as_deref(), image_name)
                .await?
                .is_some(),
        )
    }

    pub async fn list_images(
        variant: LxdVariant,
        driver_config: &DriverConfig,
        overrides: &DriverLxdConfigOverrides,
    ) -> anyhow::Result<Vec<DriverImageInfo>> {
        let project = Self::resolve_project(driver_config, overrides);
        let driver = match variant {
            LxdVariant::Lxd => DriverType::Lxd,
            LxdVariant::Incus => DriverType::Incus,
        };
        let entries = Self::local_image_entries(variant, project.as_deref()).await?;
        let mut images = Vec::new();
        for entry in entries {
            let fingerprint = entry
                .get("fingerprint")
                .and_then(|v| v.as_str())
                .map(|s| s.chars().take(12).collect::<String>());
            let created_at = entry
                .get("created_at")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let size_bytes = entry.get("size").and_then(|v| v.as_u64());
            let aliases: Vec<&str> = entry
                .get("aliases")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                .collect();
            if aliases.is_empty() {
                if let Some(fp) = fingerprint.clone() {
                    images.push(DriverImageInfo {
                        driver,
                        name: fp,
                        fingerprint,
                        created_at,
                        size_bytes,
                        project: project.clone(),
                    });
                }
            } else {
                for alias in aliases {
                    images.push(DriverImageInfo {
                        driver,
                        name: alias.to_string(),
                        fingerprint: fingerprint.clone(),
                        created_at: created_at.clone(),
                        size_bytes,
                        project: project.clone(),
                    });
                }
            }
        }
        images.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(images)
    }

    pub async fn delete_image(
        variant: LxdVariant,
        driver_config: &DriverConfig,
        overrides: &DriverLxdConfigOverrides,
        image_name: &str,
    ) -> anyhow::Result<()> {
        let project = Self::resolve_project(driver_config, overrides);
        run_checked(
            Self::lxd_cmd_for(variant, project.as_deref(), "image").args(["delete", image_name]),
            &format!("deleting {} image '{image_name}'", variant.binary()),
        )
        .await
    }

    /// Query the LXD/Incus `list` entry for this container, if it exists.
    async fn container_list_entry(&self) -> anyhow::Result<Option<serde_json::Value>> {
        let mut list_cmd = self.lxd_cmd("list");
        // Filter server-side with an anchored regex so large LXD hosts don't
        // serialize every container's state/network JSON on each lookup.
        list_cmd.args([
            format!("^{}$", self.container_name),
            "--format".to_string(),
            "json".to_string(),
        ]);
        list_cmd.stdout(Stdio::piped());

        let output = list_cmd
            .output()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list containers: {e}"))?;

        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "failed to query {} containers",
                self.variant.binary()
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let containers: Vec<serde_json::Value> = serde_json::from_str(&stdout)
            .map_err(|e| anyhow::anyhow!("Failed to parse container list JSON: {e}"))?;

        Ok(containers.into_iter().find(|container| {
            container.get("name").and_then(|v| v.as_str()) == Some(self.container_name.as_str())
        }))
    }

    fn is_entry_running(entry: &serde_json::Value) -> bool {
        entry
            .get("status")
            .and_then(|v| v.as_str())
            .map(|s| s == "Running")
            .unwrap_or(false)
    }

    fn entry_global_address(entry: &serde_json::Value) -> Option<String> {
        let network = entry.pointer("/state/network")?.as_object()?;
        let mut fallback_v6 = None;
        for iface in network.values() {
            let Some(addresses) = iface.get("addresses").and_then(|v| v.as_array()) else {
                continue;
            };
            for addr in addresses {
                if addr.get("scope").and_then(|v| v.as_str()) != Some("global") {
                    continue;
                }
                let Some(ip) = addr.get("address").and_then(|v| v.as_str()) else {
                    continue;
                };
                match addr.get("family").and_then(|v| v.as_str()) {
                    Some("inet") => return Some(ip.to_string()),
                    Some("inet6") if fallback_v6.is_none() => fallback_v6 = Some(ip.to_string()),
                    _ => {}
                }
            }
        }
        fallback_v6
    }

    /// Wait for `cloud-init status --wait` when `cloud-init` exists inside the
    /// container, bounded by `timeout` so a wedged cloud-init cannot hang
    /// indefinitely.
    async fn wait_cloud_init_if_present(&self, timeout: std::time::Duration) -> anyhow::Result<()> {
        let capture = provisioning_capture();
        let timeout_secs = timeout.as_secs().max(1).to_string();
        let ready = self
            .exec_in_container(
                &[
                    "sh",
                    "-c",
                    "command -v cloud-init >/dev/null 2>&1 || exit 0; \
                     if command -v timeout >/dev/null 2>&1; then \
                       exec timeout \"$1\" cloud-init status --wait; \
                     else \
                       exec cloud-init status --wait; \
                     fi",
                    "_",
                    &timeout_secs,
                ],
                None,
                true,
                &[],
                capture,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Error waiting for cloud-init to finish: {e}"))?;
        if ready.exit_code == 124 {
            anyhow::bail!(
                "cloud-init did not finish inside {} {} within {}s",
                self.variant.binary(),
                self.instance_noun(),
                timeout.as_secs()
            );
        }
        // cloud-init exits 2 on recoverable warnings ("done" with non-fatal
        // module errors, e.g. optional datasources); only hard errors fail.
        if ready.exit_code != 0 && ready.exit_code != 2 {
            if capture == Capture::Merged {
                replay_stderr(ready.stdout.as_deref());
            }
            anyhow::bail!(
                "cloud-init failed inside {} {} (exit code {})",
                self.variant.binary(),
                self.instance_noun(),
                ready.exit_code
            );
        }
        Ok(())
    }

    async fn wait_exec_only(&self, timeout: std::time::Duration) -> anyhow::Result<()> {
        let desc = format!(
            "{} {} {}",
            self.variant.binary(),
            self.instance_noun(),
            self.container_name
        );
        wait_exec_ready(&desc, timeout, || async {
            self.exec_in_container(&["true"], None, true, &[], Capture::ALL)
                .await
                .map(|res| res.exit_code)
        })
        .await
    }

    async fn wait_boot_ready(&self, timeout: std::time::Duration) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        self.wait_exec_only(timeout).await?;
        let remaining = deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(std::time::Duration::from_secs(1));
        self.wait_cloud_init_if_present(remaining).await
    }

    async fn wait_network_ready(&self, timeout: std::time::Duration) -> anyhow::Result<()> {
        let desc = format!(
            "{} container {}",
            self.variant.binary(),
            self.container_name
        );
        wait_network_ready_via_exec(&desc, timeout, |cmd, u, stdin, stdout| async move {
            let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
            self.spawn_exec(&refs, u.as_deref(), stdin, stdout).await
        })
        .await
    }

    async fn container_start(&self) -> anyhow::Result<()> {
        run_checked(
            self.lxd_cmd("start").arg(&self.container_name),
            &format!(
                "starting {} {}",
                self.variant.binary(),
                self.instance_noun()
            ),
        )
        .await?;
        if self.vm {
            // VMs require waiting for lxd-agent/incus-agent before any exec
            // (including mount probes, shells, or transfers) can succeed.
            self.wait_boot_ready(self.boot_timeout()).await?;
        }
        Ok(())
    }

    async fn container_stop(&self) -> anyhow::Result<()> {
        run_checked(
            self.lxd_cmd("stop").arg(&self.container_name),
            &format!("stopping {} container", self.variant.binary()),
        )
        .await
    }

    async fn container_delete_force(&self) -> anyhow::Result<()> {
        run_checked(
            self.lxd_cmd("delete")
                .args(["--force", &self.container_name]),
            &format!("removing {} container", self.variant.binary()),
        )
        .await
    }

    fn source_device_name(&self) -> String {
        resource_name(
            "debmagic-src",
            self.environment.resource_label(),
            &self.environment.id(),
        )
    }

    /// Whether `/debmagic` in the container still resolves to the current
    /// build-root inode on the host.
    async fn mount_is_live(&self) -> anyhow::Result<bool> {
        let container_probe = crate::driver::write_mount_probe(&self.environment.root_dir)?;
        let output = self
            .exec_in_container(
                &["test", "-f", &container_probe.to_string_lossy()],
                None,
                true,
                &[],
                Capture::NONE,
            )
            .await;
        crate::driver::remove_mount_probe(&self.environment.root_dir);
        Ok(output?.exit_code == 0)
    }

    /// Remove and re-add the build-root disk device, re-binding it to the
    /// current inode. Works on a running container.
    async fn remount_build_root(&self) -> anyhow::Result<()> {
        let device_name = self.source_device_name();
        self.add_or_replace_disk_device(
            &device_name,
            &self.environment.root_dir,
            ENVIRONMENT_DIR_IN_CONTAINER,
            false,
        )
        .await
    }

    pub(crate) async fn add_or_replace_disk_device(
        &self,
        device_name: &str,
        host_path: &Path,
        container_path: &str,
        readonly: bool,
    ) -> anyhow::Result<()> {
        // Removing a device that is already absent is not an error here.
        let _ = self
            .lxd_cmd("config")
            .args(["device", "remove", &self.container_name, device_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        let mut cmd = self.lxd_cmd("config");
        cmd.args(["device", "add", &self.container_name, device_name, "disk"])
            .arg(format!("source={}", host_path.display()))
            .arg(format!("path={container_path}"));
        if self.vm {
            cmd.arg("shift=true");
        }
        if readonly {
            cmd.arg("readonly=true");
        }
        run_checked(
            &mut cmd,
            &format!(
                "mounting {} at {container_path} in {} {}",
                host_path.display(),
                self.variant.binary(),
                self.instance_noun()
            ),
        )
        .await
    }

    fn instance_noun(&self) -> &'static str {
        if self.vm { "VM" } else { "container" }
    }

    async fn container_environment_fingerprint(&self) -> anyhow::Result<Option<String>> {
        let output = self
            .lxd_cmd("config")
            .args(["get", &self.container_name, ENVIRONMENT_CONFIG_KEY])
            .output()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "failed to inspect {} container: {error}",
                    self.variant.binary()
                )
            })?;
        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "failed to inspect {} container {}",
                self.variant.binary(),
                self.container_name
            ));
        }
        let fingerprint = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!fingerprint.is_empty()).then_some(fingerprint))
    }

    fn container_name_for(environment: &Environment) -> String {
        resource_name("debmagic", environment.resource_label(), &environment.id())
    }

    /// Project: CLI override > config file value.
    fn resolve_project(
        driver_config: &DriverConfig,
        overrides: &DriverLxdConfigOverrides,
    ) -> Option<String> {
        overrides
            .project
            .clone()
            .or_else(|| driver_config.lxd.project.clone())
    }

    pub(crate) fn resolve_vm(
        driver_config: &DriverConfig,
        overrides: &DriverLxdConfigOverrides,
    ) -> bool {
        overrides.vm.unwrap_or(driver_config.lxd.vm).resolve(false)
    }

    fn metadata_for(
        container_name: &str,
        project: Option<&str>,
        vm: bool,
    ) -> HashMap<String, String> {
        let mut meta = container_name_metadata(container_name);
        if let Some(project) = project {
            meta.insert(PROJECT_KEY.to_string(), project.to_string());
        }
        if vm {
            meta.insert(VM_KEY.to_string(), "true".to_string());
        }
        meta
    }

    /// Driver metadata known before the container exists. The project and VM
    /// flag must be recorded up front: reattachment cannot recover them from
    /// the config.
    pub fn planned_metadata(
        environment: &Environment,
        driver_config: &DriverConfig,
        overrides: &DriverLxdConfigOverrides,
    ) -> HashMap<String, String> {
        Self::metadata_for(
            &Self::container_name_for(environment),
            Self::resolve_project(driver_config, overrides).as_deref(),
            Self::resolve_vm(driver_config, overrides),
        )
    }

    pub async fn create(
        variant: LxdVariant,
        environment: &Environment,
        driver_config: &DriverConfig,
        overrides: &DriverLxdConfigOverrides,
        apt: &crate::apt::AptPlan,
        mounts: &[crate::environment::MountSpec],
        force_recreate: bool,
    ) -> anyhow::Result<Self> {
        let container_name = Self::container_name_for(environment);
        let project = Self::resolve_project(driver_config, overrides);
        let vm = Self::resolve_vm(driver_config, overrides);
        let base_image = overrides.base_image.clone().unwrap_or_else(|| {
            driver_config
                .lxd
                .base_image_for_distro(variant, &environment.distro)
        });
        let nesting = overrides.nesting.unwrap_or(driver_config.lxd.nesting);
        let lxd_profiles = if !overrides.profiles.is_empty() {
            overrides.profiles.clone()
        } else {
            driver_config.lxd.profiles.clone()
        };
        let host_uid = unsafe { libc::geteuid() }.to_string();
        let host_gid = unsafe { libc::getegid() }.to_string();
        let build_root = environment.root_dir.to_string_lossy();
        let setup = apt::Setup {
            distro: &environment.distro,
            mirror: apt.mirror.as_deref(),
            sources: apt.sources,
            archives: &apt.archives,
            services: environment.purpose.allows_services(),
        };
        let setup_fingerprint = setup.fingerprint();
        let lxd_profiles_key = lxd_profiles.join(",");
        let mut fingerprint_parts = vec![
            variant.binary(),
            ENVIRONMENT_SETUP_VERSION,
            &setup_fingerprint,
            &base_image,
            &environment.distro.codename,
            &host_uid,
            &host_gid,
            build_root.as_ref(),
        ];
        if let Some(purpose) = environment.purpose.fingerprint_part() {
            fingerprint_parts.push(purpose);
        }
        if vm {
            fingerprint_parts.push("vm=true");
        }
        if nesting && !vm {
            fingerprint_parts.push("nesting=true");
        }
        if !lxd_profiles_key.is_empty() {
            fingerprint_parts.push("lxd-profiles");
            fingerprint_parts.push(&lxd_profiles_key);
        }
        let desired_fingerprint = environment_fingerprint(&fingerprint_parts);

        let mut base = Self {
            variant,
            environment: environment.clone(),
            container_name: container_name.clone(),
            project,
            vm,
            reused_environment: false,
            image_created: None,
        };

        let container_entry = base.container_list_entry().await?;
        let environment_matches = container_entry.is_some()
            && base.container_environment_fingerprint().await?.as_deref()
                == Some(&desired_fingerprint);
        let reusing_container =
            !force_recreate && environment.persistence.reuses() && environment_matches;
        base.reused_environment = reusing_container;
        if !reusing_container {
            // Best-effort: if launching from a local prepared image, record its
            // creation timestamp so `apt::refresh` skips redundant upgrades
            // while the image is fresh.
            base.image_created =
                Self::find_local_image(variant, base.project.as_deref(), &base_image)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|entry| Self::entry_created_at(&entry));
        }

        let mut initialized_container = false;
        let setup_result: anyhow::Result<()> = async {
            if reusing_container {
                let already_running = container_entry
                    .as_ref()
                    .is_some_and(DriverLxd::is_entry_running);
                if !already_running {
                    base.container_start().await?;
                }
                // The build root may have been deleted and recreated on the
                // host since the container was created, leaving its disk
                // device bound to the dead inode.
                if !base.mount_is_live().await? {
                    base.remount_build_root().await?;
                    anyhow::ensure!(
                        base.mount_is_live().await?,
                        "build root mount in the {} container is stale and re-mounting did not restore it",
                        variant.binary()
                    );
                }
            } else {
                if container_entry.is_some() {
                    base.container_delete_force().await?;
                }

                let mut init = base.lxd_cmd("init");
                // `lxc init` reads instance YAML from stdin whenever stdin is
                // a non-TTY pipe, which deadlocks under `env launch --wait`.
                init.stdin(Stdio::null());
                if vm {
                    init.arg("--vm");
                }
                // Skip `--ephemeral` for testbed VMs: restoring a stateless VM
                // snapshot requires stopping the VM first, and LXD/Incus
                // auto-deletes ephemeral instances on stop. Non-test VMs (e.g.
                // builds or standalone launches) still use `--ephemeral` under
                // Persistence::No; testbed VMs are torn down by `cleanup()`.
                let allow_ephemeral =
                    !(vm && environment.purpose == crate::driver::EnvironmentPurpose::Test);
                if environment.persistence == crate::driver::Persistence::No && allow_ephemeral {
                    init.arg("--ephemeral");
                }
                for profile in &lxd_profiles {
                    init.args(["--profile", profile]);
                }
                if nesting && !vm {
                    init.args(["--config", "security.nesting=true"]);
                }
                init.args([&base_image, &container_name]);
                run_checked(
                    &mut init,
                    &format!("initialising {} {}", variant.binary(), base.instance_noun()),
                )
                .await?;
                initialized_container = true;

                // Map the host user's uid/gid to BUILD_USER_UID inside containers
                // so that files in the bind-mounted build root are writable.
                // VMs do not use user-namespace raw.idmap (they use `shift=true`
                // on disk devices instead).
                if !vm {
                    let host_uid = unsafe { libc::geteuid() };
                    let host_gid = unsafe { libc::getegid() };
                    if host_uid != 0 {
                        let idmap = format!(
                            "uid {} {}\ngid {} {}",
                            host_uid, BUILD_USER_UID, host_gid, BUILD_USER_GID
                        );
                        run_checked(
                            base.lxd_cmd("config")
                                .arg("set")
                                .arg(&container_name)
                                .arg("raw.idmap")
                                .arg(&idmap),
                            "setting raw.idmap on container",
                        )
                        .await?;
                    }
                }

                let device_name = base.source_device_name();
                base.add_or_replace_disk_device(
                    &device_name,
                    &environment.root_dir,
                    ENVIRONMENT_DIR_IN_CONTAINER,
                    false,
                )
                .await?;

                run_checked(
                    base.lxd_cmd("start").arg(&container_name),
                    &format!("starting {} {}", variant.binary(), base.instance_noun()),
                )
                .await?;

                // VMs always require waiting for lxd-agent/incus-agent before
                // the first exec; Ubuntu containers also wait for cloud-init.
                if vm {
                    base.wait_boot_ready(std::time::Duration::from_secs(VM_BOOT_TIMEOUT_SECS))
                        .await?;
                } else if matches!(environment.distro.distro, Distro::Ubuntu) {
                    base.wait_boot_ready(std::time::Duration::from_secs(
                        CONTAINER_BOOT_TIMEOUT_SECS,
                    ))
                    .await?;
                }
            }

            // Reconcile requested extra bind mounts (overlay devices, kept out of
            // the container fingerprint so adding/changing mounts does not rebuild).
            for mount in mounts {
                base.add_or_replace_disk_device(
                    &mount.device_name(),
                    &mount.host_path,
                    &mount.container_path,
                    mount.readonly,
                )
                .await?;
            }

            if !reusing_container {
                // apt runs once the run knows what to install
                let setup_dir = environment.temp_dir().join(apt::SETUP_DIR);
                setup.write(&setup_dir)?;
                let setup_dir = base.translate_path_in_container(&setup_dir)?;
                let script = setup.script(&setup_dir.to_string_lossy());
                base.exec_in_container_checked(&["sh", "-ec", &script], None, true, &[])
                    .await
                    .map_err(|e| anyhow::anyhow!("Error setting up apt in container: {e}"))?;

                let ensure_build_user = format!(
                    "getent group {gid} >/dev/null || groupadd --gid {gid} debmagic; \
                     getent passwd {uid} >/dev/null || useradd --uid {uid} --gid {gid} -m debmagic",
                    uid = BUILD_USER_UID,
                    gid = BUILD_USER_GID,
                );
                base.exec_in_container_checked(&["sh", "-ec", &ensure_build_user], None, true, &[])
                    .await
                    .map_err(|e| anyhow::anyhow!("Error creating build user in container: {e}"))?;

                run_checked(
                    base.lxd_cmd("config")
                        .arg("set")
                        .arg(&container_name)
                        .arg(ENVIRONMENT_CONFIG_KEY)
                        .arg(&desired_fingerprint),
                    &format!("recording {} environment", variant.binary()),
                )
                .await?;
            }
            Ok(())
        }
        .await;

        if let Err(error) = setup_result {
            if initialized_container && let Err(cleanup_error) = base.container_delete_force().await
            {
                return Err(error.context(format!(
                    "also failed to remove {} container: {cleanup_error}",
                    variant.binary()
                )));
            }
            return Err(error);
        }

        Ok(base)
    }

    pub fn from_metadata(
        variant: LxdVariant,
        environment: &Environment,
        _driver_config: &DriverConfig,
        metadata: &EnvironmentMetadata,
    ) -> anyhow::Result<Self> {
        let project = metadata.driver_metadata.get(PROJECT_KEY).cloned();
        let vm = metadata
            .driver_metadata
            .get(VM_KEY)
            .is_some_and(|v| v == "true");

        Ok(Self {
            variant,
            environment: environment.clone(),
            container_name: container_name_from_metadata(metadata),
            project,
            vm,
            reused_environment: true,
            image_created: None,
        })
    }

    fn translate_path_in_container(
        &self,
        path_in_source: &Path,
    ) -> Result<PathBuf, std::io::Error> {
        translate_path_in_container(&self.environment.root_dir, path_in_source)
    }

    /// Run `action` with the container running, restoring a previously
    /// stopped container to the stopped state afterwards.
    async fn with_running_container<T, Fut>(
        &self,
        action: impl FnOnce() -> Fut,
    ) -> std::io::Result<T>
    where
        Fut: Future<Output = std::io::Result<T>>,
    {
        let entry = self
            .container_list_entry()
            .await
            .map_err(std::io::Error::other)?
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "container not found")
            })?;
        let was_running = Self::is_entry_running(&entry);
        with_running_container(
            self.variant.binary(),
            was_running,
            || self.container_start(),
            || self.container_stop(),
            action,
        )
        .await
    }

    async fn exec_in_container(
        &self,
        cmd: &[&str],
        workdir: Option<&Path>,
        as_root: bool,
        env_add: &[(&str, &str)],
        capture: Capture,
    ) -> std::io::Result<CommandResult> {
        let capture = if capture == Capture::None {
            Capture::ToStderr
        } else {
            capture
        };
        self.exec(
            cmd,
            workdir,
            CommandOptions {
                requires_root: as_root,
                env_add,
                capture,
                ..Default::default()
            },
        )
        .await
    }

    async fn exec(
        &self,
        cmd: &[&str],
        workdir: Option<&Path>,
        options: CommandOptions<'_>,
    ) -> std::io::Result<CommandResult> {
        if !options.terminal && (!options.capture.captures_stdout() || crate::output::is_verbose())
        {
            eprintln!("[{}] $ {}", self.container_name, cmd.join(" "));
        }
        let mut exec_cmd = self.lxd_cmd("exec");
        exec_cmd.arg(&self.container_name);
        if let Some(wd) = workdir {
            exec_cmd.args(["--cwd", &wd.to_string_lossy()]);
        }
        if let Some(user) = options.user {
            exec_cmd.args(Self::user_exec_args(&self.container_passwd(user).await?));
        } else if !options.requires_root && !options.terminal {
            // Run as BUILD_USER_UID — the host user is mapped to this uid via
            // raw.idmap, so it owns the bind-mounted source tree inside.
            exec_cmd.args(["--user", &BUILD_USER_UID.to_string()]);
            exec_cmd.args(["--group", &BUILD_USER_GID.to_string()]);
        }
        for (key, value) in options.env_add {
            exec_cmd.args(["--env", &format!("{key}={value}")]);
        }
        exec_cmd.arg("--").args(cmd);
        let builder = subprocess::command_async(exec_cmd).capture(options.capture);
        match options.stdin {
            Some(input) => builder.input(input).run().await,
            None => builder.run().await,
        }
    }

    /// Spawn an exec child directly inside this container with explicit stdio
    /// wiring.
    async fn spawn_exec_with_stderr(
        &self,
        cmd: &[&str],
        user: Option<&str>,
        tty: bool,
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
    ) -> std::io::Result<tokio::process::Child> {
        let mut exec_cmd = self.lxd_cmd("exec");
        exec_cmd.arg(&self.container_name);
        if tty {
            exec_cmd.arg("--force-interactive");
        } else {
            exec_cmd.arg("--force-noninteractive");
        }
        if let Some(user) = user {
            exec_cmd.args(Self::user_exec_args(&self.container_passwd(user).await?));
        }
        exec_cmd
            .arg("--")
            .args(cmd)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        exec_cmd.spawn()
    }

    /// Spawn an exec child directly inside this container with explicit stdin
    /// and stdout wiring (stderr is always piped for error reporting).
    async fn spawn_exec(
        &self,
        cmd: &[&str],
        user: Option<&str>,
        stdin: Stdio,
        stdout: Stdio,
    ) -> std::io::Result<tokio::process::Child> {
        self.spawn_exec_with_stderr(cmd, user, false, stdin, stdout, Stdio::piped())
            .await
    }

    fn boot_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(if self.vm {
            VM_BOOT_TIMEOUT_SECS
        } else {
            CONTAINER_BOOT_TIMEOUT_SECS
        })
    }

    async fn read_boot_marker(&self) -> Option<String> {
        // On a VM `/proc/sys/kernel/random/boot_id` changes on every reboot; in
        // a container it mirrors the host kernel, so pair it with PID 1's start
        // time from `/proc/1/stat` (field 22).
        let out = self
            .exec_in_container(
                &[
                    "sh",
                    "-c",
                    "cat /proc/sys/kernel/random/boot_id; awk '{print $22}' /proc/1/stat",
                ],
                None,
                true,
                &[],
                Capture::ALL,
            )
            .await
            .ok()?;
        (out.exit_code == 0)
            .then(|| out.stdout.unwrap_or_default().trim().to_string())
            .filter(|id| !id.is_empty())
    }

    async fn wait_boot_marker_change(&self, initial: &str) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + self.boot_timeout();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if let Some(current) = self.read_boot_marker().await
                && current != initial
            {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                anyhow::bail!(
                    "{} {} {} did not complete guest-initiated reboot within {}s",
                    self.variant.binary(),
                    self.instance_noun(),
                    self.container_name,
                    self.boot_timeout().as_secs()
                );
            }
        }
    }

    async fn container_passwd(&self, user: &str) -> std::io::Result<crate::driver::PasswdEntry> {
        let mut getent = self.lxd_cmd("exec");
        getent.arg(&self.container_name).arg("--");
        getent_passwd(getent, user).await
    }

    /// `lxc exec` only takes numeric ids and sets no `HOME`.
    fn user_exec_args(account: &crate::driver::PasswdEntry) -> Vec<String> {
        vec![
            format!("--user={}", account.uid),
            format!("--group={}", account.gid),
            format!("--env=HOME={}", account.home),
            format!("--env=USER={}", account.name),
        ]
    }

    async fn exec_in_container_checked(
        &self,
        cmd: &[&str],
        workdir: Option<&Path>,
        as_root: bool,
        env_add: &[(&str, &str)],
    ) -> std::io::Result<()> {
        let capture = provisioning_capture();
        let result = self
            .exec_in_container(cmd, workdir, as_root, env_add, capture)
            .await?;
        if result.exit_code != 0 {
            if capture == Capture::Merged {
                replay_stderr(result.stdout.as_deref());
            }
            return Err(std::io::Error::other(format!(
                "{} exec failed with exit code {}",
                self.variant.binary(),
                result.exit_code
            )));
        }
        Ok(())
    }
}

impl EnvironmentDriver for DriverLxd {
    fn driver_metadata(&self) -> std::collections::HashMap<String, String> {
        Self::metadata_for(&self.container_name, self.project.as_deref(), self.vm)
    }

    async fn run_command(
        &self,
        cmd: &[&str],
        cwd: &Path,
        options: CommandOptions<'_>,
    ) -> std::io::Result<CommandResult> {
        let workdir = match options.container_cwd {
            Some(explicit) => Workdir::Container(explicit),
            None => Workdir::Host(cwd),
        };
        let container_path = self.environment.resolve_workdir(workdir)?;
        if !options.terminal {
            return self.exec(cmd, Some(&container_path), options).await;
        }
        self.with_running_container(|| self.exec(cmd, Some(&container_path), options))
            .await
    }

    async fn reset_root(&self) -> std::io::Result<()> {
        self.with_running_container(|| async {
            self.exec_in_container_checked(
                &[
                    "find",
                    ENVIRONMENT_DIR_IN_CONTAINER,
                    "-mindepth",
                    "1",
                    "-delete",
                ],
                None,
                true,
                &[],
            )
            .await
        })
        .await
    }

    fn reused_environment(&self) -> bool {
        self.reused_environment
    }

    fn packages_refreshed_at(&self) -> Option<SystemTime> {
        self.image_created
    }

    async fn interactive_shell(
        &self,
        cwd: Workdir<'_>,
        user: Option<&str>,
    ) -> std::io::Result<i32> {
        self.with_running_container(|| async {
            let shell = self.container_passwd(user.unwrap_or("root")).await?.shell;
            let container_path = self.environment.resolve_workdir(cwd)?;
            self.exec(
                &[&shell],
                Some(&container_path),
                CommandOptions {
                    user,
                    terminal: true,
                    ..Default::default()
                },
            )
            .await
            .map(|result| result.exit_code)
        })
        .await
    }

    async fn push_file(
        &self,
        local: &Path,
        remote: &str,
        recursive: bool,
        user: Option<&str>,
    ) -> anyhow::Result<()> {
        self.with_running_container(|| async {
            crate::driver::push_via_tar(
                local,
                remote,
                recursive,
                user,
                |cmd, u, stdin, stdout| async move {
                    let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
                    self.spawn_exec(&refs, u.as_deref(), stdin, stdout).await
                },
            )
            .await
            .map_err(std::io::Error::other)
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn pull_file(&self, remote: &str, local: &Path, recursive: bool) -> anyhow::Result<()> {
        self.with_running_container(|| async {
            crate::driver::pull_via_tar(
                remote,
                local,
                recursive,
                |cmd, u, stdin, stdout| async move {
                    let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
                    self.spawn_exec(&refs, u.as_deref(), stdin, stdout).await
                },
            )
            .await
            .map_err(std::io::Error::other)
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn push_tar_stream<R: AsyncRead + Unpin + Send + ?Sized>(
        &self,
        reader: &mut R,
        remote: &str,
        is_dir: bool,
        user: Option<&str>,
    ) -> anyhow::Result<()> {
        self.with_running_container(|| async {
            crate::driver::push_tar_stream_via_exec(
                reader,
                remote,
                is_dir,
                user,
                |cmd, u, stdin, stdout| async move {
                    let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
                    self.spawn_exec(&refs, u.as_deref(), stdin, stdout).await
                },
            )
            .await
            .map_err(std::io::Error::other)
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn pull_tar_stream<W: AsyncWrite + Unpin + Send + ?Sized>(
        &self,
        remote: &str,
        is_dir: bool,
        writer: &mut W,
    ) -> anyhow::Result<()> {
        self.with_running_container(|| async {
            crate::driver::pull_tar_stream_via_exec(
                remote,
                is_dir,
                writer,
                |cmd, u, stdin, stdout| async move {
                    let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
                    self.spawn_exec(&refs, u.as_deref(), stdin, stdout).await
                },
            )
            .await
            .map_err(std::io::Error::other)
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn add_mount(
        &self,
        name: &str,
        host: &Path,
        container_path: &str,
        readonly: bool,
    ) -> anyhow::Result<()> {
        if !container_path.starts_with('/') {
            anyhow::bail!("container mount path '{container_path}' must be absolute");
        }
        self.add_or_replace_disk_device(name, host, container_path, readonly)
            .await
    }

    async fn remove_mount(&self, name: &str) -> anyhow::Result<()> {
        run_checked(
            self.lxd_cmd("config")
                .args(["device", "remove", &self.container_name, name]),
            &format!(
                "removing mount '{name}' from {} container",
                self.variant.binary()
            ),
        )
        .await
    }

    async fn list_mounts(&self) -> anyhow::Result<Vec<AttachedMount>> {
        let Some(entry) = self.container_list_entry().await? else {
            anyhow::bail!(
                "{} container {} not found",
                self.variant.binary(),
                self.container_name
            );
        };
        let mut mounts = Vec::new();
        if let Some(devices) = entry.get("devices").and_then(|v| v.as_object()) {
            for (name, spec) in devices {
                if spec.get("type").and_then(|v| v.as_str()) != Some("disk") {
                    continue;
                }
                let Some(source) = spec.get("source").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(path) = spec.get("path").and_then(|v| v.as_str()) else {
                    continue;
                };
                let readonly = spec
                    .get("readonly")
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| v == "true");
                mounts.push(AttachedMount {
                    name: name.clone(),
                    host_path: PathBuf::from(source),
                    container_path: path.to_string(),
                    readonly,
                });
            }
        }
        mounts.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(mounts)
    }

    fn driver_type(&self) -> DriverType {
        match self.variant {
            LxdVariant::Lxd => DriverType::Lxd,
            LxdVariant::Incus => DriverType::Incus,
        }
    }

    fn isolation_capability(&self) -> IsolationCapability {
        if self.vm {
            IsolationCapability::Machine
        } else {
            IsolationCapability::Container
        }
    }

    async fn probe_resource(&self) -> ResourceStatus {
        match self.container_list_entry().await {
            Ok(Some(_)) => ResourceStatus::Present,
            Ok(None) => ResourceStatus::Absent,
            Err(_) => ResourceStatus::Unreachable,
        }
    }

    async fn resource_state(&self) -> anyhow::Result<ResourceState> {
        let Some(entry) = self.container_list_entry().await? else {
            return Ok(ResourceState::default());
        };
        let running = Self::is_entry_running(&entry);
        let address = running
            .then(|| Self::entry_global_address(&entry))
            .flatten();
        Ok(ResourceState { running, address })
    }

    async fn start_resource(&self) -> anyhow::Result<()> {
        let entry = self.container_list_entry().await?.ok_or_else(|| {
            anyhow::anyhow!(
                "{} container {} not found",
                self.variant.binary(),
                self.container_name
            )
        })?;
        if !Self::is_entry_running(&entry) {
            self.container_start().await?;
        }
        Ok(())
    }

    async fn wait_ready(
        &self,
        conditions: &[StartupReadiness],
        timeout: std::time::Duration,
    ) -> anyhow::Result<()> {
        wait_container_ready(
            conditions,
            timeout,
            |t| self.wait_boot_ready(t),
            |t| self.wait_network_ready(t),
        )
        .await
    }

    async fn stop_resource(&self) -> anyhow::Result<()> {
        let entry = self.container_list_entry().await?.ok_or_else(|| {
            anyhow::anyhow!(
                "{} container {} not found",
                self.variant.binary(),
                self.container_name
            )
        })?;
        if Self::is_entry_running(&entry) {
            self.container_stop().await?;
        }
        Ok(())
    }

    async fn publish_image(&self, image_name: &str, force: bool) -> anyhow::Result<()> {
        if !force
            && Self::find_local_image(self.variant, self.project.as_deref(), image_name)
                .await?
                .is_some()
        {
            anyhow::bail!(
                "{} image '{image_name}' already exists; pass --force to replace it",
                self.variant.binary()
            );
        }
        let entry = self.container_list_entry().await?.ok_or_else(|| {
            anyhow::anyhow!(
                "{} container {} not found",
                self.variant.binary(),
                self.container_name
            )
        })?;
        let was_running = Self::is_entry_running(&entry);
        if was_running {
            self.container_stop().await?;
        }
        // Snapshot the container filesystem via `lxc publish`. `--compression none`
        // keeps publish/launch near-instant on local storage pools.
        let mut cmd = self.lxd_cmd("publish");
        cmd.arg(&self.container_name)
            .args(["--alias", image_name, "--compression", "none"]);
        if force {
            cmd.arg("--reuse");
        }
        let publish_result = run_checked(
            &mut cmd,
            &format!(
                "publishing {} container {} as image '{image_name}'",
                self.variant.binary(),
                self.container_name
            ),
        )
        .await;
        if was_running {
            let _ = self.container_start().await;
        }
        publish_result
    }

    fn supports_revert(&self) -> bool {
        true
    }

    async fn create_snapshot(&self, name: &str) -> anyhow::Result<()> {
        if self.vm {
            // Flush guest-cached writes before taking a disk-only VM snapshot.
            let _ = self
                .exec_in_container(&["sync"], None, true, &[], Capture::ALL)
                .await;
        }
        let mut cmd = self.lxd_cmd("snapshot");
        match self.variant {
            LxdVariant::Lxd => {
                cmd.args(["--reuse", "--no-expiry", &self.container_name, name]);
            }
            LxdVariant::Incus => {
                cmd.args([
                    "create",
                    "--reuse",
                    "--no-expiry",
                    &self.container_name,
                    name,
                ]);
            }
        }
        run_checked(
            &mut cmd,
            &format!(
                "creating {} snapshot '{name}' for {}",
                self.variant.binary(),
                self.container_name
            ),
        )
        .await
    }

    async fn restore_snapshot(&self, name: &str) -> anyhow::Result<()> {
        let entry = self.container_list_entry().await?.ok_or_else(|| {
            anyhow::anyhow!(
                "{} {} {} not found",
                self.variant.binary(),
                self.instance_noun(),
                self.container_name
            )
        })?;
        // Stateless VM snapshots require the VM to be stopped before restore.
        if self.vm && Self::is_entry_running(&entry) {
            self.container_stop().await?;
        }
        let mut cmd = match self.variant {
            LxdVariant::Lxd => {
                let mut c = self.lxd_cmd("restore");
                c.args([&self.container_name, name]);
                c
            }
            LxdVariant::Incus => {
                let mut c = self.lxd_cmd("snapshot");
                c.args(["restore", &self.container_name, name]);
                c
            }
        };
        run_checked(
            &mut cmd,
            &format!(
                "restoring {} snapshot '{name}' for {}",
                self.variant.binary(),
                self.container_name
            ),
        )
        .await?;
        let after = self.container_list_entry().await?;
        let started = !after.as_ref().is_some_and(Self::is_entry_running);
        if started {
            self.container_start().await?;
        }
        // Only run full `Boot` readiness (including `cloud-init status --wait`)
        // when the instance had to be booted from stopped (`container_start()`
        // already does that for VMs). An already-running container restored from
        // a snapshot only needs exec + network readiness.
        let timeout = self.boot_timeout();
        if started {
            let readiness: &[StartupReadiness] = if self.vm {
                &[StartupReadiness::Network]
            } else {
                &[StartupReadiness::Boot, StartupReadiness::Network]
            };
            self.wait_ready(readiness, timeout).await
        } else {
            self.wait_exec_only(timeout).await?;
            self.wait_network_ready(timeout).await
        }
    }

    async fn delete_snapshot(&self, name: &str) -> anyhow::Result<()> {
        let mut cmd = match self.variant {
            LxdVariant::Lxd => {
                let mut c = self.lxd_cmd("delete");
                c.arg(format!("{}/{name}", self.container_name));
                c
            }
            LxdVariant::Incus => {
                let mut c = self.lxd_cmd("snapshot");
                c.args(["delete", &self.container_name, name]);
                c
            }
        };
        let output = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| {
                format!(
                    "deleting {} snapshot '{name}' for {} failed",
                    self.variant.binary(),
                    self.container_name
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lower = stderr.to_ascii_lowercase();
            if lower.contains("not found") || lower.contains("doesn't exist") {
                return Ok(());
            }
            anyhow::bail!(
                "deleting {} snapshot '{name}' for {} failed: {}",
                self.variant.binary(),
                self.container_name,
                stderr.trim()
            );
        }
        Ok(())
    }

    fn supports_reboot(&self) -> bool {
        true
    }

    async fn reboot_resource(&self, prepare_only: bool) -> anyhow::Result<()> {
        let initial_marker = if prepare_only {
            self.read_boot_marker().await
        } else {
            None
        };
        // Release any test waiting on `/tmp/autopkgtest-reboot-prepare` once
        // we have captured the pre-reboot marker.
        let _ = self
            .exec_in_container(
                &["rm", "-f", "/run/autopkgtest-reboot-prepare-mark"],
                None,
                true,
                &[],
                Capture::ALL,
            )
            .await;

        if prepare_only {
            if let Some(ref marker) = initial_marker {
                self.wait_boot_marker_change(marker).await?;
            } else {
                // Fallback when the boot marker could not be read: wait briefly
                // for shutdown to begin, then wait for boot readiness.
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        } else {
            run_checked(
                self.lxd_cmd("restart").arg(&self.container_name),
                &format!(
                    "rebooting {} {} {}",
                    self.variant.binary(),
                    self.instance_noun(),
                    self.container_name
                ),
            )
            .await?;
        }
        self.wait_ready(
            &[StartupReadiness::Boot, StartupReadiness::Network],
            self.boot_timeout(),
        )
        .await
    }

    async fn spawn_raw_exec(
        &self,
        cmd: &[&str],
        user: Option<&str>,
        tty: bool,
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
    ) -> std::io::Result<tokio::process::Child> {
        self.spawn_exec_with_stderr(cmd, user, tty, stdin, stdout, stderr)
            .await
    }

    async fn normal_user(&self) -> Option<String> {
        match self.container_passwd(&BUILD_USER_UID.to_string()).await {
            Ok(entry) => Some(entry.name),
            Err(_) => self
                .container_passwd("debmagic")
                .await
                .ok()
                .map(|entry| entry.name),
        }
    }

    async fn destroy_resource(&self) -> anyhow::Result<()> {
        match self.container_list_entry().await {
            Ok(None) => Ok(()),
            Ok(Some(_)) | Err(_) => self.container_delete_force().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::{EnvironmentPurpose, Persistence};
    use debmagic_common::distro::Distro;

    fn sample_env(driver: DriverType) -> Environment {
        Environment::new(
            driver,
            "foo",
            "foo-1.0-1",
            Path::new("/src"),
            DistroVersion::new(Distro::Ubuntu, "noble", "24.04"),
            Persistence::Always,
            EnvironmentPurpose::Test,
            Path::new("/envs"),
        )
    }

    #[test]
    fn vm_metadata_and_isolation_capability_roundtrip() -> anyhow::Result<()> {
        let env = sample_env(DriverType::Lxd);
        let cfg = DriverConfig::default();

        let container_meta =
            DriverLxd::planned_metadata(&env, &cfg, &DriverLxdConfigOverrides::default());
        assert!(!container_meta.contains_key(VM_KEY));
        let container = DriverLxd::from_metadata(
            LxdVariant::Lxd,
            &env,
            &cfg,
            &EnvironmentMetadata {
                environment: env.clone(),
                driver_metadata: container_meta,
            },
        )?;
        assert_eq!(
            container.isolation_capability(),
            IsolationCapability::Container
        );

        let vm_meta = DriverLxd::planned_metadata(
            &env,
            &cfg,
            &DriverLxdConfigOverrides {
                vm: Some(VmMode::Yes),
                ..Default::default()
            },
        );
        assert_eq!(vm_meta.get(VM_KEY).map(String::as_str), Some("true"));
        let vm = DriverLxd::from_metadata(
            LxdVariant::Lxd,
            &env,
            &cfg,
            &EnvironmentMetadata {
                environment: env.clone(),
                driver_metadata: vm_meta,
            },
        )?;
        assert_eq!(vm.isolation_capability(), IsolationCapability::Machine);
        assert_eq!(
            vm.driver_metadata().get(VM_KEY).map(String::as_str),
            Some("true")
        );
        Ok(())
    }
}
