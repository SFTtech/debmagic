//! Declarative environment profiles configured under `[environment.profile.<name>]`.
//!
//! Profiles act like `pyproject.toml` dependency groups: they live in a map
//! keyed by profile name so global (`~/.config/debmagic/config.toml`) and
//! project (`debian/debmagic.toml`) profiles merge by key rather than replacing
//! each other.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use debmagic_common::apt::{
    PackageInstallSpec, PackageSettings, parse_install_package, parse_package,
};
use serde::{Deserialize, Serialize};

use crate::driver::{EnvironmentPurpose, StartupReadiness};

fn default_startup_ready() -> Vec<StartupReadiness> {
    vec![StartupReadiness::Boot]
}

fn default_startup_ready_timeout_secs() -> u64 {
    30
}

/// `[environment]` section of `debmagic.toml`.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct EnvironmentConfig {
    /// Default readiness checks waited on after starting an Environment.
    pub startup_ready: Vec<StartupReadiness>,
    /// Maximum seconds to wait for each readiness check before failing.
    pub startup_ready_timeout_secs: u64,
    /// Named provisioning profiles, merged by key across config layers.
    pub profile: BTreeMap<String, EnvironmentProfile>,
}

impl Default for EnvironmentConfig {
    fn default() -> Self {
        Self {
            startup_ready: default_startup_ready(),
            startup_ready_timeout_secs: default_startup_ready_timeout_secs(),
            profile: BTreeMap::new(),
        }
    }
}

/// When a profile activates automatically during `debmagic env launch`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileActivation {
    /// Activate only when requested explicitly via `--profile <name>`.
    #[default]
    Never,
    /// Activate automatically for every `env launch` (unless `--no-default-profiles`).
    Always,
    /// Activate automatically only for the listed environment kinds.
    #[serde(untagged)]
    Kinds(Vec<EnvironmentPurpose>),
}

impl ProfileActivation {
    pub fn applies_to(&self, purpose: EnvironmentPurpose) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
            Self::Kinds(kinds) => kinds.contains(&purpose),
        }
    }
}

impl<'de> Deserialize<'de> for ProfileActivation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ProfileActivation;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("'never', 'always', or a list of environment kinds")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "never" => Ok(ProfileActivation::Never),
                    "always" => Ok(ProfileActivation::Always),
                    other => EnvironmentPurpose::from_name(other)
                        .map(|purpose| ProfileActivation::Kinds(vec![purpose]))
                        .map_err(|_| {
                            E::custom(format!(
                                "invalid activate value '{other}': expected 'never', 'always', or a kind ('none', 'build', 'test')"
                            ))
                        }),
                }
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut kinds = Vec::new();
                while let Some(name) = seq.next_element::<String>()? {
                    let purpose =
                        EnvironmentPurpose::from_name(&name).map_err(serde::de::Error::custom)?;
                    if !kinds.contains(&purpose) {
                        kinds.push(purpose);
                    }
                }
                Ok(ProfileActivation::Kinds(kinds))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// A host-to-container bind mount specification (`HOST:CONTAINER[:ro|rw]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    pub host_path: PathBuf,
    pub container_path: String,
    pub readonly: bool,
}

impl MountSpec {
    /// Parse `HOST:CONTAINER[:ro|rw]` (defaults to `rw`). Relative host paths
    /// resolve against `base_dir` (e.g. cwd or source_dir).
    pub fn parse(spec: &str, base_dir: &Path) -> anyhow::Result<Self> {
        let parts: Vec<&str> = spec.split(':').collect();
        let (host, container, readonly) = match parts.as_slice() {
            [host, container] => (*host, *container, false),
            [host, container, mode] => {
                let readonly = match *mode {
                    "ro" => true,
                    "rw" => false,
                    other => {
                        bail!("invalid mount mode '{other}' in '{spec}': expected 'ro' or 'rw'")
                    }
                };
                (*host, *container, readonly)
            }
            _ => bail!("invalid mount spec '{spec}': expected HOST:CONTAINER[:ro|rw]"),
        };
        if host.is_empty() {
            bail!("mount spec '{spec}' has an empty host path");
        }
        if !container.starts_with('/') {
            bail!(
                "container mount path '{container}' in '{spec}' must be absolute (start with '/')"
            );
        }
        let host_path = expand_tilde(host)?;
        let host_path = if host_path.is_absolute() {
            host_path
        } else {
            base_dir.join(host_path)
        };
        let host_path = std::path::absolute(&host_path).with_context(|| {
            format!("resolving mount host path '{}' failed", host_path.display())
        })?;
        Ok(Self {
            host_path,
            container_path: container.to_string(),
            readonly,
        })
    }

    /// Stable LXD/Incus device name derived from the container target path.
    pub fn device_name(&self) -> String {
        Self::device_name_for(&self.container_path)
    }

    pub(super) fn device_name_for(target: &str) -> String {
        crate::driver::resource_name("debmagic-mnt", target, target)
    }
}

fn expand_tilde(path: &str) -> anyhow::Result<PathBuf> {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = dirs::home_dir().context("cannot expand ~ in mount path")?;
        return Ok(home.join(rest));
    }
    if path == "~" {
        return dirs::home_dir().context("cannot expand ~ in mount path");
    }
    Ok(PathBuf::from(path))
}

/// One named provisioning profile under `[environment.profile.<name>]`.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(default)]
pub struct EnvironmentProfile {
    /// When to apply this profile automatically on `debmagic env launch`.
    pub activate: ProfileActivation,
    /// Other profile names to inherit from before applying this profile.
    pub base_profiles: Vec<String>,
    /// Optional default target distro supplied by this profile.
    pub distro: Option<String>,
    /// Optional base image override supplied by this profile.
    pub base_image: Option<String>,
    /// Extra apt packages installed in the environment (`<pkg>[=<ver>][/<archive>]`).
    pub apt_install: Vec<String>,
    /// Apt preference pins without force-installing (`<pattern>[=<ver>][/<archive>]`).
    pub apt_pin: Vec<String>,
    /// Commands executed via `sh -ec` as root after package installation.
    /// Multi-line shell scripts work naturally with TOML `'''...'''` / `"""..."""`.
    pub setup_commands: Vec<String>,
    /// Extra host bind mounts (`HOST:CONTAINER[:ro|rw]`).
    /// Ignored when baking an image, applied at container launch time.
    pub mounts: Vec<String>,
    /// Enable nested containers (`security.nesting=true` on LXD/Incus).
    pub nesting: Option<bool>,
    /// Launch a virtual machine (`--vm` on LXD/Incus).
    pub vm: Option<bool>,
    /// Enable `deb-src` apt sources.
    pub deb_src: Option<bool>,
    /// Additional LXD/Incus profiles to attach on container creation.
    pub lxd_profiles: Vec<String>,
}

/// Merged provisioning plan assembled from active profiles + CLI flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedProvisioning {
    pub distro: Option<String>,
    pub base_image: Option<String>,
    pub packages: Vec<String>,
    /// Apt pins extracted from `apt_install` entries carrying `=VER`/`/ARCHIVE`
    /// and from `apt_pin` entries.
    pub package_pins: Vec<(String, PackageSettings)>,
    pub setup_commands: Vec<String>,
    pub mounts: Vec<MountSpec>,
    pub nesting: Option<bool>,
    pub vm: Option<bool>,
    pub deb_src: Option<bool>,
    pub lxd_profiles: Vec<String>,
}

impl EnvironmentConfig {
    /// Look up `name` in `[environment.profile.*]`, returning an actionable
    /// error listing available profiles if missing.
    fn lookup_profile(&self, name: &str) -> anyhow::Result<&EnvironmentProfile> {
        self.profile.get(name).ok_or_else(|| {
            let available: Vec<&str> = self.profile.keys().map(String::as_str).collect();
            if available.is_empty() {
                anyhow::anyhow!(
                    "unknown environment profile '{name}' (no profiles are defined under [environment.profile.*])"
                )
            } else {
                anyhow::anyhow!(
                    "unknown environment profile '{name}'; available profiles: {}",
                    available.join(", ")
                )
            }
        })
    }

    /// Recursively expand `name` and its `base_profiles` into `ordered` (depth-first,
    /// bases before dependents, deduplicated), rejecting cycles.
    fn expand_profile<'a>(
        &'a self,
        name: &'a str,
        visiting: &mut Vec<&'a str>,
        ordered: &mut Vec<&'a str>,
    ) -> anyhow::Result<()> {
        if visiting.contains(&name) {
            let mut chain: Vec<&str> = visiting.clone();
            chain.push(name);
            bail!(
                "cyclic environment profile inheritance: {}",
                chain.join(" -> ")
            );
        }
        if ordered.contains(&name) {
            return Ok(());
        }
        let profile = self.lookup_profile(name)?;
        visiting.push(name);
        for base in &profile.base_profiles {
            self.expand_profile(base.as_str(), visiting, ordered)?;
        }
        visiting.pop();
        ordered.push(name);
        Ok(())
    }

    /// Resolve the active profiles for a launch or image build of `purpose`:
    /// 1. Unless `no_default_profiles` is set, every configured profile whose
    ///    `activate` matches `purpose` (in sorted key order), with its
    ///    `base_profiles` expanded first.
    /// 2. Every profile explicitly requested in `requested_profiles` (in order,
    ///    expanding `base_profiles`, skipping duplicates, failing on unknown
    ///    names or cycles).
    ///
    /// Pass `mount_base_dir: Some(dir)` to parse profile `mounts` relative to
    /// `dir`, or `None` when mounts are ignored (e.g. image builds).
    pub fn resolve_profiles(
        &self,
        purpose: EnvironmentPurpose,
        requested_profiles: &[String],
        no_default_profiles: bool,
        mount_base_dir: Option<&Path>,
    ) -> anyhow::Result<ResolvedProvisioning> {
        let mut selected: Vec<&str> = Vec::new();
        let mut visiting: Vec<&str> = Vec::new();
        if !no_default_profiles {
            for (name, profile) in &self.profile {
                if profile.activate.applies_to(purpose) {
                    self.expand_profile(name.as_str(), &mut visiting, &mut selected)?;
                }
            }
        }
        for name in requested_profiles {
            self.expand_profile(name.as_str(), &mut visiting, &mut selected)?;
        }

        let mut resolved = ResolvedProvisioning::default();
        for name in selected {
            let profile = &self.profile[name];
            if let Some(distro) = &profile.distro {
                resolved.distro = Some(distro.clone());
            }
            if let Some(image) = &profile.base_image {
                resolved.base_image = Some(image.clone());
            }
            for raw_pkg in &profile.apt_install {
                let parsed: PackageInstallSpec = parse_install_package(raw_pkg)
                    .map_err(|e| anyhow::anyhow!("invalid apt_install in profile '{name}': {e}"))?;
                if !resolved.packages.contains(&parsed.package) {
                    resolved.packages.push(parsed.package.clone());
                }
                if parsed.has_pin() {
                    resolved
                        .package_pins
                        .push((parsed.package, parsed.settings));
                }
            }
            for raw_pin in &profile.apt_pin {
                let (pattern, settings) = parse_package(raw_pin)
                    .map_err(|e| anyhow::anyhow!("invalid apt_pin in profile '{name}': {e}"))?;
                resolved.package_pins.push((pattern, settings));
            }
            resolved
                .setup_commands
                .extend(profile.setup_commands.iter().cloned());
            if let Some(base_dir) = mount_base_dir {
                for spec in &profile.mounts {
                    let mount = MountSpec::parse(spec, base_dir)
                        .with_context(|| format!("invalid mount in profile '{name}'"))?;
                    resolved.mounts.push(mount);
                }
            }
            if let Some(nesting) = profile.nesting {
                resolved.nesting = Some(nesting);
            }
            if let Some(vm) = profile.vm {
                resolved.vm = Some(vm);
            }
            if let Some(deb_src) = profile.deb_src {
                resolved.deb_src = Some(deb_src);
            }
            for lxd_profile in &profile.lxd_profiles {
                if !resolved.lxd_profiles.contains(lxd_profile) {
                    resolved.lxd_profiles.push(lxd_profile.clone());
                }
            }
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_parses_never_always_and_kind_lists() -> anyhow::Result<()> {
        let cfg: EnvironmentConfig = toml::from_str(
            r#"
            [profile.a]
            activate = "never"
            apt_install = ["foo"]

            [profile.b]
            activate = "always"
            apt_install = ["kitty-terminfo"]

            [profile.c]
            activate = ["none", "test"]
            apt_install = ["zsh"]
            setup_commands = ["echo hi"]
            nesting = true
            deb_src = true
            lxd_profiles = ["default", "extra"]
            "#,
        )?;
        assert_eq!(cfg.profile["a"].activate, ProfileActivation::Never);
        assert_eq!(cfg.profile["b"].activate, ProfileActivation::Always);
        assert_eq!(
            cfg.profile["c"].activate,
            ProfileActivation::Kinds(vec![EnvironmentPurpose::None, EnvironmentPurpose::Test])
        );
        assert_eq!(
            serde_json::to_string(&ProfileActivation::Never).unwrap(),
            "\"never\""
        );
        assert_eq!(
            serde_json::to_string(&ProfileActivation::Always).unwrap(),
            "\"always\""
        );
        assert_eq!(
            serde_json::to_string(&ProfileActivation::Kinds(vec![
                EnvironmentPurpose::None,
                EnvironmentPurpose::Test,
            ]))
            .unwrap(),
            "[\"none\",\"test\"]"
        );
        assert!(
            cfg.profile["b"]
                .activate
                .applies_to(EnvironmentPurpose::Build)
        );
        assert!(
            !cfg.profile["c"]
                .activate
                .applies_to(EnvironmentPurpose::Build)
        );
        assert!(
            cfg.profile["c"]
                .activate
                .applies_to(EnvironmentPurpose::None)
        );

        let resolved = cfg.resolve_profiles(
            EnvironmentPurpose::None,
            &[],
            false,
            Some(Path::new("/tmp")),
        )?;
        assert_eq!(resolved.packages, vec!["kitty-terminfo", "zsh"]);
        assert!(resolved.package_pins.is_empty());
        assert_eq!(resolved.setup_commands, vec!["echo hi"]);
        assert_eq!(resolved.nesting, Some(true));
        assert_eq!(resolved.deb_src, Some(true));
        assert_eq!(resolved.lxd_profiles, vec!["default", "extra"]);

        // --no-default-profiles skips auto-activated ones, keeping only explicit --profile
        let explicit = cfg.resolve_profiles(
            EnvironmentPurpose::None,
            &["a".to_string()],
            true,
            Some(Path::new("/tmp")),
        )?;
        assert_eq!(explicit.packages, vec!["foo"]);
        assert_eq!(explicit.nesting, None);
        Ok(())
    }

    #[test]
    fn unknown_profile_gives_actionable_error() {
        let cfg: EnvironmentConfig = toml::from_str(
            r#"
            [profile.dev]
            apt_install = ["ruff"]
            "#,
        )
        .unwrap();
        let err = cfg
            .resolve_profiles(
                EnvironmentPurpose::Build,
                &["missing".into()],
                false,
                Some(Path::new("/tmp")),
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unknown environment profile 'missing'"),
            "{err}"
        );
        assert!(err.contains("dev"), "{err}");
    }

    #[test]
    fn mount_spec_parses_ro_rw_and_defaults_to_rw() -> anyhow::Result<()> {
        let default = MountSpec::parse("/host/src:/workspace", Path::new("/base"))?;
        assert_eq!(default.host_path, PathBuf::from("/host/src"));
        assert_eq!(default.container_path, "/workspace");
        assert!(!default.readonly);

        let ro = MountSpec::parse("rel:/mnt/data:ro", Path::new("/base"))?;
        assert_eq!(ro.host_path, PathBuf::from("/base/rel"));
        assert_eq!(ro.container_path, "/mnt/data");
        assert!(ro.readonly);

        assert!(MountSpec::parse("/host:relative/path", Path::new("/base")).is_err());
        assert!(MountSpec::parse("/host:/mnt:bogus", Path::new("/base")).is_err());
        Ok(())
    }

    #[test]
    fn profile_apt_install_and_apt_pin_parse_versions_and_archives() -> anyhow::Result<()> {
        let cfg: EnvironmentConfig = toml::from_str(
            r#"
            [profile.proposed]
            activate = "never"
            apt_install = ["jq/proposed", "curl=8.5.0-2ubuntu10", "git"]
            apt_pin = ["src:foo/proposed", "libbar*=2.0-1"]
            "#,
        )?;
        let resolved = cfg.resolve_profiles(
            EnvironmentPurpose::None,
            &["proposed".into()],
            true,
            Some(Path::new("/tmp")),
        )?;
        assert_eq!(resolved.packages, vec!["jq", "curl", "git"]);
        assert_eq!(resolved.package_pins.len(), 4);
        assert_eq!(resolved.package_pins[0].0, "jq");
        assert_eq!(resolved.package_pins[0].1.from.as_deref(), Some("proposed"));
        assert_eq!(resolved.package_pins[1].0, "curl");
        assert_eq!(
            resolved.package_pins[1].1.version.as_deref(),
            Some("8.5.0-2ubuntu10")
        );
        assert_eq!(resolved.package_pins[2].0, "src:foo");
        assert_eq!(resolved.package_pins[2].1.from.as_deref(), Some("proposed"));
        assert_eq!(resolved.package_pins[3].0, "libbar*");
        assert_eq!(resolved.package_pins[3].1.version.as_deref(), Some("2.0-1"));
        Ok(())
    }

    #[test]
    fn profile_base_profiles_inherits_in_order_and_rejects_cycles() -> anyhow::Result<()> {
        let cfg: EnvironmentConfig = toml::from_str(
            r#"
            [profile.base]
            distro = "noble"
            apt_install = ["git"]
            setup_commands = ["echo base"]

            [profile.mid]
            base_profiles = ["base"]
            apt_install = ["ripgrep"]
            setup_commands = ['''
set -e
echo mid-1
echo mid-2
''']

            [profile.top]
            base_profiles = ["mid", "base"]
            distro = "resolute"
            apt_install = ["jq"]
            "#,
        )?;
        let resolved = cfg.resolve_profiles(
            EnvironmentPurpose::None,
            &["top".into()],
            true,
            Some(Path::new("/tmp")),
        )?;
        assert_eq!(resolved.distro.as_deref(), Some("resolute"));
        assert_eq!(resolved.packages, vec!["git", "ripgrep", "jq"]);
        assert_eq!(resolved.setup_commands.len(), 2);
        assert_eq!(resolved.setup_commands[0], "echo base");
        assert!(resolved.setup_commands[1].contains("echo mid-2"));

        let cyclic: EnvironmentConfig = toml::from_str(
            r#"
            [profile.a]
            base_profiles = ["b"]

            [profile.b]
            base_profiles = ["a"]
            "#,
        )?;
        let err = cyclic
            .resolve_profiles(
                EnvironmentPurpose::None,
                &["a".into()],
                true,
                Some(Path::new("/tmp")),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("cyclic"), "{err}");
        assert!(err.contains("a -> b -> a"), "{err}");
        Ok(())
    }

    #[test]
    fn resolve_profiles_skips_mounts_when_base_dir_is_none() -> anyhow::Result<()> {
        let cfg: EnvironmentConfig = toml::from_str(
            r#"
            [profile.with_mount]
            mounts = ["invalid:mount:spec:ignored"]
            apt_install = ["git"]
            "#,
        )?;
        let resolved =
            cfg.resolve_profiles(EnvironmentPurpose::None, &["with_mount".into()], true, None)?;
        assert!(resolved.mounts.is_empty());
        assert_eq!(resolved.packages, vec!["git"]);
        Ok(())
    }
}
