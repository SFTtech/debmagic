//! Reusable Unix-socket remote controller for a live [`EnvironmentDriver`].
//!
//! Exposes environment operations (`capabilities`, `snapshot`, `restore`,
//! `delete_snapshot`, `reboot`, `exec` with `SCM_RIGHTS` stdio fd passing,
//! `shell` with `SCM_RIGHTS` stdio fd passing, and zero-storage streaming tar
//! `push_tar` / `pull_tar`) over a Unix domain socket. Any client — a host
//! process (`debmagic autopkgtest-virt --env-controller <sock>`) or a sibling
//! container mounting only the socket — can drive the Environment without
//! direct access to Docker/LXD/Incus sockets or the debmagic registry.

use std::collections::BTreeSet;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Interest};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::driver::{EnvironmentDriver, IsolationCapability};
use crate::test::autopkgtest_virt::VirtBackend;

/// Reported capabilities of a remotely controlled Environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCapabilities {
    pub driver: String,
    pub isolation: String,
    pub root_on_testbed: bool,
    pub revert: bool,
    pub revert_full_system: bool,
    pub reboot: bool,
    pub normal_user: Option<String>,
}

impl RemoteCapabilities {
    pub async fn from_driver<D: EnvironmentDriver + ?Sized>(driver: &D) -> Self {
        let isolation = match driver.isolation_capability() {
            IsolationCapability::None => "none",
            IsolationCapability::Container => "container",
            IsolationCapability::Machine => "machine",
        };
        let revert = driver.supports_revert();
        Self {
            driver: driver.driver_type().as_str().to_string(),
            isolation: isolation.to_string(),
            root_on_testbed: true,
            revert,
            revert_full_system: revert,
            reboot: driver.supports_reboot(),
            normal_user: driver.normal_user().await,
        }
    }
}

/// One request sent as a single JSON line from a client to the controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControllerRequest {
    Capabilities,
    Snapshot {
        name: String,
    },
    Restore {
        name: String,
    },
    DeleteSnapshot {
        name: String,
    },
    Reboot {
        #[serde(default)]
        prepare_only: bool,
    },
    /// Execute `cmd` inside the Environment. Client must follow the JSON line
    /// with a 1-byte `SCM_RIGHTS` message carrying `[stdin_fd, stdout_fd, stderr_fd]`.
    Exec {
        cmd: Vec<String>,
        #[serde(default)]
        user: Option<String>,
    },
    /// Open an interactive root shell in `cwd` with optional `KEY=VAL` env vars.
    /// Client must follow the JSON line with a 1-byte `SCM_RIGHTS` message
    /// carrying `[stdin_fd, stdout_fd, stderr_fd]`.
    Shell {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: Vec<String>,
    },
    /// Extract a tar stream (sent immediately after this line until client
    /// half-closes write side with `Shutdown::Write`) into `remote`.
    PushTar {
        remote: String,
        is_dir: bool,
        #[serde(default)]
        user: Option<String>,
    },
    /// Archive `remote` and stream the raw tar bytes back on the socket until
    /// server closes its write side (preceded by one JSON response line).
    /// When `is_dir` is `None`, the server probes `remote` inside the testbed
    /// and reports an error before streaming if `remote` does not exist.
    PullTar {
        remote: String,
        #[serde(default)]
        is_dir: Option<bool>,
    },
    /// Serve an autopkgtest virt protocol session directly over this socket
    /// connection (used by the thin container relay so all protocol logic stays
    /// in Rust on the host).
    VirtSession {
        #[serde(default)]
        preserve_on_close: bool,
        #[serde(default)]
        extra_capabilities: Vec<String>,
        exec_prefix: Vec<String>,
    },
}

/// JSON response line sent by the controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControllerResponse {
    Ok,
    Capabilities {
        capabilities: RemoteCapabilities,
    },
    Exit {
        code: i32,
    },
    /// Precedes raw tar bytes for `PullTar` (`is_dir` tells the client whether
    /// the archive contains a directory tree or a single file).
    Stream {
        #[serde(default)]
        is_dir: bool,
    },
    Err {
        message: String,
    },
}

/// Options controlling how [`EnvironmentControllerServer`] listens.
#[derive(Debug, Clone, Default)]
pub struct ControllerServerOptions {
    /// Make the socket `0666` inside its private directory so an unprivileged
    /// sibling container with a different mapped UID can connect to it.
    pub world_accessible_socket: bool,
}

/// Running async Unix-socket remote controller for a single Environment driver.
///
/// Call [`Self::stop`] to await graceful shutdown of all in-flight handlers
/// and unlink the socket. Dropping without calling `stop()` signals shutdown
/// immediately and removes the socket file.
pub struct EnvironmentControllerServer {
    socket_path: PathBuf,
    stop_tx: watch::Sender<bool>,
    accept_task: JoinHandle<BTreeSet<String>>,
}

impl EnvironmentControllerServer {
    /// Start serving `driver` on `socket_path` on the current Tokio runtime.
    pub fn start<D>(
        driver: Arc<D>,
        socket_path: PathBuf,
        options: ControllerServerOptions,
    ) -> anyhow::Result<Self>
    where
        D: EnvironmentDriver + 'static,
    {
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("creating socket directory {} failed", parent.display())
            })?;
        }
        let listener = UnixListener::bind(&socket_path).with_context(|| {
            format!("binding controller socket {} failed", socket_path.display())
        })?;
        if options.world_accessible_socket {
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o666))
                .with_context(|| {
                    format!(
                        "setting permissions on controller socket {} failed",
                        socket_path.display()
                    )
                })?;
        }

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let socket_for_task = socket_path.clone();

        let accept_task = tokio::spawn(async move {
            let mut workers = JoinSet::new();
            let snapshots = Arc::new(Mutex::new(BTreeSet::new()));
            loop {
                tokio::select! {
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _addr)) => {
                                let driver = Arc::clone(&driver);
                                let snapshots = Arc::clone(&snapshots);
                                let worker_stop = stop_rx.clone();
                                workers.spawn(async move {
                                    if let Err(error) = handle_connection(stream, driver.as_ref(), &snapshots, worker_stop).await {
                                        eprintln!("Environment controller request failed: {error:#}");
                                    }
                                });
                            }
                            Err(_) => {
                                if *stop_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                }
                while workers.try_join_next().is_some() {}
            }
            while workers.join_next().await.is_some() {}
            let _ = std::fs::remove_file(&socket_for_task);
            std::mem::take(&mut *snapshots.lock().unwrap())
        });

        Ok(Self {
            socket_path,
            stop_tx,
            accept_task,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Return only snapshots this controller actually took and didn't delete.
    /// A controller can exit before opening the testbed, even on success.
    pub async fn stop(mut self) -> anyhow::Result<BTreeSet<String>> {
        let _ = self.stop_tx.send(true);
        (&mut self.accept_task)
            .await
            .context("stopping the Environment controller failed")
    }
}

impl Drop for EnvironmentControllerServer {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

async fn write_response<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    response: &ControllerResponse,
) -> io::Result<()> {
    let mut encoded = serde_json::to_string(response).map_err(io::Error::other)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await
}

async fn write_ok_or_err<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    result: anyhow::Result<()>,
) -> io::Result<()> {
    let response = match result {
        Ok(()) => ControllerResponse::Ok,
        Err(error) => ControllerResponse::Err {
            message: format!("{error:#}"),
        },
    };
    write_response(writer, &response).await
}

async fn handle_connection<D: EnvironmentDriver>(
    stream: UnixStream,
    driver: &D,
    snapshots: &Mutex<BTreeSet<String>>,
    stop_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(());
    }
    let request: ControllerRequest = match serde_json::from_str(line.trim_end()) {
        Ok(req) => req,
        Err(error) => {
            let _ = write_ok_or_err(
                &mut write_half,
                Err(anyhow::anyhow!("invalid controller request: {error}")),
            )
            .await;
            return Ok(());
        }
    };

    let mut backend = DriverVirtBackend { driver, snapshots };
    match request {
        ControllerRequest::Capabilities => {
            let capabilities = RemoteCapabilities::from_driver(driver).await;
            write_response(
                &mut write_half,
                &ControllerResponse::Capabilities { capabilities },
            )
            .await?;
        }
        ControllerRequest::Snapshot { name } => {
            write_ok_or_err(&mut write_half, backend.snapshot(&name).await).await?;
        }
        ControllerRequest::Restore { name } => {
            write_ok_or_err(&mut write_half, driver.restore_snapshot(&name).await).await?;
        }
        ControllerRequest::DeleteSnapshot { name } => {
            write_ok_or_err(&mut write_half, backend.delete_snapshot(&name).await).await?;
        }
        ControllerRequest::Reboot { prepare_only } => {
            write_ok_or_err(&mut write_half, driver.reboot_resource(prepare_only).await).await?;
        }
        ControllerRequest::Exec { cmd, user } => {
            let stream = reader.into_inner().reunite(write_half)?;
            handle_exec_request(stream, driver, &cmd, user.as_deref(), false, stop_rx).await?;
        }
        ControllerRequest::Shell { cwd, env } => {
            let mut shell_cmd = vec!["sh".to_string(), "-c".to_string()];
            let mut script = String::new();
            if let Some(dir) = cwd.as_deref().filter(|d| !d.is_empty()) {
                script.push_str(&format!(
                    "cd {} 2>/dev/null || cd /; ",
                    crate::apt::shell_quote(dir)
                ));
            }
            for assignment in &env {
                if let Some((k, v)) = assignment.split_once('=')
                    && !k.is_empty()
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    script.push_str(&format!("export {k}={}; ", crate::apt::shell_quote(v)));
                }
            }
            script.push_str("exec \"${SHELL:-/bin/sh}\" -i");
            shell_cmd.push(script);
            let stream = reader.into_inner().reunite(write_half)?;
            handle_exec_request(stream, driver, &shell_cmd, None, true, stop_rx).await?;
        }
        ControllerRequest::PushTar {
            remote,
            is_dir,
            user,
        } => {
            // Acknowledge readiness so the client can safely stream raw tar
            // bytes without racing our line read.
            write_response(&mut write_half, &ControllerResponse::Ok).await?;
            let res = driver
                .push_tar_stream(&mut reader, &remote, is_dir, user.as_deref())
                .await;
            write_ok_or_err(&mut write_half, res).await?;
        }
        ControllerRequest::PullTar { remote, is_dir } => {
            let resolved_is_dir = match is_dir {
                Some(explicit) => explicit,
                None => {
                    let probed = crate::driver::probe_remote_is_dir(
                        &remote,
                        &mut |cmd, user, stdin, stdout| async move {
                            let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
                            driver
                                .spawn_raw_exec(
                                    &refs,
                                    user.as_deref(),
                                    false,
                                    stdin,
                                    stdout,
                                    Stdio::piped(),
                                )
                                .await
                        },
                    )
                    .await;
                    match probed {
                        Ok(flag) => flag,
                        Err(error) => {
                            write_ok_or_err(&mut write_half, Err(error)).await?;
                            return Ok(());
                        }
                    }
                }
            };
            write_response(
                &mut write_half,
                &ControllerResponse::Stream {
                    is_dir: resolved_is_dir,
                },
            )
            .await?;
            let res = driver
                .pull_tar_stream(&remote, resolved_is_dir, &mut write_half)
                .await;
            let _ = write_half.shutdown().await;
            res?;
        }
        ControllerRequest::VirtSession {
            preserve_on_close,
            extra_capabilities,
            exec_prefix,
        } => {
            write_response(&mut write_half, &ControllerResponse::Ok).await?;
            let options = crate::test::autopkgtest_virt::VirtSessionOptions {
                extra_capabilities,
                preserve_on_close,
                exec_prefix,
            };
            // Ignore BrokenPipe on shutdown (autopkgtest closes stdout before `quit`).
            if let Err(error) = crate::test::autopkgtest_virt::serve_autopkgtest_virt(
                &mut backend,
                &options,
                &mut reader,
                &mut write_half,
            )
            .await
                && !error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
            {
                return Err(error.context("serving the autopkgtest virt session failed"));
            }
        }
    }
    Ok(())
}

/// The host client and the container relay share snapshot accounting.
struct DriverVirtBackend<'a, D: EnvironmentDriver> {
    driver: &'a D,
    snapshots: &'a Mutex<BTreeSet<String>>,
}

impl<D: EnvironmentDriver> VirtBackend for DriverVirtBackend<'_, D> {
    async fn capabilities(&mut self) -> anyhow::Result<RemoteCapabilities> {
        Ok(RemoteCapabilities::from_driver(self.driver).await)
    }

    async fn snapshot(&mut self, name: &str) -> anyhow::Result<()> {
        self.driver.create_snapshot(name).await?;
        self.snapshots.lock().unwrap().insert(name.to_string());
        Ok(())
    }

    async fn restore(&mut self, name: &str) -> anyhow::Result<()> {
        self.driver.restore_snapshot(name).await
    }

    async fn delete_snapshot(&mut self, name: &str) -> anyhow::Result<()> {
        self.driver.delete_snapshot(name).await?;
        self.snapshots.lock().unwrap().remove(name);
        Ok(())
    }

    async fn reboot(&mut self, prepare_only: bool) -> anyhow::Result<()> {
        self.driver.reboot_resource(prepare_only).await
    }

    async fn exec_capture(&mut self, cmd: &[&str]) -> anyhow::Result<(i32, String, String)> {
        let child = self
            .driver
            .spawn_raw_exec(
                cmd,
                None,
                false,
                Stdio::null(),
                Stdio::piped(),
                Stdio::piped(),
            )
            .await?;
        let out = child.wait_with_output().await?;
        Ok((
            crate::subprocess::shell_exit_code(out.status),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }

    async fn push_path(
        &mut self,
        _local: &Path,
        _remote: &str,
        _is_dir: Option<bool>,
    ) -> anyhow::Result<()> {
        bail!("copydown in remote VirtSession must be streamed by the relay via push_tar")
    }

    async fn pull_path(
        &mut self,
        _remote: &str,
        _local: &Path,
        _is_dir: Option<bool>,
    ) -> anyhow::Result<()> {
        bail!("copyup in remote VirtSession must be streamed by the relay via pull_tar")
    }

    async fn shell(&mut self, _cwd: Option<&str>, _env: &[String]) -> anyhow::Result<i32> {
        bail!("shell in remote VirtSession must pass TTY fds from the relay via shell")
    }
}

/// Handle an `Exec` or `Shell` request by receiving `[stdin, stdout, stderr]`
/// via `SCM_RIGHTS`, spawning the command directly with those kernel file
/// descriptions, and terminating the child if the client disconnects before
/// completion (e.g. autopkgtest timeout killing the proxy/shim).
async fn handle_exec_request<D: EnvironmentDriver>(
    mut stream: UnixStream,
    driver: &D,
    cmd: &[String],
    user: Option<&str>,
    tty: bool,
    mut stop_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    if cmd.is_empty() {
        write_response(
            &mut stream,
            &ControllerResponse::Err {
                message: "exec command must not be empty".to_string(),
            },
        )
        .await?;
        return Ok(());
    }
    // Tell the client we are ready for the SCM_RIGHTS ancillary message so it
    // never merges into the JSON line buffer.
    write_response(&mut stream, &ControllerResponse::Ok).await?;
    let [stdin_fd, stdout_fd, stderr_fd] = match recv_stdio_fds_async(&stream).await {
        Ok(fds) => fds,
        Err(error) => {
            let _ = write_response(
                &mut stream,
                &ControllerResponse::Err {
                    message: format!("receiving stdio fds failed: {error}"),
                },
            )
            .await;
            return Ok(());
        }
    };
    let effective_tty = tty && unsafe { libc::isatty(stdin_fd.as_raw_fd()) == 1 };
    let cmd_refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let mut child = match driver
        .spawn_raw_exec(
            &cmd_refs,
            user,
            effective_tty,
            Stdio::from(stdin_fd),
            Stdio::from(stdout_fd),
            Stdio::from(stderr_fd),
        )
        .await
    {
        Ok(child) => child,
        Err(error) => {
            let _ = write_response(
                &mut stream,
                &ControllerResponse::Err {
                    message: format!("spawning command failed: {error}"),
                },
            )
            .await;
            return Ok(());
        }
    };

    // Wait concurrently on child exit, peer socket EOF/error, and server
    // shutdown so killing the client terminates the spawned command cleanly
    // with zero polling.
    let exit_code = tokio::select! {
        status = child.wait() => {
            crate::subprocess::shell_exit_code(status?)
        }
        _ = wait_peer_disconnect(&stream) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Ok(());
        }
        changed = stop_rx.changed() => {
            if changed.is_err() || *stop_rx.borrow() {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Ok(());
            }
            crate::subprocess::shell_exit_code(child.wait().await?)
        }
    };
    let _ = write_response(&mut stream, &ControllerResponse::Exit { code: exit_code }).await;
    Ok(())
}

/// Resolves once the remote peer closes or errors the socket.
async fn wait_peer_disconnect(stream: &UnixStream) {
    let mut buf = [0u8; 16];
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        match stream.try_read(&mut buf) {
            Ok(0) => return,
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => return,
        }
    }
}

// ── Client ────────────────────────────────────────────────────────────────────

/// Async client for talking to an [`EnvironmentControllerServer`] over a Unix socket.
#[derive(Debug, Clone)]
pub struct EnvironmentControllerClient {
    socket_path: PathBuf,
}

impl EnvironmentControllerClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    async fn connect(&self) -> anyhow::Result<UnixStream> {
        UnixStream::connect(&self.socket_path)
            .await
            .with_context(|| {
                format!(
                    "connecting to environment controller socket {} failed",
                    self.socket_path.display()
                )
            })
    }

    async fn send_request<W: tokio::io::AsyncWrite + Unpin>(
        writer: &mut W,
        req: &ControllerRequest,
    ) -> anyhow::Result<()> {
        let mut encoded = serde_json::to_string(req)?;
        encoded.push('\n');
        writer.write_all(encoded.as_bytes()).await?;
        writer.flush().await?;
        Ok(())
    }

    async fn read_response<R: tokio::io::AsyncBufRead + Unpin>(
        reader: &mut R,
    ) -> anyhow::Result<ControllerResponse> {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            bail!("environment controller closed connection unexpectedly");
        }
        serde_json::from_str(line.trim_end()).context("parsing controller response failed")
    }

    async fn simple_request(&self, req: &ControllerRequest) -> anyhow::Result<ControllerResponse> {
        let stream = self.connect().await?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        Self::send_request(&mut write_half, req).await?;
        Self::read_response(&mut reader).await
    }

    async fn expect_ok(&self, req: &ControllerRequest, op: &str) -> anyhow::Result<()> {
        match self.simple_request(req).await? {
            ControllerResponse::Ok => Ok(()),
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to {op}: {other:?}"),
        }
    }

    pub async fn capabilities(&self) -> anyhow::Result<RemoteCapabilities> {
        match self
            .simple_request(&ControllerRequest::Capabilities)
            .await?
        {
            ControllerResponse::Capabilities { capabilities } => Ok(capabilities),
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to capabilities: {other:?}"),
        }
    }

    pub async fn snapshot(&self, name: &str) -> anyhow::Result<()> {
        self.expect_ok(
            &ControllerRequest::Snapshot {
                name: name.to_string(),
            },
            "snapshot",
        )
        .await
    }

    pub async fn restore(&self, name: &str) -> anyhow::Result<()> {
        self.expect_ok(
            &ControllerRequest::Restore {
                name: name.to_string(),
            },
            "restore",
        )
        .await
    }

    pub async fn delete_snapshot(&self, name: &str) -> anyhow::Result<()> {
        self.expect_ok(
            &ControllerRequest::DeleteSnapshot {
                name: name.to_string(),
            },
            "delete_snapshot",
        )
        .await
    }

    pub async fn reboot(&self, prepare_only: bool) -> anyhow::Result<()> {
        self.expect_ok(&ControllerRequest::Reboot { prepare_only }, "reboot")
            .await
    }

    async fn run_stdio_op(
        &self,
        req: &ControllerRequest,
        op: &str,
        fds: [RawFd; 3],
    ) -> anyhow::Result<i32> {
        let stream = self.connect().await?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        Self::send_request(&mut write_half, req).await?;
        match Self::read_response(&mut reader).await? {
            ControllerResponse::Ok => {}
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to {op} handshake: {other:?}"),
        }
        let stream = reader.into_inner().reunite(write_half)?;
        send_stdio_fds_async(&stream, fds)
            .await
            .with_context(|| format!("sending stdio fds for {op} failed"))?;
        let (read_half, _write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        match Self::read_response(&mut reader).await? {
            ControllerResponse::Exit { code } => Ok(code),
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to {op} result: {other:?}"),
        }
    }

    /// Execute `cmd` inside the controlled Environment using the provided raw
    /// stdio descriptors (passed via `SCM_RIGHTS`). Returns the command's exit
    /// code.
    pub async fn exec_with_stdio(
        &self,
        cmd: &[String],
        user: Option<&str>,
        stdin_fd: RawFd,
        stdout_fd: RawFd,
        stderr_fd: RawFd,
    ) -> anyhow::Result<i32> {
        self.run_stdio_op(
            &ControllerRequest::Exec {
                cmd: cmd.to_vec(),
                user: user.map(str::to_string),
            },
            "exec",
            [stdin_fd, stdout_fd, stderr_fd],
        )
        .await
    }

    /// Run an interactive shell inside the controlled Environment using the
    /// provided stdio descriptors.
    pub async fn shell_with_stdio(
        &self,
        cwd: Option<&str>,
        env: &[String],
        stdin_fd: RawFd,
        stdout_fd: RawFd,
        stderr_fd: RawFd,
    ) -> anyhow::Result<i32> {
        self.run_stdio_op(
            &ControllerRequest::Shell {
                cwd: cwd.map(str::to_string),
                env: env.to_vec(),
            },
            "shell",
            [stdin_fd, stdout_fd, stderr_fd],
        )
        .await
    }

    /// Push a local file or directory to `remote` by streaming a tar archive
    /// directly over the socket (zero intermediate storage).
    ///
    /// When `is_dir` is `None`, probes `local` via `symlink_metadata` so
    /// directories work even without trailing slashes (required by autopkgtest
    /// 6.x `copydown`).
    pub async fn push_path(
        &self,
        local: &Path,
        remote: &str,
        is_dir: Option<bool>,
        user: Option<&str>,
    ) -> anyhow::Result<()> {
        let is_dir = match is_dir {
            Some(flag) => flag,
            None => std::fs::symlink_metadata(local)
                .with_context(|| format!("checking local path '{}' failed", local.display()))?
                .is_dir(),
        };
        let stream = self.connect().await?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        Self::send_request(
            &mut write_half,
            &ControllerRequest::PushTar {
                remote: remote.to_string(),
                is_dir,
                user: user.map(str::to_string),
            },
        )
        .await?;
        match Self::read_response(&mut reader).await? {
            ControllerResponse::Ok => {}
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to push_tar handshake: {other:?}"),
        }

        let (pipe_reader, pipe_writer) = io::pipe()?;
        let mut async_pipe_reader =
            tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(pipe_reader))
                .context("wrapping tar pipe reader failed")?;

        let local_owned = local.to_path_buf();
        let remote_owned = remote.to_string();
        let tar_task = tokio::task::spawn_blocking(move || {
            crate::driver::write_local_tar(pipe_writer, &local_owned, &remote_owned, is_dir)
        });

        let copy_res = tokio::io::copy(&mut async_pipe_reader, &mut write_half).await;
        let _ = write_half.shutdown().await;
        tar_task.await.context("tar builder task panicked")??;
        copy_res.context("streaming tar archive to environment controller failed")?;

        match Self::read_response(&mut reader).await? {
            ControllerResponse::Ok => Ok(()),
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to push_tar result: {other:?}"),
        }
    }

    /// Pull `remote` from the controlled Environment into `local` by reading a
    /// tar archive directly from the socket (zero intermediate storage).
    ///
    /// When `is_dir` is `None`, the server probes `remote` in the testbed and
    /// reports the resolved type in the `Stream` response header.
    pub async fn pull_path(
        &self,
        remote: &str,
        local: &Path,
        is_dir: Option<bool>,
    ) -> anyhow::Result<()> {
        let stream = self.connect().await?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        Self::send_request(
            &mut write_half,
            &ControllerRequest::PullTar {
                remote: remote.to_string(),
                is_dir,
            },
        )
        .await?;
        let is_dir = match Self::read_response(&mut reader).await? {
            ControllerResponse::Stream { is_dir } => is_dir,
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to pull_tar: {other:?}"),
        };

        let (pipe_reader, pipe_writer) = io::pipe()?;
        let mut async_pipe_writer =
            tokio::net::unix::pipe::Sender::from_owned_fd(OwnedFd::from(pipe_writer))
                .context("wrapping tar pipe writer failed")?;

        let local_owned = local.to_path_buf();
        let remote_owned = remote.to_string();
        let unpack_task = tokio::task::spawn_blocking(move || {
            crate::driver::unpack_local_tar(pipe_reader, &remote_owned, &local_owned, is_dir)
        });

        let copy_res = tokio::io::copy(&mut reader, &mut async_pipe_writer).await;
        drop(async_pipe_writer);
        let unpack_res = unpack_task.await.context("tar unpack task panicked")?;
        unpack_res?;
        copy_res.context("reading tar stream from environment controller failed")?;
        Ok(())
    }
}

// ── SCM_RIGHTS fd passing ─────────────────────────────────────────────────────

async fn send_stdio_fds_async(stream: &UnixStream, fds: [RawFd; 3]) -> io::Result<()> {
    stream
        .async_io(Interest::WRITABLE, || {
            send_stdio_fds(stream.as_raw_fd(), fds)
        })
        .await
}

async fn recv_stdio_fds_async(stream: &UnixStream) -> io::Result<[OwnedFd; 3]> {
    stream
        .async_io(Interest::READABLE, || recv_stdio_fds(stream.as_raw_fd()))
        .await
}

fn send_stdio_fds(sock_fd: RawFd, fds: [RawFd; 3]) -> io::Result<()> {
    let mut byte = [b'F'; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: byte.len(),
    };

    const FD_BYTES: usize = std::mem::size_of::<[RawFd; 3]>();
    let cmsg_space = unsafe { libc::CMSG_SPACE(FD_BYTES as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(FD_BYTES as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), FD_BYTES);
    }

    let sent = unsafe { libc::sendmsg(sock_fd, &msg, 0) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn recv_stdio_fds(sock_fd: RawFd) -> io::Result<[OwnedFd; 3]> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: byte.len(),
    };

    const FD_BYTES: usize = std::mem::size_of::<[RawFd; 3]>();
    let cmsg_space = unsafe { libc::CMSG_SPACE(FD_BYTES as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    let received = unsafe { libc::recvmsg(sock_fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if received < 0 {
        return Err(io::Error::last_os_error());
    }
    if received == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer closed socket before sending stdio fds",
        ));
    }

    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    while !cmsg.is_null() {
        unsafe {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_len =
                    ((*cmsg).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
                if data_len >= FD_BYTES {
                    let mut raw = [0 as RawFd; 3];
                    std::ptr::copy_nonoverlapping(
                        libc::CMSG_DATA(cmsg),
                        raw.as_mut_ptr().cast::<u8>(),
                        FD_BYTES,
                    );
                    return Ok([
                        OwnedFd::from_raw_fd(raw[0]),
                        OwnedFd::from_raw_fd(raw[1]),
                        OwnedFd::from_raw_fd(raw[2]),
                    ]);
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "missing SCM_RIGHTS stdio file descriptors",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::io::{Read, Write};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio::process::Command;

    use crate::driver::{AttachedMount, CommandOptions, DriverType, ResourceStatus, Workdir};
    use crate::subprocess::CommandResult;

    struct FakeDriver {
        snapshots: Mutex<Vec<String>>,
        restored: Mutex<Vec<String>>,
        rebooted: AtomicBool,
    }

    impl FakeDriver {
        fn new() -> Self {
            Self {
                snapshots: Mutex::new(Vec::new()),
                restored: Mutex::new(Vec::new()),
                rebooted: AtomicBool::new(false),
            }
        }
    }

    impl EnvironmentDriver for FakeDriver {
        fn driver_metadata(&self) -> HashMap<String, String> {
            HashMap::new()
        }

        async fn run_command(
            &self,
            _cmd: &[&str],
            _cwd: &Path,
            _options: CommandOptions<'_>,
        ) -> io::Result<CommandResult> {
            unreachable!()
        }

        async fn interactive_shell(
            &self,
            _cwd: Workdir<'_>,
            _user: Option<&str>,
        ) -> io::Result<i32> {
            Ok(0)
        }

        async fn push_file(
            &self,
            _local: &Path,
            _remote: &str,
            _recursive: bool,
            _user: Option<&str>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn pull_file(
            &self,
            _remote: &str,
            _local: &Path,
            _recursive: bool,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn push_tar_stream<R: AsyncRead + Unpin + Send + ?Sized>(
            &self,
            reader: &mut R,
            remote: &str,
            is_dir: bool,
            user: Option<&str>,
        ) -> anyhow::Result<()> {
            crate::driver::push_tar_stream_via_exec(
                reader,
                remote,
                is_dir,
                user,
                |cmd, _u, stdin, stdout| async move {
                    Command::new(&cmd[0])
                        .args(&cmd[1..])
                        .stdin(stdin)
                        .stdout(stdout)
                        .stderr(Stdio::piped())
                        .spawn()
                },
            )
            .await
        }

        async fn pull_tar_stream<W: AsyncWrite + Unpin + Send + ?Sized>(
            &self,
            remote: &str,
            is_dir: bool,
            writer: &mut W,
        ) -> anyhow::Result<()> {
            crate::driver::pull_tar_stream_via_exec(
                remote,
                is_dir,
                writer,
                |cmd, _u, stdin, stdout| async move {
                    Command::new(&cmd[0])
                        .args(&cmd[1..])
                        .stdin(stdin)
                        .stdout(stdout)
                        .stderr(Stdio::piped())
                        .spawn()
                },
            )
            .await
        }

        async fn add_mount(
            &self,
            _name: &str,
            _host: &Path,
            _container_path: &str,
            _readonly: bool,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn remove_mount(&self, _name: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn list_mounts(&self) -> anyhow::Result<Vec<AttachedMount>> {
            Ok(Vec::new())
        }

        fn driver_type(&self) -> DriverType {
            DriverType::Lxd
        }

        fn isolation_capability(&self) -> IsolationCapability {
            IsolationCapability::Machine
        }

        async fn reset_root(&self) -> io::Result<()> {
            Ok(())
        }

        async fn probe_resource(&self) -> ResourceStatus {
            ResourceStatus::Present
        }

        fn supports_revert(&self) -> bool {
            true
        }

        async fn create_snapshot(&self, name: &str) -> anyhow::Result<()> {
            self.snapshots.lock().unwrap().push(name.to_string());
            Ok(())
        }

        async fn restore_snapshot(&self, name: &str) -> anyhow::Result<()> {
            self.restored.lock().unwrap().push(name.to_string());
            Ok(())
        }

        async fn delete_snapshot(&self, _name: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn supports_reboot(&self) -> bool {
            true
        }

        async fn reboot_resource(&self, _prepare_only: bool) -> anyhow::Result<()> {
            self.rebooted.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn spawn_raw_exec(
            &self,
            cmd: &[&str],
            _user: Option<&str>,
            _tty: bool,
            stdin: Stdio,
            stdout: Stdio,
            stderr: Stdio,
        ) -> io::Result<tokio::process::Child> {
            Command::new(cmd[0])
                .args(&cmd[1..])
                .stdin(stdin)
                .stdout(stdout)
                .stderr(stderr)
                .spawn()
        }

        async fn normal_user(&self) -> Option<String> {
            Some("ubuntu".to_string())
        }

        async fn destroy_resource(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn remote_controller_roundtrips_capabilities_snapshots_exec_and_tar() -> anyhow::Result<()>
    {
        let tmp = tempfile::Builder::new()
            .prefix("debmagic-env-ctrl-")
            .tempdir()?;
        let sock = tmp.path().join("controller.sock");
        let fake = Arc::new(FakeDriver::new());
        let server = EnvironmentControllerServer::start(
            fake.clone(),
            sock.clone(),
            ControllerServerOptions::default(),
        )?;
        let client = EnvironmentControllerClient::new(sock);

        let caps = client.capabilities().await?;
        assert_eq!(caps.isolation, "machine");
        assert!(caps.revert);
        assert!(caps.reboot);
        assert_eq!(caps.normal_user.as_deref(), Some("ubuntu"));

        client.snapshot("clean").await?;
        client.restore("clean").await?;
        client.reboot(false).await?;
        assert_eq!(*fake.snapshots.lock().unwrap(), vec!["clean"]);
        assert_eq!(*fake.restored.lock().unwrap(), vec!["clean"]);
        assert!(fake.rebooted.load(Ordering::SeqCst));

        // Test SCM_RIGHTS exec with pipes for stdin/stdout/stderr.
        let (in_r, mut in_w) = std::io::pipe()?;
        let (mut out_r, out_w) = std::io::pipe()?;
        let (mut err_r, err_w) = std::io::pipe()?;
        in_w.write_all(b"hello remote\n")?;
        drop(in_w);

        let code = client
            .exec_with_stdio(
                &[
                    "sh".into(),
                    "-c".into(),
                    "cat; echo err-line >&2; exit 7".into(),
                ],
                None,
                in_r.as_raw_fd(),
                out_w.as_raw_fd(),
                err_w.as_raw_fd(),
            )
            .await?;
        drop(in_r);
        drop(out_w);
        drop(err_w);

        let mut stdout_str = String::new();
        out_r.read_to_string(&mut stdout_str)?;
        let mut stderr_str = String::new();
        err_r.read_to_string(&mut stderr_str)?;
        assert_eq!(code, 7);
        assert_eq!(stdout_str, "hello remote\n");
        assert_eq!(stderr_str, "err-line\n");

        // Test zero-storage tar push/pull for both directory and single file.
        let src_dir = tmp.path().join("src");
        fs::create_dir_all(src_dir.join("sub"))?;
        fs::write(src_dir.join("a.txt"), "alpha")?;
        fs::write(src_dir.join("sub/b.txt"), "beta")?;

        let remote_dir = tmp.path().join("remote-dir");
        let remote_dir_str = remote_dir.to_string_lossy().into_owned();
        client
            .push_path(&src_dir, &remote_dir_str, None, None)
            .await?;
        assert_eq!(fs::read_to_string(remote_dir.join("sub/b.txt"))?, "beta");

        let pulled_dir = tmp.path().join("pulled-dir");
        client.pull_path(&remote_dir_str, &pulled_dir, None).await?;
        assert_eq!(fs::read_to_string(pulled_dir.join("a.txt"))?, "alpha");
        assert_eq!(fs::read_to_string(pulled_dir.join("sub/b.txt"))?, "beta");

        let remote_file = tmp.path().join("remote-single/renamed.txt");
        let remote_file_str = remote_file.to_string_lossy().into_owned();
        client
            .push_path(&src_dir.join("a.txt"), &remote_file_str, None, None)
            .await?;
        let pulled_file = tmp.path().join("pulled-single/out.txt");
        client
            .pull_path(&remote_file_str, &pulled_file, None)
            .await?;
        assert_eq!(fs::read_to_string(&pulled_file)?, "alpha");

        client.snapshot("temporary").await?;
        client.delete_snapshot("temporary").await?;
        assert_eq!(server.stop().await?, BTreeSet::from(["clean".to_string()]));
        Ok(())
    }
}
