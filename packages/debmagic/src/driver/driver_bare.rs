use std::{ffi::OsString, path::Path, process::Command};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::build::artifacts::copy_dir_all;
use crate::driver::{
    AttachedMount, CommandOptions, DriverType, Environment, EnvironmentDriver, EnvironmentMetadata,
    IsolationCapability, ResourceState, ResourceStatus, Workdir, config::DriverConfig,
};
use crate::subprocess::{self, CommandResult};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DriverBareConfig {}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DriverBareConfigOverrides {}

pub struct DriverBare {
    environment: Environment,
    _driver_config: DriverConfig,
}

impl DriverBare {
    pub fn create(
        environment: &Environment,
        driver_config: &DriverConfig,
        _overrides: &DriverBareConfigOverrides,
    ) -> Self {
        Self {
            environment: environment.clone(),
            _driver_config: driver_config.clone(),
        }
    }

    pub fn from_metadata(
        environment: &Environment,
        driver_config: &DriverConfig,
        _metadata: &EnvironmentMetadata,
    ) -> Self {
        Self {
            environment: environment.clone(),
            _driver_config: driver_config.clone(),
        }
    }
}

impl EnvironmentDriver for DriverBare {
    fn driver_metadata(&self) -> std::collections::HashMap<String, String> {
        std::collections::HashMap::from([])
    }

    fn run_command(
        &self,
        cmd: &[&str],
        cwd: &Path,
        options: CommandOptions<'_>,
    ) -> std::io::Result<CommandResult> {
        let effective_cwd = options.container_cwd.map(Path::new).unwrap_or(cwd);
        let is_root = unsafe { libc::geteuid() == 0 };
        let mut argv: Vec<OsString> = if let Some(user) = options.user {
            ["sudo", "-u", user, "--"].map(OsString::from).into()
        } else if options.requires_root && !is_root {
            vec!["sudo".into()]
        } else {
            Vec::new()
        };
        argv.extend(cmd.iter().map(OsString::from));
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(effective_cwd)
            .envs(options.env_add.iter().copied());
        let builder = subprocess::command(command).capture(options.capture);
        match options.stdin {
            Some(input) => builder.input(input).run(),
            None => builder.run(),
        }
    }

    fn interactive_shell(&self, cwd: Workdir<'_>, user: Option<&str>) -> std::io::Result<i32> {
        let effective_cwd = match cwd {
            Workdir::Host(path) => path,
            Workdir::Container(path) => Path::new(path),
        };
        let mut command = match user {
            Some(user) => {
                // -H prevents the caller's SHELL from replacing the target's.
                let mut command = Command::new("sudo");
                command.args(["-H", "-s", "-u", user]);
                command
            }
            None => {
                Command::new(std::env::var_os("SHELL").unwrap_or_else(|| OsString::from("/bin/sh")))
            }
        };
        let status = command.current_dir(effective_cwd).status()?;
        Ok(subprocess::shell_exit_code(status))
    }

    fn push_file(
        &self,
        local: &Path,
        remote: &str,
        recursive: bool,
        user: Option<&str>,
    ) -> anyhow::Result<()> {
        if user.is_some() {
            anyhow::bail!("--user on `env file push` is not supported by the bare driver");
        }
        copy_local_path(local, Path::new(remote), recursive)
    }

    fn pull_file(&self, remote: &str, local: &Path, recursive: bool) -> anyhow::Result<()> {
        copy_local_path(Path::new(remote), local, recursive)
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
            |cmd, u, stdin, stdout| {
                self.spawn_raw_exec(cmd, u, false, stdin, stdout, std::process::Stdio::piped())
            },
        )
    }

    fn pull_tar_stream(
        &self,
        remote: &str,
        is_dir: bool,
        writer: &mut dyn std::io::Write,
    ) -> anyhow::Result<()> {
        crate::driver::pull_tar_stream_via_exec(remote, is_dir, writer, |cmd, u, stdin, stdout| {
            self.spawn_raw_exec(cmd, u, false, stdin, stdout, std::process::Stdio::piped())
        })
    }

    fn add_mount(
        &self,
        _name: &str,
        _host: &Path,
        _container_path: &str,
        _readonly: bool,
    ) -> anyhow::Result<()> {
        anyhow::bail!("mounts are not supported by the bare driver")
    }

    fn remove_mount(&self, _name: &str) -> anyhow::Result<()> {
        anyhow::bail!("mounts are not supported by the bare driver")
    }

    fn list_mounts(&self) -> anyhow::Result<Vec<AttachedMount>> {
        Ok(Vec::new())
    }

    fn driver_type(&self) -> DriverType {
        DriverType::Bare
    }

    fn isolation_capability(&self) -> IsolationCapability {
        IsolationCapability::None
    }

    fn reset_root(&self) -> std::io::Result<()> {
        if self.environment.root_dir.exists() {
            std::fs::remove_dir_all(&self.environment.root_dir)?;
        }
        Ok(())
    }

    fn probe_resource(&self) -> ResourceStatus {
        if self.environment.root_dir.exists() {
            ResourceStatus::Present
        } else {
            ResourceStatus::Absent
        }
    }

    fn resource_state(&self) -> anyhow::Result<ResourceState> {
        let present = self.environment.root_dir.exists();
        Ok(ResourceState {
            running: present,
            address: present.then(|| "127.0.0.1".to_string()),
        })
    }

    fn spawn_raw_exec(
        &self,
        cmd: &[&str],
        user: Option<&str>,
        _tty: bool,
        stdin: std::process::Stdio,
        stdout: std::process::Stdio,
        stderr: std::process::Stdio,
    ) -> std::io::Result<std::process::Child> {
        let is_root = unsafe { libc::geteuid() == 0 };
        let mut argv: Vec<OsString> = if let Some(user) = user {
            ["sudo", "-u", user, "--"].map(OsString::from).into()
        } else if !is_root {
            vec!["sudo".into()]
        } else {
            Vec::new()
        };
        argv.extend(cmd.iter().map(OsString::from));
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        command.spawn()
    }

    fn normal_user(&self) -> Option<String> {
        let uid = unsafe { libc::geteuid() };
        let lookup = if uid == 0 {
            "1000".to_string()
        } else {
            uid.to_string()
        };
        crate::driver::getent_passwd(Command::new("env"), &lookup)
            .ok()
            .map(|entry| entry.name)
    }

    fn destroy_resource(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

fn copy_local_path(src: &Path, dst: &Path, recursive: bool) -> anyhow::Result<()> {
    if src.is_dir() {
        if !recursive {
            anyhow::bail!(
                "'{}' is a directory; pass --recursive / -r to copy directories",
                src.display()
            );
        }
        return copy_dir_all(src, dst)
            .with_context(|| format!("copying {} to {} failed", src.display(), dst.display()));
    }
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {} failed", parent.display()))?;
    }
    std::fs::copy(src, dst)
        .with_context(|| format!("copying {} to {} failed", src.display(), dst.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_local_path_handles_files_and_recursive_directories() -> anyhow::Result<()> {
        let tmp = tempfile::Builder::new()
            .prefix("debmagic-copy-")
            .tempdir()?;
        let src_file = tmp.path().join("hello.txt");
        std::fs::write(&src_file, "world")?;

        let dst_file = tmp.path().join("nested/out.txt");
        copy_local_path(&src_file, &dst_file, false)?;
        assert_eq!(std::fs::read_to_string(&dst_file)?, "world");

        let src_dir = tmp.path().join("dir");
        std::fs::create_dir_all(src_dir.join("sub"))?;
        std::fs::write(src_dir.join("sub/a.txt"), "alpha")?;

        let dst_dir = tmp.path().join("dir-copy");
        assert!(copy_local_path(&src_dir, &dst_dir, false).is_err());
        copy_local_path(&src_dir, &dst_dir, true)?;
        // Existing destination directory still receives contents directly (cp -rT semantics).
        std::fs::write(src_dir.join("sub/a.txt"), "updated")?;
        std::fs::write(dst_dir.join("keep.txt"), "stay")?;
        copy_local_path(&src_dir, &dst_dir, true)?;
        assert_eq!(
            std::fs::read_to_string(dst_dir.join("sub/a.txt"))?,
            "updated"
        );
        assert_eq!(std::fs::read_to_string(dst_dir.join("keep.txt"))?, "stay");
        assert!(!dst_dir.join("dir").exists());
        Ok(())
    }
}
