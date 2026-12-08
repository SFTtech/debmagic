use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use super::autopkgtest_virt::CLEAN_SNAPSHOT_NAME;
use super::intent::TestIntent;
use crate::apt::AptConfig;
use crate::build::artifacts::{copy_changes_artifacts, copy_dir_all};
use crate::build::source::{stage_dir, stage_source_tree};
use crate::build_intent::BuildKind;
use crate::config::ControllerLocation;
use crate::driver::{DriverType, Environment, EnvironmentDriver, EnvironmentPurpose, Persistence};
use crate::driver::{IsolationCapability, config::DriverConfig};
use crate::environment::remote::{ControllerServerOptions, EnvironmentControllerServer};
use crate::environment::{
    ClaimedEnvironment, CommandCompletion, HostRootPolicy, InvocationKind, RecordedInvocation,
    Registry, claim_command, claim_existing_command, prior_binary_invocation, resolve_managed_slot,
};
use crate::package::distro_resolve_mode_for_driver;
use crate::package::load_package;
use anyhow::{Context, anyhow, bail};
use debian_control::lossless::changes::Changes;
use debmagic_common::apt::names_package;
use debmagic_common::distro::{DistroTable, DistroVersion};
use debmagic_common::package::SourcePackage;

/// autopkgtest(1) exit status values (Debian autopkgtest 6.x).
/// Some codes combine categories (e.g. 6 = 4|2); treat them as bitmasks where noted.
pub const AUTOPKGTEST_EXIT_PASS: i32 = 0;
pub const AUTOPKGTEST_EXIT_SKIP: i32 = 2;
pub const AUTOPKGTEST_EXIT_FAIL: i32 = 4;
pub const AUTOPKGTEST_EXIT_NO_TESTS: i32 = 8;
pub const AUTOPKGTEST_EXIT_ERRONEOUS_PKG: i32 = 12;
pub const AUTOPKGTEST_EXIT_TESTBED_FAILURE: i32 = 16;
pub const AUTOPKGTEST_EXIT_OTHER: i32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestOutcome {
    Passed,
    Failed,
    StrictFailure,
}

fn map_autopkgtest_exit(exit_code: i32, strict: bool) -> TestOutcome {
    if exit_code == AUTOPKGTEST_EXIT_PASS {
        return TestOutcome::Passed;
    }
    if exit_code < 0 {
        return TestOutcome::Failed;
    }

    let has_fail = (exit_code & AUTOPKGTEST_EXIT_FAIL) != 0
        || exit_code == AUTOPKGTEST_EXIT_TESTBED_FAILURE
        || exit_code == AUTOPKGTEST_EXIT_OTHER
        || exit_code == AUTOPKGTEST_EXIT_ERRONEOUS_PKG;
    if has_fail {
        return TestOutcome::Failed;
    }

    let has_skip = (exit_code & AUTOPKGTEST_EXIT_SKIP) != 0;
    let has_no_tests = (exit_code & AUTOPKGTEST_EXIT_NO_TESTS) != 0;
    if strict && (has_skip || has_no_tests) {
        return TestOutcome::StrictFailure;
    }

    TestOutcome::Passed
}

/// Resolve an explicit `--distro` override like a build would: built-in
/// suites, plus custom suites declared in the chosen Driver's `base_images`.
fn lookup_distro_override(
    name: &str,
    distros: &DistroTable,
    driver: DriverType,
    driver_config: &DriverConfig,
) -> anyhow::Result<DistroVersion> {
    let mode = distro_resolve_mode_for_driver(
        driver,
        &driver_config.docker.base_images,
        &driver_config.lxd.base_images,
    );
    crate::package::lookup_distro(name, distros, mode)
}

/// Whether any suite in a `.changes` `Distribution` field (space-separated,
/// codenames or aliases like `unstable`) names `distro`.
fn distribution_matches(distribution: &str, distro: &DistroVersion, distros: &DistroTable) -> bool {
    distribution.split_whitespace().any(|suite| {
        suite == distro.codename
            || distros
                .get(suite)
                .is_some_and(|resolved| resolved.codename == distro.codename)
    })
}

/// Point out where the prior binary-build Invocation that supplies the
/// defaults disagrees with what is about to be tested.
fn warn_on_prior_build_mismatch(
    intent: &TestIntent,
    package: &SourcePackage,
    invocation: &RecordedInvocation,
    changes_path: &Path,
    distros: &DistroTable,
) {
    let current_version = package.version().to_string();
    if intent.changes.is_none() && invocation.package_version != current_version {
        eprintln!(
            "Warning: testing {} {} from the last successful binary build; \
             debian/changelog is now at {current_version}",
            package.name(),
            invocation.package_version
        );
    }
    if intent.changes.is_some()
        && intent.distro.is_none()
        && let Ok(changes) = Changes::from_file(changes_path)
        && let Some(distribution) = changes.distribution()
        && !distribution_matches(&distribution, &invocation.distro, distros)
    {
        eprintln!(
            "Warning: {} targets {distribution}, but the test defaults to {} from the \
             prior binary build; pass --distro to override",
            changes_path.display(),
            invocation.distro.codename
        );
    }
}

/// Written into every exported test directory; only directories carrying it
/// are ever replaced, so an unrelated folder next to the `.changes` survives.
const TEST_OUTPUT_MARKER: &str = ".debmagic-test-output";

/// `<dir>/<changes stem>.test` — named after the `.changes` so it cannot
/// clash with a generic folder (e.g. a package's own `test/`) when the
/// output directory is the source tree or its parent.
fn exported_test_dir(changes_path: &Path) -> anyhow::Result<PathBuf> {
    let stem = changes_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| anyhow!("invalid .changes path: {}", changes_path.display()))?;
    let parent = changes_path.parent().unwrap_or_else(|| Path::new("."));
    Ok(parent.join(format!("{stem}.test")))
}

fn ensure_exported_test_dir_replaceable(dir: &Path) -> anyhow::Result<()> {
    if dir.exists() && !dir.join(TEST_OUTPUT_MARKER).is_file() {
        bail!(
            "{} exists but was not written by debmagic; move it away and retry",
            dir.display()
        );
    }
    Ok(())
}

fn replace_exported_test_dir(dir: &Path) -> anyhow::Result<()> {
    ensure_exported_test_dir_replaceable(dir)?;
    if !dir.exists() {
        return Ok(());
    }
    fs::remove_dir_all(dir).with_context(|| format!("failed to remove {}", dir.display()))
}

fn read_autopkgtest_summary(
    exit_code: i32,
    summary_path: &Path,
) -> anyhow::Result<Vec<SummaryEntry>> {
    let summary = match fs::read_to_string(summary_path) {
        Ok(summary) => summary,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to read autopkgtest summary from {}",
                    summary_path.display()
                )
            });
        }
    };
    if !summary.trim().is_empty() {
        eprintln!("autopkgtest summary:");
        for line in summary.lines() {
            eprintln!("  {line}");
        }
    }

    if exit_code == AUTOPKGTEST_EXIT_NO_TESTS {
        eprintln!(
            "WARNING: autopkgtest reported no tests declared or only superficial tests ran (exit code {exit_code})"
        );
    }
    Ok(parse_autopkgtest_summary(&summary))
}

/// Parsed entry from an autopkgtest `summary` file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SummaryEntry {
    pub name: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

/// Parse autopkgtest's `summary` lines (`<name>  <PASS|FAIL|SKIP|FLAKY|BROKEN> [details]`),
/// ignoring non-test banner lines such as `quitting: unexpected error, see log`
/// or `testbed failure: ...`.
pub fn parse_autopkgtest_summary(content: &str) -> Vec<SummaryEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(status) = parts.next() else {
            continue;
        };
        if !matches!(status, "PASS" | "FAIL" | "SKIP" | "FLAKY" | "BROKEN") {
            continue;
        }
        let rest: Vec<&str> = parts.collect();
        let details = (!rest.is_empty()).then(|| rest.join(" "));
        entries.push(SummaryEntry {
            name: name.to_string(),
            status: status.to_string(),
            details,
        });
    }
    entries
}

/// Whether `debian/tests/control` declares any test with `isolation-machine`
/// (filtered to `selected_tests` when non-empty).
pub(crate) fn tests_require_machine_isolation(
    source_dir: &Path,
    selected_tests: &[String],
) -> bool {
    let Ok(content) = fs::read_to_string(source_dir.join("debian/tests/control")) else {
        return false;
    };
    let Ok(paragraphs) = debmagic_common::debian::deb822::parse(&content).into_result() else {
        return false;
    };
    let mut command_idx = 0usize;
    for paragraph in paragraphs {
        let restrictions: Vec<&str> = paragraph
            .get("Restrictions")
            .map(|r| {
                r.split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let needs_machine = restrictions.contains(&"isolation-machine");

        let mut names: Vec<String> = Vec::new();
        if let Some(tests) = paragraph.get("Tests") {
            names.extend(
                tests
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            );
        } else if paragraph.get("Test-Command").is_some() {
            command_idx += 1;
            let explicit = paragraph.get("Features").and_then(|f| {
                f.split(|c: char| c == ',' || c.is_whitespace())
                    .find_map(|tok| tok.strip_prefix("test-name="))
                    .map(str::to_string)
            });
            names.push(explicit.unwrap_or_else(|| format!("command{command_idx}")));
        }

        if !needs_machine {
            continue;
        }
        if selected_tests.is_empty()
            || names
                .iter()
                .any(|name| selected_tests.iter().any(|sel| sel == name))
        {
            return true;
        }
    }
    false
}

/// Extract a direct reproduction hint from `debian/tests/control` for a failed
/// test name (`Test-Command:` or `debian/tests/<name>`).
fn direct_test_hint(source_dir: &Path, test_name: &str) -> Option<String> {
    let control_path = source_dir.join("debian/tests/control");
    let content = fs::read_to_string(&control_path).ok()?;
    let paragraphs = debmagic_common::debian::deb822::parse(&content)
        .into_result()
        .ok()?;
    let mut command_idx = 0usize;
    for paragraph in paragraphs {
        if let Some(tests) = paragraph.get("Tests") {
            let found = tests
                .split(|c: char| c == ',' || c.is_whitespace())
                .any(|name| name == test_name);
            if found {
                let dir = paragraph
                    .get("Tests-Directory")
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .unwrap_or("debian/tests");
                return Some(format!("{dir}/{test_name}"));
            }
        } else if let Some(cmd) = paragraph.get("Test-Command") {
            command_idx += 1;
            let explicit_name = paragraph.get("Features").and_then(|f| {
                f.split(|c: char| c == ',' || c.is_whitespace())
                    .find_map(|tok| tok.strip_prefix("test-name="))
            });
            let expected = explicit_name
                .map(str::to_string)
                .unwrap_or_else(|| format!("command{command_idx}"));
            if expected == test_name {
                return Some(cmd.trim().to_string());
            }
        }
    }
    None
}

fn find_in_path(name: &Path) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Resolve the host `autopkgtest` launch command (`test.launch_command`) and
/// verify it is executable on the host, returning an actionable error if absent.
fn resolve_host_launch_command(
    launch_command: &str,
    needs_local_binary_index: bool,
) -> anyhow::Result<PathBuf> {
    if launch_command.starts_with("mount:") {
        bail!(
            "'mount:...' in test.launch_command / --launch-command is only valid with \
             --controller-location=isolated"
        );
    }
    let expanded = if let Some(rest) = launch_command.strip_prefix("~/") {
        dirs::home_dir()
            .context("cannot expand ~ in launch_command")?
            .join(rest)
    } else {
        PathBuf::from(launch_command)
    };
    let resolved = if expanded.components().count() > 1 {
        if expanded.is_file() {
            expanded
        } else {
            bail!(
                "autopkgtest command '{}' not found on the host.\n\
                 Either:\n\
                 - fix --launch-command / test.launch_command,\n\
                 - install autopkgtest on the host or clone https://salsa.debian.org/ci-team/autopkgtest.git and point test.launch_command at its runner/autopkgtest,\n\
                 - run with --controller-location=isolated (or `debmagic config set --global test.controller_location isolated`), or\n\
                 - run with --controller-location=in-testbed",
                expanded.display()
            );
        }
    } else if let Some(found) = find_in_path(&expanded) {
        found
    } else {
        bail!(
            "autopkgtest ('{launch_command}') is not installed on the host.\n\
             Either:\n\
             - install autopkgtest on the host, or clone https://salsa.debian.org/ci-team/autopkgtest.git and set `test.launch_command = \"/path/to/autopkgtest/runner/autopkgtest\"`,\n\
             - use a sibling controller container: `--controller-location=isolated` (or `debmagic config set --global test.controller_location isolated`), or\n\
             - run inside the testbed: `--controller-location=in-testbed`"
        );
    };
    if needs_local_binary_index && find_in_path(Path::new("apt-ftparchive")).is_none() {
        bail!(
            "host `autopkgtest` requires `apt-ftparchive` (from `apt-utils`) on the host \
             to index locally built .deb packages, but it was not found in PATH.\n\
             Use `--controller-location=isolated` (or `debmagic config set --global test.controller_location isolated`) \
             or `--controller-location=in-testbed` instead."
        );
    }
    Ok(resolved)
}

/// Append common autopkgtest options shared across all controller locations.
fn push_common_autopkgtest_args(
    args: &mut Vec<String>,
    intent: &TestIntent,
    output_dir: &str,
    summary_path: &str,
) {
    args.push("-B".to_string());
    args.push("--no-auto-control".to_string());
    args.push(format!("--output-dir={output_dir}"));
    args.push(format!("--summary={summary_path}"));
    for name in &intent.test_names {
        args.push(format!("--test-name={name}"));
    }
    if intent.shell_fail {
        args.push("--shell-fail".to_string());
    }
    if intent.shell {
        args.push("--shell".to_string());
    }
    args.extend(intent.extra_args.iter().cloned());
}

fn build_failure_lines(
    source_dir: &Path,
    exit_code: i32,
    summary_entries: &[SummaryEntry],
    exported_test_dir: &Path,
    reverted_after_failure: bool,
) -> Vec<String> {
    let mut lines = vec![
        format!("Tests failed (autopkgtest exit code {exit_code})."),
        format!("Test logs: {}", exported_test_dir.display()),
    ];
    let failed: Vec<&SummaryEntry> = summary_entries
        .iter()
        .filter(|e| e.status == "FAIL")
        .collect();
    if let Some(first_fail) = failed.first() {
        if reverted_after_failure {
            lines.push(format!(
                "Note: later tests ran after '{}' failed; rerun with `--test-name {}` or `--shell-fail` to inspect its exact state.",
                first_fail.name, first_fail.name
            ));
        }
        if let Some(cmd) = direct_test_hint(source_dir, &first_fail.name) {
            lines.push(format!(
                "To re-run '{}' directly inside the shell: {cmd}",
                first_fail.name
            ));
        }
    }
    lines
}

/// Whether another test executed after the last failing test (meaning a
/// `revert` may have reset the testbed since that failure).
fn later_test_ran_after_failure(entries: &[SummaryEntry]) -> bool {
    let Some(last_fail_idx) = entries.iter().rposition(|e| e.status == "FAIL") else {
        return false;
    };
    last_fail_idx + 1 < entries.len()
}

/// autopkgtest(1) `--ignore-restrictions` for this IsolationCapability and
/// every rung below it.
///
/// virt-null cannot advertise isolation via `--fake-capability`: it always
/// sets a host downtmp prefix, and autopkgtest 5.49+ asserts that
/// isolation-container/machine and downtmp-host are mutually exclusive
/// (testbed failure, exit 16). Ignoring only the rungs this Environment
/// actually provides is the same honesty rule: isolation-container tests
/// run on Docker/LXD/Incus and still skip on Bare; isolation-machine runs
/// on LXD/Incus VMs.
fn autopkgtest_isolation_args(
    isolation: IsolationCapability,
    extra_capabilities: &[String],
) -> Vec<String> {
    let mut ignored: Vec<String> = match isolation {
        IsolationCapability::None => Vec::new(),
        IsolationCapability::Container => vec!["isolation-container".to_string()],
        IsolationCapability::Machine => {
            vec![
                "isolation-container".to_string(),
                "isolation-machine".to_string(),
            ]
        }
    };
    for cap in extra_capabilities {
        if (cap == "isolation-container" || cap == "isolation-machine") && !ignored.contains(cap) {
            ignored.push(cap.clone());
        }
    }
    if ignored.is_empty() {
        Vec::new()
    } else {
        vec!["--ignore-restrictions".to_string(), ignored.join(",")]
    }
}

/// The apt config to test the archive's build of `package` instead of a
/// local one, `None` to test a local build: when the package settings name
/// it or one of its binaries, with the same settings for all its binaries
/// so their versions match.
fn archive_build_apt(
    package: &SourcePackage,
    apt: &AptConfig,
) -> anyhow::Result<Option<AptConfig>> {
    let binaries = &package
        .control()
        .context("reading the binary packages failed")?
        .binaries;
    let name = package.name();
    let Some(settings) = apt
        .packages
        .iter()
        .find(|(pattern, _)| names_package(pattern, name, binaries))
        .map(|(_, settings)| settings.clone())
    else {
        return Ok(None);
    };
    let mut archive = apt.clone();
    archive
        .packages
        .entry(format!("src:{name}"))
        .or_insert(settings);
    Ok(Some(archive))
}

pub async fn run_test(intent: &TestIntent) -> anyhow::Result<TestOutcome> {
    let package = load_package(&intent.source_dir)?;
    let distros = crate::distro_info::load()
        .await
        .context("loading the Debian and Ubuntu releases failed")?;
    let registry = match intent.env.as_deref() {
        Some(reference) => Registry::open_default_if_exists()
            .await?
            .with_context(|| format!("no Environment matching '{reference}'"))?,
        None => Registry::open_default_or_ephemeral().await?,
    };
    let archive_apt = archive_build_apt(&package, &intent.config.apt)?;
    let from_archive = archive_apt.is_some();
    let apt = archive_apt.as_ref().unwrap_or(&intent.config.apt);
    if from_archive && intent.changes.is_some() {
        bail!(
            "--changes tests a local build, but the package settings name {} to test the \
             archive's",
            package.name()
        );
    }

    let requested_distro = intent.distro.as_deref().map(|suite| {
        distros
            .get(suite)
            .map_or_else(|| suite.to_string(), |distro| distro.codename)
    });
    let existing_env = if let Some(env_ref) = intent.env.as_deref() {
        Some(
            crate::environment::resolve_existing_env_for_command(
                &registry,
                env_ref,
                intent.driver,
                requested_distro.as_deref(),
                &intent.driver_overrides,
                &intent.apt_overrides,
            )
            .await?,
        )
    } else {
        None
    };
    let invocations = registry
        .binary_build_changes_for_tree(&intent.source_dir)
        .await
        .context("reading prior binary builds from the registry failed")?;
    let prior_invocation = prior_binary_invocation(
        &invocations,
        existing_env.as_ref(),
        requested_distro.as_deref(),
        intent.changes.is_some(),
    );
    // the archive's build needs a prior one at most for its driver
    let prior_invocation = match from_archive {
        true => prior_invocation.ok().flatten(),
        false => prior_invocation?,
    };

    let changes_path = if from_archive {
        None
    } else if let Some(ref explicit) = intent.changes {
        if !explicit.is_file() {
            bail!("--changes file {} does not exist", explicit.display());
        }
        Some(explicit.clone())
    } else {
        Some(
            prior_invocation
                .as_ref()
                .and_then(|invocation| invocation.changes_path.clone())
                .context(
                    "no prior binary build found; run `debmagic build binary` first, pass \
                     --changes, or name the package in --proposed/--experimental to test the \
                     archive's build",
                )?,
        )
    };
    if let (Some(invocation), Some(changes_path)) = (&prior_invocation, &changes_path) {
        warn_on_prior_build_mismatch(intent, &package, invocation, changes_path, &distros);
    }
    let exported_test_dir = match &changes_path {
        Some(changes_path) => exported_test_dir(changes_path)?,
        None => {
            let output_dir = crate::output_dir::resolve(&intent.source_dir, &intent.config, None)?;
            crate::output_dir::create(&output_dir)?;
            let version = package.version().upstream_revision();
            output_dir.join(format!("{}_{version}.test", package.name()))
        }
    };
    ensure_exported_test_dir_replaceable(&exported_test_dir)?;

    let driver = existing_env
        .as_ref()
        .map(|row| row.environment.driver)
        .or(intent.driver)
        .or_else(|| {
            prior_invocation
                .as_ref()
                .and_then(|invocation| invocation.driver)
        })
        .or(intent.config.driver.default)
        .ok_or_else(|| {
            anyhow!(
                "no driver specified and no prior build found; pass --driver, configure driver.default, or run `debmagic build binary` first"
            )
        })?;

    if driver == DriverType::Bare && !intent.allow_host_test {
        bail!(
            "the bare driver runs autopkgtest as root directly on the host; \
             pass --allow-host-test to opt in explicitly"
        );
    }

    let controller_location = intent.config.test.controller_location;
    let host_launch_cmd = if controller_location == ControllerLocation::Host {
        Some(resolve_host_launch_command(
            &intent.config.test.launch_command,
            changes_path.is_some(),
        )?)
    } else {
        None
    };
    if controller_location == ControllerLocation::Isolated {
        // Validate launch_command / mount path upfront before provisioning the testbed.
        let spec =
            super::controller::ControllerLaunchSpec::parse(&intent.config.test.launch_command)?;
        let _ = spec.extra_mount()?;
        let _ = super::controller::resolve_controller_driver(&intent.config, driver)?;
    }

    let distro = if let Some(registered) = &existing_env {
        registered.environment.distro.clone()
    } else if from_archive {
        let mode = distro_resolve_mode_for_driver(
            driver,
            &intent.config.driver.docker.base_images,
            &intent.config.driver.lxd.base_images,
        );
        let changelog = package.distributions();
        crate::package::select_distro_version(changelog, intent.distro.as_deref(), &distros, mode)?
    } else if let Some(ref override_distro) = intent.distro {
        lookup_distro_override(override_distro, &distros, driver, &intent.config.driver)?
    } else if let Some(ref invocation) = prior_invocation {
        // The Invocation recorded the full DistroVersion, so custom suites
        // from a Driver's base_images work without re-resolving.
        invocation.distro.clone()
    } else {
        bail!(
            "no prior build metadata found; pass --distro when using --changes without a prior Invocation"
        );
    };
    let apt = apt
        .plan(&distro, &intent.config.sign)
        .await
        .context("resolving the apt archives failed")?;

    // Resolve `--vm=auto` for LXD/Incus testbeds: promote to a VM when any
    // selected test in `debian/tests/control` declares `isolation-machine`.
    let mut driver_overrides = intent.driver_overrides.clone();
    if existing_env.is_none() && matches!(driver, DriverType::Lxd | DriverType::Incus) {
        let vm_mode = driver_overrides
            .lxd
            .vm
            .unwrap_or(intent.config.driver.lxd.vm);
        if vm_mode == crate::driver::driver_lxd::VmMode::Auto
            && tests_require_machine_isolation(&intent.source_dir, &intent.test_names)
        {
            crate::output::step(
                "Detected isolation-machine in debian/tests/control; launching a VM testbed",
            );
            driver_overrides.lxd.vm = Some(crate::driver::driver_lxd::VmMode::Yes);
        }
    }

    let version = package.version().to_string();
    let stage = |environment: &Environment, _: Option<&crate::driver::Driver>| {
        stage_source_tree(
            environment,
            BuildKind::Binary,
            &package,
            intent.config.source_sync_mode,
            false,
            &crate::output_dir::resolve(&intent.source_dir, &intent.config, None)?,
        )?;
        match &changes_path {
            Some(changes_path) => copy_changes_artifacts(changes_path, &environment.work_dir()),
            None => Ok(()),
        }
    };
    let run_fn = |claimed: &ClaimedEnvironment<'_>| {
        let staged_source_dir = stage_dir(claimed.environment(), &package, BuildKind::Binary);
        let tested_binaries = package
            .control()
            .map(|c| c.binaries.as_slice())
            .unwrap_or(&[]);

        // Install any extra `--with` packages (plus autopkgtest itself only
        // when running inside the testbed).
        let mut packages: Vec<&str> = match controller_location {
            ControllerLocation::InTestbed => vec!["autopkgtest", "autodep8", "fakeroot"],
            ControllerLocation::Host | ControllerLocation::Isolated => Vec::new(),
        };
        for extra in &claimed.apt().install {
            // If `--with` named the tested package itself (to test the archive
            // build), let autopkgtest install it under test rather than pre-installing.
            if names_package(extra, package.name(), tested_binaries) {
                continue;
            }
            if !packages.contains(&extra.as_str()) {
                packages.push(extra.as_str());
            }
        }
        if !packages.is_empty() {
            if controller_location == ControllerLocation::InTestbed {
                crate::output::stage("Installing autopkgtest");
            } else {
                crate::output::stage("Installing extra testbed packages");
            }
            let install = crate::apt::Install {
                packages,
                ..Default::default()
            };
            let distro = &claimed.environment().distro;
            let archives = &claimed.apt().archives;
            crate::apt::install(
                claimed.driver(),
                &staged_source_dir,
                distro,
                archives,
                &install,
            )
            .context("installing testbed packages failed")?;
        }

        let work_dir = claimed.environment().work_dir();
        let changes_filename = changes_path
            .as_ref()
            .map(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| anyhow!("invalid .changes path: {}", path.display()))
            })
            .transpose()?;
        let source_tree_name = staged_source_dir
            .file_name()
            .and_then(|name| name.to_str())
            .context("stage dir has no file name")?;
        let autopkgtest_out_host = claimed.environment().root_dir.join("autopkgtest-out");
        if autopkgtest_out_host.exists() {
            fs::remove_dir_all(&autopkgtest_out_host)?;
        }

        let preserve_on_close =
            existing_env.is_some() || claimed.environment().persistence != Persistence::No;

        crate::output::stage(&format!("Running autopkgtest for {}", package.name()));
        let exit_code = match controller_location {
            ControllerLocation::InTestbed => {
                let output_dir_arg = "../autopkgtest-out";
                let summary_arg = "../autopkgtest-out/summary";
                let source_tree_arg = format!("{source_tree_name}/");
                let mut autopkgtest_args: Vec<String> = Vec::new();
                push_common_autopkgtest_args(
                    &mut autopkgtest_args,
                    intent,
                    output_dir_arg,
                    summary_arg,
                );
                autopkgtest_args.extend(autopkgtest_isolation_args(
                    claimed.driver().isolation_capability(),
                    &intent.config.test.capabilities,
                ));
                if let Some(changes) = changes_filename {
                    autopkgtest_args.push(changes.to_string());
                }
                autopkgtest_args.push(source_tree_arg);
                autopkgtest_args.push("--".to_string());
                autopkgtest_args.push("null".to_string());

                let mut cmd: Vec<&str> = if matches!(
                    claimed.driver().driver_type(),
                    DriverType::Lxd | DriverType::Incus
                ) {
                    vec![
                        "bash",
                        "-c",
                        "exec 2> >(cat >&2); exec \"$@\"",
                        "_",
                        "autopkgtest",
                    ]
                } else {
                    vec!["autopkgtest"]
                };
                cmd.extend(autopkgtest_args.iter().map(String::as_str));
                claimed
                    .driver()
                    .run_command(
                        &cmd,
                        &work_dir,
                        crate::driver::CommandOptions {
                            requires_root: true,
                            terminal: intent.shell_fail || intent.shell,
                            ..Default::default()
                        },
                    )
                    .map(|result| result.exit_code)
                    .unwrap_or(-1)
            }
            ControllerLocation::Host => {
                let launch_cmd = host_launch_cmd
                    .as_ref()
                    .expect("host launch command resolved upfront");
                let self_exe =
                    std::env::current_exe().context("locating current debmagic binary failed")?;
                let sock = claimed.environment().temp_dir().join("env-controller.sock");
                let server = EnvironmentControllerServer::start(
                    claimed.driver_arc() as Arc<dyn EnvironmentDriver + Send + Sync>,
                    sock.clone(),
                    ControllerServerOptions::default(),
                )?;

                let output_dir_str = autopkgtest_out_host.to_string_lossy().into_owned();
                let summary_str = autopkgtest_out_host
                    .join("summary")
                    .to_string_lossy()
                    .into_owned();
                let mut args: Vec<String> = Vec::new();
                push_common_autopkgtest_args(&mut args, intent, &output_dir_str, &summary_str);
                if let Some(changes) = changes_filename {
                    args.push(work_dir.join(changes).to_string_lossy().into_owned());
                }
                args.push(format!("{}/", staged_source_dir.to_string_lossy()));
                args.push("--".to_string());
                args.push(self_exe.to_string_lossy().into_owned());
                args.push("autopkgtest-virt".to_string());
                args.push("--env-controller".to_string());
                args.push(sock.to_string_lossy().into_owned());
                if preserve_on_close {
                    args.push("--preserve-on-close".to_string());
                }
                for cap in &intent.config.test.capabilities {
                    args.push("--capability".to_string());
                    args.push(cap.clone());
                }

                let mut cmd = Command::new(launch_cmd);
                cmd.args(&args).current_dir(&work_dir);
                let result = crate::subprocess::command(cmd)
                    .run()
                    .map(|r| r.exit_code)
                    .unwrap_or(-1);
                server.stop();
                result
            }
            ControllerLocation::Isolated => {
                let output_dir_str = autopkgtest_out_host.to_string_lossy().into_owned();
                let summary_str = autopkgtest_out_host
                    .join("summary")
                    .to_string_lossy()
                    .into_owned();
                let mut common_args: Vec<String> = Vec::new();
                push_common_autopkgtest_args(
                    &mut common_args,
                    intent,
                    &output_dir_str,
                    &summary_str,
                );
                let handle = tokio::runtime::Handle::current();
                crate::subprocess::run_blocking(|| {
                    handle.block_on(super::controller::run_in_isolated_controller(
                        super::controller::IsolatedRunRequest {
                            registry: &registry,
                            config: &intent.config,
                            testbed: claimed,
                            driver_overrides: &driver_overrides,
                            staged_source_dir: &staged_source_dir,
                            changes_filename,
                            autopkgtest_out_host: &autopkgtest_out_host,
                            common_args: &common_args,
                            interactive: intent.shell_fail || intent.shell,
                            quiet_stdout: false,
                            preserve_on_close,
                        },
                    ))
                })?
            }
        };

        let summary_path = autopkgtest_out_host.join("summary");
        let summary_entries = read_autopkgtest_summary(exit_code, &summary_path)?;

        replace_exported_test_dir(&exported_test_dir)?;
        if autopkgtest_out_host.exists() {
            copy_dir_all(&autopkgtest_out_host, &exported_test_dir).with_context(|| {
                format!(
                    "failed to copy test output to {}",
                    exported_test_dir.display()
                )
            })?;
        } else {
            fs::create_dir_all(&exported_test_dir)?;
        }
        fs::write(exported_test_dir.join(TEST_OUTPUT_MARKER), "")?;
        println!("Test output written to {}", exported_test_dir.display());

        let outcome = map_autopkgtest_exit(exit_code, intent.strict);
        let is_shell_worthy = outcome == TestOutcome::Failed;
        if controller_location != ControllerLocation::InTestbed
            && claimed.driver().supports_revert()
        {
            // When tests passed (not shell-worthy) on a preserved environment,
            // restore the clean snapshot so the testbed doesn't retain dirty
            // test state; on failure keep the post-failure state for `env shell`.
            if preserve_on_close && !is_shell_worthy {
                let _ = claimed.driver().restore_snapshot(CLEAN_SNAPSHOT_NAME);
            }
            let _ = claimed.driver().delete_snapshot(CLEAN_SNAPSHOT_NAME);
        }

        let failure_lines = if outcome == TestOutcome::Failed {
            let reverted_after_failure = claimed.driver().supports_revert()
                && controller_location != ControllerLocation::InTestbed
                && later_test_ran_after_failure(&summary_entries);
            build_failure_lines(
                &intent.source_dir,
                exit_code,
                &summary_entries,
                &exported_test_dir,
                reverted_after_failure,
            )
        } else {
            Vec::new()
        };
        Ok(CommandCompletion {
            value: Ok(outcome),
            success: outcome == TestOutcome::Passed,
            shell_worthy: outcome == TestOutcome::Failed,
            finish_error_fails_command: false,
            changes_path: None,
            failure_lines,
        })
    };

    let result = if let Some(existing) = &existing_env {
        claim_existing_command(
            &registry,
            existing,
            &intent.config.driver,
            &apt,
            HostRootPolicy::Reset,
            stage,
            &intent.source_dir,
            package.name(),
            InvocationKind::Test,
            &version,
            run_fn,
        )
        .await
    } else {
        let default_env = Environment::new(
            driver,
            package.name(),
            &format!("{}-{}", package.name(), package.version()),
            &intent.source_dir,
            distro,
            intent.config.driver.persistent,
            EnvironmentPurpose::Test,
            &intent.config.environments_dir,
        );
        let environment = resolve_managed_slot(
            &registry,
            &intent.config.driver,
            default_env,
            &intent.config.environments_dir,
        )
        .await?;
        claim_command(
            &registry,
            environment,
            &intent.config.driver,
            &apt,
            &driver_overrides,
            HostRootPolicy::Reset,
            stage,
            InvocationKind::Test,
            &version,
            run_fn,
        )
        .await
    };
    if intent.config.test_notify() {
        let summary = match &result {
            Ok(TestOutcome::Passed) => "debmagic: tests passed",
            Ok(TestOutcome::Failed | TestOutcome::StrictFailure) => "debmagic: tests failed",
            Err(_) => "debmagic: test run failed",
        };
        crate::output::notify_send_bell(summary, &format!("{} {version}", package.name()));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Persistence;

    #[test]
    fn naming_the_package_tests_the_archive_build_of_all_its_binaries() -> anyhow::Result<()> {
        use debmagic_common::apt::parse_package;

        let package = SourcePackage::from_files([
            (
                "changelog",
                "foo (1.0-1) unstable; urgency=medium\n\n  * Change.\n\n -- A <a@example.com>  Mon, 01 Jan 2024 00:00:00 +0000\n",
            ),
            (
                "control",
                "Source: foo\n\nPackage: libfoo1\n\nPackage: foo-bin\n",
            ),
        ])?;
        let apt = |specs: &[&str]| AptConfig {
            packages: specs
                .iter()
                .map(|spec| parse_package(spec).unwrap())
                .collect(),
            ..AptConfig::default()
        };
        let archive = archive_build_apt(&package, &apt(&["libbar1/proposed", "libfoo1=2.0"]))?;
        assert_eq!(
            archive.unwrap().packages,
            apt(&["libbar1/proposed", "libfoo1=2.0", "src:foo=2.0"]).packages
        );
        assert!(archive_build_apt(&package, &apt(&["libbar1/proposed"]))?.is_none());
        Ok(())
    }

    #[test]
    fn exported_test_dir_is_named_after_the_changes_file() -> anyhow::Result<()> {
        assert_eq!(
            exported_test_dir(Path::new("/out/pkg_1.0-1_amd64.changes"))?,
            PathBuf::from("/out/pkg_1.0-1_amd64.test")
        );
        Ok(())
    }

    #[test]
    fn foreign_test_dir_is_never_removed() -> anyhow::Result<()> {
        let _dir_tmp = tempfile::Builder::new()
            .prefix("debmagic-test-")
            .tempdir()
            .unwrap();
        let dir = _dir_tmp.path().to_path_buf();
        let foreign = dir.join("pkg.test");
        fs::create_dir_all(&foreign)?;
        fs::write(foreign.join("keep"), "user data")?;
        assert!(replace_exported_test_dir(&foreign).is_err());
        assert!(foreign.join("keep").is_file());

        fs::write(foreign.join(TEST_OUTPUT_MARKER), "")?;
        replace_exported_test_dir(&foreign)?;
        assert!(!foreign.exists());
        Ok(())
    }

    #[test]
    fn test_environment_id_differs_from_build() {
        let distro = DistroVersion::new(debmagic_common::distro::Distro::Debian, "trixie", "13");
        let envs = PathBuf::from("/envs");
        let source_dir = PathBuf::from("/src");
        let build = Environment::new(
            DriverType::Docker,
            "pkg",
            "pkg-1.0-1",
            &source_dir,
            distro.clone(),
            Persistence::Always,
            EnvironmentPurpose::Build,
            &envs,
        );
        let test = Environment::new(
            DriverType::Docker,
            "pkg",
            "pkg-1.0-1",
            &source_dir,
            distro,
            Persistence::Always,
            EnvironmentPurpose::Test,
            &envs,
        );
        assert_ne!(build.id(), test.id());
        assert_ne!(build.root_dir, test.root_dir);
    }

    #[test]
    fn map_exit_pass() {
        assert_eq!(
            map_autopkgtest_exit(AUTOPKGTEST_EXIT_PASS, false),
            TestOutcome::Passed
        );
        assert_eq!(
            map_autopkgtest_exit(AUTOPKGTEST_EXIT_PASS, true),
            TestOutcome::Passed
        );
    }

    #[test]
    fn map_exit_fail_and_testbed_failure() {
        for code in [
            AUTOPKGTEST_EXIT_FAIL,
            6,
            AUTOPKGTEST_EXIT_ERRONEOUS_PKG,
            14,
            AUTOPKGTEST_EXIT_TESTBED_FAILURE,
            AUTOPKGTEST_EXIT_OTHER,
        ] {
            assert_eq!(
                map_autopkgtest_exit(code, false),
                TestOutcome::Failed,
                "code {code}"
            );
            assert_eq!(
                map_autopkgtest_exit(code, true),
                TestOutcome::Failed,
                "code {code} strict"
            );
        }
    }

    #[test]
    fn map_exit_spawn_failure_is_failed() {
        assert_eq!(map_autopkgtest_exit(-1, false), TestOutcome::Failed);
    }

    #[test]
    fn map_exit_skip_and_no_tests_respects_strict() {
        assert_eq!(
            map_autopkgtest_exit(AUTOPKGTEST_EXIT_SKIP, false),
            TestOutcome::Passed
        );
        assert_eq!(
            map_autopkgtest_exit(AUTOPKGTEST_EXIT_SKIP, true),
            TestOutcome::StrictFailure
        );
        assert_eq!(
            map_autopkgtest_exit(AUTOPKGTEST_EXIT_NO_TESTS, false),
            TestOutcome::Passed
        );
        assert_eq!(
            map_autopkgtest_exit(AUTOPKGTEST_EXIT_NO_TESTS, true),
            TestOutcome::StrictFailure
        );
    }

    #[test]
    fn autopkgtest_isolation_args_ignore_provided_rungs_only() {
        assert_eq!(
            autopkgtest_isolation_args(IsolationCapability::None, &[]),
            Vec::<String>::new()
        );
        assert_eq!(
            autopkgtest_isolation_args(IsolationCapability::Container, &[]),
            vec!["--ignore-restrictions", "isolation-container"]
        );
        assert_eq!(
            autopkgtest_isolation_args(IsolationCapability::Machine, &[]),
            vec![
                "--ignore-restrictions",
                "isolation-container,isolation-machine"
            ]
        );
        assert_eq!(
            autopkgtest_isolation_args(
                IsolationCapability::None,
                &["isolation-container".into(), "reboot".into()]
            ),
            vec!["--ignore-restrictions", "isolation-container"]
        );
    }

    #[test]
    fn autopkgtest_isolation_args_never_use_fake_capability() {
        for isolation in [
            IsolationCapability::None,
            IsolationCapability::Container,
            IsolationCapability::Machine,
        ] {
            let args = autopkgtest_isolation_args(isolation, &[]);
            assert!(
                !args.iter().any(|arg| arg.contains("fake-capability")),
                "virt-null --fake-capability isolation-* crashes autopkgtest 5.49+ (downtmp_prefix assert); isolation={isolation:?} args={args:?}"
            );
        }
    }

    #[test]
    fn detects_isolation_machine_and_respects_test_name_filter() -> anyhow::Result<()> {
        let dir = tempfile::Builder::new()
            .prefix("debmagic-vm-auto-")
            .tempdir()?;
        fs::create_dir_all(dir.path().join("debian/tests"))?;
        fs::write(
            dir.path().join("debian/tests/control"),
            "Tests: fast-unit\nRestrictions: isolation-container\n\n\
             Tests: kernel-nbd\nRestrictions: needs-root, isolation-machine\n\n\
             Features: test-name=custom-cmd\nTest-Command: true\nRestrictions: isolation-machine\n",
        )?;
        assert!(tests_require_machine_isolation(dir.path(), &[]));
        assert!(!tests_require_machine_isolation(
            dir.path(),
            &["fast-unit".into()]
        ));
        assert!(tests_require_machine_isolation(
            dir.path(),
            &["kernel-nbd".into()]
        ));
        assert!(tests_require_machine_isolation(
            dir.path(),
            &["custom-cmd".into()]
        ));
        Ok(())
    }

    #[test]
    fn parse_summary_and_failure_hints() {
        let summary = "\
unit                 PASS
integration          FAIL non-zero exit status 1
smoke                SKIP Test lists explicitly supported architectures
quitting: unexpected error, see log
testbed failure: unexpected eof from the testbed
";
        let entries = parse_autopkgtest_summary(summary);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].name, "integration");
        assert_eq!(entries[1].status, "FAIL");
        assert_eq!(
            entries[1].details.as_deref(),
            Some("non-zero exit status 1")
        );
        assert!(later_test_ran_after_failure(&entries));

        let last_failed = parse_autopkgtest_summary("unit PASS\nintegration FAIL\n");
        assert!(!later_test_ran_after_failure(&last_failed));
    }

    #[test]
    fn resolve_host_launch_command_rejects_mount_prefix_and_missing_binary() {
        let err = resolve_host_launch_command("mount:/tmp/adt:runner/autopkgtest", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("isolated"));

        let err =
            resolve_host_launch_command("definitely-not-a-real-autopkgtest-binary-xyz", false)
                .unwrap_err()
                .to_string();
        assert!(err.contains("--controller-location=isolated"));
        assert!(err.contains("test.launch_command"));
    }
}
