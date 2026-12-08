//! Isolated sibling controller container for `--controller-location=isolated`.
//!
//! Runs `autopkgtest` inside a lightweight container (separate from the
//! testbed) and connects it to the host's [`EnvironmentControllerServer`] via a
//! bind-mounted Unix domain socket and a zero-storage Python stdlib virt relay
//! (`virt_relay.py`) using `SCM_RIGHTS` fd-passing and streaming tar transfers.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use debmagic_common::distro::DistroVersion;

use crate::config::Config;
use crate::driver::config::DriverOverrides;
use crate::driver::{
    CommandOptions, DriverType, ENVIRONMENT_DIR_IN_CONTAINER, Environment, EnvironmentDriver,
    EnvironmentPurpose, Persistence, driver_image_exists, resolve_driver,
};
use crate::environment::remote::{ControllerServerOptions, EnvironmentControllerServer};
use crate::environment::{
    ClaimedEnvironment, DestroyWhen, HostRootPolicy, MountSpec, Registry, acquire_environment,
    claim_and_destroy,
};
use crate::subprocess::Capture;

/// Default local cached image name for the autopkgtest controller container.
pub fn default_controller_image_name(distro: &DistroVersion) -> String {
    format!("debmagic-{}-autopkgtest-controller", distro.codename)
}

/// Parsed `test.launch_command` specification for `isolated` mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControllerLaunchSpec {
    /// Invoke a command already installed inside the controller container
    /// (e.g. `"autopkgtest"`).
    InContainer(String),
    /// Bind-mount `host_dir` read-only at `/debmagic-autopkgtest-src` inside
    /// the controller container and invoke `command` (resolved relative to
    /// `/debmagic-autopkgtest-src` if relative).
    Mounted { host_dir: PathBuf, command: String },
}

const MOUNTED_AUTOPKGTEST_DIR: &str = "/debmagic-autopkgtest-src";

/// Thin container-side relay script (compiled from `virt_relay.py`).
///
/// All autopkgtest virt protocol state lives on the host in Rust
/// ([`crate::test::autopkgtest_virt::serve_autopkgtest_virt`] via
/// `ControllerRequest::VirtSession`); the relay only forwards lines and
/// performs the namespace-local `SCM_RIGHTS` fd-passing and streaming tar I/O.
pub const VIRT_RELAY_PY: &str = include_str!("virt_relay.py");

impl ControllerLaunchSpec {
    /// Parse `test.launch_command` for `isolated` mode.
    ///
    /// Syntax:
    /// - `mount:<host-dir>:<cmd>` — bind-mount `<host-dir>` read-only at
    ///   `/debmagic-autopkgtest-src` and run `<cmd>` (relative paths resolve
    ///   against `/debmagic-autopkgtest-src`).
    /// - `<cmd>` — run `<cmd>` inside the controller container.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("test.launch_command must not be empty");
        }
        if let Some(rest) = trimmed.strip_prefix("mount:") {
            let Some((host_raw, cmd_raw)) = rest.split_once(':') else {
                bail!(
                    "invalid mount launch_command '{trimmed}': expected 'mount:<host-dir>:<cmd>'"
                );
            };
            let host_trimmed = host_raw.trim();
            let cmd_trimmed = cmd_raw.trim();
            if host_trimmed.is_empty() || cmd_trimmed.is_empty() {
                bail!(
                    "invalid mount launch_command '{trimmed}': expected 'mount:<host-dir>:<cmd>'"
                );
            }
            let host_dir = if let Some(after_tilde) = host_trimmed.strip_prefix("~/") {
                dirs::home_dir()
                    .context("cannot expand ~ in launch_command")?
                    .join(after_tilde)
            } else {
                PathBuf::from(host_trimmed)
            };
            let host_dir = std::path::absolute(&host_dir).with_context(|| {
                format!(
                    "resolving launch_command host directory '{}' failed",
                    host_dir.display()
                )
            })?;
            return Ok(Self::Mounted {
                host_dir,
                command: cmd_trimmed.to_string(),
            });
        }
        Ok(Self::InContainer(trimmed.to_string()))
    }

    /// Command path to execute inside the controller container.
    pub fn container_executable(&self) -> String {
        match self {
            Self::InContainer(cmd) => cmd.clone(),
            Self::Mounted { command, .. } => {
                if command.starts_with('/') {
                    command.clone()
                } else {
                    format!("{MOUNTED_AUTOPKGTEST_DIR}/{command}")
                }
            }
        }
    }

    /// Optional read-only bind mount to attach to the controller container.
    pub fn extra_mount(&self) -> anyhow::Result<Option<MountSpec>> {
        match self {
            Self::InContainer(_) => Ok(None),
            Self::Mounted { host_dir, .. } => {
                if !host_dir.is_dir() {
                    bail!(
                        "launch_command mount host directory '{}' does not exist",
                        host_dir.display()
                    );
                }
                Ok(Some(MountSpec {
                    host_path: host_dir.clone(),
                    container_path: MOUNTED_AUTOPKGTEST_DIR.to_string(),
                    readonly: true,
                }))
            }
        }
    }
}

/// Resolve which container driver runs the isolated controller container.
///
/// Defaults to the testbed driver (always as a lightweight container, never a
/// VM); falls back to `driver.default` / detected container driver when the
/// testbed itself is `bare`.
pub fn resolve_controller_driver(
    config: &Config,
    testbed_driver: DriverType,
) -> anyhow::Result<DriverType> {
    if let Some(explicit) = config.test.controller_driver {
        if explicit == DriverType::Bare {
            bail!(
                "test.controller_driver cannot be 'bare' when using --controller-location=isolated; \
                 use --controller-location=host instead"
            );
        }
        return Ok(explicit);
    }
    if testbed_driver != DriverType::Bare {
        return Ok(testbed_driver);
    }
    resolve_driver(None, config.driver.default, false)
}

/// Ensure a cached local controller image exists (containing `autopkgtest`,
/// `autodep8`, `python3`, `tar`) and return its image alias/tag.
async fn ensure_controller_image(
    registry: &Registry,
    config: &Config,
    controller_driver: DriverType,
    distro: &DistroVersion,
    base_overrides: &DriverOverrides,
) -> anyhow::Result<String> {
    if let Some(explicit) = config.test.controller_image.as_deref() {
        return Ok(explicit.to_string());
    }
    let image_name = default_controller_image_name(distro);
    let exists = crate::subprocess::run_blocking(|| {
        driver_image_exists(
            controller_driver,
            &config.driver,
            base_overrides,
            &image_name,
        )
    })?;
    if exists {
        return Ok(image_name);
    }

    crate::output::stage(&format!(
        "Building cached autopkgtest controller image '{image_name}'"
    ));
    let apt = config
        .apt
        .plan(distro, &config.sign)
        .await
        .context("resolving apt archives for controller image failed")?;

    let mut builder_overrides = base_overrides.clone();
    builder_overrides.skip_base_image_discovery = true;
    builder_overrides.lxd.vm = Some(crate::driver::driver_lxd::VmMode::No);

    let builder_env = Environment::standalone(
        controller_driver,
        None,
        distro.clone(),
        Persistence::Always,
        EnvironmentPurpose::None,
        &config.environments_dir,
    )
    .with_slot(Environment::fresh_slot(), &config.environments_dir);

    let claimed = acquire_environment(
        registry,
        builder_env,
        &config.driver,
        &apt,
        &builder_overrides,
        HostRootPolicy::Keep,
        |_, _| Ok(()),
    )
    .await
    .with_context(|| format!("creating controller image builder for '{image_name}' failed"))?;

    let builder_id = claimed.environment().id();
    let install_and_publish: anyhow::Result<()> = crate::subprocess::run_blocking(|| {
        let install = crate::apt::Install {
            packages: vec!["autopkgtest", "autodep8", "python3", "tar"],
            ..Default::default()
        };
        crate::apt::install(
            claimed.driver(),
            &claimed.environment().work_dir(),
            distro,
            &apt.archives,
            &install,
        )
        .context("installing autopkgtest in controller image failed")?;
        claimed
            .driver()
            .publish_image(&image_name, true)
            .with_context(|| format!("publishing controller image '{image_name}' failed"))?;
        Ok(())
    });

    if let Err(error) = install_and_publish {
        return claimed.abort_launch(error, false).await;
    }
    claimed.complete().await?;
    claim_and_destroy(
        registry,
        &config.driver,
        &builder_id,
        DestroyWhen::Reachable,
    )
    .await
    .context("cleaning up temporary controller image builder failed")?;
    Ok(image_name)
}

/// Inputs required to execute autopkgtest inside a sibling isolated controller
/// container against a live testbed [`ClaimedEnvironment`].
pub struct IsolatedRunRequest<'a> {
    pub registry: &'a Registry,
    pub config: &'a Config,
    pub testbed: &'a ClaimedEnvironment<'a>,
    pub driver_overrides: &'a DriverOverrides,
    pub staged_source_dir: &'a Path,
    pub changes_filename: Option<&'a str>,
    pub autopkgtest_out_host: &'a Path,
    pub common_args: &'a [String],
    pub interactive: bool,
    pub quiet_stdout: bool,
    pub preserve_on_close: bool,
}

/// Run `autopkgtest` inside an ephemeral sibling controller container wired to
/// `testbed` via the host's [`EnvironmentControllerServer`].
pub async fn run_in_isolated_controller(req: IsolatedRunRequest<'_>) -> anyhow::Result<i32> {
    let launch_spec = ControllerLaunchSpec::parse(&req.config.test.launch_command)?;
    let extra_mount = launch_spec.extra_mount()?;
    let controller_driver =
        resolve_controller_driver(req.config, req.testbed.environment().driver)?;
    let distro = &req.testbed.environment().distro;

    let mut base_overrides = DriverOverrides::default();
    base_overrides.lxd.project = req.driver_overrides.lxd.project.clone();
    base_overrides.lxd.vm = Some(crate::driver::driver_lxd::VmMode::No);

    let controller_image = ensure_controller_image(
        req.registry,
        req.config,
        controller_driver,
        distro,
        &base_overrides,
    )
    .await?;

    let mut ctrl_overrides = base_overrides;
    ctrl_overrides.skip_base_image_discovery = true;
    ctrl_overrides.set_base_image_for(controller_driver, controller_image);
    if let Some(mount) = extra_mount {
        ctrl_overrides.mounts.push(mount);
    }

    let apt = req
        .config
        .apt
        .plan(distro, &req.config.sign)
        .await
        .context("resolving apt plan for controller container failed")?;

    let ctrl_env = Environment::standalone(
        controller_driver,
        None,
        distro.clone(),
        Persistence::No,
        EnvironmentPurpose::None,
        &req.config.environments_dir,
    )
    .with_slot(Environment::fresh_slot(), &req.config.environments_dir);

    // Mount the testbed's root_dir at /debmagic-testbed inside the
    // controller (outside /debmagic so resetting the controller's own
    // /debmagic host root never touches the testbed mount).
    let testbed_root_mount = "/debmagic-testbed";
    ctrl_overrides.mounts.push(MountSpec {
        host_path: req.testbed.environment().root_dir.clone(),
        container_path: testbed_root_mount.to_string(),
        readonly: false,
    });

    let ctrl_claimed = acquire_environment(
        req.registry,
        ctrl_env,
        &req.config.driver,
        &apt,
        &ctrl_overrides,
        HostRootPolicy::Reset,
        |_, _| Ok(()),
    )
    .await
    .context("launching isolated autopkgtest controller container failed")?;

    let run_result: anyhow::Result<i32> = (|| {
        // Start the host remote controller socket inside the testbed's temp_dir
        // (bind-mounted at /debmagic/testbed-io/temp inside the controller).
        let sock_host = req
            .testbed
            .environment()
            .temp_dir()
            .join("env-controller.sock");
        let sock_container = format!("{testbed_root_mount}/temp/env-controller.sock");
        let server = EnvironmentControllerServer::start(
            req.testbed.driver_arc() as Arc<dyn EnvironmentDriver + Send + Sync>,
            sock_host,
            ControllerServerOptions {
                world_accessible_socket: true,
            },
        )?;

        // Write the thin container-side relay into the controller's temp dir.
        let relay_host = ctrl_claimed.environment().temp_dir().join("virt-relay.py");
        fs::write(&relay_host, VIRT_RELAY_PY)
            .with_context(|| format!("writing {} failed", relay_host.display()))?;
        fs::set_permissions(&relay_host, fs::Permissions::from_mode(0o755))?;
        let relay_container = format!("{ENVIRONMENT_DIR_IN_CONTAINER}/temp/virt-relay.py");

        let source_tree_name = req
            .staged_source_dir
            .file_name()
            .and_then(|n| n.to_str())
            .context("staged source dir has no file name")?;
        let out_rel = req
            .autopkgtest_out_host
            .strip_prefix(&req.testbed.environment().root_dir)
            .context("autopkgtest output dir is not under testbed root_dir")?;
        let out_container = format!("{testbed_root_mount}/{}", out_rel.display());
        let summary_container = format!("{out_container}/summary");

        // Run autopkgtest inside the sibling controller container.
        // Under `lxc exec` in an unprivileged user namespace, fd 2 is a
        // host-owned pipe (nobody:nogroup 0600), so `autopkgtest`'s
        // `tee -a /dev/stderr` hits EACCES. `exec 2> >(cat >&2)` re-backs fd 2
        // with an in-namespace pipe before execing autopkgtest (and `wait`
        // keeps stderr flushed before exit).
        let mut cmd_owned: Vec<String> = vec![
            "bash".to_string(),
            "-c".to_string(),
            "exec 2> >(cat >&2); exec \"$@\"".to_string(),
            "_".to_string(),
            launch_spec.container_executable(),
        ];
        for arg in req.common_args {
            // Rewrite host paths for --output-dir / --summary into container paths.
            if arg.starts_with("--output-dir=") {
                cmd_owned.push(format!("--output-dir={out_container}"));
            } else if arg.starts_with("--summary=") {
                cmd_owned.push(format!("--summary={summary_container}"));
            } else {
                cmd_owned.push(arg.clone());
            }
        }
        if let Some(changes) = req.changes_filename {
            cmd_owned.push(format!("{testbed_root_mount}/work/{changes}"));
        }
        cmd_owned.push(format!("{testbed_root_mount}/work/{source_tree_name}/"));
        cmd_owned.push("--".to_string());
        cmd_owned.push(relay_container);
        cmd_owned.push("--socket".to_string());
        cmd_owned.push(sock_container);
        if req.preserve_on_close {
            cmd_owned.push("--preserve-on-close".to_string());
        }
        for cap in &req.config.test.capabilities {
            cmd_owned.push("--capability".to_string());
            cmd_owned.push(cap.clone());
        }

        let mut env_add: Vec<(&str, &str)> = Vec::new();
        if matches!(launch_spec, ControllerLaunchSpec::Mounted { .. }) {
            // Host git checkout is owned by the mapped build user, not root;
            // suppress git's dubious-ownership check when autopkgtest logs HEAD.
            env_add.extend([
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "safe.directory"),
                ("GIT_CONFIG_VALUE_0", MOUNTED_AUTOPKGTEST_DIR),
            ]);
        }

        let cmd_refs: Vec<&str> = cmd_owned.iter().map(String::as_str).collect();
        let capture = if req.quiet_stdout && !req.interactive {
            Capture::ToStderr
        } else {
            Capture::None
        };
        let exit_code = crate::subprocess::run_blocking(|| {
            ctrl_claimed.driver().run_command(
                &cmd_refs,
                &ctrl_claimed.environment().work_dir(),
                CommandOptions {
                    requires_root: true,
                    container_cwd: Some(&format!("{testbed_root_mount}/work")),
                    env_add: &env_add,
                    terminal: req.interactive,
                    capture,
                    ..Default::default()
                },
            )
        })
        .map(|r| r.exit_code)
        .unwrap_or(-1);

        server.stop();
        Ok(exit_code)
    })();

    let finish_res = ctrl_claimed.complete().await;
    if let Err(err) = finish_res {
        eprintln!("Warning: tearing down isolated controller container failed: {err:#}");
    }
    run_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_spec_parses_in_container_and_mount_prefix() -> anyhow::Result<()> {
        let plain = ControllerLaunchSpec::parse("autopkgtest")?;
        assert_eq!(
            plain,
            ControllerLaunchSpec::InContainer("autopkgtest".into())
        );
        assert_eq!(plain.container_executable(), "autopkgtest");

        let mounted = ControllerLaunchSpec::parse("mount:/opt/autopkgtest:runner/autopkgtest")?;
        assert_eq!(
            mounted,
            ControllerLaunchSpec::Mounted {
                host_dir: PathBuf::from("/opt/autopkgtest"),
                command: "runner/autopkgtest".into(),
            }
        );
        assert_eq!(
            mounted.container_executable(),
            "/debmagic-autopkgtest-src/runner/autopkgtest"
        );

        assert!(ControllerLaunchSpec::parse("mount:/only-one-part").is_err());
        assert!(ControllerLaunchSpec::parse("mount::runner/autopkgtest").is_err());
        assert!(ControllerLaunchSpec::parse("").is_err());
        Ok(())
    }

    #[test]
    fn virt_relay_python_syntax_is_valid() -> anyhow::Result<()> {
        let tmp = tempfile::Builder::new()
            .prefix("debmagic-relay-check-")
            .tempdir()?;
        let script = tmp.path().join("virt-relay.py");
        fs::write(&script, VIRT_RELAY_PY)?;
        let status = std::process::Command::new("python3")
            .args(["-m", "py_compile"])
            .arg(&script)
            .status()?;
        assert!(status.success(), "virt-relay.py failed python3 py_compile");
        Ok(())
    }

    #[test]
    fn virt_shim_end_to_end_against_remote_controller() -> anyhow::Result<()> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        use crate::driver::{
            AttachedMount, CommandOptions, IsolationCapability, ResourceStatus, Workdir,
        };
        use crate::subprocess::CommandResult;

        struct LocalExecDriver;
        impl EnvironmentDriver for LocalExecDriver {
            fn driver_metadata(&self) -> std::collections::HashMap<String, String> {
                Default::default()
            }
            fn run_command(
                &self,
                _cmd: &[&str],
                _cwd: &Path,
                _options: CommandOptions<'_>,
            ) -> std::io::Result<CommandResult> {
                unreachable!()
            }
            fn interactive_shell(
                &self,
                _cwd: Workdir<'_>,
                _user: Option<&str>,
            ) -> std::io::Result<i32> {
                Ok(0)
            }
            fn push_file(
                &self,
                _local: &Path,
                _remote: &str,
                _recursive: bool,
                _user: Option<&str>,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            fn pull_file(
                &self,
                _remote: &str,
                _local: &Path,
                _recursive: bool,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            fn push_tar_stream(
                &self,
                reader: &mut dyn std::io::Read,
                remote: &str,
                is_dir: bool,
                user: Option<&str>,
            ) -> anyhow::Result<()> {
                crate::driver::push_tar_stream_via_exec(
                    reader,
                    remote,
                    is_dir,
                    user,
                    |cmd, _u, stdin, stdout| {
                        Command::new(cmd[0])
                            .args(&cmd[1..])
                            .stdin(stdin)
                            .stdout(stdout)
                            .stderr(Stdio::piped())
                            .spawn()
                    },
                )
            }
            fn pull_tar_stream(
                &self,
                remote: &str,
                is_dir: bool,
                writer: &mut dyn std::io::Write,
            ) -> anyhow::Result<()> {
                crate::driver::pull_tar_stream_via_exec(
                    remote,
                    is_dir,
                    writer,
                    |cmd, _u, stdin, stdout| {
                        Command::new(cmd[0])
                            .args(&cmd[1..])
                            .stdin(stdin)
                            .stdout(stdout)
                            .stderr(Stdio::piped())
                            .spawn()
                    },
                )
            }
            fn add_mount(
                &self,
                _name: &str,
                _host: &Path,
                _container_path: &str,
                _readonly: bool,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            fn remove_mount(&self, _name: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn list_mounts(&self) -> anyhow::Result<Vec<AttachedMount>> {
                Ok(Vec::new())
            }
            fn driver_type(&self) -> DriverType {
                DriverType::Lxd
            }
            fn isolation_capability(&self) -> IsolationCapability {
                IsolationCapability::Container
            }
            fn reset_root(&self) -> std::io::Result<()> {
                Ok(())
            }
            fn probe_resource(&self) -> ResourceStatus {
                ResourceStatus::Present
            }
            fn supports_revert(&self) -> bool {
                true
            }
            fn create_snapshot(&self, _name: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn restore_snapshot(&self, _name: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn spawn_raw_exec(
                &self,
                cmd: &[&str],
                _user: Option<&str>,
                _tty: bool,
                stdin: Stdio,
                stdout: Stdio,
                stderr: Stdio,
            ) -> std::io::Result<std::process::Child> {
                Command::new(cmd[0])
                    .args(&cmd[1..])
                    .stdin(stdin)
                    .stdout(stdout)
                    .stderr(stderr)
                    .spawn()
            }
            fn normal_user(&self) -> Option<String> {
                Some("ubuntu".into())
            }
            fn destroy_resource(&self) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let tmp = tempfile::Builder::new()
            .prefix("debmagic-shim-e2e-")
            .tempdir()?;
        let sock = tmp.path().join("ctrl.sock");
        let server = EnvironmentControllerServer::start(
            Arc::new(LocalExecDriver),
            sock.clone(),
            ControllerServerOptions::default(),
        )?;

        let shim = tmp.path().join("virt-relay.py");
        fs::write(&shim, VIRT_RELAY_PY)?;
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755))?;

        let src_file = tmp.path().join("hello.txt");
        fs::write(&src_file, "shim-stream-ok")?;
        let remote_file = tmp.path().join("tb/copied.txt");
        let pulled_file = tmp.path().join("pulled/back.txt");

        let src_dir = tmp.path().join("src-tree");
        fs::create_dir_all(src_dir.join("sub"))?;
        fs::write(src_dir.join("sub/nested.txt"), "dir-without-slash")?;
        let remote_dir = tmp.path().join("tb/copied-dir");
        let pulled_dir = tmp.path().join("pulled/back-dir");

        let mut child = Command::new(&shim)
            .args(["--socket", &sock.to_string_lossy(), "--preserve-on-close"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        {
            let mut stdin = child.stdin.take().unwrap();
            let cmds = format!(
                "capabilities\nopen\nprint-execute-command\ncopydown {} {}\ncopyup {} {}\ncopydown {} {}\ncopyup {} {}\nclose\nquit\n",
                crate::test::autopkgtest_virt::url_encode(&src_file.to_string_lossy()),
                crate::test::autopkgtest_virt::url_encode(&remote_file.to_string_lossy()),
                crate::test::autopkgtest_virt::url_encode(&remote_file.to_string_lossy()),
                crate::test::autopkgtest_virt::url_encode(&pulled_file.to_string_lossy()),
                // autopkgtest 6.x strips trailing slashes via os.path.normpath()
                crate::test::autopkgtest_virt::url_encode(&src_dir.to_string_lossy()),
                crate::test::autopkgtest_virt::url_encode(&remote_dir.to_string_lossy()),
                crate::test::autopkgtest_virt::url_encode(&remote_dir.to_string_lossy()),
                crate::test::autopkgtest_virt::url_encode(&pulled_dir.to_string_lossy()),
            );
            stdin.write_all(cmds.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "virt-relay.py failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines[0], "ok");
        assert!(lines[1].contains("isolation-container"));
        assert!(lines[1].contains("revert-full-system"));
        assert!(lines[1].contains("snapshot"));
        assert!(lines[2].starts_with("ok /var/tmp/autopkgtest."));
        assert!(lines[3].starts_with("ok "));
        assert_eq!(lines[4], "ok");
        assert_eq!(lines[5], "ok");
        assert_eq!(lines[6], "ok");
        assert_eq!(lines[7], "ok");
        assert_eq!(lines[8], "ok");
        assert_eq!(lines.len(), 9);

        assert_eq!(fs::read_to_string(&pulled_file)?, "shim-stream-ok");
        assert_eq!(
            fs::read_to_string(pulled_dir.join("sub/nested.txt"))?,
            "dir-without-slash"
        );

        let exec_out = Command::new(&shim)
            .args([
                "exec",
                &sock.to_string_lossy(),
                "sh",
                "-c",
                "printf hi-from-shim; exit 3",
            ])
            .output()?;
        assert_eq!(exec_out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&exec_out.stdout), "hi-from-shim");

        if let Some(scratch) = lines[2].strip_prefix("ok ") {
            let _ = fs::remove_dir_all(scratch);
        }

        server.stop();
        Ok(())
    }
}
