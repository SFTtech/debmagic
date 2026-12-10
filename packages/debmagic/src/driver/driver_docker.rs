use std::{
    collections::HashMap,
    fs,
    future::Future,
    io::IsTerminal,
    path::{Path, PathBuf},
    process::Stdio,
    time::SystemTime,
};

use anyhow::{Context, anyhow};
use debmagic_common::distro::DistroVersion;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;

use crate::apt;
use crate::driver::{
    AttachedMount, CommandOptions, DriverImageInfo, DriverType, ENVIRONMENT_DIR_IN_CONTAINER,
    Environment, EnvironmentDriver, EnvironmentMetadata, IsolationCapability, ResourceState,
    ResourceStatus, StartupReadiness, Workdir, config::DriverConfig, container_name_from_metadata,
    container_name_metadata, environment_fingerprint, getent_passwd, provisioning_capture,
    replay_stderr, resource_name, run_checked, wait_container_ready, wait_exec_ready,
    wait_network_ready_via_exec, with_running_container,
};
use crate::subprocess::{self, CommandResult};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DriverDockerConfig {
    pub base_images: HashMap<String, String>,
}

impl DriverDockerConfig {
    pub fn base_image_for_distro(&self, distro: &DistroVersion) -> String {
        self.base_images
            .get(&format!("{}:{}", distro.distro, distro.codename))
            .cloned()
            .unwrap_or_else(|| format!("docker.io/{}:{}", distro.distro, distro.codename))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DriverDockerConfigOverrides {
    pub base_image: Option<String>,
}

// Constants
const ENVIRONMENT_LABEL: &str = "dev.debmagic.environment";

fn bind_mount_arg(src: &Path, dst: &str, readonly: bool) -> String {
    if readonly {
        format!("type=bind,src={},dst={},readonly", src.display(), dst)
    } else {
        format!("type=bind,src={},dst={}", src.display(), dst)
    }
}
const DOCKERFILE_TEMPLATE: &str = r#"
FROM {base_image}
ARG USER_UID=1000
ARG USER_GID=$USER_UID
ARG DEBIAN_FRONTEND=noninteractive
COPY {setup_dir} /tmp/{setup_dir}
RUN {setup} && rm -rf /tmp/{setup_dir} && {apt}
RUN set -e; \
    getent group "$USER_GID" >/dev/null || groupadd --gid "$USER_GID" debmagic; \
    getent passwd "$USER_UID" >/dev/null || useradd --uid "$USER_UID" --gid "$USER_GID" -m debmagic
RUN mkdir -p {build_dir} && chown $USER_UID:$USER_GID {build_dir}
USER $USER_UID:$USER_GID
ENTRYPOINT ["sleep", "infinity"]
"#;

/// The image applies the apt setup and refreshes its packages, so a fresh
/// container from a cached image is as current as the image.
fn dockerfile(environment: &Environment, base_image: &str, setup: &apt::Setup) -> String {
    let setup_dir = apt::SETUP_DIR;
    let mut apt_commands = apt::refresh_commands();
    apt_commands.extend(apt::install_commands(
        debmagic_common::apt::has_satisfy(&environment.distro),
        &apt::Install::default(),
        None,
    ));
    DOCKERFILE_TEMPLATE
        .replace("{base_image}", base_image)
        .replace("{setup}", &setup.script(&format!("/tmp/{setup_dir}")))
        .replace("{apt}", &apt::shell_line(&apt_commands))
        .replace("{setup_dir}", setup_dir)
        .replace("{build_dir}", ENVIRONMENT_DIR_IN_CONTAINER)
}

pub struct DriverDocker {
    environment: Environment,
    container_name: String,
    reused_environment: bool,
    /// Creation time of the image a fresh container was started from.
    image_created: Option<SystemTime>,
}

/// Replace characters that Docker image/container names disallow.
fn sanitize_docker_reference(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '-',
        })
        .collect()
}

async fn build_build_image(
    environment: &Environment,
    dockerfile: &str,
    setup: &apt::Setup<'_>,
    image_name: &str,
) -> anyhow::Result<()> {
    setup
        .write(&environment.temp_dir().join(apt::SETUP_DIR))
        .context("writing the apt setup failed")?;
    let dockerfile_path = environment.temp_dir().join("Dockerfile");
    fs::write(&dockerfile_path, dockerfile)
        .map_err(|e| anyhow!("Failed to write Dockerfile, {e}"))?;

    let mut build_args = Vec::new();

    let uid = unsafe { libc::geteuid() };
    if uid != 0 {
        build_args.extend(["--build-arg".to_string(), format!("USER_UID={uid}")]);
    }
    let gid = unsafe { libc::getegid() };
    if gid != 0 {
        build_args.extend(["--build-arg".to_string(), format!("USER_GID={gid}")]);
    }

    let mut build_cmd = Command::new("docker");
    build_cmd
        .args(["build"])
        .args(&build_args)
        .args(["--tag", image_name, "-f"])
        .arg(dockerfile_path)
        .arg(environment.temp_dir());

    run_checked(&mut build_cmd, "building docker image").await?;

    Ok(())
}

/// The image's creation time, `None` if it doesn't exist.
async fn image_created(image_name: &str) -> anyhow::Result<Option<SystemTime>> {
    let output = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Created}}", image_name])
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(|error| anyhow!("Failed to inspect Docker image: {error}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let created = String::from_utf8_lossy(&output.stdout);
    let created = chrono::DateTime::parse_from_rfc3339(created.trim())
        .with_context(|| format!("parsing the creation time {created:?} of {image_name} failed"))?;
    Ok(Some(created.into()))
}

/// Inspect `container_name` via `docker inspect`, returning `Ok(None)` when
/// the container does not exist.
async fn inspect_container(container_name: &str) -> anyhow::Result<Option<serde_json::Value>> {
    let output = Command::new("docker")
        .args(["inspect", container_name])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(|error| anyhow!("failed to inspect Docker container: {error}"))?;
    if !output.status.success() {
        // docker inspect exits non-zero when the container doesn't exist.
        return Ok(None);
    }
    let containers: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)
        .map_err(|error| anyhow!("failed to parse Docker inspect output: {error}"))?;
    Ok(containers.into_iter().next())
}

/// The environment fingerprint stored in the container's labels, or `None`
/// if the container does not exist (or has no fingerprint label).
async fn container_environment_fingerprint(container_name: &str) -> anyhow::Result<Option<String>> {
    Ok(inspect_container(container_name)
        .await?
        .and_then(|container| {
            container
                .pointer("/Config/Labels")
                .and_then(|labels| labels.get(ENVIRONMENT_LABEL))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        }))
}

impl DriverDocker {
    pub async fn image_exists(image_name: &str) -> anyhow::Result<bool> {
        Ok(image_created(image_name).await?.is_some())
    }

    pub async fn list_images() -> anyhow::Result<Vec<DriverImageInfo>> {
        let output = Command::new("docker")
            .args(["images", "--format", "{{json .}}"])
            .stdout(Stdio::piped())
            .output()
            .await
            .map_err(|error| anyhow!("listing Docker images failed: {error}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "listing Docker images failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut images = Vec::new();
        for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
            let entry: serde_json::Value = serde_json::from_str(line)
                .with_context(|| format!("parsing Docker image JSON failed: {line}"))?;
            let repo = entry
                .get("Repository")
                .and_then(|v| v.as_str())
                .unwrap_or("<none>");
            let tag = entry
                .get("Tag")
                .and_then(|v| v.as_str())
                .unwrap_or("<none>");
            if repo == "<none>" && tag == "<none>" {
                continue;
            }
            let name = if tag == "<none>" || tag == "latest" {
                repo.to_string()
            } else {
                format!("{repo}:{tag}")
            };
            let fingerprint = entry.get("ID").and_then(|v| v.as_str()).map(str::to_owned);
            let created_at = entry
                .get("CreatedAt")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            images.push(DriverImageInfo {
                driver: DriverType::Docker,
                name,
                fingerprint,
                created_at,
                size_bytes: None,
                project: None,
            });
        }
        images.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(images)
    }

    pub async fn delete_image(image_name: &str) -> anyhow::Result<()> {
        run_checked(
            Command::new("docker").args(["rmi", image_name]),
            &format!("deleting Docker image '{image_name}'"),
        )
        .await
    }

    async fn container_start(&self) -> anyhow::Result<()> {
        run_checked(
            Command::new("docker").args(["start", &self.container_name]),
            "starting docker container",
        )
        .await
    }

    async fn container_stop(&self) -> anyhow::Result<()> {
        run_checked(
            Command::new("docker").args(["stop", &self.container_name]),
            "stopping docker container",
        )
        .await
    }

    async fn container_is_running(&self) -> anyhow::Result<bool> {
        let output = Command::new("docker")
            .args([
                "inspect",
                "--format",
                "{{.State.Running}}",
                &self.container_name,
            ])
            .output()
            .await
            .map_err(|error| anyhow!("failed to inspect Docker container: {error}"))?;
        if !output.status.success() {
            return Err(anyhow!(
                "Docker container {} not found",
                self.container_name
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim() == "true")
    }

    async fn container_remove_force(&self) -> anyhow::Result<()> {
        run_checked(
            Command::new("docker").args(["rm", "-f", &self.container_name]),
            "removing docker container",
        )
        .await
    }

    /// Whether `/debmagic` in the container still resolves to the current
    /// build-root inode on the host.
    async fn mount_is_live(&self) -> anyhow::Result<bool> {
        let container_probe = crate::driver::write_mount_probe(&self.environment.root_dir)?;
        let output = self
            .run_command(
                &["test", "-f", &container_probe.to_string_lossy()],
                &self.environment.root_dir,
                CommandOptions {
                    requires_root: true,
                    ..Default::default()
                },
            )
            .await;
        crate::driver::remove_mount_probe(&self.environment.root_dir);
        Ok(output?.exit_code == 0)
    }

    fn container_name_for(environment: &Environment) -> String {
        resource_name(
            "debmagic",
            environment.resource_label(),
            &sanitize_docker_reference(&environment.id()),
        )
    }

    /// Driver metadata known before the container exists.
    pub fn planned_metadata(environment: &Environment) -> HashMap<String, String> {
        container_name_metadata(&Self::container_name_for(environment))
    }

    pub async fn create(
        environment: &Environment,
        driver_config: &DriverConfig,
        overrides: &DriverDockerConfigOverrides,
        apt: &crate::apt::AptPlan,
        mounts: &[crate::environment::MountSpec],
        force_recreate: bool,
    ) -> anyhow::Result<Self> {
        let base_image = overrides.base_image.clone().unwrap_or_else(|| {
            driver_config
                .docker
                .base_image_for_distro(&environment.distro)
        });
        let uid = unsafe { libc::geteuid() }.to_string();
        let gid = unsafe { libc::getegid() }.to_string();
        let build_root = environment.root_dir.to_string_lossy();
        let setup = apt::Setup {
            distro: &environment.distro,
            mirror: apt.mirror.as_deref(),
            sources: apt.sources,
            archives: &apt.archives,
            services: environment.purpose.allows_services(),
        };
        let dockerfile = dockerfile(environment, &base_image, &setup);
        let image_fingerprint = environment_fingerprint(&[
            "docker",
            &dockerfile,
            &setup.fingerprint(),
            &environment.distro.codename,
            &uid,
            &gid,
        ]);
        let mut container_fingerprint_parts =
            vec!["docker-container", &image_fingerprint, build_root.as_ref()];
        if let Some(purpose) = environment.purpose.fingerprint_part() {
            container_fingerprint_parts.push(purpose);
        }
        let desired_fingerprint = environment_fingerprint(&container_fingerprint_parts);
        let container_name = Self::container_name_for(environment);
        let mut driver = Self {
            environment: environment.clone(),
            container_name,
            reused_environment: false,
            image_created: None,
        };
        let environment_matches = container_environment_fingerprint(&driver.container_name)
            .await?
            .as_deref()
            == Some(&desired_fingerprint);

        let mut reuse = !force_recreate && environment.persistence.reuses() && environment_matches;
        if reuse {
            if !mounts.is_empty() {
                let attached = driver.list_mounts().await?;
                for mount in mounts {
                    if !attached.iter().any(|m| {
                        m.host_path == mount.host_path
                            && m.container_path == mount.container_path
                            && m.readonly == mount.readonly
                    }) {
                        anyhow::bail!(
                            "Docker cannot change the mount at '{}' on an existing container; \
                             recreate it with `debmagic env launch --force`",
                            mount.container_path
                        );
                    }
                }
            }
            if !driver.container_is_running().await? {
                driver.container_start().await?;
            }
            if !driver.mount_is_live().await? {
                driver.container_remove_force().await?;
                reuse = false;
            }
        }

        if reuse {
            driver.reused_environment = true;
        } else {
            // The container may not exist; removal errors don't matter here.
            let _ = Command::new("docker")
                .args(["rm", "-f", &driver.container_name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;

            let docker_image_name = format!("debmagic-env-{}", &image_fingerprint[..16]);
            driver.image_created = image_created(&docker_image_name).await?;
            if driver.image_created.is_none() {
                build_build_image(environment, &dockerfile, &setup, &docker_image_name).await?;
                driver.image_created = image_created(&docker_image_name).await?;
            }
            let mut run = Command::new("docker");
            run.args([
                "run",
                "--detach",
                "--name",
                &driver.container_name,
                "--label",
                &format!("{ENVIRONMENT_LABEL}={desired_fingerprint}"),
                "--mount",
            ])
            .arg(bind_mount_arg(
                &environment.root_dir,
                ENVIRONMENT_DIR_IN_CONTAINER,
                false,
            ));
            for mount in mounts {
                run.arg("--mount").arg(bind_mount_arg(
                    &mount.host_path,
                    &mount.container_path,
                    mount.readonly,
                ));
            }
            run.arg(&docker_image_name);
            run_checked(&mut run, "starting docker container").await?;
        }

        Ok(driver)
    }

    pub fn from_metadata(
        environment: &Environment,
        _driver_config: &DriverConfig,
        metadata: &EnvironmentMetadata,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            environment: environment.clone(),
            container_name: container_name_from_metadata(metadata),
            reused_environment: true,
            image_created: None,
        })
    }

    async fn exec(
        &self,
        cmd: &[&str],
        cwd: &Path,
        options: CommandOptions<'_>,
    ) -> std::io::Result<CommandResult> {
        let mut exec_cmd = Command::new("docker");
        exec_cmd.args(["exec", "--workdir"]).arg(cwd);
        if options.terminal || options.stdin.is_some() {
            exec_cmd.arg("--interactive");
            if options.terminal
                && options.stdin.is_none()
                && std::io::stdin().is_terminal()
                && std::io::stdout().is_terminal()
            {
                exec_cmd.arg("--tty");
            }
        }
        if !options.terminal && (!options.capture.captures_stdout() || crate::output::is_verbose())
        {
            eprintln!("[{}] $ {}", self.container_name, cmd.join(" "));
        }
        if options.requires_root || options.user.is_some() || options.terminal {
            exec_cmd.args(["--user", options.user.unwrap_or("root")]);
        }
        // Pass env values via the child `docker` process's environment and name
        // only the key on the command line (`--env KEY`), keeping secret values
        // out of argv and `/proc/<pid>/cmdline`.
        for (key, value) in options.env_add {
            exec_cmd.env(key, value);
            exec_cmd.args(["--env", key]);
        }
        exec_cmd.arg(&self.container_name).args(cmd);
        let builder = subprocess::command_async(exec_cmd).capture(options.capture);
        match options.stdin {
            Some(input) => builder.input(input).run().await,
            None => builder.run().await,
        }
    }

    /// Spawn an exec child directly inside this container with explicit stdio
    /// wiring.
    fn spawn_exec_with_stderr(
        &self,
        cmd: &[&str],
        user: Option<&str>,
        tty: bool,
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
    ) -> std::io::Result<tokio::process::Child> {
        let mut exec_cmd = Command::new("docker");
        exec_cmd.args(["exec", "--interactive"]);
        if tty {
            exec_cmd.arg("--tty");
        }
        exec_cmd.args(["--user", user.unwrap_or("root")]);
        exec_cmd
            .arg(&self.container_name)
            .args(cmd)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        exec_cmd.spawn()
    }

    /// Spawn an exec child directly inside this container with explicit stdin
    /// and stdout wiring (stderr is always piped for error reporting).
    fn spawn_exec(
        &self,
        cmd: &[&str],
        user: Option<&str>,
        stdin: Stdio,
        stdout: Stdio,
    ) -> std::io::Result<tokio::process::Child> {
        self.spawn_exec_with_stderr(cmd, user, false, stdin, stdout, Stdio::piped())
    }

    fn snapshot_image_name(&self, name: &str) -> String {
        format!(
            "debmagic-snap-{}-{}",
            sanitize_docker_reference(&self.environment.id()),
            sanitize_docker_reference(name)
        )
    }

    async fn with_running_container<T, Fut>(
        &self,
        action: impl FnOnce() -> Fut,
    ) -> std::io::Result<T>
    where
        Fut: Future<Output = std::io::Result<T>>,
    {
        let was_running = self
            .container_is_running()
            .await
            .map_err(std::io::Error::other)?;
        with_running_container(
            "docker",
            was_running,
            || self.container_start(),
            || self.container_stop(),
            action,
        )
        .await
    }

    async fn account(&self, user: &str) -> std::io::Result<crate::driver::PasswdEntry> {
        let mut getent = Command::new("docker");
        getent.args(["exec", &self.container_name]);
        getent_passwd(getent, user).await
    }
}

impl EnvironmentDriver for DriverDocker {
    fn driver_metadata(&self) -> std::collections::HashMap<String, String> {
        container_name_metadata(&self.container_name)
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
            return self.exec(cmd, &container_path, options).await;
        }
        self.with_running_container(|| self.exec(cmd, &container_path, options))
            .await
    }

    async fn reset_root(&self) -> std::io::Result<()> {
        self.with_running_container(|| async {
            let find_cmd = [
                "find",
                ENVIRONMENT_DIR_IN_CONTAINER,
                "-mindepth",
                "1",
                "-delete",
            ];
            let capture = provisioning_capture();
            let result = self
                .exec(
                    &find_cmd,
                    Path::new("/"),
                    CommandOptions {
                        requires_root: true,
                        capture,
                        ..Default::default()
                    },
                )
                .await?;
            if result.exit_code != 0 {
                if capture == crate::subprocess::Capture::Merged {
                    replay_stderr(result.stdout.as_deref());
                }
                return Err(std::io::Error::other(
                    "failed to reset Docker build directory",
                ));
            }
            Ok(())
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
            let account = self.account(user.unwrap_or("root")).await?;
            let container_path = self.environment.resolve_workdir(cwd)?;
            self.exec(
                &[&account.shell],
                &container_path,
                CommandOptions {
                    user,
                    env_add: &[("HOME", &account.home)],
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
                    self.spawn_exec(&refs, u.as_deref(), stdin, stdout)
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
                    self.spawn_exec(&refs, u.as_deref(), stdin, stdout)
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
                    self.spawn_exec(&refs, u.as_deref(), stdin, stdout)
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
                    self.spawn_exec(&refs, u.as_deref(), stdin, stdout)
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
        _name: &str,
        _host: &Path,
        _container_path: &str,
        _readonly: bool,
    ) -> anyhow::Result<()> {
        anyhow::bail!(
            "Docker does not support adding mounts to an existing container; \
             pass --mount at `debmagic env launch` time or use the lxd/incus driver"
        )
    }

    async fn remove_mount(&self, _name: &str) -> anyhow::Result<()> {
        anyhow::bail!(
            "Docker does not support removing mounts from an existing container; \
             recreate with `debmagic env launch --force` or use the lxd/incus driver"
        )
    }

    async fn list_mounts(&self) -> anyhow::Result<Vec<AttachedMount>> {
        let Some(container) = inspect_container(&self.container_name).await? else {
            anyhow::bail!("Docker container {} not found", self.container_name);
        };
        let mut mounts = Vec::new();
        if let Some(list) = container.get("Mounts").and_then(|v| v.as_array()) {
            for mount in list {
                let Some(src) = mount.get("Source").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(dst) = mount.get("Destination").and_then(|v| v.as_str()) else {
                    continue;
                };
                let readonly = mount
                    .get("RW")
                    .and_then(|v| v.as_bool())
                    .map(|rw| !rw)
                    .unwrap_or(false);
                mounts.push(AttachedMount {
                    name: dst.to_string(),
                    host_path: PathBuf::from(src),
                    container_path: dst.to_string(),
                    readonly,
                });
            }
        }
        Ok(mounts)
    }

    fn driver_type(&self) -> DriverType {
        DriverType::Docker
    }

    fn isolation_capability(&self) -> IsolationCapability {
        IsolationCapability::Container
    }

    async fn probe_resource(&self) -> ResourceStatus {
        match Command::new("docker")
            .args(["inspect", &self.container_name])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
        {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ResourceStatus::Unreachable
            }
            Err(_) => ResourceStatus::Unreachable,
            Ok(output) if output.status.success() => ResourceStatus::Present,
            Ok(output) => {
                // Docker says "No such object", Podman's docker shim "no such object".
                let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
                if stderr.contains("no such object") || stderr.contains("no such container") {
                    ResourceStatus::Absent
                } else {
                    ResourceStatus::Unreachable
                }
            }
        }
    }

    async fn resource_state(&self) -> anyhow::Result<ResourceState> {
        let Some(container) = inspect_container(&self.container_name).await? else {
            return Ok(ResourceState::default());
        };
        let running = container
            .pointer("/State/Running")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let address = if running {
            container
                .pointer("/NetworkSettings/Networks")
                .and_then(serde_json::Value::as_object)
                .and_then(|networks| {
                    networks.values().find_map(|net| {
                        net.get("IPAddress")
                            .and_then(serde_json::Value::as_str)
                            .filter(|ip| !ip.is_empty())
                            .map(str::to_owned)
                    })
                })
                .or_else(|| {
                    container
                        .pointer("/NetworkSettings/IPAddress")
                        .and_then(serde_json::Value::as_str)
                        .filter(|ip| !ip.is_empty())
                        .map(str::to_owned)
                })
        } else {
            None
        };
        Ok(ResourceState { running, address })
    }

    async fn start_resource(&self) -> anyhow::Result<()> {
        if !self.container_is_running().await? {
            self.container_start().await?;
        }
        Ok(())
    }

    async fn wait_ready(
        &self,
        conditions: &[StartupReadiness],
        timeout: std::time::Duration,
    ) -> anyhow::Result<()> {
        let desc = format!("Docker container {}", self.container_name);
        wait_container_ready(
            conditions,
            timeout,
            |t| {
                let desc = desc.clone();
                async move {
                    wait_exec_ready(&desc, t, || async {
                        self.exec(
                            &["true"],
                            Path::new("/"),
                            CommandOptions {
                                requires_root: true,
                                capture: crate::subprocess::Capture::ALL,
                                ..Default::default()
                            },
                        )
                        .await
                        .map(|res| res.exit_code)
                    })
                    .await
                }
            },
            |t| {
                let desc = desc.clone();
                async move {
                    wait_network_ready_via_exec(&desc, t, |cmd, u, stdin, stdout| async move {
                        let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
                        self.spawn_exec(&refs, u.as_deref(), stdin, stdout)
                    })
                    .await
                }
            },
        )
        .await
    }

    async fn stop_resource(&self) -> anyhow::Result<()> {
        if self.container_is_running().await? {
            self.container_stop().await?;
        }
        Ok(())
    }

    async fn publish_image(&self, image_name: &str, force: bool) -> anyhow::Result<()> {
        if !force && Self::image_exists(image_name).await? {
            anyhow::bail!("Docker image '{image_name}' already exists; pass --force to replace it");
        }
        run_checked(
            Command::new("docker").args(["commit", &self.container_name, image_name]),
            &format!(
                "publishing Docker container {} as image '{image_name}'",
                self.container_name
            ),
        )
        .await
    }

    fn supports_revert(&self) -> bool {
        true
    }

    async fn create_snapshot(&self, name: &str) -> anyhow::Result<()> {
        let image = self.snapshot_image_name(name);
        run_checked(
            Command::new("docker").args(["commit", &self.container_name, &image]),
            &format!(
                "creating Docker snapshot '{name}' for {}",
                self.container_name
            ),
        )
        .await
    }

    async fn restore_snapshot(&self, name: &str) -> anyhow::Result<()> {
        let image = self.snapshot_image_name(name);
        if !Self::image_exists(&image).await? {
            anyhow::bail!("Docker snapshot image '{image}' does not exist");
        }
        let fingerprint = container_environment_fingerprint(&self.container_name).await?;
        let mounts = self.list_mounts().await?;
        self.container_remove_force().await?;

        let mut run = Command::new("docker");
        run.args(["run", "--detach", "--name", &self.container_name]);
        if let Some(fp) = fingerprint {
            run.args(["--label", &format!("{ENVIRONMENT_LABEL}={fp}")]);
        }
        if mounts.is_empty() {
            run.arg("--mount").arg(bind_mount_arg(
                &self.environment.root_dir,
                ENVIRONMENT_DIR_IN_CONTAINER,
                false,
            ));
        } else {
            for mount in &mounts {
                run.arg("--mount").arg(bind_mount_arg(
                    &mount.host_path,
                    &mount.container_path,
                    mount.readonly,
                ));
            }
        }
        run.arg(&image);
        run_checked(
            &mut run,
            &format!(
                "restoring Docker container {} from snapshot '{name}'",
                self.container_name
            ),
        )
        .await?;
        self.wait_ready(
            &[StartupReadiness::Boot],
            std::time::Duration::from_secs(15),
        )
        .await
    }

    async fn delete_snapshot(&self, name: &str) -> anyhow::Result<()> {
        let image = self.snapshot_image_name(name);
        let output = Command::new("docker")
            .args(["rmi", "-f", &image])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("deleting Docker snapshot image '{image}' failed"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lower = stderr.to_ascii_lowercase();
            if lower.contains("no such image") || lower.contains("not known") {
                return Ok(());
            }
            anyhow::bail!(
                "deleting Docker snapshot image '{image}' failed: {}",
                stderr.trim()
            );
        }
        Ok(())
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
    }

    async fn normal_user(&self) -> Option<String> {
        let uid = unsafe { libc::geteuid() };
        let lookup_uid = if uid == 0 { 1000 } else { uid };
        match self.account(&lookup_uid.to_string()).await {
            Ok(entry) => Some(entry.name),
            Err(_) => self.account("debmagic").await.ok().map(|entry| entry.name),
        }
    }

    async fn destroy_resource(&self) -> anyhow::Result<()> {
        match self.probe_resource().await {
            ResourceStatus::Absent => Ok(()),
            ResourceStatus::Present | ResourceStatus::Unreachable => {
                self.container_remove_force().await
            }
        }
    }
}
