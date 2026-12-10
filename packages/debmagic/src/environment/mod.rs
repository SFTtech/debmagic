pub mod commands;
pub mod image;
pub mod launch;
mod process;
pub mod profile;
mod registry;
pub mod remote;

pub use commands::{
    EnvironmentInfo, add_mount_environment, clean_environments, keep_environment,
    list_environments, list_mounts_environment, pull_file_environment, push_file_environment,
    remove_environments, remove_mount_environment, start_environment, status_environment,
    stop_environment,
};
pub use image::{build_image, list_images, publish_environment, remove_image};
pub use launch::launch_environment;
pub use profile::{
    EnvironmentConfig, EnvironmentProfile, MountSpec, ProfileActivation, ResolvedProvisioning,
};
pub use registry::{InvocationKind, RecordedInvocation, RegisteredEnvironment, Registry};

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use process::Process;
use sqlx::sqlite::SqliteConnection;

use crate::apt::AptPlan;
use crate::driver::{
    Driver, Environment, EnvironmentDriver, EnvironmentMetadata, EnvironmentOrigin, Persistence,
    ResourceState, ResourceStatus,
    config::{DriverConfig, DriverOverrides},
    create_driver_from_metadata, planned_driver_metadata, remove_environment_root,
};

/// How [`ClaimedEnvironment::acquire`] treats the Host root of an Environment
/// it reuses (Persistence `on-failure` or `always`). A Host root that is not
/// reused always starts empty.
pub enum HostRootPolicy {
    Reset,
    /// Keep the tree when `manifest` exists in it, so an Incremental build
    /// continues from the previous run's state.
    KeepIncremental {
        manifest: std::path::PathBuf,
    },
    /// Keep the whole Host root. The caller has already decided an incremental
    /// manifest for this run exists.
    Keep,
    /// Delete only this stage directory, so a sibling build kind sharing the
    /// Environment keeps its tree.
    ResetStage {
        stage_dir: std::path::PathBuf,
    },
}

/// An Environment this process has claimed in the Environment registry, with
/// its Host root prepared and its Driver created.
pub struct ClaimedEnvironment<'a> {
    registry: &'a Registry,
    driver_config: &'a DriverConfig,
    apt: &'a AptPlan,
    environment: Environment,
    driver: std::sync::Arc<Driver>,
    /// `on-failure` keeps the Environment only when the build or TestRun
    /// command itself failed. Set before [`Self::finish`].
    keep_after_failure: bool,
    /// When reusing an explicitly selected `--env` container, never destroy it
    /// on command completion (only release ownership).
    preserve_on_finish: bool,
}

impl<'a> ClaimedEnvironment<'a> {
    /// Claim `environment`, prepare its Host root, run `stage` to fill it
    /// (after the Environment directories exist), and create its Driver.
    ///
    /// A fresh Host root is staged before the Driver is created, because
    /// container Drivers bind-mount it. A reused one gets its Driver first,
    /// so the Driver can reset the root from inside the Environment.
    async fn acquire<StageFn>(
        registry: &'a Registry,
        environment: Environment,
        driver_config: &'a DriverConfig,
        apt: &'a AptPlan,
        overrides: &DriverOverrides,
        root_policy: HostRootPolicy,
        stage: StageFn,
    ) -> anyhow::Result<Self>
    where
        StageFn: AsyncFnOnce(&Environment, Option<&Driver>) -> anyhow::Result<()>,
    {
        let planned = planned_driver_metadata(&environment, driver_config, overrides);
        let previous = begin_environment(registry, &environment, Process::current(), &planned)
            .await?
            .map(|row| row.metadata());

        if !overrides.force_recreate
            && environment.persistence.reuses()
            && environment.root_dir.exists()
        {
            let claimed = Self::create_driver(
                registry,
                environment,
                driver_config,
                apt,
                overrides,
                previous.as_ref(),
            )
            .await?;
            if let Err(error) = claimed.prepare_reused_root(root_policy, stage).await {
                return claimed.abort(error).await;
            }
            return Ok(claimed);
        }

        let prepared = async {
            remove_environment_root(&environment.root_dir, driver_config, previous.as_ref())
                .await?;
            environment
                .create_dirs()
                .context("failed to create Environment directories")?;
            stage(&environment, None).await
        }
        .await;
        if let Err(error) = prepared {
            abandon_claim(registry, &environment, driver_config, false).await;
            return Err(error);
        }
        Self::create_driver(registry, environment, driver_config, apt, overrides, None).await
    }

    pub fn environment(&self) -> &Environment {
        &self.environment
    }

    pub fn driver(&self) -> &Driver {
        &self.driver
    }

    /// Shared handle to the live [`Driver`] (e.g. for serving it through
    /// [`remote::EnvironmentControllerServer`]).
    pub fn driver_arc(&self) -> std::sync::Arc<Driver> {
        std::sync::Arc::clone(&self.driver)
    }

    /// Where the Environment's packages come from.
    pub fn apt(&self) -> &AptPlan {
        self.apt
    }

    async fn finish(self) -> anyhow::Result<()> {
        if self.preserve_on_finish {
            let id = self.environment.id();
            wait_for_detach(self.registry, &id, false).await?;
            return release(self.registry, &id).await;
        }
        finish_environment(
            self.registry,
            &self.environment,
            &self.driver,
            self.driver_config,
            self.keep_after_failure,
        )
        .await
    }

    /// Finish after `error` stopped the run, keeping `error` as the result.
    async fn abort<T>(self, error: anyhow::Error) -> anyhow::Result<T> {
        let id = self.environment.id();
        if let Err(teardown) = self.finish().await {
            eprintln!("Warning: failed to tear down Environment {id}: {teardown:#}");
        }
        Err(error)
    }

    async fn create_driver(
        registry: &'a Registry,
        environment: Environment,
        driver_config: &'a DriverConfig,
        apt: &'a AptPlan,
        overrides: &DriverOverrides,
        previous: Option<&crate::driver::EnvironmentMetadata>,
    ) -> anyhow::Result<Self> {
        let create_result =
            crate::driver::create_driver(&environment, driver_config, apt, overrides).await;
        let (driver, mut setup_state) = match create_result {
            Ok(pair) => pair,
            Err(error) => {
                abandon_claim(registry, &environment, driver_config, true).await;
                return Err(
                    error.context(format!("failed to create {:?} driver", environment.driver))
                );
            }
        };
        // Reusing a container leaves unmentioned mounts attached. An ordinary
        // --mount replacing the checkout must not inherit its cwd preference.
        if driver.reused_environment() && setup_state.source_mount_target.is_none() {
            setup_state.source_mount_target = previous
                .and_then(|row| {
                    crate::driver::EnvironmentSetupState::from_metadata(&row.driver_metadata)
                })
                .and_then(|state| state.source_mount_target)
                .filter(|target| !overrides.mounts.iter().any(|m| m.container_path == *target));
        }
        // Best effort: the claim already recorded the planned Driver metadata,
        // which is enough to find the resource.
        if let Err(error) =
            record_driver_metadata(registry, &environment, &driver, &setup_state).await
        {
            eprintln!("Warning: failed to record Driver metadata: {error:#}");
        }
        let mut claimed = Self {
            registry,
            driver_config,
            apt,
            environment,
            driver: std::sync::Arc::new(driver),
            keep_after_failure: false,
            preserve_on_finish: false,
        };
        if let Err(error) = claimed.upgrade_packages(apt.update_age).await {
            // A freshly created container that failed during initial package
            // upgrade is half-initialized: tear it down unless OnFailure was
            // explicitly asked for, so partial startups do not leak containers.
            if !claimed.driver.reused_environment()
                && claimed.environment.persistence == Persistence::Always
            {
                claimed.environment.persistence = Persistence::No;
            }
            return claimed
                .abort(error.context("upgrading the packages in the Environment failed"))
                .await;
        }
        Ok(claimed)
    }

    /// Upgrade the packages of a container Environment unless `policy` says
    /// the last upgrade is recent enough: the one recorded in the registry
    /// for a reused Environment, the image's for a fresh one. A fresh one
    /// without a refreshed image always upgrades. The Bare driver is the
    /// host, which the user maintains.
    async fn upgrade_packages(&self, policy: crate::time::RefreshPolicy) -> anyhow::Result<()> {
        if self.environment.driver == crate::driver::DriverType::Bare {
            return Ok(());
        }
        let id = self.environment.id();
        let reused = self.driver.reused_environment();
        let last_update = if reused {
            registry::apt_updated_at(&mut *self.registry.connection().await?, &id).await?
        } else {
            self.driver.packages_refreshed_at()
        };
        let current = (reused || last_update.is_some())
            && !crate::driver::apt_update_needed_on_reuse(policy, last_update);
        if current && reused {
            return Ok(());
        }
        // record a fresh Environment's image time for its reuse
        let updated_at = match last_update.filter(|_| current) {
            Some(image_refreshed_at) => image_refreshed_at,
            None => {
                crate::output::step("Upgrading the packages in the Environment");
                crate::apt::refresh(self.driver.as_ref(), &self.environment.root_dir).await?;
                std::time::SystemTime::now()
            }
        };
        let recorded = async {
            let mut conn = self.registry.connection().await?;
            registry::set_apt_updated_at(&mut conn, &id, updated_at).await
        };
        if let Err(error) = recorded.await {
            eprintln!("Warning: failed to record the apt upgrade time: {error:#}");
        }
        Ok(())
    }

    async fn prepare_reused_root<StageFn>(
        &self,
        root_policy: HostRootPolicy,
        stage: StageFn,
    ) -> anyhow::Result<()>
    where
        StageFn: AsyncFnOnce(&Environment, Option<&Driver>) -> anyhow::Result<()>,
    {
        enum Action {
            Reset,
            Keep,
            ResetStage(std::path::PathBuf),
        }
        let action = match root_policy {
            HostRootPolicy::Reset => Action::Reset,
            HostRootPolicy::KeepIncremental { manifest } => {
                if manifest.is_file() {
                    Action::Keep
                } else {
                    Action::Reset
                }
            }
            HostRootPolicy::Keep => Action::Keep,
            HostRootPolicy::ResetStage { stage_dir } => Action::ResetStage(stage_dir),
        };
        match action {
            Action::Reset => {
                self.driver
                    .reset_root()
                    .await
                    .context("failed to reset the Host root of the reused Environment")?;
            }
            Action::ResetStage(stage_dir) => {
                if stage_dir.exists() {
                    self.driver
                        .run_command_checked(
                            &["find", ".", "-mindepth", "1", "-delete"],
                            &stage_dir,
                            true,
                            &[],
                        )
                        .await
                        .context("failed to reset the source stage directory")?;
                }
            }
            Action::Keep => {}
        }
        self.environment
            .create_dirs()
            .context("failed to create Environment directories")?;
        stage(&self.environment, Some(&self.driver)).await
    }
}

async fn record_driver_metadata(
    registry: &Registry,
    environment: &Environment,
    driver: &Driver,
    setup_state: &crate::driver::EnvironmentSetupState,
) -> anyhow::Result<()> {
    let mut metadata = driver.driver_metadata();
    if let Some(serialized) = setup_state.to_json() {
        metadata.insert(crate::driver::SETUP_STATE_KEY.to_string(), serialized);
    }
    let mut conn = registry.connection().await?;
    registry::set_driver_metadata(&mut conn, &environment.id(), &metadata).await
}

/// What a command finished with, once an Environment is claimed.
///
/// `Err` from the command callback is not a completion: nothing is recorded,
/// and the Environment is finished with a warning on failure.
pub struct CommandCompletion<T> {
    /// Returned after the Invocation is recorded and the claim is finished.
    /// A failed build is a completion whose value is `Err`.
    pub value: anyhow::Result<T>,
    /// Whether the Invocation succeeded.
    pub success: bool,
    /// Whether the build or TestRun command itself failed. Persistence
    /// `on-failure` keeps the Environment, and the inspection hint is printed.
    /// Export, signing, and a strict skip are not this.
    pub shell_worthy: bool,
    /// Whether a finish error fails the command. Otherwise it is a warning
    /// and `value` is still returned.
    pub finish_error_fails_command: bool,
    /// Exported `.changes` for a successful binary build. Absent for a source
    /// build, a TestRun, and a failed binary build.
    pub changes_path: Option<PathBuf>,
    /// Lines printed before the inspection hint when `shell_worthy`.
    pub failure_lines: Vec<String>,
}

/// Hint printed when a failed build or TestRun kept its Environment.
fn inspection_hint(environment: &Environment, kind: InvocationKind) -> String {
    let label = environment.name.clone().unwrap_or_else(|| environment.id());
    // A reused Environment may default to a build tree or checkout instead.
    let cwd = if kind == InvocationKind::Test {
        let path = environment
            .resolve_workdir(crate::driver::Workdir::Host(&environment.test_source_dir()))
            .expect("test sources are staged under the Environment root");
        format!(
            " --cwd {}",
            crate::apt::shell_quote(&path.to_string_lossy())
        )
    } else {
        String::new()
    };
    format!("Get a shell with `debmagic env shell --id {label}{cwd}`")
}

/// Acquire an Environment and return a live [`ClaimedEnvironment`] whose
/// lifecycle the caller drives explicitly (provision, wait/keep, or finish).
#[allow(clippy::too_many_arguments)]
pub async fn acquire_environment<'a, StageFn>(
    registry: &'a Registry,
    environment: Environment,
    driver_config: &'a DriverConfig,
    apt: &'a AptPlan,
    overrides: &DriverOverrides,
    root_policy: HostRootPolicy,
    stage: StageFn,
) -> anyhow::Result<ClaimedEnvironment<'a>>
where
    StageFn: AsyncFnOnce(&Environment, Option<&Driver>) -> anyhow::Result<()>,
{
    ClaimedEnvironment::acquire(
        registry,
        environment,
        driver_config,
        apt,
        overrides,
        root_policy,
        stage,
    )
    .await
}

/// Open `environment` via its Driver and apply `during`.
async fn with_reattached_driver<T, DuringFn>(
    driver_config: &DriverConfig,
    metadata: EnvironmentMetadata,
    during: DuringFn,
) -> anyhow::Result<T>
where
    DuringFn: AsyncFnOnce(&Driver) -> anyhow::Result<T>,
{
    let driver = create_driver_from_metadata(driver_config, &metadata)?;
    during(&driver).await
}

/// Ensure a registered Environment is Live (returning its assessment), failing
/// with actionable messages if Unreachable or Stale.
async fn require_live(
    registry: &Registry,
    driver_config: &DriverConfig,
    registered: &RegisteredEnvironment,
) -> anyhow::Result<AssessedEnvironment> {
    let id = registered.environment.id();
    let assessed = assess_environment(registry, registered, driver_config).await?;
    match assessed.status {
        EnvironmentStatus::Unreachable => bail!("Environment {id} is Unreachable"),
        EnvironmentStatus::Stale => {
            bail!("Environment {id} is Stale; run `debmagic env rm {id}`")
        }
        EnvironmentStatus::Live => Ok(assessed),
    }
}

/// Resolve an existing Environment passed via `--env <id|name>` for `build`
/// or `test`, rejecting flags that contradict the existing container's state
/// (`--driver`, `--distro`, `--base-image`, `--nesting`, `--driver-lxd-project`,
/// `--driver-lxd-profile`, `--apt-mirror`, `--deb-src`, `--proposed`,
/// `--experimental`, `--archive`, `--pin`, or pinned `--with`).
pub async fn resolve_existing_env_for_command(
    registry: &Registry,
    env_ref: &str,
    requested_driver: Option<crate::driver::DriverType>,
    requested_distro: Option<&str>,
    driver_overrides: &DriverOverrides,
    apt_overrides: &crate::apt::AptOverrides,
) -> anyhow::Result<RegisteredEnvironment> {
    let registered = registry
        .resolve_reference(env_ref)
        .await?
        .with_context(|| format!("no Environment matching '{env_ref}'"))?;
    validate_existing_env_overrides(
        env_ref,
        &registered,
        requested_driver,
        requested_distro,
        driver_overrides,
        apt_overrides,
    )?;
    Ok(registered)
}

/// Check CLI setup overrides against an existing registered Environment,
/// failing whenever a flag contradicts the container's recorded creation-time
/// state (or cannot be verified on an older container with no recorded setup).
fn validate_existing_env_overrides(
    env_ref: &str,
    registered: &RegisteredEnvironment,
    requested_driver: Option<crate::driver::DriverType>,
    requested_distro: Option<&str>,
    driver_overrides: &DriverOverrides,
    apt_overrides: &crate::apt::AptOverrides,
) -> anyhow::Result<()> {
    let driver = registered.environment.driver;
    if let Some(requested) = requested_driver
        && requested != driver
    {
        bail!(
            "--env '{env_ref}' uses driver '{}', which conflicts with --driver '{}'",
            driver.as_str(),
            requested.as_str()
        );
    }
    if let Some(requested_distro) = requested_distro
        && requested_distro != registered.environment.distro.codename
    {
        bail!(
            "--env '{env_ref}' runs '{}', which conflicts with --distro '{}'",
            registered.environment.distro.codename,
            requested_distro
        );
    }

    let state = crate::driver::EnvironmentSetupState::from_metadata(registered.driver_metadata());
    let mut conflicts: Vec<String> = Vec::new();

    if let Some(image) = driver_overrides.base_image_for(driver) {
        let recorded = state.as_ref().and_then(|s| s.base_image.as_deref());
        if recorded != Some(image) {
            conflicts.push(match recorded {
                Some(actual) => format!("--base-image '{image}' (environment uses '{actual}')"),
                None => format!("--base-image '{image}'"),
            });
        }
    }
    if matches!(
        driver,
        crate::driver::DriverType::Lxd | crate::driver::DriverType::Incus
    ) {
        if let Some(project) = driver_overrides.lxd.project.as_deref() {
            let recorded = registered
                .driver_metadata()
                .get("project")
                .map(String::as_str)
                .or_else(|| state.as_ref().and_then(|s| s.project.as_deref()));
            if recorded != Some(project) {
                conflicts.push(match recorded {
                    Some(actual) => {
                        format!("--driver-lxd-project '{project}' (environment uses '{actual}')")
                    }
                    None => format!(
                        "--driver-lxd-project '{project}' (environment uses default project)"
                    ),
                });
            }
        }
        if let Some(nesting) = driver_overrides.lxd.nesting {
            let recorded = state.as_ref().and_then(|s| s.nesting);
            if recorded != Some(nesting) {
                conflicts.push(match recorded {
                    Some(actual) => format!("--nesting={nesting} (environment has {actual})"),
                    None => format!("--nesting={nesting}"),
                });
            }
        }
        if let Some(vm_mode) = driver_overrides.lxd.vm
            && vm_mode != crate::driver::driver_lxd::VmMode::Auto
        {
            let vm = vm_mode.resolve(false);
            let recorded = state.as_ref().and_then(|s| s.vm);
            if recorded != Some(vm) {
                conflicts.push(match recorded {
                    Some(actual) => format!("--vm={vm} (environment has {actual})"),
                    None => format!("--vm={vm}"),
                });
            }
        }
        if !driver_overrides.lxd.profiles.is_empty() {
            let recorded = state.as_ref().map(|s| s.lxd_profiles.as_slice());
            if recorded != Some(driver_overrides.lxd.profiles.as_slice()) {
                conflicts.push(format!(
                    "--driver-lxd-profile={} (environment has [{}])",
                    driver_overrides.lxd.profiles.join(","),
                    recorded.unwrap_or(&[]).join(", ")
                ));
            }
        }
    }

    if driver != crate::driver::DriverType::Bare {
        if let Some(mirror) = apt_overrides.mirror.as_deref() {
            let recorded = state.as_ref().and_then(|s| s.apt_mirror.as_deref());
            if recorded != Some(mirror) {
                conflicts.push(match recorded {
                    Some(actual) => {
                        format!("--apt-mirror '{mirror}' (environment uses '{actual}')")
                    }
                    None => format!("--apt-mirror '{mirror}' (environment uses default mirror)"),
                });
            }
        }
        if let Some(sources) = apt_overrides.sources {
            let recorded = state.as_ref().map(|s| s.apt_sources);
            if recorded != Some(sources) {
                conflicts.push(match recorded {
                    Some(actual) => format!("--deb-src={sources} (environment has {actual})"),
                    None => format!("--deb-src={sources}"),
                });
            }
        }
        if let Some(proposed) = apt_overrides.proposed {
            let recorded = state.as_ref().map(|s| s.apt_proposed);
            if recorded != Some(proposed) {
                conflicts.push(match recorded {
                    Some(actual) => format!("--proposed={proposed} (environment has {actual})"),
                    None => format!("--proposed={proposed}"),
                });
            }
        }
        if let Some(experimental) = apt_overrides.experimental {
            let recorded = state.as_ref().map(|s| s.apt_experimental);
            if recorded != Some(experimental) {
                conflicts.push(match recorded {
                    Some(actual) => {
                        format!("--experimental={experimental} (environment has {actual})")
                    }
                    None => format!("--experimental={experimental}"),
                });
            }
        }
        for (name, _spec) in &apt_overrides.archives {
            let present = state
                .as_ref()
                .is_some_and(|s| s.apt_archives.iter().any(|a| a == name));
            if !present {
                conflicts.push(format!(
                    "--archive '{name}' (not configured in environment)"
                ));
            }
        }
        for (pattern, settings) in &apt_overrides.packages {
            let expected = (
                pattern.clone(),
                settings.from.clone(),
                settings.version.clone(),
            );
            let present = state
                .as_ref()
                .is_some_and(|s| s.apt_pins.contains(&expected));
            if !present {
                conflicts.push(format!(
                    "apt pin for '{pattern}' (not configured in environment)"
                ));
            }
        }
    }

    if !conflicts.is_empty() {
        bail!(
            "--env '{env_ref}' reuses an existing Environment and conflicts with setup option(s): {}\n\
             recreate it with `debmagic env launch --force ...` or drop the conflicting flag(s)",
            conflicts.join("; ")
        );
    }
    Ok(())
}

/// Claim an already-existing Environment for exclusive ownership (used by
/// `debmagic env keep` and `build`/`test --env`). Refuses if another live
/// process owns it, if it has live Attachments (when `require_unattached`),
/// or if it is Stale/Unreachable.
pub async fn claim_existing(
    registry: &Registry,
    driver_config: &DriverConfig,
    registered: &RegisteredEnvironment,
) -> anyhow::Result<()> {
    let id = registered.environment.id();
    require_live(registry, driver_config, registered).await?;
    let me = Process::current();
    let mut tx = registry.write().await?;
    let row = registry::get_environment(&mut tx, &id)
        .await?
        .with_context(|| format!("no Environment with id {id}"))?;
    if row.destroying {
        bail!("Environment {id} is being destroyed");
    }
    if let Some(holder) = row.owner
        && holder.pid != me.pid
        && holder.is_alive()
    {
        bail!(
            "Environment {id} is already in use by process {}",
            holder.pid
        );
    }
    registry::set_claim(&mut tx, &id, Some(me), false).await?;
    tx.commit().await?;
    Ok(())
}

/// Release this process's exclusive claim on an Environment (leaving it alive).
pub async fn release_claim(registry: &Registry, id: &str) -> anyhow::Result<()> {
    release(registry, id).await
}

/// Finish a [`ClaimedEnvironment`] acquired via [`acquire_environment`],
/// applying its persistence policy (keeping or destroying it).
impl<'a> ClaimedEnvironment<'a> {
    /// Claim an already-existing Environment selected explicitly via `--env`:
    /// reattach to its Driver without recreating it, prepare its Host root,
    /// run `command`, record the Invocation, and release ownership without
    /// destroying the Environment.
    async fn acquire_existing<StageFn>(
        registry: &'a Registry,
        registered: &RegisteredEnvironment,
        driver_config: &'a DriverConfig,
        apt: &'a AptPlan,
        root_policy: HostRootPolicy,
        stage: StageFn,
    ) -> anyhow::Result<Self>
    where
        StageFn: AsyncFnOnce(&Environment, Option<&Driver>) -> anyhow::Result<()>,
    {
        let id = registered.environment.id();
        claim_existing(registry, driver_config, registered).await?;
        let live_attachments = reap_attachments(registry, &id).await?;
        if live_attachments > 0 {
            let _ = release(registry, &id).await;
            bail!(
                "Environment {id} has {live_attachments} live Attachment(s) \
                 (`debmagic env shell`); exit them first"
            );
        }
        let driver = match create_driver_from_metadata(driver_config, &registered.metadata()) {
            Ok(driver) => driver,
            Err(error) => {
                let _ = release(registry, &id).await;
                return Err(error.context(format!("reattaching to Environment {id} failed")));
            }
        };
        if let Err(error) = driver.start_resource().await {
            let _ = release(registry, &id).await;
            return Err(error.context(format!("starting Environment {id} failed")));
        }
        let claimed = Self {
            registry,
            driver_config,
            apt,
            environment: registered.environment.clone(),
            driver: std::sync::Arc::new(driver),
            keep_after_failure: false,
            preserve_on_finish: true,
        };
        if let Err(error) = claimed.upgrade_packages(apt.update_age).await {
            return claimed
                .abort(error.context("upgrading the packages in the Environment failed"))
                .await;
        }
        if let Err(error) = claimed.prepare_reused_root(root_policy, stage).await {
            return claimed.abort(error).await;
        }
        Ok(claimed)
    }

    pub async fn complete(self) -> anyhow::Result<()> {
        self.finish().await
    }

    /// Tear down a newly created environment after a startup/provisioning
    /// failure, preserving `error`. If `keep_on_failure` is false and the
    /// container was newly created (not reused), force-destroys it so partial
    /// startups do not leave broken containers behind.
    pub async fn abort_launch<T>(
        mut self,
        error: anyhow::Error,
        keep_on_failure: bool,
    ) -> anyhow::Result<T> {
        if keep_on_failure {
            self.keep_after_failure = true;
        } else if !self.driver.reused_environment() {
            self.environment.persistence = Persistence::No;
        }
        self.abort(error).await
    }
}

/// Install the signal handlers before announcing the lease to its caller.
async fn wait_until_released<T>(
    announce: impl AsyncFnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use std::io::Write;
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt()).context("listening for SIGINT failed")?;
    let mut terminate = signal(SignalKind::terminate()).context("listening for SIGTERM failed")?;

    // Tokio's stdin read cannot be cancelled: runtime shutdown would still
    // block on the pipe after a signal. A dedicated reader can exit with the CLI.
    let (tx, eof) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = tx.send(std::io::copy(
                &mut std::io::stdin().lock(),
                &mut std::io::sink(),
            ));
        })
        .context("starting the lease stdin reader failed")?;
    let value = announce().await?;
    std::io::stdout()
        .flush()
        .context("flushing the lease announcement failed")?;
    tokio::select! {
        result = eof => {
            result.context("lease stdin reader stopped")?.context("reading lease stdin failed")?;
        }
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(value)
}

/// Claim `environment`, stage it, run `command`, and on a completion record
/// the Invocation, maybe print the inspection hint, and finish.
///
/// The caller builds the Environment and opens the registry. Distro, Driver,
/// Environment id, package name, and source directory on the Invocation come
/// from the Environment.
#[allow(clippy::too_many_arguments)]
pub async fn claim_command<T, StageFn, CmdFn>(
    registry: &Registry,
    environment: Environment,
    driver_config: &DriverConfig,
    apt: &AptPlan,
    overrides: &DriverOverrides,
    root_policy: HostRootPolicy,
    stage: StageFn,
    kind: InvocationKind,
    package_version: &str,
    command: CmdFn,
) -> anyhow::Result<T>
where
    StageFn: AsyncFnOnce(&Environment, Option<&Driver>) -> anyhow::Result<()>,
    CmdFn: AsyncFnOnce(&ClaimedEnvironment<'_>) -> anyhow::Result<CommandCompletion<T>>,
{
    let claimed = ClaimedEnvironment::acquire(
        registry,
        environment,
        driver_config,
        apt,
        overrides,
        root_policy,
        stage,
    )
    .await?;
    run_claimed_command(
        registry,
        claimed,
        None,
        None,
        kind,
        package_version,
        command,
    )
    .await
}

/// Like [`claim_command`], but targets an existing Environment selected
/// explicitly via `--env <id|name>` (preserving it on completion).
#[allow(clippy::too_many_arguments)]
pub async fn claim_existing_command<T, StageFn, CmdFn>(
    registry: &Registry,
    registered: &RegisteredEnvironment,
    driver_config: &DriverConfig,
    apt: &AptPlan,
    root_policy: HostRootPolicy,
    stage: StageFn,
    invocation_source_dir: &std::path::Path,
    invocation_package_name: &str,
    kind: InvocationKind,
    package_version: &str,
    command: CmdFn,
) -> anyhow::Result<T>
where
    StageFn: AsyncFnOnce(&Environment, Option<&Driver>) -> anyhow::Result<()>,
    CmdFn: AsyncFnOnce(&ClaimedEnvironment<'_>) -> anyhow::Result<CommandCompletion<T>>,
{
    let claimed = ClaimedEnvironment::acquire_existing(
        registry,
        registered,
        driver_config,
        apt,
        root_policy,
        stage,
    )
    .await?;
    run_claimed_command(
        registry,
        claimed,
        Some(invocation_source_dir),
        Some(invocation_package_name),
        kind,
        package_version,
        command,
    )
    .await
}

async fn run_claimed_command<T, CmdFn>(
    registry: &Registry,
    mut claimed: ClaimedEnvironment<'_>,
    source_dir_override: Option<&std::path::Path>,
    package_name_override: Option<&str>,
    kind: InvocationKind,
    package_version: &str,
    command: CmdFn,
) -> anyhow::Result<T>
where
    CmdFn: AsyncFnOnce(&ClaimedEnvironment<'_>) -> anyhow::Result<CommandCompletion<T>>,
{
    let completion = match command(&claimed).await {
        Ok(completion) => completion,
        Err(error) => return claimed.abort(error).await,
    };

    let environment = claimed.environment();
    let environment_id = environment.id();
    let purpose = environment.purpose.as_str();
    let invocation = RecordedInvocation {
        kind,
        source_dir: source_dir_override
            .map(PathBuf::from)
            .unwrap_or_else(|| environment.source_dir.clone()),
        package_name: package_name_override
            .map(str::to_string)
            .unwrap_or_else(|| environment.package_name.clone()),
        package_version: package_version.to_string(),
        distro: environment.distro.clone(),
        driver: Some(environment.driver),
        success: completion.success,
        changes_path: completion.changes_path.clone(),
        environment_id: Some(environment_id),
    };
    if let Err(error) = registry.record_invocation(&invocation).await {
        eprintln!("Warning: failed to record Invocation: {error:#}");
    }

    if completion.shell_worthy {
        for line in &completion.failure_lines {
            eprintln!("{line}");
        }
        if claimed.preserve_on_finish || environment.persistence.reuses() {
            eprintln!("{}", inspection_hint(environment, kind));
            claimed.keep_after_failure = true;
        }
    }

    let finish_error_fails = completion.finish_error_fails_command;
    let value = completion.value;
    match claimed.finish().await {
        Ok(()) => value,
        Err(error) if finish_error_fails => {
            Err(error.context(format!("failed to clean up {purpose} environment")))
        }
        Err(error) => {
            eprintln!("Failed to clean up {purpose} environment: {error:#}");
            value
        }
    }
}

/// Register `environment` as claimed by `owner` with the Driver metadata
/// planned for it, refusing when a live different process already owns it
/// or a live Attachment is open on it (the run would reset the Host root, or
/// replace the container, under the shell).
///
/// Returns the row as it was before, so the caller can still reach a Driver
/// resource recorded under the previous metadata.
async fn begin_environment(
    registry: &Registry,
    environment: &Environment,
    owner: Process,
    planned_driver_metadata: &HashMap<String, String>,
) -> anyhow::Result<Option<RegisteredEnvironment>> {
    let id = environment.id();
    let mut tx = registry.write().await?;
    let previous = registry::get_environment(&mut tx, &id).await?;
    let mut environment = environment.clone();
    if let Some(previous) = &previous {
        if let Some(holder) = previous.owner
            && holder.pid != owner.pid
            && holder.is_alive()
        {
            bail!(
                "Environment {id} is already in use by process {}",
                holder.pid
            );
        }
        let attachments = live_attachment_count(&mut tx, &id).await?;
        if attachments > 0 {
            bail!(
                "Environment {id} has {attachments} live Attachment(s) \
                 (`debmagic env shell`); exit them first"
            );
        }
        // Reusing a user-launched environment (e.g. via `build --persistent`)
        // preserves its Launched origin and custom name so later commands still
        // recognize and protect it.
        if previous.environment.origin == EnvironmentOrigin::Launched {
            environment.origin = EnvironmentOrigin::Launched;
        }
        if environment.name.is_none() {
            environment.name = previous.environment.name.clone();
        }
    }
    // Check name uniqueness outside `if let Some(previous)` so a new
    // Environment whose name collides with a different existing id fails
    // cleanly rather than surfacing a raw SQLite UNIQUE constraint error.
    if let Some(name) = environment.name.as_deref()
        && let Some(clash) = registry::get_environment_by_name(&mut tx, name).await?
        && clash.environment.id() != id
    {
        bail!(
            "an Environment named '{name}' already exists (id {}); remove it with \
             `debmagic env rm {name}` or choose another name",
            clash.environment.id()
        );
    }
    registry::upsert_environment(&mut tx, &environment, Some(owner)).await?;
    // A failed attempt to reuse the same resource (e.g. changing a Docker
    // mount) must leave its actual setup available for the next attachment.
    let same_resource = previous.as_ref().is_some_and(|row| {
        let mut metadata = row.driver_metadata.clone();
        metadata.remove(crate::driver::SETUP_STATE_KEY);
        &metadata == planned_driver_metadata
    });
    if !same_resource {
        registry::set_driver_metadata(&mut tx, &id, planned_driver_metadata).await?;
    }
    tx.commit().await?;
    Ok(previous)
}

/// Verify that an Environment has no live Attachments and no live owner,
/// then mark it as being destroyed by this process, returning its row.
/// Until released or deleted, this blocks new `env shell` Attachments
/// (refused while `destroying`) and `begin_environment` (live owner).
async fn claim_for_destroy(registry: &Registry, id: &str) -> anyhow::Result<RegisteredEnvironment> {
    let me = Process::current();
    let mut tx = registry.write().await?;
    let row = registry::get_environment(&mut tx, id)
        .await?
        .with_context(|| format!("no Environment with id {id}"))?;
    if live_attachment_count(&mut tx, id).await? > 0 {
        bail!("Environment {id} has live Attachments; stop them first");
    }
    if let Some(holder) = row.owner
        && holder.pid != me.pid
        && holder.is_alive()
    {
        if row.destroying {
            bail!(
                "Environment {id} is already being destroyed by process {}",
                holder.pid
            );
        }
        bail!("Environment {id} still has a creating command running");
    }
    registry::set_claim(&mut tx, id, Some(me), true).await?;
    tx.commit().await?;
    Ok(row)
}

async fn owned_by_me(conn: &mut SqliteConnection, id: &str) -> anyhow::Result<bool> {
    let me = Process::current();
    Ok(registry::get_environment(conn, id)
        .await?
        .and_then(|row| row.owner)
        .is_some_and(|owner| owner.pid == me.pid))
}

/// Drop this process's hold on an Environment, if it still has it.
async fn release(registry: &Registry, id: &str) -> anyhow::Result<()> {
    let mut tx = registry.write().await?;
    if owned_by_me(&mut tx, id).await? {
        registry::set_claim(&mut tx, id, None, false).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Delete the registry row, if this process still holds it.
async fn delete_if_owned(registry: &Registry, id: &str) -> anyhow::Result<()> {
    let mut tx = registry.write().await?;
    if owned_by_me(&mut tx, id).await? {
        registry::delete_environment(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Live Attachments of an Environment, deleting those whose shell is gone.
async fn live_attachment_count(conn: &mut SqliteConnection, id: &str) -> anyhow::Result<usize> {
    let mut live = 0;
    for attachment in registry::attachments(&mut *conn, id).await? {
        if attachment.process.is_alive() {
            live += 1;
        } else {
            registry::delete_attachment(&mut *conn, attachment.id).await?;
        }
    }
    Ok(live)
}

async fn reap_attachments(registry: &Registry, id: &str) -> anyhow::Result<usize> {
    let mut tx = registry.write().await?;
    let live = live_attachment_count(&mut tx, id).await?;
    tx.commit().await?;
    Ok(live)
}

/// Wait until no live Attachments remain. With `mark_destroying`, mark the
/// Environment as being destroyed in that same transaction, so no new
/// Attachment slips in before the teardown.
async fn wait_for_detach(
    registry: &Registry,
    id: &str,
    mark_destroying: bool,
) -> anyhow::Result<()> {
    let mut announced = false;
    loop {
        let mut tx = registry.write().await?;
        let live = live_attachment_count(&mut tx, id).await?;
        if live == 0 && mark_destroying {
            if !owned_by_me(&mut tx, id).await? {
                bail!("Environment {id} is no longer owned by this process");
            }
            registry::set_claim(&mut tx, id, Some(Process::current()), true).await?;
        }
        tx.commit().await?;
        if live == 0 {
            return Ok(());
        }
        if !announced {
            println!("Waiting for all attached shells to exit...");
            announced = true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Attach `process` to an Environment, refusing one that is gone or being
/// destroyed.
async fn attach(registry: &Registry, id: &str, process: Process) -> anyhow::Result<i64> {
    let mut tx = registry.write().await?;
    match registry::get_environment(&mut tx, id).await? {
        Some(row) if !row.destroying => {}
        _ => bail!("Environment {id} is gone or being destroyed"),
    }
    let attachment = registry::insert_attachment(&mut tx, id, process).await?;
    tx.commit().await?;
    Ok(attachment)
}

/// Undo a claim when acquiring failed before a Driver existed. A failed
/// Driver creation may have left a resource under the planned metadata, so
/// then the row stays (unowned, hence Stale) for `debmagic env clean`.
async fn abandon_claim(
    registry: &Registry,
    environment: &Environment,
    driver_config: &DriverConfig,
    driver_attempted: bool,
) {
    let id = environment.id();
    let destroy = environment.persistence != Persistence::Always
        && !driver_attempted
        && match remove_environment_root(&environment.root_dir, driver_config, None).await {
            Ok(()) => true,
            Err(error) => {
                eprintln!("Warning: failed to remove the Host root of {id}: {error:#}");
                false
            }
        };
    let released = if destroy {
        delete_if_owned(registry, &id).await
    } else {
        release(registry, &id).await
    };
    if let Err(error) = released {
        eprintln!("Warning: failed to release Environment {id} in the registry: {error:#}");
    }
}

async fn finish_environment(
    registry: &Registry,
    environment: &Environment,
    driver: &Driver,
    driver_config: &DriverConfig,
    keep_after_failure: bool,
) -> anyhow::Result<()> {
    let id = environment.id();
    let keep = match environment.persistence {
        Persistence::Always => true,
        Persistence::OnFailure => keep_after_failure,
        Persistence::No => false,
    };
    if keep {
        wait_for_detach(registry, &id, false).await?;
        return release(registry, &id).await;
    }

    // Keep ownership while destroying: concurrent `begin_environment` calls
    // see a live owner and refuse, and marking `destroying` blocks new
    // Attachments, so nothing can start using the Environment mid-teardown.
    wait_for_detach(registry, &id, true).await?;
    let metadata = EnvironmentMetadata {
        environment: environment.clone(),
        driver_metadata: driver.driver_metadata(),
    };
    destroy_claimed(registry, &metadata, Some(driver), driver_config, false).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentStatus {
    Live,
    Stale,
    Unreachable,
}

impl EnvironmentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Stale => "stale",
            Self::Unreachable => "unreachable",
        }
    }
}

/// Live, Stale, or Unreachable, plus the live Attachment count and live Driver
/// runtime state (running flag and reachable address when available).
pub struct AssessedEnvironment {
    pub status: EnvironmentStatus,
    pub attachments: usize,
    pub state: ResourceState,
}

/// Derive whether a registered Environment is Live, Stale, or Unreachable,
/// how many live Attachments it has, and (when Live) its runtime state.
pub async fn assess_environment(
    registry: &Registry,
    registered: &RegisteredEnvironment,
    driver_config: &DriverConfig,
) -> anyhow::Result<AssessedEnvironment> {
    // Fail closed: a registry error must never look like "no Attachments",
    // since this status drives destruction.
    let attachments = reap_attachments(registry, &registered.environment.id()).await?;
    let leftover = registered.environment.persistence == Persistence::No
        && registered.owner.is_none_or(|owner| !owner.is_alive())
        && attachments == 0;
    let root_gone = !registered.environment.root_dir.exists();

    let metadata = registered.metadata();
    let (status, state) = match create_driver_from_metadata(driver_config, &metadata) {
        Err(_) if leftover || root_gone => (EnvironmentStatus::Stale, ResourceState::default()),
        Err(_) => (EnvironmentStatus::Unreachable, ResourceState::default()),
        Ok(driver) => match driver.probe_resource().await {
            ResourceStatus::Unreachable => {
                (EnvironmentStatus::Unreachable, ResourceState::default())
            }
            ResourceStatus::Absent => (EnvironmentStatus::Stale, ResourceState::default()),
            ResourceStatus::Present if leftover || root_gone => {
                (EnvironmentStatus::Stale, ResourceState::default())
            }
            ResourceStatus::Present => {
                let state = driver.resource_state().await.unwrap_or_default();
                (EnvironmentStatus::Live, state)
            }
        },
    };
    Ok(AssessedEnvironment {
        status,
        attachments,
        state,
    })
}

/// Assess a Live Environment, verify no active Attachment is open on it,
/// reattach its Driver, and run `during`. Used for operations that stop or
/// snapshot the container (`stop`, `publish`).
pub async fn with_unattached_environment<T, DuringFn>(
    registry: &Registry,
    driver_config: &DriverConfig,
    registered: &RegisteredEnvironment,
    action_gerund: &str,
    during: DuringFn,
) -> anyhow::Result<T>
where
    DuringFn: AsyncFnOnce(&Driver) -> anyhow::Result<T>,
{
    let id = registered.environment.id();
    let assessed = require_live(registry, driver_config, registered).await?;
    if assessed.attachments > 0 {
        bail!(
            "Environment {id} has {} live Attachment(s); exit them before {action_gerund}",
            assessed.attachments
        );
    }
    with_reattached_driver(driver_config, registered.metadata(), during).await
}

/// Choose the slot for a build or test run so it never clobbers a manually
/// launched or `always`-persistent Environment:
/// - `Persistence::No`: always gets a fresh unique slot so it never touches
///   any existing Environment (and concurrent ephemeral runs do not collide).
/// - `Persistence::OnFailure`: if the default slot already holds a Live
///   manually-launched or `always`-persistent Environment, run in a fresh
///   isolated slot instead of overwriting or deleting it on success.
/// - `Persistence::Always`: reuses the default slot (including an unnamed
///   `debmagic env launch` of the same package/purpose/distro/driver).
pub async fn resolve_managed_slot(
    registry: &Registry,
    driver_config: &DriverConfig,
    mut environment: Environment,
    environments_dir: &std::path::Path,
) -> anyhow::Result<Environment> {
    match environment.persistence {
        Persistence::No => {
            return Ok(environment.with_slot(Environment::fresh_slot(), environments_dir));
        }
        Persistence::Always => return Ok(environment),
        Persistence::OnFailure => {}
    }
    let default_id = environment.id();
    if let Some(existing) = registry.get(&default_id).await? {
        let protected = existing.environment.origin == EnvironmentOrigin::Launched
            || existing.environment.persistence == Persistence::Always;
        if protected {
            let status = assess_environment(registry, &existing, driver_config)
                .await
                .map(|a| a.status)
                .unwrap_or(EnvironmentStatus::Live);
            if status != EnvironmentStatus::Stale {
                let label = existing
                    .environment
                    .name
                    .as_deref()
                    .unwrap_or(default_id.as_str());
                eprintln!(
                    "debmagic: note: persistent environment '{label}' exists; \
                     running in an isolated environment (pass --persistent to reuse it)"
                );
                environment = environment.with_slot(Environment::fresh_slot(), environments_dir);
            }
        }
    }
    Ok(environment)
}

/// Open a login shell on a chosen Live Environment, holding its Attachment.
pub async fn shell_environment(
    registry: &Registry,
    driver_config: &DriverConfig,
    registered: &RegisteredEnvironment,
    user: Option<&str>,
    cwd: Option<&str>,
) -> anyhow::Result<i32> {
    let (host_default, container_cwd) = shell_cwd(registered, cwd);
    let workdir = match container_cwd.as_deref() {
        Some(path) => crate::driver::Workdir::Container(path),
        None => crate::driver::Workdir::Host(&host_default),
    };
    with_attached_environment(registry, driver_config, registered, async |driver| {
        driver
            .interactive_shell(workdir, user)
            .await
            .map_err(|error| anyhow::anyhow!("interactive shell failed: {error}"))
    })
    .await
}

/// Execute a command directly on a chosen Live Environment, holding its Attachment.
#[allow(clippy::too_many_arguments)]
pub async fn exec_environment(
    registry: &Registry,
    driver_config: &DriverConfig,
    registered: &RegisteredEnvironment,
    user: Option<&str>,
    cwd: Option<&str>,
    env_add: &[(&str, &str)],
    command: &[&str],
) -> anyhow::Result<i32> {
    let (host_cwd, container_cwd) = shell_cwd(registered, cwd);
    with_attached_environment(registry, driver_config, registered, async |driver| {
        driver
            .run_command(
                command,
                &host_cwd,
                crate::driver::CommandOptions {
                    user,
                    env_add,
                    container_cwd: container_cwd.as_deref(),
                    terminal: true,
                    ..Default::default()
                },
            )
            .await
            .map(|result| result.exit_code)
            .map_err(|error| anyhow::anyhow!("executing command failed: {error}"))
    })
    .await
}

/// Assess a Live Environment, hold an Attachment around `during`, then release it.
pub async fn with_attached_environment<T, DuringFn>(
    registry: &Registry,
    driver_config: &DriverConfig,
    registered: &RegisteredEnvironment,
    during: DuringFn,
) -> anyhow::Result<T>
where
    DuringFn: AsyncFnOnce(&Driver) -> anyhow::Result<T>,
{
    let id = registered.environment.id();
    require_live(registry, driver_config, registered).await?;

    let attachment = attach(registry, &id, Process::current()).await?;
    let result = with_reattached_driver(driver_config, registered.metadata(), during).await;
    let detached =
        async { registry::delete_attachment(&mut *registry.connection().await?, attachment).await }
            .await;
    let value = result?;
    detached?;
    Ok(value)
}

/// Where a shell or direct command starts. Binary and source builds stage into
/// sibling trees; the binary tree is the iteration workflow, with the source
/// tree as fallback. Before a build, only `--mount-source` opts into working
/// directly in the checkout.
fn shell_cwd(registered: &RegisteredEnvironment, cwd: Option<&str>) -> (PathBuf, Option<String>) {
    let environment = &registered.environment;
    let work_dir = environment.work_dir();
    if let Some(path) = cwd {
        return (work_dir, Some(path.to_string()));
    }
    let binary = work_dir.join(format!("{}-binary", environment.package_identifier));
    let source = work_dir.join(format!("{}-source", environment.package_identifier));
    if binary.is_dir() {
        return (binary, None);
    }
    if source.is_dir() {
        return (source, None);
    }
    // When `--env` was used to build a different package than the env was
    // launched for, fall back to a unique `*-binary` / `*-source` tree in work_dir.
    if let Ok(entries) = std::fs::read_dir(&work_dir) {
        let mut dirs: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for suffix in ["-binary", "-source"] {
            let matching: Vec<&std::path::PathBuf> = dirs
                .iter()
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(suffix))
                })
                .collect();
            if matching.len() == 1 {
                return (matching[0].clone(), None);
            }
        }
    }
    let mounted = crate::driver::EnvironmentSetupState::from_metadata(registered.driver_metadata())
        .and_then(|state| state.source_mount_target);
    let test_tree = environment.test_source_dir();
    if test_tree.is_dir()
        && (mounted.is_none() || environment.purpose == crate::driver::EnvironmentPurpose::Test)
    {
        return (test_tree, None);
    }
    (environment.staged_source_dir(), mounted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyWhen {
    /// `env clean`: only what is still Stale once claimed.
    StillStale,
    /// `env rm <id>`: anything but Unreachable.
    Reachable,
    /// `env rm <id> --force`: also without Driver cooperation; Driver
    /// failures only warn.
    Always,
}

/// Claim the Environment for destruction (refusing live Attachments and a
/// live owner), then assess the row read by the claim: between the caller's
/// assessment and the claim, a run may have recreated it. Destroys the
/// Driver resource, Host root, and registry row when `when` still holds;
/// otherwise releases the claim and returns `false`.
///
/// The Driver commands run outside the claim's transaction, which would
/// otherwise lock every other debmagic out of the registry meanwhile; the
/// `destroying` mark keeps the Environment reserved instead.
pub async fn claim_and_destroy(
    registry: &Registry,
    driver_config: &DriverConfig,
    id: &str,
    when: DestroyWhen,
) -> anyhow::Result<bool> {
    let mut claimed = claim_for_destroy(registry, id).await?;
    // The claim verified the previous owner was gone; we are only holding
    // the row, which must not make it look in use.
    claimed.owner = None;
    let status = match assess_environment(registry, &claimed, driver_config).await {
        Ok(assessed) => assessed.status,
        Err(error) => {
            let _ = release(registry, id).await;
            return Err(error);
        }
    };
    let proceed = match when {
        DestroyWhen::StillStale => status == EnvironmentStatus::Stale,
        DestroyWhen::Reachable => status != EnvironmentStatus::Unreachable,
        DestroyWhen::Always => true,
    };
    if !proceed {
        release(registry, id).await?;
        return Ok(false);
    }

    let force = when == DestroyWhen::Always;
    let metadata = claimed.metadata();
    let driver = match create_driver_from_metadata(driver_config, &metadata) {
        Ok(driver) => Some(driver),
        Err(error) if force => {
            eprintln!(
                "Warning: cannot reattach to the Driver of {id} ({error}); its resource may leak"
            );
            None
        }
        Err(error) => {
            let _ = release(registry, id).await;
            return Err(error.context(format!(
                "cannot reattach to the Driver of Environment {id}; \
                 pass --force to destroy it without Driver cooperation"
            )));
        }
    };
    destroy_claimed(registry, &metadata, driver.as_ref(), driver_config, force).await?;
    Ok(true)
}

/// Destroy an Environment this process has marked `destroying`: its Driver
/// resource, Host root, and registry row, in that order. Any failure keeps
/// the claim, so the row stays `destroying` (no new Attachments) and still
/// records the resource for a later `env rm`. With `force`, a failed
/// resource destroy only warns.
async fn destroy_claimed(
    registry: &Registry,
    metadata: &EnvironmentMetadata,
    driver: Option<&Driver>,
    driver_config: &DriverConfig,
    force: bool,
) -> anyhow::Result<()> {
    let id = metadata.environment.id();
    if let Some(driver) = driver {
        if let Err(error) = driver.reset_root().await {
            eprintln!("Warning: failed to reset the Host root of {id} before destroy: {error}");
        }
        if let Err(error) = driver.destroy_resource().await {
            if !force {
                return Err(error.context(format!(
                    "failed to destroy the Driver resource of Environment {id}"
                )));
            }
            eprintln!("Warning: failed to destroy the Driver resource of {id}: {error}");
        }
    }
    remove_environment_root(
        &metadata.environment.root_dir,
        driver_config,
        Some(metadata),
    )
    .await?;
    delete_if_owned(registry, &id).await
}

/// 0 / 1 / 2+ selection for `debmagic env` commands with no explicit `--id`.
///
/// Filters by `kind` when given, then prefers Environments matching the Source
/// tree's current `package_identifier` over older versions so a changelog bump
/// does not make the choice ambiguous.
pub fn select_unique_environment<'a>(
    environments: &'a [RegisteredEnvironment],
    current_package_identifier: &str,
    kind: Option<crate::driver::EnvironmentPurpose>,
) -> anyhow::Result<&'a RegisteredEnvironment> {
    let by_kind: Vec<&RegisteredEnvironment> = environments
        .iter()
        .filter(|registered| kind.is_none_or(|k| registered.environment.purpose == k))
        .collect();
    let current: Vec<&RegisteredEnvironment> = by_kind
        .iter()
        .copied()
        .filter(|registered| {
            registered.environment.package_identifier == current_package_identifier
        })
        .collect();
    let candidates = if current.is_empty() { by_kind } else { current };
    match candidates.as_slice() {
        [] => match kind {
            Some(k) => bail!("no {} Environment found for this Source tree", k.as_str()),
            None => bail!("no Environment found for this Source tree"),
        },
        [only] => Ok(*only),
        many => {
            let distinct_kinds = many
                .iter()
                .map(|r| r.environment.purpose)
                .collect::<std::collections::HashSet<_>>()
                .len()
                > 1;
            let hint = if distinct_kinds && kind.is_none() {
                "pass --kind <build|test|none> or --id <id|name>"
            } else {
                "pass --id <id|name>"
            };
            let mut message =
                format!("more than one Environment exists for this Source tree; {hint}:\n");
            for registered in many {
                message.push_str(&format!(
                    "  {}  {}  {}  {}  {}\n",
                    registered.environment.id(),
                    registered.environment.purpose.as_str(),
                    registered.environment.driver.as_str(),
                    registered.environment.distro.codename,
                    registered.environment.package_identifier,
                ));
            }
            bail!("{}", message.trim_end());
        }
    }
}

/// Latest Invocation per DistroVersion. `invocations` must be newest-first.
fn matching_binary_changes<'a>(
    invocations: &'a [RecordedInvocation],
    distro_filter: Option<&str>,
) -> Vec<&'a RecordedInvocation> {
    let mut seen = std::collections::HashSet::new();
    invocations
        .iter()
        .filter(|invocation| {
            distro_filter.is_none_or(|codename| invocation.distro.codename == codename)
        })
        .filter(|invocation| {
            seen.insert((
                invocation.distro.distro.as_str().to_string(),
                invocation.distro.codename.clone(),
            ))
        })
        .collect()
}

/// `--env` selects the release just like `--distro`. An explicit `--changes`
/// overrides the artifact path, but not the prior build's driver and distro defaults.
pub fn prior_binary_invocation(
    invocations: &[RecordedInvocation],
    existing: Option<&RegisteredEnvironment>,
    requested_distro: Option<&str>,
    changes_explicit: bool,
) -> anyhow::Result<Option<RecordedInvocation>> {
    let distro_filter = existing
        .map(|row| row.environment.distro.codename.as_str())
        .or(requested_distro);
    match matching_binary_changes(invocations, distro_filter).as_slice() {
        [] if changes_explicit => Ok(None),
        [] => {
            if let Some(codename) = distro_filter {
                bail!(
                    "no binary-build Invocation with a .changes file for distro {codename}; run `debmagic build binary` first"
                );
            }
            bail!(
                "no prior binary build found; run `debmagic build binary` first or pass --changes"
            )
        }
        [only] => Ok(Some((*only).clone())),
        many => {
            let mut message = String::from(
                "more than one DistroVersion has a binary-build Invocation; pass --distro:\n",
            );
            for invocation in many {
                message.push_str(&format!("  {}\n", invocation.distro.codename));
            }
            bail!("{}", message.trim_end());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use debmagic_common::distro::{Distro, DistroVersion};

    use super::registry::tests::{sample_environment, temp_registry, upsert};
    use super::*;
    use crate::build_intent::BuildKind;
    use crate::driver::{DriverType, EnvironmentPurpose};

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    fn registered(environment: Environment) -> RegisteredEnvironment {
        RegisteredEnvironment {
            environment,
            driver_metadata: HashMap::new(),
            owner: None,
            destroying: false,
        }
    }

    #[test]
    fn shell_and_exec_use_only_an_explicit_source_mount_before_staging() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut row = registered(sample_environment(dir.path(), EnvironmentPurpose::Build));
        let mount = MountSpec::parse(".:/custom:ro", dir.path())?;
        let mut overrides = DriverOverrides {
            mounts: vec![mount.clone()],
            ..Default::default()
        };
        for expected in [None, Some("/custom")] {
            let setup = crate::driver::EnvironmentSetupState::from_creation(
                &row.environment,
                &DriverConfig::default(),
                &AptPlan::default(),
                &overrides,
            );
            row.driver_metadata.insert(
                crate::driver::SETUP_STATE_KEY.into(),
                setup.to_json().unwrap(),
            );
            assert_eq!(shell_cwd(&row, None).1.as_deref(), expected);
            overrides.source_mount = overrides.mounts.pop();
        }

        let binary = row.environment.work_dir().join("pkg-1.0-binary");
        std::fs::create_dir_all(&binary)?;
        assert_eq!(shell_cwd(&row, None), (binary, None));
        assert_eq!(shell_cwd(&row, Some("/tmp")).1.as_deref(), Some("/tmp"));
        Ok(())
    }

    #[tokio::test]
    async fn begin_environment_refuses_live_owner_and_allows_takeover() -> anyhow::Result<()> {
        let (_dir, registry) = temp_registry().await;
        let environment = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Build);
        let none = HashMap::new();

        // pid 1 is always alive; a different process must not take over.
        begin_environment(&registry, &environment, Process::of(1), &none).await?;
        let error = begin_environment(&registry, &environment, Process::current(), &none)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("already in use by process 1"), "{error}");

        // A dead owner can be taken over.
        upsert(&registry, &environment, Some(Process::of(dead_pid()))).await;
        begin_environment(&registry, &environment, Process::current(), &none).await?;

        // The same process re-beginning is idempotent.
        begin_environment(&registry, &environment, Process::current(), &none).await?;
        Ok(())
    }

    #[tokio::test]
    async fn begin_environment_refuses_live_attachments() -> anyhow::Result<()> {
        let (_dir, registry) = temp_registry().await;
        let environment = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Build);
        upsert(&registry, &environment, None).await;
        attach(&registry, &environment.id(), Process::current()).await?;

        let error = begin_environment(&registry, &environment, Process::current(), &HashMap::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("live Attachment"), "{error}");
        Ok(())
    }

    #[tokio::test]
    async fn begin_environment_records_planned_metadata_and_returns_previous() -> anyhow::Result<()>
    {
        let (_dir, registry) = temp_registry().await;
        let environment = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Build);
        let same = HashMap::from([("project".to_string(), "old".to_string())]);
        let mut first = same.clone();
        first.insert(
            crate::driver::SETUP_STATE_KEY.to_string(),
            r#"{"source_mount_target":"/checkout"}"#.to_string(),
        );
        let second = HashMap::from([("project".to_string(), "new".to_string())]);

        let me = Process::current();
        assert!(
            begin_environment(&registry, &environment, me, &first)
                .await?
                .is_none()
        );
        begin_environment(&registry, &environment, me, &same).await?;
        let previous = begin_environment(&registry, &environment, me, &second)
            .await?
            .expect("previous row");
        assert_eq!(previous.driver_metadata, first);
        assert_eq!(
            registry
                .get(&environment.id())
                .await?
                .unwrap()
                .driver_metadata,
            second
        );
        Ok(())
    }

    #[tokio::test]
    async fn released_destroy_claim_allows_attachments_again() -> anyhow::Result<()> {
        let (_dir, registry) = temp_registry().await;
        let environment = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Build);
        let id = environment.id();
        upsert(&registry, &environment, None).await;
        claim_for_destroy(&registry, &id).await?;
        release(&registry, &id).await?;

        attach(&registry, &id, Process::current()).await?;
        assert_eq!(registry.get(&id).await?.unwrap().owner, None);
        Ok(())
    }

    #[tokio::test]
    async fn claim_for_destroy_blocks_attachments_and_delete_removes_row() -> anyhow::Result<()> {
        let (_dir, registry) = temp_registry().await;
        let environment = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Build);
        let id = environment.id();
        upsert(&registry, &environment, None).await;

        claim_for_destroy(&registry, &id).await?;
        let error = attach(&registry, &id, Process::current())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("gone or being destroyed"), "{error}");

        delete_if_owned(&registry, &id).await?;
        assert!(registry.get(&id).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn begin_environment_rejects_duplicate_name_on_new_environment() -> anyhow::Result<()> {
        let (_dir, registry) = temp_registry().await;
        let first = Environment::standalone(
            DriverType::Docker,
            Some("shared-name".into()),
            DistroVersion::new(Distro::Ubuntu, "noble", "24.04"),
            Persistence::Always,
            EnvironmentPurpose::None,
            Path::new("/envs"),
        );
        let second = Environment::standalone(
            DriverType::Lxd,
            Some("shared-name".into()),
            DistroVersion::new(Distro::Ubuntu, "noble", "24.04"),
            Persistence::Always,
            EnvironmentPurpose::None,
            Path::new("/envs"),
        );
        assert_ne!(first.id(), second.id());
        begin_environment(&registry, &first, Process::current(), &HashMap::new()).await?;
        let err = begin_environment(&registry, &second, Process::current(), &HashMap::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("already exists"),
            "expected actionable duplicate-name error, got: {err}"
        );
        assert!(err.contains("debmagic env rm shared-name"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn claim_for_destroy_refuses_live_attachments() -> anyhow::Result<()> {
        let (_dir, registry) = temp_registry().await;
        let environment = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Build);
        upsert(&registry, &environment, None).await;
        attach(&registry, &environment.id(), Process::current()).await?;

        let error = claim_for_destroy(&registry, &environment.id())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("live Attachments"), "{error}");
        Ok(())
    }

    #[test]
    fn unique_shell_selection_is_zero_one_many_and_filters_by_kind() {
        let build = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Build);
        let test = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Test);
        let one = vec![registered(build.clone())];
        assert!(select_unique_environment(&one, "pkg-1.0", None).is_ok());
        assert!(select_unique_environment(&[], "pkg-1.0", None).is_err());
        let two = vec![registered(build), registered(test)];
        let error = select_unique_environment(&two, "pkg-1.0", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("more than one Environment"));
        assert!(error.contains("--kind"), "{error}");

        let picked_test =
            select_unique_environment(&two, "pkg-1.0", Some(EnvironmentPurpose::Test)).unwrap();
        assert_eq!(picked_test.environment.purpose, EnvironmentPurpose::Test);
        let missing_none =
            select_unique_environment(&two, "pkg-1.0", Some(EnvironmentPurpose::None)).unwrap_err();
        assert!(missing_none.to_string().contains("no none Environment"));
    }

    #[test]
    fn shell_selection_prefers_the_current_package_version() {
        let version = |identifier: &str| {
            registered(Environment::new(
                DriverType::Docker,
                "pkg",
                identifier,
                Path::new("/src/a"),
                DistroVersion::new(Distro::Debian, "trixie", "13"),
                Persistence::Always,
                EnvironmentPurpose::Build,
                Path::new("/envs"),
            ))
        };
        let both = vec![version("pkg-1.0"), version("pkg-1.1")];
        let picked = select_unique_environment(&both, "pkg-1.1", None).unwrap();
        assert_eq!(picked.environment.package_identifier, "pkg-1.1");

        // No Environment of the current version: fall back to all of them.
        let error = select_unique_environment(&both, "pkg-2.0", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("more than one Environment"));
    }

    fn recorded_binary(codename: &str, changes: &str) -> RecordedInvocation {
        RecordedInvocation {
            kind: InvocationKind::Build(BuildKind::Binary),
            source_dir: PathBuf::from("/src"),
            package_name: "pkg".to_string(),
            package_version: "1.0".to_string(),
            distro: DistroVersion::new(Distro::Debian, codename, "13"),
            driver: Some(DriverType::Docker),
            success: true,
            changes_path: Some(PathBuf::from(changes)),
            environment_id: None,
        }
    }

    #[test]
    fn binary_changes_selection_splits_on_distro() {
        let trixie = recorded_binary("trixie", "/out/trixie.changes");
        let older_trixie = recorded_binary("trixie", "/out/old.changes");
        let sid = recorded_binary("sid", "/out/sid.changes");
        let found = [sid, trixie, older_trixie];

        let error = prior_binary_invocation(&found, None, None, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("more than one DistroVersion"));
        let env = registered(sample_environment(
            Path::new("/other"),
            EnvironmentPurpose::Build,
        ));
        for (existing, suite) in [(Some(&env), None), (None, Some("trixie"))] {
            let picked = prior_binary_invocation(&found, existing, suite, false)
                .unwrap()
                .unwrap();
            assert_eq!(
                picked.changes_path.as_deref(),
                Some(Path::new("/out/trixie.changes"))
            );
        }
    }

    #[test]
    fn explicit_changes_still_reads_a_prior_invocation() {
        let trixie = recorded_binary("trixie", "/out/trixie.changes");
        let sid = recorded_binary("sid", "/out/sid.changes");

        let prior = prior_binary_invocation(std::slice::from_ref(&trixie), None, None, true)
            .unwrap()
            .unwrap();
        assert_eq!(prior.driver, Some(DriverType::Docker));
        assert_eq!(prior.distro.codename, "trixie");

        assert!(
            prior_binary_invocation(&[], None, None, true)
                .unwrap()
                .is_none()
        );

        let error = prior_binary_invocation(&[trixie, sid], None, None, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("more than one DistroVersion"));

        let missing = prior_binary_invocation(&[], None, None, false).unwrap_err();
        assert!(missing.to_string().contains("no prior binary build"));
    }

    #[test]
    fn validate_existing_env_overrides_accepts_matching_and_rejects_conflicting() {
        let env = Environment::standalone(
            DriverType::Lxd,
            Some("my-box".into()),
            DistroVersion::new(Distro::Ubuntu, "noble", "24.04"),
            Persistence::Always,
            EnvironmentPurpose::Build,
            Path::new("/envs"),
        );
        let state = crate::driver::EnvironmentSetupState {
            source_mount_target: None,
            base_image: Some("ubuntu:24.04".into()),
            project: Some("work".into()),
            nesting: Some(true),
            vm: Some(false),
            lxd_profiles: vec!["default".into(), "dev".into()],
            apt_mirror: Some("http://mirror.local/ubuntu".into()),
            apt_sources: true,
            apt_proposed: false,
            apt_experimental: false,
            apt_pins: vec![("jq".into(), Some("proposed".into()), None)],
            apt_archives: vec!["ppa:me/stuff".into()],
        };
        let mut meta = HashMap::new();
        meta.insert("project".into(), "work".into());
        meta.insert(
            crate::driver::SETUP_STATE_KEY.into(),
            state.to_json().unwrap(),
        );
        let row = RegisteredEnvironment {
            environment: env,
            driver_metadata: meta,
            owner: None,
            destroying: false,
        };

        // Matching overrides and plain `--with` (without pins) succeed.
        let mut matching_driver = DriverOverrides::default();
        matching_driver.lxd.base_image = Some("ubuntu:24.04".into());
        matching_driver.lxd.project = Some("work".into());
        matching_driver.lxd.nesting = Some(true);
        matching_driver.lxd.profiles = vec!["default".into(), "dev".into()];
        let matching_apt = crate::apt::AptOverrides {
            mirror: Some("http://mirror.local/ubuntu".into()),
            sources: Some(true),
            proposed: Some(false),
            install: vec!["curl".into()],
            packages: vec![(
                "jq".into(),
                debmagic_common::apt::PackageSettings {
                    from: Some("proposed".into()),
                    version: None,
                },
            )],
            archives: vec![("ppa:me/stuff".into(), "ppa:me/stuff".into())],
            ..Default::default()
        };
        validate_existing_env_overrides(
            "my-box",
            &row,
            Some(DriverType::Lxd),
            Some("noble"),
            &matching_driver,
            &matching_apt,
        )
        .unwrap();

        // Contradictory setup flags error and name the conflicts.
        let mut conflicting_driver = DriverOverrides::default();
        conflicting_driver.lxd.base_image = Some("ubuntu:26.04".into());
        conflicting_driver.lxd.nesting = Some(false);
        conflicting_driver.lxd.project = Some("other".into());
        let conflicting_apt = crate::apt::AptOverrides {
            mirror: Some("http://other.example/ubuntu".into()),
            sources: Some(false),
            proposed: Some(true),
            archives: vec![("mine".into(), "ppa:other/ppa".into())],
            ..Default::default()
        };
        let err = validate_existing_env_overrides(
            "my-box",
            &row,
            None,
            None,
            &conflicting_driver,
            &conflicting_apt,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--base-image"), "{err}");
        assert!(err.contains("--driver-lxd-project"), "{err}");
        assert!(err.contains("--nesting=false"), "{err}");
        assert!(err.contains("--apt-mirror"), "{err}");
        assert!(err.contains("--deb-src=false"), "{err}");
        assert!(err.contains("--proposed=true"), "{err}");
        assert!(err.contains("--archive 'mine'"), "{err}");
    }
}

#[cfg(test)]
mod teardown_tests {
    use std::path::PathBuf;

    use debmagic_common::distro::{Distro, DistroVersion};

    use super::registry::tests::upsert;
    use super::*;
    use crate::driver::{DriverType, EnvironmentPurpose};

    struct Fixture {
        _tmp: tempfile::TempDir,
        dir: PathBuf,
        registry: Registry,
    }

    impl Fixture {
        async fn new() -> Self {
            let tmp = tempfile::Builder::new()
                .prefix("debmagic-lifecycle-")
                .tempdir()
                .unwrap();
            let dir = tmp.path().to_path_buf();
            let registry = Registry::open(&dir.join("db.sqlite")).await.unwrap();
            Self {
                _tmp: tmp,
                dir,
                registry,
            }
        }

        /// A registered Bare-driver Environment whose Host root exists.
        async fn environment(&self, persistence: Persistence, owner: Option<u32>) -> Environment {
            let environment = Environment::new(
                DriverType::Bare,
                "pkg",
                "pkg-1.0",
                &self.dir.join("src"),
                DistroVersion::new(Distro::Debian, "trixie", "13"),
                persistence,
                EnvironmentPurpose::Build,
                &self.dir.join("envs"),
            );
            environment.create_dirs().unwrap();
            upsert(&self.registry, &environment, owner.map(Process::of)).await;
            environment
        }

        async fn row(&self, environment: &Environment) -> Option<RegisteredEnvironment> {
            self.registry.get(&environment.id()).await.unwrap()
        }

        async fn assess(&self, environment: &Environment) -> AssessedEnvironment {
            let registered = self.row(environment).await.unwrap();
            assess_environment(&self.registry, &registered, &DriverConfig::default())
                .await
                .unwrap()
        }

        async fn claim_and_destroy(
            &self,
            environment: &Environment,
            when: DestroyWhen,
        ) -> anyhow::Result<bool> {
            claim_and_destroy(
                &self.registry,
                &DriverConfig::default(),
                &environment.id(),
                when,
            )
            .await
        }
    }

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[tokio::test]
    async fn non_persistent_environment_with_dead_owner_is_stale() {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::No, Some(dead_pid())).await;
        assert_eq!(
            fixture.assess(&environment).await.status,
            EnvironmentStatus::Stale
        );
    }

    #[tokio::test]
    async fn non_persistent_environment_with_live_owner_is_live() {
        let fixture = Fixture::new().await;
        let environment = fixture
            .environment(Persistence::No, Some(std::process::id()))
            .await;
        assert_eq!(
            fixture.assess(&environment).await.status,
            EnvironmentStatus::Live
        );
    }

    #[tokio::test]
    async fn persistent_environment_with_root_and_resource_is_live() {
        let fixture = Fixture::new().await;
        let environment = fixture
            .environment(Persistence::Always, Some(dead_pid()))
            .await;
        assert_eq!(
            fixture.assess(&environment).await.status,
            EnvironmentStatus::Live
        );
    }

    #[tokio::test]
    async fn environment_without_host_root_is_stale() {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always, None).await;
        std::fs::remove_dir_all(&environment.root_dir).unwrap();
        assert_eq!(
            fixture.assess(&environment).await.status,
            EnvironmentStatus::Stale
        );
    }

    #[tokio::test]
    async fn still_stale_releases_the_claim_when_no_longer_stale() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always, None).await;

        assert!(
            !fixture
                .claim_and_destroy(&environment, DestroyWhen::StillStale)
                .await?
        );

        let row = fixture.row(&environment).await.unwrap();
        assert_eq!(row.owner, None);
        assert!(environment.root_dir.exists());
        // Released means no longer `destroying`, so Attachments are allowed.
        attach(&fixture.registry, &environment.id(), Process::current()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn still_stale_destroys_a_stale_environment() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::No, Some(dead_pid())).await;

        assert!(
            fixture
                .claim_and_destroy(&environment, DestroyWhen::StillStale)
                .await?
        );

        assert!(fixture.row(&environment).await.is_none());
        assert!(!environment.root_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn reachable_destroys_a_live_environment() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always, None).await;

        assert!(
            fixture
                .claim_and_destroy(&environment, DestroyWhen::Reachable)
                .await?
        );

        assert!(fixture.row(&environment).await.is_none());
        assert!(!environment.root_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn claim_is_refused_while_an_attachment_is_live() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always, None).await;
        attach(&fixture.registry, &environment.id(), Process::current()).await?;

        let result = fixture
            .claim_and_destroy(&environment, DestroyWhen::Always)
            .await;

        assert!(result.is_err());
        assert!(fixture.row(&environment).await.is_some());
        assert!(environment.root_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn assess_reports_live_attachment_count() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always, None).await;
        let assessed = fixture.assess(&environment).await;
        assert_eq!(assessed.status, EnvironmentStatus::Live);
        assert_eq!(assessed.attachments, 0);

        attach(&fixture.registry, &environment.id(), Process::current()).await?;
        assert_eq!(fixture.assess(&environment).await.attachments, 1);

        attach(
            &fixture.registry,
            &environment.id(),
            Process::of(dead_pid()),
        )
        .await?;
        assert_eq!(
            fixture.assess(&environment).await.attachments,
            1,
            "dead shells are reaped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn shell_holds_and_releases_attachment() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always, None).await;
        let registered = fixture.row(&environment).await.unwrap();

        let mut attached = None;
        let exit_code = with_attached_environment(
            &fixture.registry,
            &DriverConfig::default(),
            &registered,
            async |_driver| {
                attached = Some(registered.environment.id());
                Ok(3)
            },
        )
        .await?;
        assert_eq!(attached, Some(environment.id()));
        assert_eq!(exit_code, 3);

        let assessed = fixture.assess(&environment).await;
        assert_eq!(assessed.status, EnvironmentStatus::Live);
        assert_eq!(assessed.attachments, 0);
        Ok(())
    }

    #[tokio::test]
    async fn shell_on_stale_environment_leaves_no_attachment() {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always, None).await;
        std::fs::remove_dir_all(&environment.root_dir).unwrap();
        let registered = fixture.row(&environment).await.unwrap();

        let error = shell_environment(
            &fixture.registry,
            &DriverConfig::default(),
            &registered,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Stale"));

        let assessed = fixture.assess(&environment).await;
        assert_eq!(assessed.status, EnvironmentStatus::Stale);
        assert_eq!(assessed.attachments, 0);
    }
}

#[cfg(test)]
mod claimed_environment_tests {
    use super::registry::tests::sample_environment;
    use super::*;
    use crate::build_intent::BuildKind;
    use crate::driver::{DriverType, EnvironmentPurpose};
    use debmagic_common::distro::{Distro, DistroVersion};
    use std::path::{Path, PathBuf};

    struct Fixture {
        _tmp: tempfile::TempDir,
        dir: PathBuf,
        registry: Registry,
        driver_config: DriverConfig,
        apt: AptPlan,
        overrides: DriverOverrides,
    }

    impl Fixture {
        async fn new() -> Self {
            let tmp = tempfile::Builder::new()
                .prefix("debmagic-lifecycle-")
                .tempdir()
                .unwrap();
            let dir = tmp.path().to_path_buf();
            let registry = Registry::open(&dir.join("db.sqlite")).await.unwrap();
            Self {
                _tmp: tmp,
                dir,
                registry,
                driver_config: DriverConfig::default(),
                apt: AptPlan::default(),
                overrides: DriverOverrides::default(),
            }
        }

        fn environment(&self, persistence: Persistence) -> Environment {
            Environment::new(
                DriverType::Bare,
                "pkg",
                "pkg-1.0",
                &self.dir.join("src"),
                DistroVersion::new(Distro::Debian, "trixie", "13"),
                persistence,
                EnvironmentPurpose::Build,
                &self.dir.join("environments"),
            )
        }

        async fn acquire(
            &self,
            environment: Environment,
            root_policy: HostRootPolicy,
            stage: impl AsyncFnOnce(&Environment, Option<&Driver>) -> anyhow::Result<()>,
        ) -> anyhow::Result<ClaimedEnvironment<'_>> {
            ClaimedEnvironment::acquire(
                &self.registry,
                environment,
                &self.driver_config,
                &self.apt,
                &self.overrides,
                root_policy,
                stage,
            )
            .await
        }

        async fn owner(&self, environment: &Environment) -> Option<Option<u32>> {
            self.registry
                .get(&environment.id())
                .await
                .unwrap()
                .map(|row| row.owner.map(|owner| owner.pid))
        }
    }

    fn write_staged_file(environment: &Environment) -> anyhow::Result<()> {
        std::fs::write(environment.staged_source_dir().join("staged"), "")?;
        Ok(())
    }

    fn staged_file(environment: &Environment) -> PathBuf {
        environment.staged_source_dir().join("staged")
    }

    #[tokio::test]
    async fn finish_tears_down_non_persistent_environment() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::No);
        let claimed = fixture
            .acquire(
                environment.clone(),
                HostRootPolicy::Reset,
                async |environment, _| write_staged_file(environment),
            )
            .await?;
        assert!(staged_file(claimed.environment()).is_file());
        assert_eq!(
            fixture.owner(&environment).await,
            Some(Some(std::process::id()))
        );

        claimed.finish().await?;
        assert!(!environment.root_dir.exists());
        assert_eq!(fixture.owner(&environment).await, None);
        Ok(())
    }

    #[tokio::test]
    async fn staging_failure_releases_claim_and_host_root() {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::No);
        let result = fixture
            .acquire(
                environment.clone(),
                HostRootPolicy::Reset,
                async |environment, _| {
                    write_staged_file(environment)?;
                    anyhow::bail!("staging failed")
                },
            )
            .await;
        assert!(result.is_err());
        assert!(!environment.root_dir.exists());
        assert_eq!(fixture.owner(&environment).await, None);
    }

    #[tokio::test]
    async fn persistent_environment_stays_registered_without_owner() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always);
        fixture
            .acquire(
                environment.clone(),
                HostRootPolicy::Reset,
                async |environment, _| write_staged_file(environment),
            )
            .await?
            .finish()
            .await?;
        assert!(staged_file(&environment).is_file());
        assert_eq!(fixture.owner(&environment).await, Some(None));
        Ok(())
    }

    #[tokio::test]
    async fn reused_host_root_is_kept_only_for_incremental_with_manifest() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always);
        let manifest = environment.root_dir.join("manifest");
        let keep = || HostRootPolicy::KeepIncremental {
            manifest: manifest.clone(),
        };

        fixture
            .acquire(environment.clone(), keep(), async |environment, _| {
                write_staged_file(environment)
            })
            .await?
            .finish()
            .await?;
        fixture
            .acquire(environment.clone(), keep(), async |_, _| Ok(()))
            .await?
            .finish()
            .await?;
        assert!(!staged_file(&environment).exists(), "no manifest: reset");

        fixture
            .acquire(environment.clone(), keep(), async |environment, _| {
                write_staged_file(environment)
            })
            .await?
            .finish()
            .await?;
        std::fs::write(&manifest, "")?;
        fixture
            .acquire(environment.clone(), keep(), async |_, _| Ok(()))
            .await?
            .finish()
            .await?;
        assert!(staged_file(&environment).is_file(), "manifest: kept");

        fixture
            .acquire(environment.clone(), HostRootPolicy::Reset, async |_, _| {
                Ok(())
            })
            .await?
            .finish()
            .await?;
        assert!(
            !staged_file(&environment).exists(),
            "Reset ignores manifest"
        );
        assert!(Path::new(&environment.staged_source_dir()).is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn staging_failure_on_reused_root_releases_claim() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::Always);
        fixture
            .acquire(
                environment.clone(),
                HostRootPolicy::Reset,
                async |environment, _| write_staged_file(environment),
            )
            .await?
            .finish()
            .await?;
        let result = fixture
            .acquire(environment.clone(), HostRootPolicy::Reset, async |_, _| {
                anyhow::bail!("staging failed")
            })
            .await;
        assert!(result.is_err());
        assert_eq!(fixture.owner(&environment).await, Some(None));
        Ok(())
    }

    const SOURCE_BUILD: InvocationKind = InvocationKind::Build(BuildKind::Source);

    async fn claim(
        fixture: &Fixture,
        environment: Environment,
        command: impl AsyncFnOnce(&ClaimedEnvironment<'_>) -> anyhow::Result<CommandCompletion<()>>,
    ) -> anyhow::Result<()> {
        claim_command(
            &fixture.registry,
            environment,
            &fixture.driver_config,
            &fixture.apt,
            &fixture.overrides,
            HostRootPolicy::Reset,
            async |_, _| Ok(()),
            SOURCE_BUILD,
            "9.9",
            command,
        )
        .await
    }

    fn completion(value: anyhow::Result<()>) -> CommandCompletion<()> {
        let success = value.is_ok();
        CommandCompletion {
            value,
            success,
            shell_worthy: !success,
            finish_error_fails_command: success,
            changes_path: None,
            failure_lines: Vec::new(),
        }
    }

    #[tokio::test]
    async fn claim_command_records_a_successful_completion() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::No);
        claim(&fixture, environment.clone(), async |_| {
            Ok(completion(Ok(())))
        })
        .await?;
        let rows = fixture
            .registry
            .invocations_for_source(&environment.source_dir)
            .await?;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].success);
        assert_eq!(rows[0].kind, SOURCE_BUILD);
        assert_eq!(rows[0].package_version, "9.9");
        assert_eq!(rows[0].driver, Some(DriverType::Bare));
        assert_eq!(rows[0].source_dir, environment.source_dir);
        // the Environment row is gone, the Invocation stays
        assert_eq!(rows[0].environment_id, None);
        assert!(!environment.root_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn claim_command_records_a_failed_completion() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::No);
        let error = claim(&fixture, environment.clone(), async |_| {
            Ok(completion(Err(anyhow::anyhow!("build failed"))))
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("build failed"));
        let rows = fixture
            .registry
            .invocations_for_source(&environment.source_dir)
            .await?;
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].success);
        assert_eq!(rows[0].package_version, "9.9");
        assert!(!environment.root_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn claim_command_tears_down_and_records_nothing_when_the_command_stops()
    -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::No);
        let error = claim(&fixture, environment.clone(), async |_| {
            anyhow::bail!("stopped")
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("stopped"));
        let rows = fixture
            .registry
            .invocations_for_source(&environment.source_dir)
            .await?;
        assert!(rows.is_empty());
        assert!(!environment.root_dir.exists());
        assert_eq!(fixture.owner(&environment).await, None);
        Ok(())
    }

    #[tokio::test]
    async fn on_failure_success_tears_the_environment_down() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::OnFailure);
        claim(&fixture, environment.clone(), async |_| {
            Ok(completion(Ok(())))
        })
        .await?;
        assert!(!environment.root_dir.exists());
        assert_eq!(fixture.owner(&environment).await, None);
        Ok(())
    }

    #[tokio::test]
    async fn on_failure_command_failure_keeps_the_environment() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let environment = fixture.environment(Persistence::OnFailure);
        let error = claim(&fixture, environment.clone(), async |_| {
            Ok(completion(Err(anyhow::anyhow!("build failed"))))
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("build failed"));
        assert!(environment.root_dir.exists());
        assert_eq!(fixture.owner(&environment).await, Some(None));
        Ok(())
    }

    #[test]
    fn inspection_hint_selects_the_test_tree_even_in_a_build_environment() {
        let mut env = sample_environment(Path::new("/src/a"), EnvironmentPurpose::Build)
            .with_name("bld-abc".into(), Path::new("/local envs"));
        assert_eq!(
            inspection_hint(&env, InvocationKind::Build(BuildKind::Binary)),
            "Get a shell with `debmagic env shell --id bld-abc`"
        );
        assert_eq!(
            inspection_hint(&env, InvocationKind::Test),
            "Get a shell with `debmagic env shell --id bld-abc --cwd /debmagic/autopkgtest/source`"
        );
        env.driver = DriverType::Bare;
        assert!(
            inspection_hint(&env, InvocationKind::Test)
                .contains(&format!("--cwd '{}'", env.test_source_dir().display()))
        );
    }

    #[tokio::test]
    async fn resolve_managed_slot_isolates_non_persistent_and_protects_launched()
    -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let envs_dir = fixture.dir.join("environments");
        let default_build = fixture.environment(Persistence::OnFailure);
        let default_id = default_build.id();

        // Persistence::No always receives an isolated slot.
        let no_persist = fixture.environment(Persistence::No);
        let resolved = resolve_managed_slot(
            &fixture.registry,
            &fixture.driver_config,
            no_persist,
            &envs_dir,
        )
        .await?;
        assert_ne!(resolved.id(), default_id);
        assert!(!resolved.slot.is_empty());

        // Without a launched/always env in the default slot, OnFailure uses the default slot.
        let resolved = resolve_managed_slot(
            &fixture.registry,
            &fixture.driver_config,
            default_build.clone(),
            &envs_dir,
        )
        .await?;
        assert_eq!(resolved.id(), default_id);

        // Once a user-launched env occupies the default slot, OnFailure runs in an isolated slot
        // while Always reuses the launched slot.
        let launched = fixture
            .environment(Persistence::Always)
            .with_origin(EnvironmentOrigin::Launched);
        launched.create_dirs()?;
        registry::tests::upsert(&fixture.registry, &launched, None).await;
        assert_eq!(launched.id(), default_id);

        let isolated = resolve_managed_slot(
            &fixture.registry,
            &fixture.driver_config,
            default_build.clone(),
            &envs_dir,
        )
        .await?;
        assert_ne!(isolated.id(), default_id);

        let reused = resolve_managed_slot(
            &fixture.registry,
            &fixture.driver_config,
            fixture.environment(Persistence::Always),
            &envs_dir,
        )
        .await?;
        assert_eq!(reused.id(), default_id);

        // Reusing preserves Launched origin on the registry row.
        begin_environment(
            &fixture.registry,
            &reused,
            Process::current(),
            &HashMap::new(),
        )
        .await?;
        let row = fixture.registry.get(&default_id).await?.unwrap();
        assert_eq!(row.environment.origin, EnvironmentOrigin::Launched);
        Ok(())
    }

    #[tokio::test]
    async fn registry_resolves_by_id_name_or_unique_prefix_and_round_trips_standalone()
    -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let envs_dir = fixture.dir.join("environments");
        let standalone = Environment::standalone(
            DriverType::Bare,
            Some("my-sandbox".to_string()),
            DistroVersion::new(Distro::Ubuntu, "noble", "24.04"),
            Persistence::Always,
            EnvironmentPurpose::None,
            &envs_dir,
        );
        standalone.create_dirs()?;
        registry::tests::upsert(&fixture.registry, &standalone, None).await;

        let full_id = standalone.id();
        let by_name = fixture
            .registry
            .resolve_reference("my-sandbox")
            .await?
            .expect("found by name");
        let by_id = fixture
            .registry
            .resolve_reference(&full_id)
            .await?
            .expect("found by id");
        let by_prefix = fixture
            .registry
            .resolve_reference(&full_id[..6])
            .await?
            .expect("found by unique prefix");
        let by_upper_prefix = fixture
            .registry
            .resolve_reference(&full_id[..6].to_ascii_uppercase())
            .await?
            .expect("found by case-insensitive prefix");
        assert_eq!(by_name.environment.id(), full_id);
        assert_eq!(by_id.environment.id(), full_id);
        assert_eq!(by_prefix.environment.id(), full_id);
        assert_eq!(by_upper_prefix.environment.id(), full_id);
        assert_eq!(by_name.environment.name.as_deref(), Some("my-sandbox"));
        assert!(by_name.environment.is_standalone());
        assert_eq!(by_name.environment.purpose, EnvironmentPurpose::None);
        assert_eq!(by_name.environment.origin, EnvironmentOrigin::Launched);

        // Non-hex unknown ref returns None cleanly.
        assert!(
            fixture
                .registry
                .resolve_reference("nonexistent")
                .await?
                .is_none()
        );

        // Ambiguous prefix lists candidates. Insert many envs until two share a first hex char.
        let mut second = None;
        for i in 0..64 {
            let candidate = Environment::standalone(
                DriverType::Bare,
                Some(format!("box-{i}")),
                DistroVersion::new(Distro::Ubuntu, "noble", "24.04"),
                Persistence::Always,
                EnvironmentPurpose::None,
                &envs_dir,
            );
            if candidate.id().starts_with(&full_id[..1]) && candidate.id() != full_id {
                registry::tests::upsert(&fixture.registry, &candidate, None).await;
                second = Some(candidate);
                break;
            }
        }
        let second = second.expect("found second env sharing first hex digit");
        let err = fixture
            .registry
            .resolve_reference(&full_id[..1])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("ambiguous"), "{err}");
        assert!(err.contains(&full_id), "{err}");
        assert!(err.contains(&second.id()), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn claim_existing_command_preserves_target_environment() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let envs_dir = fixture.dir.join("environments");
        let launched = Environment::standalone(
            DriverType::Bare,
            Some("keep-me".to_string()),
            DistroVersion::new(Distro::Debian, "trixie", "13"),
            Persistence::Always,
            EnvironmentPurpose::None,
            &envs_dir,
        );
        let claimed = acquire_environment(
            &fixture.registry,
            launched.clone(),
            &fixture.driver_config,
            &fixture.apt,
            &fixture.overrides,
            HostRootPolicy::Keep,
            async |_, _| Ok(()),
        )
        .await?;
        claimed.complete().await?;

        let registered = fixture.registry.get_by_name("keep-me").await?.unwrap();
        claim_existing_command(
            &fixture.registry,
            &registered,
            &fixture.driver_config,
            &fixture.apt,
            HostRootPolicy::Reset,
            async |_, _| Ok(()),
            Path::new("/src/other"),
            "otherpkg",
            SOURCE_BUILD,
            "2.0",
            async |_| Ok(completion(Ok(()))),
        )
        .await?;

        // Target environment still exists and is unowned after the command finishes.
        let after = fixture.registry.get_by_name("keep-me").await?.unwrap();
        assert_eq!(after.owner, None);
        assert!(after.environment.root_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn claim_existing_blocks_concurrent_owner_and_releases_cleanly() -> anyhow::Result<()> {
        let fixture = Fixture::new().await;
        let envs_dir = fixture.dir.join("environments");
        let launched = Environment::standalone(
            DriverType::Bare,
            Some("held".to_string()),
            DistroVersion::new(Distro::Debian, "trixie", "13"),
            Persistence::Always,
            EnvironmentPurpose::None,
            &envs_dir,
        );
        launched.create_dirs()?;
        registry::tests::upsert(&fixture.registry, &launched, None).await;

        let row = fixture.registry.get_by_name("held").await?.unwrap();
        claim_existing(&fixture.registry, &fixture.driver_config, &row).await?;
        assert_eq!(
            fixture.owner(&launched).await,
            Some(Some(std::process::id()))
        );
        release_claim(&fixture.registry, &launched.id()).await?;
        assert_eq!(fixture.owner(&launched).await, Some(None));
        Ok(())
    }
}
