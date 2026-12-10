//! Building, publishing, listing and removing reusable Driver images
//! (`debmagic env publish` and `debmagic env image ...`).

use std::path::Path;

use anyhow::{Context, bail};
use debmagic_common::distro::DistroVersion;
use debmagic_common::package::SourcePackage;

use crate::cli::{EnvImageBuildArgs, EnvProvisionArgs, EnvTargetArgs, LxdArgs};
use crate::config::Config;
use crate::driver::config::DriverOverrides;
use crate::driver::{
    DriverType, Environment, EnvironmentDriver, EnvironmentPurpose, Persistence,
    default_image_name, delete_driver_image, driver_image_exists, list_driver_images,
    resolve_driver,
};
use crate::environment::{
    DestroyWhen, HostRootPolicy, Registry, acquire_environment, claim_and_destroy,
    with_unattached_environment,
};
use crate::package::{load_package, resolve_package_dir};

use super::commands::resolve_target;
use super::launch::{apply_provisioning, provision_launched, resolve_env_distro};

/// If `overrides` selects a `base_image` that does not exist locally yet and
/// matches a configured `[environment.profile.<name>]`, automatically build and
/// publish that profile as a local image (recursively supporting chained
/// `base_image` profiles, with cycle detection).
pub(super) fn ensure_profile_base_image<'a>(
    driver: DriverType,
    config: &'a Config,
    overrides: &'a DriverOverrides,
    visiting: &'a mut Vec<String>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + 'a>> {
    Box::pin(async move {
        if driver == DriverType::Bare {
            return Ok(());
        }
        let Some(image_name) = overrides.base_image_for(driver).map(str::to_string) else {
            return Ok(());
        };
        if !config.environment.profile.contains_key(&image_name) {
            return Ok(());
        }
        let exists = crate::subprocess::run_blocking(|| {
            driver_image_exists(driver, &config.driver, overrides, &image_name)
        })?;
        if exists {
            return Ok(());
        }
        if visiting.contains(&image_name) {
            let mut chain = visiting.clone();
            chain.push(image_name);
            bail!(
                "cyclic base_image profile dependency: {}",
                chain.join(" -> ")
            );
        }
        crate::output::stage(&format!(
            "Local image '{image_name}' not found; auto-building from profile '{image_name}'"
        ));
        visiting.push(image_name.clone());
        let build_result = async {
            let mut profile_config = config.clone();
            let provisioning = profile_config.environment.resolve_profiles(
                EnvironmentPurpose::None,
                std::slice::from_ref(&image_name),
                true,
                None,
            )?;
            let mut empty_cli = EnvProvisionArgs::default();
            empty_cli.environment.lxd.project = overrides.lxd.project.clone();
            let mut profile_overrides =
                apply_provisioning(&mut profile_config, &provisioning, &empty_cli, false);
            profile_overrides.skip_base_image_discovery = true;

            ensure_profile_base_image(driver, &profile_config, &profile_overrides, visiting)
                .await?;

            let distro = resolve_env_distro(
                driver,
                &profile_config,
                &profile_overrides,
                None,
                None,
                provisioning.distro.as_deref(),
                &format!("auto-building image from profile '{image_name}'"),
            )
            .await?;

            let _ = build_and_publish_image(
                driver,
                &profile_config,
                &profile_overrides,
                distro,
                EnvironmentPurpose::None,
                None,
                &image_name,
                &provisioning.setup_commands,
                false,
                false,
            )
            .await?;
            Ok(())
        }
        .await;
        visiting.pop();
        build_result
    })
}

/// Provision a temporary standalone builder Environment, snapshot it as
/// `image_name`, and destroy the builder unless `keep` is set. Returns the
/// builder Environment id.
#[allow(clippy::too_many_arguments)]
async fn build_and_publish_image(
    driver: DriverType,
    config: &Config,
    driver_overrides: &DriverOverrides,
    distro: DistroVersion,
    purpose: EnvironmentPurpose,
    package: Option<&SourcePackage>,
    image_name: &str,
    setup_commands: &[String],
    force: bool,
    keep: bool,
) -> anyhow::Result<String> {
    let apt = config
        .apt
        .plan(&distro, &config.sign)
        .await
        .context("resolving the apt archives failed")?;

    // Always use a fresh slot so the temporary builder container never touches
    // any existing standalone Environment. Use Persistence::Always during build
    // because LXD `--ephemeral` containers cannot be stopped for `lxc publish`
    // (stopping deletes them); when `keep` is false we explicitly destroy the
    // temporary builder after publishing.
    let environment = Environment::standalone(
        driver,
        None,
        distro,
        Persistence::Always,
        purpose,
        &config.environments_dir,
    )
    .with_slot(Environment::fresh_slot(), &config.environments_dir);

    let registry = Registry::open(&crate::data_dir::registry_path()?).await?;
    let claimed = acquire_environment(
        &registry,
        environment,
        &config.driver,
        &apt,
        driver_overrides,
        HostRootPolicy::Keep,
        |_, _| Ok(()),
    )
    .await
    .with_context(|| {
        format!("creating temporary builder Environment for image '{image_name}' failed")
    })?;

    let build_result: anyhow::Result<()> = crate::subprocess::run_blocking(|| {
        let (startup_ready, startup_timeout) = super::launch::resolve_startup_ready(&[], config)?;
        claimed
            .driver()
            .wait_ready(startup_ready, startup_timeout)
            .context("waiting for temporary builder Environment startup readiness failed")?;
        provision_launched(&claimed, package, purpose, setup_commands)
            .with_context(|| format!("provisioning image '{image_name}' failed"))?;
        crate::output::step(&format!("Publishing image '{image_name}'"));
        claimed
            .driver()
            .publish_image(image_name, force)
            .with_context(|| format!("publishing image '{image_name}' failed"))?;
        Ok(())
    });

    let builder_id = claimed.environment().id();
    if let Err(error) = build_result {
        return claimed.abort_launch(error, keep).await;
    }

    claimed
        .complete()
        .await
        .context("releasing temporary builder Environment failed")?;
    if !keep {
        claim_and_destroy(
            &registry,
            &config.driver,
            &builder_id,
            DestroyWhen::Reachable,
        )
        .await
        .context("removing temporary builder Environment failed")?;
    }
    Ok(builder_id)
}

/// Snapshot an existing Live Environment into a reusable Driver image.
pub async fn publish_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    image_name: &str,
    force: bool,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    crate::output::stage(&format!(
        "Publishing Environment '{}' as image '{image_name}'",
        registered
            .environment
            .name
            .as_deref()
            .unwrap_or(&registered.environment.id())
    ));
    with_unattached_environment(
        &registry,
        &config.driver,
        &registered,
        "publishing",
        |driver| driver.publish_image(image_name, force),
    )
    .await?;
    println!("Published image '{image_name}'.");
    Ok(())
}

/// Build and publish a reusable Driver image from a temporary Environment.
///
/// - `--kind` defaults to `build` (installs `build-essential`; with
///   `--for-package` also bakes `debian/control` `Build-Depends`). `--kind=test`
///   installs `autopkgtest` (and `debian/tests/control` deps with
///   `--for-package`). `--kind=none` starts from a clean base image.
/// - If `[NAME]` matches a configured `[environment.profile.<NAME>]`, that
///   profile (and its `base_profiles`) is automatically included as the recipe.
/// - If `[NAME]` is omitted, defaults to `debmagic-<distro>-<kind>` (or
///   `debmagic-<pkg>-<distro>-<kind>` with `--for-package`), which `build`,
///   `test`, and `env launch` automatically discover and use.
pub async fn build_image(
    current_dir: &Path,
    config_file: Option<&Path>,
    args: &EnvImageBuildArgs,
) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let purpose = args.kind.unwrap_or(EnvironmentPurpose::Build);

    let (package, mut config) = if args.for_package {
        let dir = resolve_package_dir(current_dir, args.common.source_dir.as_deref())
            .with_context(|| "--for-package requires a Debian source package tree")?;
        let pkg = load_package(&dir).context("reading package metadata failed")?;
        let cfg = Config::load(Some(&dir), config_file)?;
        (Some(pkg), cfg)
    } else {
        (None, Config::load(None, config_file)?)
    };

    let driver = resolve_driver(args.provision.driver, config.driver.default, false)?;
    if driver == DriverType::Bare {
        bail!("building images is not supported by the bare driver");
    }

    // If the positional image name matches a configured profile, treat that
    // profile as the recipe base unless the user already listed it in --profile.
    let mut requested_profiles = Vec::new();
    if let Some(name) = args.name.as_deref()
        && config.environment.profile.contains_key(name)
        && !args.provision.profiles.iter().any(|p| p == name)
    {
        requested_profiles.push(name.to_string());
    }
    requested_profiles.extend(args.provision.profiles.iter().cloned());

    // Mounts are runtime overlays and must never be baked into an image builder.
    let provisioning = config.environment.resolve_profiles(
        purpose,
        &requested_profiles,
        args.provision.no_default_profiles,
        None,
    )?;

    let mut driver_overrides =
        apply_provisioning(&mut config, &provisioning, &args.provision, false);
    driver_overrides.skip_base_image_discovery = true;

    let distro = resolve_env_distro(
        driver,
        &config,
        &driver_overrides,
        package.as_ref(),
        args.provision.distro.as_deref(),
        provisioning.distro.as_deref(),
        "`debmagic env image build`",
    )
    .await?;

    let image_name = args.name.clone().unwrap_or_else(|| {
        default_image_name(&distro, purpose, package.as_ref().map(|p| p.name()))
    });

    let exists = crate::subprocess::run_blocking(|| {
        driver_image_exists(driver, &config.driver, &driver_overrides, &image_name)
    })?;
    if !args.force && exists {
        bail!(
            "image '{image_name}' already exists on driver {}; pass --force to rebuild it",
            driver.as_str()
        );
    }

    // If this image builds on top of another declared profile's base_image,
    // auto-build that parent image first (avoiding self-recursion).
    let mut visiting = vec![image_name.clone()];
    ensure_profile_base_image(driver, &config, &driver_overrides, &mut visiting).await?;

    let mut setup_commands = provisioning.setup_commands;
    setup_commands.extend(args.provision.setup_cmds.iter().cloned());

    crate::output::stage(&format!(
        "Building {} image '{}' ({}, {})",
        purpose.as_str(),
        image_name,
        driver.as_str(),
        distro.codename
    ));

    let codename = distro.codename.clone();
    let builder_id = build_and_publish_image(
        driver,
        &config,
        &driver_overrides,
        distro,
        purpose,
        package.as_ref(),
        &image_name,
        &setup_commands,
        args.force,
        args.keep,
    )
    .await?;

    println!(
        "Built image '{image_name}' ({}, {}, {}) in {}.",
        purpose.as_str(),
        driver.as_str(),
        codename,
        crate::output::format_duration(started.elapsed())
    );
    if args.keep {
        println!("Kept builder Environment {builder_id}.");
    }
    Ok(())
}

/// List local images stored by a Driver.
pub async fn list_images(
    config_file: Option<&Path>,
    driver: Option<DriverType>,
    lxd: &LxdArgs,
    json: bool,
) -> anyhow::Result<()> {
    let config = Config::load(None, config_file)?;
    let driver = resolve_driver(driver, config.driver.default, false)?;
    let mut overrides = DriverOverrides::default();
    overrides.lxd.project = lxd.project.clone();
    let images =
        crate::subprocess::run_blocking(|| list_driver_images(driver, &config.driver, &overrides))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&images)?);
        return Ok(());
    }
    if images.is_empty() {
        println!("No images found on driver {}.", driver.as_str());
        return Ok(());
    }
    let mut rows = vec![["NAME", "FINGERPRINT", "CREATED", "SIZE"].map(String::from)];
    for img in images {
        let size = img
            .size_bytes
            .map(format_size_mib)
            .unwrap_or_else(|| "-".to_string());
        rows.push([
            img.name,
            img.fingerprint.unwrap_or_else(|| "-".to_string()),
            img.created_at.unwrap_or_else(|| "-".to_string()),
            size,
        ]);
    }
    print!("{}", crate::output::table(&rows));
    Ok(())
}

/// Delete a local image from a Driver.
pub async fn remove_image(
    config_file: Option<&Path>,
    name: &str,
    driver: Option<DriverType>,
    lxd: &LxdArgs,
) -> anyhow::Result<()> {
    let config = Config::load(None, config_file)?;
    let driver = resolve_driver(driver, config.driver.default, false)?;
    let mut overrides = DriverOverrides::default();
    overrides.lxd.project = lxd.project.clone();
    crate::subprocess::run_blocking(|| {
        delete_driver_image(driver, &config.driver, &overrides, name)
    })?;
    println!("Removed image '{name}'.");
    Ok(())
}

fn format_size_mib(bytes: u64) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    format!("{mib:.1} MiB")
}
