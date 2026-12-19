use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Serialize;

use super::launch;
use super::{
    AssessedEnvironment, DestroyWhen, EnvironmentStatus, RegisteredEnvironment, Registry,
    assess_environment, claim_and_destroy, claim_existing, release_claim,
    select_unique_environment, wait_until_released, with_attached_environment,
    with_unattached_environment,
};
use crate::cli::EnvTargetArgs;
use crate::config::Config;
use crate::driver::{
    Driver, EnvironmentDriver, EnvironmentPurpose, EnvironmentSetupState, StartupReadiness,
};
use crate::package::{load_package, resolve_package_dir};

/// Structured view of one Environment, emitted by `debmagic env list --json`
/// and `debmagic env status --json`.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentInfo {
    pub id: String,
    pub name: Option<String>,
    pub purpose: String,
    pub origin: String,
    pub driver: String,
    pub distro: String,
    pub distro_family: String,
    pub distro_version: String,
    pub package_name: Option<String>,
    pub package_identifier: Option<String>,
    pub source_dir: Option<PathBuf>,
    pub root_dir: PathBuf,
    pub persistence: String,
    pub status: EnvironmentStatus,
    pub running: bool,
    pub address: Option<String>,
    pub attachments: usize,
    pub owner_pid: Option<u32>,
    pub driver_metadata: HashMap<String, String>,
}

impl EnvironmentInfo {
    pub fn from_assessed(
        registered: &RegisteredEnvironment,
        assessed: &AssessedEnvironment,
    ) -> Self {
        let env = &registered.environment;
        Self {
            id: env.id(),
            name: env.name.clone(),
            purpose: env.purpose.as_str().to_string(),
            origin: env.origin.as_str().to_string(),
            driver: env.driver.as_str().to_string(),
            distro: env.distro.codename.clone(),
            distro_family: env.distro.distro.as_str().to_string(),
            distro_version: env.distro.version.clone(),
            package_name: (!env.package_name.is_empty()).then(|| env.package_name.clone()),
            package_identifier: (!env.package_identifier.is_empty())
                .then(|| env.package_identifier.clone()),
            source_dir: (!env.is_standalone()).then(|| env.source_dir.clone()),
            root_dir: env.root_dir.clone(),
            persistence: env.persistence.as_str().to_string(),
            status: assessed.status,
            running: assessed.state.running,
            address: assessed.state.address.clone(),
            attachments: assessed.attachments,
            owner_pid: registered.live_owner_pid(),
            driver_metadata: registered.driver_metadata().clone(),
        }
    }
}

/// Hold exclusive ownership of an existing Live Environment until stdin EOF
/// or SIGINT/SIGTERM, then release it without destroying it.
pub async fn keep_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    json: bool,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    let env_id = registered.environment.id();
    claim_existing(&registry, &config.driver, &registered).await?;
    let hold_result = wait_until_released(async || {
        let refreshed = registry
            .get(&env_id)
            .await?
            .with_context(|| format!("Environment {env_id} disappeared after claiming"))?;
        let assessed = assess_environment(&registry, &refreshed, &config.driver).await?;
        let info = EnvironmentInfo::from_assessed(&refreshed, &assessed);
        if json {
            println!("{}", serde_json::to_string_pretty(&info)?);
        } else {
            let label = info.name.as_deref().unwrap_or(info.id.as_str());
            eprintln!(
                "Holding exclusive ownership of Environment '{label}' (Ctrl-C or EOF to release)..."
            );
        }
        Ok(())
    })
    .await;
    let release_result = release_claim(&registry, &env_id).await;
    hold_result?;
    release_result?;
    Ok(())
}

pub async fn list_environments(
    config: &Config,
    kind: Option<EnvironmentPurpose>,
    json: bool,
) -> anyhow::Result<()> {
    let Some(registry) = Registry::open_default_if_exists().await? else {
        if json {
            println!("[]");
        } else {
            println!("No Environments in the registry.");
        }
        return Ok(());
    };
    let environments: Vec<_> = registry
        .list()
        .await?
        .into_iter()
        .filter(|reg| kind.is_none_or(|k| reg.environment.purpose == k))
        .collect();
    if environments.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("No Environments in the registry.");
        }
        return Ok(());
    }

    let mut infos = Vec::with_capacity(environments.len());
    for registered in &environments {
        let assessed = assess_environment(&registry, registered, &config.driver).await?;
        infos.push(EnvironmentInfo::from_assessed(registered, &assessed));
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&infos)?);
        return Ok(());
    }

    let has_names = infos.iter().any(|info| info.name.is_some());
    let mut header = vec!["ID".to_string()];
    if has_names {
        header.push("NAME".to_string());
    }
    header.extend(
        [
            "PURPOSE", "DRIVER", "PACKAGE", "DISTRO", "PERSIST", "STATUS", "ATTACH", "SOURCE",
        ]
        .map(String::from),
    );
    let mut rows = vec![header];
    for info in infos {
        let mut row = vec![info.id];
        if has_names {
            row.push(info.name.unwrap_or_else(|| "-".to_string()));
        }
        row.extend([
            info.purpose,
            info.driver,
            info.package_identifier.unwrap_or_else(|| "-".to_string()),
            info.distro,
            info.persistence,
            info.status.as_str().to_string(),
            info.attachments.to_string(),
            info.source_dir
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "-".to_string()),
        ]);
        rows.push(row);
    }
    let row_refs: Vec<&[String]> = rows.iter().map(Vec::as_slice).collect();
    print!("{}", crate::output::table_dynamic(&row_refs));
    Ok(())
}

/// Show detailed status for one Environment (human-readable or `--json`).
pub async fn status_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    json: bool,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    let assessed = assess_environment(&registry, &registered, &config.driver).await?;
    let info = EnvironmentInfo::from_assessed(&registered, &assessed);

    if json {
        println!("{}", serde_json::to_string_pretty(&info)?);
        return Ok(());
    }

    let mut rows: Vec<[String; 2]> = vec![["ID".into(), info.id.clone()]];
    if let Some(name) = &info.name {
        rows.push(["Name".into(), name.clone()]);
    }
    rows.push(["Status".into(), info.status.as_str().to_string()]);
    rows.push([
        "Running".into(),
        if info.running { "yes" } else { "no" }.into(),
    ]);
    rows.push(["Driver".into(), info.driver.clone()]);
    if let Some(container) = info.driver_metadata.get("container_name") {
        rows.push(["Container".into(), container.clone()]);
    }
    if let Some(project) = info.driver_metadata.get("project") {
        rows.push(["Project".into(), project.clone()]);
    }
    if let Some(address) = &info.address {
        rows.push(["Address".into(), address.clone()]);
    }
    rows.push(["Purpose".into(), info.purpose.clone()]);
    rows.push(["Origin".into(), info.origin.clone()]);
    rows.push([
        "Distro".into(),
        format!("{} {}", info.distro_family, info.distro),
    ]);
    rows.push(["Persistence".into(), info.persistence.clone()]);
    if let Some(pkg) = &info.package_identifier {
        rows.push(["Package".into(), pkg.clone()]);
    }
    if let Some(src) = &info.source_dir {
        rows.push(["Source".into(), src.display().to_string()]);
    }
    rows.push(["Root".into(), info.root_dir.display().to_string()]);
    rows.push(["Attachments".into(), info.attachments.to_string()]);
    if let Some(pid) = info.owner_pid {
        rows.push(["Owner PID".into(), pid.to_string()]);
    }
    print!("{}", crate::output::table(&rows));
    Ok(())
}

/// Start a stopped Live Environment and wait for the requested startup
/// readiness checks.
pub async fn start_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    startup_ready_cli: &[StartupReadiness],
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    let (conditions, timeout) = launch::resolve_startup_ready(startup_ready_cli, &config)?;
    with_attached_environment(&registry, &config.driver, &registered, async |driver| {
        driver.start_resource().await?;
        driver
            .wait_ready(conditions, timeout)
            .await
            .context("waiting for Environment startup readiness failed")
    })
    .await
}

/// Stop a running Live Environment.
pub async fn stop_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    with_unattached_environment(
        &registry,
        &config.driver,
        &registered,
        "stopping",
        async |driver| driver.stop_resource().await,
    )
    .await
}

/// Destroy every Stale Environment on the machine.
pub async fn clean_environments(config: &Config) -> anyhow::Result<()> {
    let Some(registry) = Registry::open_default_if_exists().await? else {
        println!("Cleaned 0 Stale Environment(s); skipped 0.");
        return Ok(());
    };
    let environments = registry.list().await?;
    let mut cleaned = 0;
    let mut skipped = 0;
    for registered in environments {
        let id = registered.environment.id();
        let status = match assess_environment(&registry, &registered, &config.driver).await {
            Ok(assessed) => assessed.status,
            Err(error) => {
                // Fail closed: never destroy what we cannot assess.
                eprintln!("skipping Environment {id}: {error}");
                skipped += 1;
                continue;
            }
        };
        match status {
            EnvironmentStatus::Unreachable => {
                eprintln!("skipping unreachable Environment {id}");
                skipped += 1;
            }
            EnvironmentStatus::Stale => {
                match claim_and_destroy(&registry, &config.driver, &id, DestroyWhen::StillStale)
                    .await
                {
                    Ok(true) => cleaned += 1,
                    Ok(false) => {
                        eprintln!("skipping Environment {id}: no longer Stale");
                        skipped += 1;
                    }
                    Err(error) => {
                        eprintln!("skipping Environment {id}: {error}");
                        skipped += 1;
                    }
                }
            }
            EnvironmentStatus::Live => {}
        }
    }
    println!("Cleaned {cleaned} Stale Environment(s); skipped {skipped}.");
    Ok(())
}

/// Destroy the given Environments, even healthy ones. Like `docker rm`, a
/// failure does not stop the others.
pub async fn remove_environments(
    config: &Config,
    ids: &[String],
    force: bool,
) -> anyhow::Result<()> {
    let Some(registry) = Registry::open_default_if_exists().await? else {
        bail!("no Environment with id {}", ids.join(", "));
    };
    let mut failed = 0;
    for id in ids {
        match remove_one(&registry, config, id, force).await {
            Ok(()) => println!("Destroyed Environment {id}"),
            Err(error) => {
                eprintln!("Error: {error:#}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {} Environment(s) not removed", ids.len());
    }
    Ok(())
}

async fn remove_one(
    registry: &Registry,
    config: &Config,
    reference: &str,
    force: bool,
) -> anyhow::Result<()> {
    let Some(registered) = registry.resolve_reference(reference).await? else {
        bail!("no Environment matching '{reference}'");
    };
    let id = registered.environment.id();
    let when = if force {
        DestroyWhen::Always
    } else {
        DestroyWhen::Reachable
    };
    if !claim_and_destroy(registry, &config.driver, &id, when).await? {
        bail!(
            "Environment {reference} is Unreachable; make the Driver queryable and retry, \
             or pass --force to destroy it without Driver cooperation"
        );
    }
    Ok(())
}

/// Resolve the config, registry, and target Environment for any single-target
/// `debmagic env` subcommand using `--id`, `--kind`, or Source-tree inference.
pub(super) async fn resolve_target(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
) -> anyhow::Result<(Config, Registry, RegisteredEnvironment)> {
    let id = target.id.as_deref();
    let (config, resolved_source_dir) = if id.is_some() {
        (Config::load(None, config_file)?, current_dir.to_path_buf())
    } else {
        let dir = resolve_package_dir(current_dir, source_dir)
            .context("not a Source tree; pass --id <id|name> (see `debmagic env list`)")?;
        (Config::load(Some(&dir), config_file)?, dir)
    };

    let Some(registry) = Registry::open_default_if_exists().await? else {
        match id {
            Some(reference) => bail!("no Environment matching '{reference}'"),
            None => bail!("no Environment found for this Source tree"),
        }
    };
    let registered = match id {
        Some(reference) => {
            let found = registry
                .resolve_reference(reference)
                .await?
                .with_context(|| format!("no Environment matching '{reference}'"))?;
            if let Some(expected_kind) = target.kind
                && found.environment.purpose != expected_kind
            {
                bail!(
                    "Environment '{reference}' has kind '{}', not '{}'",
                    found.environment.purpose.as_str(),
                    expected_kind.as_str()
                );
            }
            found
        }
        None => {
            let package = load_package(&resolved_source_dir)?;
            let candidates = registry.list_for_source_tree(&resolved_source_dir).await?;
            let package_identifier = format!("{}-{}", package.name(), package.version());
            select_unique_environment(&candidates, &package_identifier, target.kind)?.clone()
        }
    };
    Ok((config, registry, registered))
}

/// Returns the login shell's exit code.
pub async fn shell_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    user: Option<&str>,
    cwd: Option<&str>,
) -> anyhow::Result<i32> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    crate::environment::shell_environment(&registry, &config.driver, &registered, user, cwd).await
}

/// Resolve `-e KEY=VAL` / `-e KEY` (pass-through from host env) and
/// `--env-file <PATH>` entries into `(key, value)` pairs. Secret values are
/// never logged.
fn resolve_exec_env(
    env_files: &[PathBuf],
    env_vars: &[String],
) -> anyhow::Result<Vec<(String, String)>> {
    let mut resolved: Vec<(String, String)> = Vec::new();
    for path in env_files {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("reading env file '{}' failed", path.display()))?;
        for (idx, raw_line) in content.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=').with_context(|| {
                format!(
                    "invalid line {} in env file '{}': expected KEY=VALUE",
                    idx + 1,
                    path.display()
                )
            })?;
            let key = key.trim();
            if key.is_empty() {
                bail!(
                    "empty variable name on line {} of env file '{}'",
                    idx + 1,
                    path.display()
                );
            }
            resolved.push((key.to_string(), value.to_string()));
        }
    }
    for spec in env_vars {
        if let Some((key, value)) = spec.split_once('=') {
            if key.is_empty() {
                bail!("empty variable name in --env '{spec}'");
            }
            resolved.push((key.to_string(), value.to_string()));
        } else {
            if spec.is_empty() {
                bail!("empty variable name in --env");
            }
            let value = std::env::var(spec).with_context(|| {
                format!("environment variable '{spec}' passed via --env is not set")
            })?;
            resolved.push((spec.clone(), value));
        }
    }
    Ok(resolved)
}

/// Execute `command` directly, without a shell, and return its exit code.
#[allow(clippy::too_many_arguments)]
pub async fn exec_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    user: Option<&str>,
    cwd: Option<&str>,
    env_vars: &[String],
    env_files: &[PathBuf],
    command: &[String],
) -> anyhow::Result<i32> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    let owned_env = resolve_exec_env(env_files, env_vars)?;
    let env_refs: Vec<(&str, &str)> = owned_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let command: Vec<&str> = command.iter().map(String::as_str).collect();
    crate::environment::exec_environment(
        &registry,
        &config.driver,
        &registered,
        user,
        cwd,
        &env_refs,
        &command,
    )
    .await
}

/// Copy a file or directory from the host into an Environment.
#[allow(clippy::too_many_arguments)]
pub async fn push_file_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    local: &Path,
    remote: &str,
    recursive: bool,
    user: Option<&str>,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    let local = std::path::absolute(local)
        .with_context(|| format!("resolving local path '{}' failed", local.display()))?;
    with_attached_environment(&registry, &config.driver, &registered, async |driver| {
        driver.push_file(&local, remote, recursive, user).await
    })
    .await
}

/// Copy a file or directory from an Environment to the host.
#[allow(clippy::too_many_arguments)]
pub async fn pull_file_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    remote: &str,
    local: &Path,
    recursive: bool,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    let local = std::path::absolute(local)
        .with_context(|| format!("resolving local path '{}' failed", local.display()))?;
    with_attached_environment(&registry, &config.driver, &registered, async |driver| {
        driver.pull_file(remote, &local, recursive).await
    })
    .await
}

/// A removed or manually replaced device is no longer the source checkout.
async fn forget_source_mount(
    registry: &Registry,
    registered: &RegisteredEnvironment,
    driver: &Driver,
    name: &str,
) -> anyhow::Result<()> {
    if let Some(mut state) = EnvironmentSetupState::from_metadata(registered.driver_metadata())
        && let Some(target) = &state.source_mount_target
        && super::MountSpec::device_name_for(target) == name
    {
        state.source_mount_target = None;
        super::record_driver_metadata(registry, &registered.environment, driver, &state)
            .await
            .context("clearing the source mount in the registry failed")?;
    }
    Ok(())
}

/// Attach a bind mount to an existing Environment.
#[allow(clippy::too_many_arguments)]
pub async fn add_mount_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    name: &str,
    host_path: &Path,
    container_path: &str,
    readonly: bool,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    let host_path = std::fs::canonicalize(host_path)
        .with_context(|| format!("resolving host mount path '{}' failed", host_path.display()))?;
    with_attached_environment(&registry, &config.driver, &registered, async |driver| {
        driver
            .add_mount(name, &host_path, container_path, readonly)
            .await?;
        forget_source_mount(&registry, &registered, driver, name).await
    })
    .await
}

/// Remove a bind mount from an existing Environment.
pub async fn remove_mount_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    name: &str,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    with_attached_environment(&registry, &config.driver, &registered, async |driver| {
        driver.remove_mount(name).await?;
        forget_source_mount(&registry, &registered, driver, name).await
    })
    .await
}

/// List bind mounts attached to an Environment.
pub async fn list_mounts_environment(
    current_dir: &Path,
    config_file: Option<&Path>,
    target: &EnvTargetArgs,
    source_dir: Option<&Path>,
    json: bool,
) -> anyhow::Result<()> {
    let (config, registry, registered) =
        resolve_target(current_dir, config_file, target, source_dir).await?;
    let mounts =
        with_attached_environment(&registry, &config.driver, &registered, async |driver| {
            driver.list_mounts().await
        })
        .await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&mounts)?);
        return Ok(());
    }
    if mounts.is_empty() {
        println!("No mounts attached.");
        return Ok(());
    }
    let mut rows = vec![["NAME", "HOST", "CONTAINER", "MODE"].map(String::from)];
    for mount in mounts {
        rows.push([
            mount.name,
            mount.host_path.display().to_string(),
            mount.container_path,
            if mount.readonly { "ro" } else { "rw" }.to_string(),
        ]);
    }
    print!("{}", crate::output::table(&rows));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_exec_env_reads_files_and_flags_without_leaking_values() -> anyhow::Result<()> {
        let tmp = tempfile::Builder::new().prefix("debmagic-env-").tempdir()?;
        let env_file = tmp.path().join("secrets.env");
        std::fs::write(
            &env_file,
            "# comment\n\nTOKEN=super=secret\nPLAIN = value\n",
        )?;

        let vars = resolve_exec_env(&[env_file], &["EXTRA=123".to_string()])?;
        assert_eq!(
            vars,
            vec![
                ("TOKEN".to_string(), "super=secret".to_string()),
                ("PLAIN".to_string(), " value".to_string()),
                ("EXTRA".to_string(), "123".to_string()),
            ]
        );
        assert!(resolve_exec_env(&[], &["=bad".to_string()]).is_err());
        assert!(resolve_exec_env(&[], &["DEBMAGIC_DEFINITELY_UNSET_VAR_XYZ".to_string()]).is_err());
        Ok(())
    }
}
