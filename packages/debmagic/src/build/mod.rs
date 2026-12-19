use std::{
    io,
    path::Path,
    process::{Command, Stdio},
};

use crate::apt::{self, AptPlan};
use crate::build::source::{source_manifest_path, stage_dir, stage_source_tree};
use crate::build_intent::{BuildIntent, BuildIntentInput, BuildKind, resolve_build_intent};
use crate::driver::{Driver, DriverType, Environment, EnvironmentDriver, EnvironmentPurpose};
use crate::environment::{
    ClaimedEnvironment, CommandCompletion, HostRootPolicy, InvocationKind, RegisteredEnvironment,
    Registry, claim_command, claim_existing_command, resolve_managed_slot,
};
use crate::package::PackageTarget;
use crate::upstream::orig::link_or_copy;
use anyhow::{Context, anyhow};
use debmagic_common::debian::control::BuildScope;
use debmagic_common::debian::source::SourceFormat;
use debmagic_common::package::SourcePackage;

pub mod artifacts;
pub mod source;

pub use source::SourceSyncMode;

struct PlannedBuild {
    environment: Environment,
    existing: Option<RegisteredEnvironment>,
    root_policy: HostRootPolicy,
    incremental: bool,
}

async fn plan_build(
    registry: &Registry,
    intent: &BuildIntent,
    target: &PackageTarget,
) -> anyhow::Result<PlannedBuild> {
    let package = &target.package;
    let (environment, existing) = if let Some(env_ref) = intent.env.as_deref() {
        let registered = registry
            .resolve_reference(env_ref)
            .await?
            .with_context(|| format!("no Environment matching '{env_ref}'"))?;
        (registered.environment.clone(), Some(registered))
    } else {
        let default_env = Environment::new(
            intent.driver,
            package.name(),
            &format!("{}-{}", package.name(), package.version()),
            &intent.source_dir,
            target.distro.clone(),
            intent.config.driver.persistent,
            EnvironmentPurpose::Build,
            &intent.config.environments_dir,
        );
        let environment = resolve_managed_slot(
            registry,
            &intent.config.driver,
            default_env,
            &intent.config.environments_dir,
        )
        .await?;
        (environment, None)
    };

    // An incremental sync needs a manifest from a previous build of the same
    // kind and the matching package tree; without both the tree is reset so no
    // stale files leak into the build. A source build shares the Environment
    // with the binary tree, so only its own stage dir is restaged.
    let target_stage_dir = stage_dir(&environment, package, intent.kind);
    let manifest = source_manifest_path(&environment, intent.kind);
    let incremental = intent.config.incremental && manifest.is_file() && target_stage_dir.is_dir();
    let root_policy = if incremental {
        HostRootPolicy::Keep
    } else if intent.kind.is_source() {
        HostRootPolicy::ResetStage {
            stage_dir: target_stage_dir,
        }
    } else {
        HostRootPolicy::Reset
    };
    Ok(PlannedBuild {
        environment,
        existing,
        root_policy,
        incremental,
    })
}

/// Whether an incremental sync must first unapply quilt patches in the
/// build tree: only `3.0 (quilt)` manages patches through `.pc`, and no
/// `.pc` means none are applied.
fn needs_quilt_unapply(source_format: SourceFormat, staged_source_dir: &Path) -> bool {
    source_format == SourceFormat::Quilt && staged_source_dir.join(".pc").exists()
}

/// Unapply quilt patches a previous build or shell session left in the
/// build tree, before the incremental sync overwrites the patched files
/// with pristine worktree contents — `.pc` would still record the patches
/// as applied, making the next source build abort on "unexpected upstream
/// changes" (or a binary build silently compile unpatched sources).
/// `dpkg-source --after-build --unapply-patches` restores the pre-patch
/// state from the `.pc` backups and removes the quilt db entirely.
async fn unapply_quilt_patches(
    driver: &Driver,
    environment: &Environment,
    kind: BuildKind,
    package: &SourcePackage,
) -> anyhow::Result<()> {
    let staged_source_dir = stage_dir(environment, package, kind);
    if !needs_quilt_unapply(package.source_format(), &staged_source_dir) {
        return Ok(());
    }
    driver
        .run_command_checked(
            &["dpkg-source", "--after-build", "--unapply-patches", "."],
            &staged_source_dir,
            false,
            &[],
        )
        .await
        .context("failed to unapply quilt patches left in the build tree")
}

fn deb_build_options(existing: Option<&str>, build_debug_symbols: bool, run_test: bool) -> String {
    let mut options = existing
        .unwrap_or_default()
        .split_whitespace()
        .filter(|option| *option != "noautodbgsym" && *option != "nocheck")
        .collect::<Vec<_>>();
    if !build_debug_symbols {
        options.push("noautodbgsym");
    }
    if !run_test {
        options.push("nocheck");
    }
    options.join(" ")
}

/// Everything needed to run one package build.
/// Structured machine-readable report emitted by `debmagic build --json`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BuildReport {
    pub package: String,
    pub version: String,
    pub kind: String,
    pub distro: String,
    pub driver: String,
    pub changes_path: std::path::PathBuf,
    pub artifacts: Vec<std::path::PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
}

/// Output returned by [`run_build`] alongside the exported `.changes` path.
struct BuildOutput {
    changes_path: std::path::PathBuf,
    environment_id: Option<String>,
}

/// Collect artifact paths listed in `changes_path`'s `Files` section.
fn changes_artifact_paths(changes_path: &Path) -> Vec<std::path::PathBuf> {
    let parent = changes_path.parent().unwrap_or_else(|| Path::new("."));
    let Ok(changes) = debian_control::lossless::changes::Changes::from_file(changes_path) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in changes.files().into_iter().flatten() {
        let p = parent.join(entry.filename);
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

struct BuildRequest<'a> {
    intent: &'a BuildIntent,
    target: &'a PackageTarget,
    apt: &'a AptPlan,
}

/// Shared build orchestration: claim the Environment, run `build_commands`
/// in it, export the artifacts to the output dir, and sign them if requested.
/// Recording, the failure shell, and finish belong to [`claim_command`].
async fn run_build<F>(request: &BuildRequest<'_>, build_commands: F) -> anyhow::Result<BuildOutput>
where
    F: AsyncFnOnce(&ClaimedEnvironment<'_>) -> anyhow::Result<()>,
{
    let sign = &request.intent.config.sign;
    let registry = Registry::open_default_or_ephemeral().await?;

    let package = &request.target.package;
    crate::output::stage(&format!(
        "Preparing build environment for {} {}",
        package.name(),
        package.version()
    ));
    let planned = plan_build(&registry, request.intent, request.target).await?;
    let build_kind = request.intent.kind;
    let version = package.version().to_string();

    let stage = async |environment: &Environment, driver: Option<&Driver>| {
        crate::output_dir::create(&request.intent.output_dir)
            .context("failed to create output directory")?;
        if planned.incremental
            && let Some(driver) = driver
        {
            unapply_quilt_patches(driver, environment, build_kind, package).await?;
        }
        crate::output::step("Staging source tree");
        stage_source_tree(
            environment,
            build_kind,
            package,
            request.intent.config.source_sync_mode,
            request.intent.config.incremental,
            &request.intent.output_dir,
        )
    };
    let run_fn = async |claimed: &ClaimedEnvironment<'_>| {
        let built = build_commands(claimed).await;
        let shell_worthy = built.is_err();
        let result = built.and_then(|()| {
            let environment = claimed.environment();
            crate::output::stage(&format!(
                "Exporting artifacts to {}",
                request.intent.output_dir.display()
            ));
            let changes_file = artifacts::export_build_artifacts(
                &environment.work_dir(),
                &request.intent.output_dir,
                build_kind,
            )?;
            if sign.source.is_enabled() {
                let package = format!("{}-{}", package.name(), package.version());
                crate::output::stage(&format!("Signing {package}"));
                // one notification for both: the build is done when
                // the key wants a touch
                let config = &request.intent.config;
                let notice = if config.build_notify() {
                    Some(crate::output::Notice::new(
                        "debmagic: build finished, signing",
                        &format!("touch your key to sign {package}"),
                    ))
                } else {
                    config
                        .sign_notify()
                        .then(|| crate::sign::sign_notice(&package))
                };
                crate::sign::sign_file(&changes_file, sign, sign.source, notice.as_ref())?;
            }
            let kept_env_id = if planned.existing.is_some()
                || environment.persistence == crate::driver::Persistence::Always
            {
                Some(environment.id())
            } else {
                None
            };
            Ok(BuildOutput {
                changes_path: changes_file,
                environment_id: kept_env_id,
            })
        });
        let success = result.is_ok();
        let changes_path = match (&result, build_kind) {
            (Ok(out), BuildKind::Binary) => Some(out.changes_path.clone()),
            _ => None,
        };
        let (value, failure_lines) = match result {
            Ok(out) => (Ok(out), Vec::new()),
            Err(error) => {
                let failure_lines = vec![format!("Build failed: {error}")];
                (Err(error), failure_lines)
            }
        };
        Ok(CommandCompletion {
            value,
            success,
            shell_worthy,
            finish_error_fails_command: success,
            changes_path,
            failure_lines,
        })
    };

    if let Some(existing) = &planned.existing {
        claim_existing_command(
            &registry,
            existing,
            &request.intent.config.driver,
            request.apt,
            planned.root_policy,
            stage,
            &request.intent.source_dir,
            package.name(),
            InvocationKind::Build(build_kind),
            &version,
            run_fn,
        )
        .await
    } else {
        claim_command(
            &registry,
            planned.environment,
            &request.intent.config.driver,
            request.apt,
            &request.intent.driver_overrides,
            planned.root_policy,
            stage,
            InvocationKind::Build(build_kind),
            &version,
            run_fn,
        )
        .await
    }
}

async fn build_binary_package_with_output(
    intent: &BuildIntent,
    target: &PackageTarget,
    apt: &AptPlan,
    changes_options: &[String],
    quiet_stdout: bool,
) -> anyhow::Result<BuildOutput> {
    let request = BuildRequest {
        intent,
        target,
        apt,
    };
    run_build(&request, async |claimed| {
        crate::output::stage("Building binary package(s)");
        let staged_source_dir =
            stage_dir(claimed.environment(), &target.package, BuildKind::Binary);
        let profiles = build_profiles(
            std::env::var("DEB_BUILD_PROFILES").ok().as_deref(),
            intent.config.run_test,
        );
        // build-essential is an implicit build dependency
        let mut packages: Vec<&str> = vec!["build-essential"];
        packages.extend(gain_root_package(target)?);
        for extra in &claimed.apt().install {
            if !packages.contains(&extra.as_str()) {
                packages.push(extra.as_str());
            }
        }
        install_packages(
            claimed,
            target,
            BuildKind::Binary,
            packages,
            Some(BuildScope::Full),
            &profiles,
        )
        .await?;
        let inherited_options = std::env::var("DEB_BUILD_OPTIONS").ok();
        let options = deb_build_options(
            inherited_options.as_deref(),
            intent.config.build_debug_symbols,
            intent.config.run_test,
        );
        let profiles = profiles.join(" ");
        let mut env_add = vec![("DEB_BUILD_OPTIONS", options.as_str())];
        if !profiles.is_empty() {
            env_add.push(("DEB_BUILD_PROFILES", &profiles));
        }
        if let Some(variant) = intent.config.host_arch_variant.as_deref() {
            env_add.push(("DEB_HOST_ARCH_VARIANT", variant));
        }
        let mut dpkg_buildpackage_args: Vec<String> = vec![
            "dpkg-buildpackage".into(),
            "-us".into(),
            "-uc".into(),
            "-ui".into(),
        ];
        if !intent.config.clean {
            // Non-incremental builds already stage a clean source tree, while
            // incremental builds preserve their outputs intentionally.
            dpkg_buildpackage_args.push("-nc".into());
        }
        for option in changes_options {
            dpkg_buildpackage_args.push(format!("--changes-option={option}"));
        }
        dpkg_buildpackage_args.push("-b".into());
        let dpkg_buildpackage_args: Vec<&str> =
            dpkg_buildpackage_args.iter().map(String::as_str).collect();
        let capture = if quiet_stdout {
            crate::subprocess::Capture::ToStderr
        } else {
            crate::subprocess::Capture::None
        };
        let res = claimed
            .driver()
            .run_command(
                &dpkg_buildpackage_args,
                &staged_source_dir,
                crate::driver::CommandOptions {
                    requires_root: false,
                    env_add: &env_add,
                    capture,
                    ..Default::default()
                },
            )
            .await?;
        if res.exit_code != 0 {
            anyhow::bail!("Command failed with exit code: {}", res.exit_code);
        }
        Ok(())
    })
    .await
}

pub async fn build_binary_package(
    intent: &BuildIntent,
    target: &PackageTarget,
    apt: &AptPlan,
    changes_options: &[String],
) -> anyhow::Result<std::path::PathBuf> {
    Ok(
        build_binary_package_with_output(intent, target, apt, changes_options, false)
            .await?
            .changes_path,
    )
}

/// `fakeroot` if `dpkg-buildpackage` will demand it for this package. It is
/// only recommended by dpkg-dev, which `apt-get build-dep` doesn't pull in.
fn gain_root_package(target: &PackageTarget) -> anyhow::Result<Option<&'static str>> {
    Ok(target
        .package
        .control()
        .context("checking Rules-Requires-Root failed")?
        .needs_gain_root()
        .then_some("fakeroot"))
}

/// Install `packages` and, for `scope`, the build relations of the staged
/// source tree, evaluated with `profiles`.
async fn install_packages(
    claimed: &ClaimedEnvironment<'_>,
    target: &PackageTarget,
    kind: BuildKind,
    packages: Vec<&str>,
    scope: Option<BuildScope>,
    profiles: &[String],
) -> anyhow::Result<()> {
    let build_relations = scope
        .map(|scope| {
            anyhow::Ok(
                target
                    .package
                    .control()
                    .context("reading the build dependencies failed")?
                    .build_relations(scope),
            )
        })
        .transpose()?;
    let install = apt::Install {
        packages,
        build_relations,
        profiles: profiles.to_vec(),
    };
    let environment = claimed.environment();
    let archives = &claimed.apt().archives;
    let staged_source_dir = stage_dir(environment, &target.package, kind);
    apt::install(
        claimed.driver(),
        &staged_source_dir,
        &environment.distro,
        archives,
        &install,
    )
    .await
    .context("installing the build dependencies failed")
}

/// The build profiles from `inherited` (`DEB_BUILD_PROFILES`), plus
/// `nocheck` when tests don't run, so test-only build dependencies are
/// skipped.
fn build_profiles(inherited: Option<&str>, run_test: bool) -> Vec<String> {
    let mut profiles: Vec<String> = inherited
        .unwrap_or_default()
        .split_whitespace()
        .filter(|profile| *profile != "nocheck")
        .map(str::to_string)
        .collect();
    if !run_test {
        profiles.push("nocheck".to_string());
    }
    profiles
}

/// Confirm `cmd` is on `PATH`, failing with an actionable message (rather
/// than a raw "command not found") if it isn't.
fn check_command_available(cmd: &str, install_hint: &str) -> anyhow::Result<()> {
    match Command::new(cmd)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(anyhow!("{cmd} not found on PATH. {install_hint}"))
        }
        Err(e) => Err(e).with_context(|| format!("failed to check for {cmd}")),
    }
}

fn check_dpkg_buildpackage_available() -> anyhow::Result<()> {
    check_command_available(
        "dpkg-buildpackage",
        "It's part of dpkg-dev; install it, or pass --driver lxd/incus/docker to build inside a Debian-ish container instead.",
    )
}

/// Build a `.dsc` + tarball + `.buildinfo` + `.changes` source package.
///
/// If `config.clean` is set, build-dependencies are installed before
/// `dpkg-buildpackage` runs `debian/rules clean` once.
/// `changes_options` are extra `--changes-option=...` arguments passed
/// to `dpkg-buildpackage` verbatim, e.g.
/// `--changes-option=-DVcs-Git=https://...` for git-ubuntu's
/// upload/git correlation.
async fn build_source_package_with_output(
    intent: &BuildIntent,
    target: &PackageTarget,
    apt: &AptPlan,
    changes_options: &[String],
    include_orig: bool,
    quiet_stdout: bool,
) -> anyhow::Result<BuildOutput> {
    if intent.driver == DriverType::Bare {
        check_dpkg_buildpackage_available()?;
    }

    // dpkg-source looks for the orig tarball in the parent of the source
    // dir it builds, which inside the environment is the work dir. The
    // output dir is where `upstream switch` puts it and where the source
    // artifacts land anyway, so fetch into it and stage from there.
    let name = target.package.name();
    let upstream_version = target.package.version().upstream_version();
    crate::output_dir::create(&intent.output_dir)?;
    let orig_tarball = crate::upstream::orig::fetch_orig_tarball(
        &intent.config.orig_tarball,
        &target.package,
        &intent.output_dir,
    )
    .await
    .with_context(|| format!("fetching the orig tarball for {name} {upstream_version} failed"))?;
    if orig_tarball.is_none() && target.package.source_format() == SourceFormat::Quilt {
        anyhow::bail!(
            "no orig tarball for {name} {upstream_version} in {}, the source tree's parent dir or the distro archives; \
             run 'debmagic upstream switch {upstream_version}' or place it in one of those dirs",
            intent.output_dir.display()
        );
    }
    let mut orig_tarballs: Vec<std::path::PathBuf> = orig_tarball.into_iter().collect();
    if !target.package.is_native() {
        // dpkg-source picks up component origs next to the main one;
        // without them their subdirs become unrepresentable changes
        let components =
            crate::upstream::orig::mut_components(&target.package).unwrap_or_else(|error| {
                eprintln!("debmagic: warning: ignoring MUT components: {error:#}");
                Vec::new()
            });
        for component in components {
            let tarball = crate::upstream::orig::fetch_orig_tarball_for_version(
                &intent.config.orig_tarball,
                &target.package,
                &intent.output_dir,
                upstream_version,
                Some(&component),
            )
            .await
            .with_context(|| {
                format!("fetching the orig tarball of component {component} for {name} {upstream_version} failed")
            })?
            .with_context(|| {
                format!(
                    "no orig tarball of component {component} for {name} {upstream_version} in {}, the source tree's parent dir or the distro archives; \
                     run 'debmagic upstream fetch' or place it in one of those dirs",
                    intent.output_dir.display()
                )
            })?;
            orig_tarballs.push(tarball);
        }
    }

    let request = BuildRequest {
        intent,
        target,
        apt,
    };
    run_build(&request, async |claimed| {
        crate::output::stage("Building source package");
        let staged_source_dir = stage_dir(claimed.environment(), &target.package, BuildKind::Source);
        for tarball in &orig_tarballs {
            // the work dir is the staged source dir's parent, which is where
            // dpkg-source looks for the tarballs
            let destination = claimed.environment().work_dir().join(
                tarball
                    .file_name()
                    .expect("orig tarball has a file name"),
            );
            link_or_copy(tarball, &destination).with_context(|| {
                format!(
                    "staging {} into the build environment failed",
                    tarball.display()
                )
            })?;
        }
        // dpkg-buildpackage looks for the gain-root command even for -S
        let packages = gain_root_package(target)?.into_iter().collect();
        let scope = intent.config.clean.then_some(BuildScope::Clean);
        install_packages(claimed, target, BuildKind::Source, packages, scope, &[]).await?;
        let mut args: Vec<String> = vec![
            "dpkg-buildpackage".into(),
            "-S".into(),
            "-d".into(),
            "-us".into(),
            "-uc".into(),
            "-ui".into(),
        ];
        if !intent.config.clean {
            args.push("-nc".into());
        }
        // -sa/-sd decide whether the .changes references the orig tarball
        args.push(if include_orig {
            "-sa".into()
        } else {
            "-sd".into()
        });
        for option in changes_options {
            args.push(format!("--changes-option={option}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let capture = if quiet_stdout {
            crate::subprocess::Capture::ToStderr
        } else {
            crate::subprocess::Capture::None
        };
        let result = claimed
            .driver()
            .run_command(
                &args,
                &staged_source_dir,
                crate::driver::CommandOptions {
                    requires_root: false,
                    capture,
                    ..Default::default()
                },
            )
            .await
            .and_then(|res| {
                if res.exit_code == 0 {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "Command failed with exit code: {}",
                        res.exit_code
                    )))
                }
            });
        if result.is_err()
            && needs_quilt_unapply(target.package.source_format(), &staged_source_dir)
        {
            eprintln!(
                "debmagic: hint: debian/patches are still applied in the build tree; the next incremental build unapplies them before syncing sources"
            );
        }
        result?;
        Ok(())
    })
    .await
    .context("failed to build source package")
}

pub async fn build_source_package(
    intent: &BuildIntent,
    target: &PackageTarget,
    apt: &AptPlan,
    changes_options: &[String],
    include_orig: bool,
) -> anyhow::Result<std::path::PathBuf> {
    Ok(
        build_source_package_with_output(intent, target, apt, changes_options, include_orig, false)
            .await?
            .changes_path,
    )
}

/// Inputs for the `debmagic build` command: the resolved
/// intent plus the flags that don't belong in the config.
#[derive(Debug, Clone)]
pub struct BuildCommand {
    pub intent: BuildIntentInput,
    /// `--distro` override; the changelog's single distro when unset.
    pub distro: Option<String>,
    /// `--include-orig` (source builds only).
    pub include_orig: Option<crate::upload::orig::IncludeOrig>,
    /// `--bare-ignore-release`: with the bare driver, build even though
    /// the target distro differs from the host's os-release.
    pub bare_ignore_release: bool,
    /// Extra `--changes-option=...` values passed to dpkg-buildpackage.
    pub changes_options: Vec<String>,
    /// `--upload <target>`: after building (and signing, if enabled),
    /// upload the resulting `.changes` to this target.
    pub upload: Option<String>,
    /// `--json`: emit a machine-readable JSON build report on stdout.
    pub json: bool,
}

/// Run the `debmagic build` command: resolve the intent and target,
/// build the binary or source package, and upload the result when
/// `--upload` was passed.
pub async fn build(command: BuildCommand) -> anyhow::Result<()> {
    let mut intent = resolve_build_intent(command.intent.clone())?;
    let existing_env = if let Some(env_ref) = intent.env.as_deref() {
        let registry = Registry::open_default_if_exists()
            .await?
            .with_context(|| format!("no Environment matching '{env_ref}'"))?;
        let registered = crate::environment::resolve_existing_env_for_command(
            &registry,
            env_ref,
            command.intent.driver,
            command.distro.as_deref(),
            &command.intent.driver_overrides,
            &command.intent.apt_overrides,
        )
        .await?;
        intent.driver = registered.environment.driver;
        Some(registered)
    } else {
        None
    };

    let target = if let Some(registered) = existing_env {
        let package = crate::package::load_package(&intent.source_dir)
            .context("failed to read package metadata")?;
        PackageTarget {
            package,
            distro: registered.environment.distro,
        }
    } else {
        let distros = crate::distro_info::load()
            .await
            .context("loading the Debian and Ubuntu releases failed")?;
        crate::package::resolve_package_target(
            &intent.source_dir,
            command.distro.as_deref(),
            &distros,
            crate::package::distro_resolve_mode_for_driver(
                intent.driver,
                &intent.config.driver.docker.base_images,
                &intent.config.driver.lxd.base_images,
            ),
        )
        .context("failed to determine package target")?
    };
    let apt = intent
        .config
        .apt
        .plan(&target.distro, &intent.config.sign)
        .await
        .context("resolving the apt archives failed")?;

    let package = format!("{} {}", target.package.name(), target.package.version());
    let notify = intent.config.build_notify();
    let result = build_and_upload(&intent, target, &apt, &command).await;
    // a signed build already notified when signing started
    let notified = result.is_ok() && intent.config.sign.source.is_enabled();
    if notify && !notified {
        let summary = match &result {
            Ok(()) => "debmagic: build finished",
            Err(_) => "debmagic: build failed",
        };
        crate::output::notify_send_bell(summary, &package);
    }
    result
}

async fn build_and_upload(
    intent: &BuildIntent,
    target: PackageTarget,
    apt: &AptPlan,
    command: &BuildCommand,
) -> anyhow::Result<()> {
    let package_name = target.package.name().to_string();
    let package_version = target.package.version().to_string();
    let upstream_version = target.package.version().upstream_version().to_string();
    let (build_output, distro_codename) = if intent.kind.is_source() {
        let include_orig = match command.include_orig {
            Some(mode) => crate::upload::orig::decide_orig_upload(mode, &intent.source_dir)?,
            None => true,
        };
        let distro = target.distro.codename.clone();
        let out = build_source_package_with_output(
            intent,
            &target,
            apt,
            &command.changes_options,
            include_orig,
            command.json,
        )
        .await
        .context("Building the source package failed")?;
        (out, distro)
    } else {
        let mut target = target;
        if intent.driver == DriverType::Bare && !command.bare_ignore_release {
            target.distro = crate::package::validate_bare_host_target(
                &target.distro,
                Path::new("/etc/os-release"),
            )
            .context("host's /etc/os-release does not match the build target distro")?;
        }
        let distro = target.distro.codename.clone();
        let out = build_binary_package_with_output(
            intent,
            &target,
            apt,
            &command.changes_options,
            command.json,
        )
        .await
        .context("Building the package failed")?;
        (out, distro)
    };
    let changes_file = build_output.changes_path;

    if let Some(spec) = &command.upload {
        let upload_target = crate::upload::resolve_target(spec, Some(&intent.config.upload))?;
        crate::output::stage(&format!("Uploading to {spec}"));
        crate::upload::upload_changes(
            &upload_target,
            spec,
            &changes_file,
            false,
            false,
            Some(upstream_version.as_str()),
        )
        .with_context(|| {
            format!(
                "uploading {} to target '{spec}' failed",
                changes_file.display()
            )
        })?;
    }

    if command.json {
        let kind = if intent.kind.is_source() {
            "source"
        } else {
            "binary"
        };
        let report = BuildReport {
            package: package_name,
            version: package_version,
            kind: kind.to_string(),
            distro: distro_codename,
            driver: intent.driver.as_str().to_string(),
            artifacts: changes_artifact_paths(&changes_file),
            changes_path: changes_file,
            environment_id: build_output.environment_id,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quilt_unapply_needed_only_for_quilt_with_applied_patches() {
        let _dir_tmp = tempfile::Builder::new()
            .prefix("debmagic-quilt-")
            .tempdir()
            .unwrap();
        let dir = _dir_tmp.path().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!needs_quilt_unapply(SourceFormat::Quilt, &dir));
        std::fs::create_dir_all(dir.join(".pc")).unwrap();
        assert!(needs_quilt_unapply(SourceFormat::Quilt, &dir));
        assert!(!needs_quilt_unapply(SourceFormat::Native, &dir));
        assert!(!needs_quilt_unapply(SourceFormat::V1, &dir));
    }

    #[test]
    fn debug_symbol_option_preserves_other_build_options() {
        assert_eq!(
            deb_build_options(Some("nocheck parallel=8"), false, true),
            "parallel=8 noautodbgsym"
        );
        assert_eq!(
            deb_build_options(Some("nocheck noautodbgsym parallel=8"), true, true),
            "parallel=8"
        );
    }

    #[test]
    fn run_test_option_adds_nocheck() {
        assert_eq!(
            deb_build_options(None, false, false),
            "noautodbgsym nocheck"
        );
        assert_eq!(
            deb_build_options(Some("parallel=8"), true, false),
            "parallel=8 nocheck"
        );
        assert_eq!(
            deb_build_options(Some("nocheck parallel=8"), true, true),
            "parallel=8"
        );
    }

    #[test]
    fn run_test_profile_adds_nocheck() {
        assert_eq!(build_profiles(None, true), Vec::<String>::new());
        assert_eq!(build_profiles(Some("nodoc"), false), ["nodoc", "nocheck"]);
        assert_eq!(build_profiles(Some("nocheck nodoc"), true), ["nodoc"]);
    }
}
