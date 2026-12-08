//! Provisioning and launching Environments (`debmagic env launch`), plus shared
//! provisioning helpers used by image builds.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail};
use debmagic_common::debian::control::BuildScope;
use debmagic_common::distro::{Distro, DistroVersion};
use debmagic_common::package::SourcePackage;

use crate::cli::{EnvLaunchArgs, EnvProvisionArgs, MountMode};
use crate::config::Config;
use crate::driver::config::DriverOverrides;
use crate::driver::{
    DriverType, Environment, EnvironmentDriver, EnvironmentOrigin, EnvironmentPurpose, Persistence,
    StartupReadiness, resolve_driver, validate_environment_name,
};
use crate::environment::{
    ClaimedEnvironment, HostRootPolicy, MountSpec, Registry, ResolvedProvisioning,
    acquire_environment, assess_environment, wait_until_released,
};
use crate::package::{
    distro_resolve_mode_for_driver, load_package, lookup_distro, resolve_package_dir,
    select_distro_version,
};

use super::commands::EnvironmentInfo;
use super::image::ensure_profile_base_image;

/// Apply resolved profile provisioning + CLI overrides to `config.apt` and
/// return the merged [`DriverOverrides`].
pub(super) fn apply_provisioning(
    config: &mut Config,
    provisioning: &ResolvedProvisioning,
    cli: &EnvProvisionArgs,
    force_recreate: bool,
) -> DriverOverrides {
    if let Some(deb_src) = provisioning.deb_src {
        config.apt.sources = deb_src;
    }
    for pkg in &provisioning.packages {
        if !config.apt.install.contains(pkg) {
            config.apt.install.push(pkg.clone());
        }
    }
    config
        .apt
        .packages
        .extend(provisioning.package_pins.iter().cloned());
    cli.environment.apt_overrides().apply(&mut config.apt);

    let mut driver_overrides = cli.environment.driver_overrides();
    if let Some(profile_image) = provisioning.base_image.as_deref() {
        if driver_overrides.docker.base_image.is_none() {
            driver_overrides.docker.base_image = Some(profile_image.to_string());
        }
        if driver_overrides.lxd.base_image.is_none() {
            driver_overrides.lxd.base_image = Some(profile_image.to_string());
        }
    }
    if driver_overrides.lxd.nesting.is_none() {
        driver_overrides.lxd.nesting = provisioning.nesting;
    }
    if driver_overrides.lxd.vm.is_none() {
        driver_overrides.lxd.vm = provisioning.vm.map(|v| {
            if v {
                crate::driver::driver_lxd::VmMode::Yes
            } else {
                crate::driver::driver_lxd::VmMode::No
            }
        });
    }
    if driver_overrides.lxd.profiles.is_empty() && !provisioning.lxd_profiles.is_empty() {
        driver_overrides.lxd.profiles = provisioning.lxd_profiles.clone();
    }
    driver_overrides.mounts = provisioning.mounts.clone();
    driver_overrides.force_recreate = force_recreate;
    driver_overrides
}

/// Resolve the active startup readiness checks (CLI `--startup-ready` overrides
/// `environment.startup_ready`) and validate them.
pub(super) fn resolve_startup_ready<'a>(
    cli: &'a [StartupReadiness],
    config: &'a Config,
) -> anyhow::Result<(&'a [StartupReadiness], std::time::Duration)> {
    let conditions = if cli.is_empty() {
        config.environment.startup_ready.as_slice()
    } else {
        cli
    };
    StartupReadiness::validate(conditions)?;
    let timeout = std::time::Duration::from_secs(config.environment.startup_ready_timeout_secs);
    Ok((conditions, timeout))
}

/// Resolve the target [`DistroVersion`] for `env launch` / `env image build`.
///
/// Precedence outside a package tree: CLI `--distro` → profile `distro` →
/// `distro.default` → custom image label from `--base-image`.
pub(super) async fn resolve_env_distro(
    driver: DriverType,
    config: &Config,
    driver_overrides: &DriverOverrides,
    package: Option<&SourcePackage>,
    requested_distro: Option<&str>,
    profile_distro: Option<&str>,
    missing_context: &str,
) -> anyhow::Result<DistroVersion> {
    let distros = crate::distro_info::load()
        .await
        .context("loading the Debian and Ubuntu releases failed")?;
    let resolve_mode = distro_resolve_mode_for_driver(
        driver,
        &config.driver.docker.base_images,
        &config.driver.lxd.base_images,
    );
    let explicit_distro = requested_distro.or(profile_distro);
    if let Some(pkg) = package {
        select_distro_version(pkg.distributions(), explicit_distro, &distros, resolve_mode)
    } else if let Some(name) = explicit_distro.or(config.distro.default.as_deref()) {
        lookup_distro(name, &distros, resolve_mode)
    } else if let Some(image) = driver_overrides.base_image_for(driver) {
        // Explicit custom image with no --distro: treat the image alias as a
        // custom distro label so the driver launches it verbatim.
        Ok(DistroVersion::custom(
            Distro::Custom("image".to_string()),
            image,
        ))
    } else {
        bail!(
            "{missing_context} requires --distro, --base-image, or 'distro.default' in debmagic.toml"
        );
    }
}

/// Launch a new (or refresh an existing) persistent or `--wait`-owned
/// Environment, applying configured profiles, `--with` packages,
/// `--setup-cmd` commands and bind mounts.
pub async fn launch_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    args: &EnvLaunchArgs,
) -> anyhow::Result<EnvironmentInfo> {
    if let Some(name) = args.name.as_deref() {
        validate_environment_name(name)?;
    }
    let started = std::time::Instant::now();

    let default_purpose = if args.standalone {
        EnvironmentPurpose::None
    } else {
        EnvironmentPurpose::Build
    };
    let purpose = args.kind.unwrap_or(default_purpose);

    let (source_dir, package, mut config) = if args.standalone {
        let cfg = Config::load(None, config_file)?;
        (None, None, cfg)
    } else {
        let dir = resolve_package_dir(current_dir, args.common.source_dir.as_deref())
            .with_context(
                || "not a Debian source tree; pass --standalone to launch without a package",
            )?;
        let pkg = load_package(&dir).context("reading package metadata failed")?;
        let cfg = Config::load(Some(&dir), config_file)?;
        (Some(dir), Some(pkg), cfg)
    };

    let mount_base = source_dir.as_deref().unwrap_or(current_dir);
    let mut provisioning = config.environment.resolve_profiles(
        purpose,
        &args.provision.profiles,
        args.provision.no_default_profiles,
        Some(mount_base),
    )?;

    provisioning
        .setup_commands
        .extend(args.provision.setup_cmds.iter().cloned());
    for spec in &args.mounts {
        provisioning
            .mounts
            .push(MountSpec::parse(spec, current_dir)?);
    }

    let driver = resolve_driver(args.provision.driver, config.driver.default, true)?;
    if driver == DriverType::Bare
        && (args.mount_source.is_some() || !provisioning.mounts.is_empty())
    {
        bail!("--mount / --mount-source is not supported by the bare driver");
    }

    let mut driver_overrides =
        apply_provisioning(&mut config, &provisioning, &args.provision, args.force);
    if let Some(mode) = args.mount_source {
        let host_dir = source_dir
            .as_deref()
            .unwrap_or(args.common.source_dir.as_deref().unwrap_or(current_dir));
        let host_dir = std::fs::canonicalize(host_dir)
            .with_context(|| format!("resolving mount-source '{}' failed", host_dir.display()))?;
        if !args.mount_source_target.starts_with('/') {
            bail!(
                "--mount-source-target '{}' must be an absolute path",
                args.mount_source_target
            );
        }
        driver_overrides.source_mount = Some(MountSpec {
            host_path: host_dir,
            container_path: args.mount_source_target.clone(),
            readonly: mode == MountMode::Ro,
        });
    }

    let persistence = args
        .provision
        .environment
        .persistent
        .unwrap_or(Persistence::Always);
    if persistence != Persistence::Always && !args.wait {
        bail!(
            "--persistent={} without --wait would destroy the Environment immediately; \
             pass --wait to keep it alive while this process runs",
            persistence.as_str()
        );
    }

    let mut visiting = Vec::new();
    ensure_profile_base_image(driver, &config, &driver_overrides, &mut visiting).await?;

    let distro = resolve_env_distro(
        driver,
        &config,
        &driver_overrides,
        (purpose != EnvironmentPurpose::None)
            .then_some(package.as_ref())
            .flatten(),
        args.provision.distro.as_deref(),
        provisioning.distro.as_deref(),
        if args.standalone {
            "--standalone"
        } else {
            "--kind=none"
        },
    )
    .await?;

    let apt = config
        .apt
        .plan(&distro, &config.sign)
        .await
        .context("resolving the apt archives failed")?;

    let mut environment = if let Some(pkg) = &package {
        let mut env = Environment::new(
            driver,
            pkg.name(),
            &format!("{}-{}", pkg.name(), pkg.version()),
            source_dir.as_deref().expect("package has source_dir"),
            distro.clone(),
            persistence,
            purpose,
            &config.environments_dir,
        )
        .with_origin(EnvironmentOrigin::Launched);
        if let Some(name) = args.name.clone() {
            env = env.with_name(name, &config.environments_dir);
        }
        env
    } else {
        Environment::standalone(
            driver,
            args.name.clone(),
            distro.clone(),
            persistence,
            purpose,
            &config.environments_dir,
        )
    };

    // A successful lease may tear down only the slot it created.
    if persistence != Persistence::Always && environment.slot.is_empty() {
        environment = environment.with_slot(Environment::fresh_slot(), &config.environments_dir);
    }

    let registry = Registry::open(&crate::data_dir::registry_path()?).await?;
    let label = environment.name.clone().unwrap_or_else(|| environment.id());
    crate::output::stage(&format!(
        "Launching {} environment '{label}' ({}, {})",
        purpose.as_str(),
        driver.as_str(),
        distro.codename
    ));

    let (startup_ready, startup_timeout) = resolve_startup_ready(&args.startup_ready, &config)?;

    let claimed = acquire_environment(
        &registry,
        environment,
        &config.driver,
        &apt,
        &driver_overrides,
        HostRootPolicy::Keep,
        |_, _| Ok(()),
    )
    .await
    .context("creating the Environment failed")?;

    let keep_on_failure = persistence == Persistence::OnFailure;
    let init_result = crate::subprocess::run_blocking(|| {
        claimed
            .driver()
            .wait_ready(startup_ready, startup_timeout)
            .context("waiting for Environment startup readiness failed")?;
        provision_launched(
            &claimed,
            package.as_ref(),
            purpose,
            &provisioning.setup_commands,
        )
        .context("provisioning the Environment failed")
    });
    if let Err(error) = init_result {
        return claimed.abort_launch(error, keep_on_failure).await;
    }

    let id = claimed.environment().id();
    let registered = registry
        .get(&id)
        .await?
        .with_context(|| format!("launched Environment {id} missing from registry"))?;
    let assessed = assess_environment(&registry, &registered, &config.driver).await?;
    let info = EnvironmentInfo::from_assessed(&registered, &assessed);

    if args.wait {
        emit_launch_info(&info, started.elapsed(), args.json, true)?;
        let _ = std::io::stdout().flush();
        wait_until_released().await;
        claimed
            .complete()
            .await
            .context("cleaning up the Environment after --wait failed")?;
    } else {
        claimed
            .complete()
            .await
            .context("releasing the Environment failed")?;
        // Re-read after releasing ownership so owner_pid reflects the final state.
        let registered = registry.get(&id).await?;
        let final_info = match registered {
            Some(row) => {
                let assessed = assess_environment(&registry, &row, &config.driver).await?;
                EnvironmentInfo::from_assessed(&row, &assessed)
            }
            None => info,
        };
        emit_launch_info(&final_info, started.elapsed(), args.json, false)?;
        return Ok(final_info);
    }

    Ok(info)
}

pub(super) fn provision_launched(
    claimed: &ClaimedEnvironment<'_>,
    package: Option<&SourcePackage>,
    purpose: EnvironmentPurpose,
    setup_commands: &[String],
) -> anyhow::Result<()> {
    let environment = claimed.environment();
    let work_dir = environment.work_dir();

    let mut packages: Vec<String> = Vec::new();
    let mut build_relations = None;

    match purpose {
        EnvironmentPurpose::None => {}
        EnvironmentPurpose::Build => {
            packages.push("build-essential".to_string());
            if let Some(pkg) = package {
                let control = pkg
                    .control()
                    .context("reading debian/control for build dependencies failed")?;
                if control.needs_gain_root() {
                    packages.push("fakeroot".to_string());
                }
                build_relations = Some(control.build_relations(BuildScope::Full));
            }
        }
        EnvironmentPurpose::Test => {
            packages.extend(["autopkgtest", "autodep8", "fakeroot"].map(String::from));
            if let Some(pkg) = package {
                let control = pkg
                    .control()
                    .context("reading debian/control for test dependencies failed")?;
                let relations = pkg.tests_control()?.install_relations(control);
                if !relations.depends.is_empty() || !relations.conflicts.is_empty() {
                    build_relations = Some(relations);
                }
            }
        }
    }

    for pkg in &claimed.apt().install {
        if !packages.contains(pkg) {
            packages.push(pkg.clone());
        }
    }

    if environment.driver != DriverType::Bare && (!packages.is_empty() || build_relations.is_some())
    {
        crate::output::step("Installing packages in the Environment");
        // For older releases without `apt-get satisfy`, `apt-get build-dep .`
        // expects `debian/control` inside the working directory. Copy it into
        // `work_dir` when needed so build-dep resolution works there too.
        let install_cwd = if build_relations.is_some()
            && !debmagic_common::apt::has_satisfy(&environment.distro)
            && let Some(pkg) = package
            && let Ok(src_dir) = pkg.source_dir()
        {
            let tmp_pkg = environment.temp_dir().join("build-dep-control");
            let dst_debian = tmp_pkg.join("debian");
            std::fs::create_dir_all(&dst_debian)?;
            std::fs::copy(src_dir.join("debian/control"), dst_debian.join("control"))
                .context("staging debian/control for apt-get build-dep failed")?;
            tmp_pkg
        } else {
            work_dir.clone()
        };
        let pkg_refs: Vec<&str> = packages.iter().map(String::as_str).collect();
        let install = crate::apt::Install {
            packages: pkg_refs,
            build_relations,
            profiles: Vec::new(),
        };
        crate::apt::install(
            claimed.driver(),
            &install_cwd,
            &environment.distro,
            &claimed.apt().archives,
            &install,
        )
        .context("installing packages in the Environment failed")?;
    }

    for command in setup_commands {
        let summary = crate::output::summarize_command(command);
        crate::output::step(&format!("Running setup command: {summary}"));
        claimed
            .driver()
            .run_provisioning_checked(&["sh", "-ec", command], &work_dir, true, &[])
            .with_context(|| format!("setup command failed: {summary}"))?;
    }

    Ok(())
}

fn emit_launch_info(
    info: &EnvironmentInfo,
    elapsed: std::time::Duration,
    json: bool,
    waiting: bool,
) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(info)?);
    } else {
        let label = info.name.as_deref().unwrap_or(info.id.as_str());
        let elapsed_str = crate::output::format_duration(elapsed);
        let addr_part = info
            .address
            .as_deref()
            .map(|ip| format!(", {ip}"))
            .unwrap_or_default();
        println!(
            "Ready: '{label}' (id {}, {}, {}{addr_part}) in {elapsed_str}",
            info.id, info.driver, info.distro
        );
        if !waiting {
            println!("Run: debmagic env shell --id {label}");
        }
    }
    Ok(())
}
