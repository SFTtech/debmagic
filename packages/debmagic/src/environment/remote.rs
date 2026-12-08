//! Reusable Unix-socket remote controller for a live [`EnvironmentDriver`].
//!
//! Exposes environment operations (`capabilities`, `snapshot`, `restore`,
//! `delete_snapshot`, `reboot`, `exec` with `SCM_RIGHTS` stdio fd passing,
//! `shell` with `SCM_RIGHTS` stdio fd passing, and zero-storage streaming tar
//! `push_tar` / `pull_tar`) over a Unix domain socket. Any client — a host
//! process (`debmagic autopkgtest-virt --env-controller <sock>`) or a sibling
//! container mounting only the socket — can drive the Environment without
//! direct access to Docker/LXD/Incus sockets or the debmagic registry.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::driver::{EnvironmentDriver, IsolationCapability};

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
    pub fn from_driver(driver: &dyn EnvironmentDriver) -> Self {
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
            normal_user: driver.normal_user(),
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

/// Running Unix-socket remote controller for a single Environment driver.
///
/// Dropping the handle signals the accept loop to stop, joins all active
/// handler threads, and removes the socket file.
pub struct EnvironmentControllerServer {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl EnvironmentControllerServer {
    /// Start serving `driver` on `socket_path`.
    pub fn start(
        driver: Arc<dyn EnvironmentDriver + Send + Sync>,
        socket_path: PathBuf,
        options: ControllerServerOptions,
    ) -> anyhow::Result<Self> {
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
        listener
            .set_nonblocking(true)
            .context("setting controller socket non-blocking failed")?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let socket_for_thread = socket_path.clone();
        let active_workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let accept_thread = thread::Builder::new()
            .name("debmagic-env-controller".to_string())
            .spawn(move || {
                while !stop_loop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _addr)) => {
                            let _ = stream.set_nonblocking(false);
                            let driver = Arc::clone(&driver);
                            let stop_worker = Arc::clone(&stop_loop);
                            let handle = thread::spawn(move || {
                                let _ = handle_connection(stream, driver.as_ref(), &stop_worker);
                            });
                            if let Ok(mut workers) = active_workers.lock() {
                                workers.retain(|h| !h.is_finished());
                                workers.push(handle);
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => {
                            if stop_loop.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
                if let Ok(mut workers) = active_workers.lock() {
                    for handle in workers.drain(..) {
                        let _ = handle.join();
                    }
                }
                let _ = std::fs::remove_file(&socket_for_thread);
            })
            .context("spawning environment controller thread failed")?;

        Ok(Self {
            socket_path,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Stop the controller and wait for in-flight requests to finish.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for EnvironmentControllerServer {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn write_response(stream: &mut UnixStream, response: &ControllerResponse) -> io::Result<()> {
    let mut encoded = serde_json::to_string(response).map_err(io::Error::other)?;
    encoded.push('\n');
    stream.write_all(encoded.as_bytes())?;
    stream.flush()
}

fn write_ok_or_err(stream: &mut UnixStream, result: anyhow::Result<()>) -> io::Result<()> {
    let response = match result {
        Ok(()) => ControllerResponse::Ok,
        Err(error) => ControllerResponse::Err {
            message: format!("{error:#}"),
        },
    };
    write_response(stream, &response)
}

fn handle_connection(
    mut stream: UnixStream,
    driver: &dyn EnvironmentDriver,
    stop: &AtomicBool,
) -> anyhow::Result<()> {
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(());
        }
        // Reject unread buffered bytes for protocols that follow immediately
        // with raw binary / SCM_RIGHTS data — client must send only one line
        // before waiting or switching to raw stream.
    }
    let request: ControllerRequest = match serde_json::from_str(line.trim_end()) {
        Ok(req) => req,
        Err(error) => {
            let _ = write_ok_or_err(
                &mut stream,
                Err(anyhow::anyhow!("invalid controller request: {error}")),
            );
            return Ok(());
        }
    };

    match request {
        ControllerRequest::Capabilities => {
            let capabilities = RemoteCapabilities::from_driver(driver);
            write_response(
                &mut stream,
                &ControllerResponse::Capabilities { capabilities },
            )?;
        }
        ControllerRequest::Snapshot { name } => {
            write_ok_or_err(&mut stream, driver.create_snapshot(&name))?;
        }
        ControllerRequest::Restore { name } => {
            write_ok_or_err(&mut stream, driver.restore_snapshot(&name))?;
        }
        ControllerRequest::DeleteSnapshot { name } => {
            write_ok_or_err(&mut stream, driver.delete_snapshot(&name))?;
        }
        ControllerRequest::Reboot { prepare_only } => {
            write_ok_or_err(&mut stream, driver.reboot_resource(prepare_only))?;
        }
        ControllerRequest::Exec { cmd, user } => {
            handle_exec_request(&mut stream, driver, &cmd, user.as_deref(), false, stop)?;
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
            handle_exec_request(&mut stream, driver, &shell_cmd, None, true, stop)?;
        }
        ControllerRequest::PushTar {
            remote,
            is_dir,
            user,
        } => {
            // Acknowledge readiness so the client can safely stream raw tar
            // bytes without racing our line read.
            write_response(&mut stream, &ControllerResponse::Ok)?;
            let res = driver.push_tar_stream(&mut stream, &remote, is_dir, user.as_deref());
            write_ok_or_err(&mut stream, res)?;
        }
        ControllerRequest::PullTar { remote, is_dir } => {
            let resolved_is_dir = match is_dir {
                Some(explicit) => explicit,
                None => {
                    let probed = crate::driver::probe_remote_is_dir(
                        &remote,
                        &mut |cmd, user, stdin, stdout| {
                            driver.spawn_raw_exec(cmd, user, false, stdin, stdout, Stdio::piped())
                        },
                    );
                    match probed {
                        Ok(flag) => flag,
                        Err(error) => {
                            write_ok_or_err(&mut stream, Err(error))?;
                            return Ok(());
                        }
                    }
                }
            };
            write_response(
                &mut stream,
                &ControllerResponse::Stream {
                    is_dir: resolved_is_dir,
                },
            )?;
            let res = driver.pull_tar_stream(&remote, resolved_is_dir, &mut stream);
            let _ = stream.shutdown(std::net::Shutdown::Write);
            res?;
        }
        ControllerRequest::VirtSession {
            preserve_on_close,
            extra_capabilities,
            exec_prefix,
        } => {
            write_response(&mut stream, &ControllerResponse::Ok)?;
            let mut backend = DriverVirtBackend::new(driver);
            let options = crate::test::autopkgtest_virt::VirtSessionOptions {
                extra_capabilities,
                preserve_on_close,
                exec_prefix,
            };
            let reader_stream = stream.try_clone()?;
            let mut reader = BufReader::new(reader_stream);
            // Ignore BrokenPipe on shutdown (autopkgtest closes stdout before `quit`).
            let _ = crate::test::autopkgtest_virt::serve_autopkgtest_virt(
                &mut backend,
                &options,
                &mut reader,
                &mut stream,
            );
        }
    }
    Ok(())
}

/// [`crate::test::autopkgtest_virt::VirtBackend`] backed directly by an in-process
/// [`EnvironmentDriver`] (used when the host serves a `VirtSession` directly over
/// a Unix socket for the thin container relay).
struct DriverVirtBackend<'a> {
    driver: &'a dyn EnvironmentDriver,
}

impl<'a> DriverVirtBackend<'a> {
    fn new(driver: &'a dyn EnvironmentDriver) -> Self {
        Self { driver }
    }
}

impl crate::test::autopkgtest_virt::VirtBackend for DriverVirtBackend<'_> {
    fn capabilities(&mut self) -> anyhow::Result<RemoteCapabilities> {
        Ok(RemoteCapabilities::from_driver(self.driver))
    }

    fn snapshot(&mut self, name: &str) -> anyhow::Result<()> {
        self.driver.create_snapshot(name)
    }

    fn restore(&mut self, name: &str) -> anyhow::Result<()> {
        self.driver.restore_snapshot(name)
    }

    fn delete_snapshot(&mut self, name: &str) -> anyhow::Result<()> {
        self.driver.delete_snapshot(name)
    }

    fn reboot(&mut self, prepare_only: bool) -> anyhow::Result<()> {
        self.driver.reboot_resource(prepare_only)
    }

    fn exec_capture(&mut self, cmd: &[&str]) -> anyhow::Result<(i32, String, String)> {
        let child = self.driver.spawn_raw_exec(
            cmd,
            None,
            false,
            Stdio::null(),
            Stdio::piped(),
            Stdio::piped(),
        )?;
        let out = child.wait_with_output()?;
        Ok((
            crate::subprocess::shell_exit_code(out.status),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }

    fn push_path(
        &mut self,
        _local: &Path,
        _remote: &str,
        _is_dir: Option<bool>,
    ) -> anyhow::Result<()> {
        bail!("copydown in remote VirtSession must be streamed by the relay via push_tar")
    }

    fn pull_path(
        &mut self,
        _remote: &str,
        _local: &Path,
        _is_dir: Option<bool>,
    ) -> anyhow::Result<()> {
        bail!("copyup in remote VirtSession must be streamed by the relay via pull_tar")
    }

    fn shell(&mut self, _cwd: Option<&str>, _env: &[String]) -> anyhow::Result<i32> {
        bail!("shell in remote VirtSession must pass TTY fds from the relay via shell")
    }
}

/// Handle an `Exec` or `Shell` request by receiving `[stdin, stdout, stderr]`
/// via `SCM_RIGHTS`, spawning the command directly with those kernel file
/// descriptions, and terminating the child if the client disconnects before
/// completion (e.g. autopkgtest timeout killing the proxy/shim).
fn handle_exec_request(
    stream: &mut UnixStream,
    driver: &dyn EnvironmentDriver,
    cmd: &[String],
    user: Option<&str>,
    tty: bool,
    stop: &AtomicBool,
) -> anyhow::Result<()> {
    if cmd.is_empty() {
        write_response(
            stream,
            &ControllerResponse::Err {
                message: "exec command must not be empty".to_string(),
            },
        )?;
        return Ok(());
    }
    // Tell the client we are ready for the SCM_RIGHTS ancillary message so it
    // never merges into the JSON line buffer.
    write_response(stream, &ControllerResponse::Ok)?;
    let [stdin_fd, stdout_fd, stderr_fd] = match recv_stdio_fds(stream.as_raw_fd()) {
        Ok(fds) => fds,
        Err(error) => {
            let _ = write_response(
                stream,
                &ControllerResponse::Err {
                    message: format!("receiving stdio fds failed: {error}"),
                },
            );
            return Ok(());
        }
    };
    let effective_tty = tty && unsafe { libc::isatty(stdin_fd.as_raw_fd()) == 1 };
    let cmd_refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let mut child = match driver.spawn_raw_exec(
        &cmd_refs,
        user,
        effective_tty,
        Stdio::from(stdin_fd),
        Stdio::from(stdout_fd),
        Stdio::from(stderr_fd),
    ) {
        Ok(child) => child,
        Err(error) => {
            let _ = write_response(
                stream,
                &ControllerResponse::Err {
                    message: format!("spawning command failed: {error}"),
                },
            );
            return Ok(());
        }
    };

    // Poll both the child exit and socket peer disconnect so killing the
    // client process terminates the spawned command cleanly instead of
    // leaving orphaned processes inside the testbed.
    let _ = stream.set_nonblocking(true);
    let mut probe = [0u8; 1];
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break crate::subprocess::shell_exit_code(status);
        }
        if stop.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(());
        }
        match stream.read(&mut probe) {
            Ok(0) => {
                // Client closed connection / died: kill child cleanly.
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(15));
    };
    let _ = stream.set_nonblocking(false);
    let _ = write_response(stream, &ControllerResponse::Exit { code: exit_code });
    Ok(())
}

// ── Client ────────────────────────────────────────────────────────────────────

/// Client for talking to an [`EnvironmentControllerServer`] over a Unix socket.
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

    fn connect(&self) -> anyhow::Result<UnixStream> {
        UnixStream::connect(&self.socket_path).with_context(|| {
            format!(
                "connecting to environment controller socket {} failed",
                self.socket_path.display()
            )
        })
    }

    fn send_request(stream: &mut UnixStream, req: &ControllerRequest) -> anyhow::Result<()> {
        let mut encoded = serde_json::to_string(req)?;
        encoded.push('\n');
        stream.write_all(encoded.as_bytes())?;
        stream.flush()?;
        Ok(())
    }

    fn read_response(stream: &UnixStream) -> anyhow::Result<ControllerResponse> {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            bail!("environment controller closed connection unexpectedly");
        }
        serde_json::from_str(line.trim_end()).context("parsing controller response failed")
    }

    fn simple_request(&self, req: &ControllerRequest) -> anyhow::Result<ControllerResponse> {
        let mut stream = self.connect()?;
        Self::send_request(&mut stream, req)?;
        Self::read_response(&stream)
    }

    fn expect_ok(&self, req: &ControllerRequest, op: &str) -> anyhow::Result<()> {
        match self.simple_request(req)? {
            ControllerResponse::Ok => Ok(()),
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to {op}: {other:?}"),
        }
    }

    pub fn capabilities(&self) -> anyhow::Result<RemoteCapabilities> {
        match self.simple_request(&ControllerRequest::Capabilities)? {
            ControllerResponse::Capabilities { capabilities } => Ok(capabilities),
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to capabilities: {other:?}"),
        }
    }

    pub fn snapshot(&self, name: &str) -> anyhow::Result<()> {
        self.expect_ok(
            &ControllerRequest::Snapshot {
                name: name.to_string(),
            },
            "snapshot",
        )
    }

    pub fn restore(&self, name: &str) -> anyhow::Result<()> {
        self.expect_ok(
            &ControllerRequest::Restore {
                name: name.to_string(),
            },
            "restore",
        )
    }

    pub fn delete_snapshot(&self, name: &str) -> anyhow::Result<()> {
        self.expect_ok(
            &ControllerRequest::DeleteSnapshot {
                name: name.to_string(),
            },
            "delete_snapshot",
        )
    }

    pub fn reboot(&self, prepare_only: bool) -> anyhow::Result<()> {
        self.expect_ok(&ControllerRequest::Reboot { prepare_only }, "reboot")
    }

    fn run_stdio_op(
        &self,
        req: &ControllerRequest,
        op: &str,
        fds: [RawFd; 3],
    ) -> anyhow::Result<i32> {
        let mut stream = self.connect()?;
        Self::send_request(&mut stream, req)?;
        match Self::read_response(&stream)? {
            ControllerResponse::Ok => {}
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to {op} handshake: {other:?}"),
        }
        send_stdio_fds(stream.as_raw_fd(), fds)
            .with_context(|| format!("sending stdio fds for {op} failed"))?;
        match Self::read_response(&stream)? {
            ControllerResponse::Exit { code } => Ok(code),
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to {op} result: {other:?}"),
        }
    }

    /// Execute `cmd` inside the controlled Environment using the provided raw
    /// stdio descriptors (passed via `SCM_RIGHTS`). Returns the command's exit
    /// code.
    pub fn exec_with_stdio(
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
    }

    /// Run an interactive shell inside the controlled Environment using the
    /// provided stdio descriptors.
    pub fn shell_with_stdio(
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
    }

    /// Push a local file or directory to `remote` by streaming a tar archive
    /// directly over the socket (zero intermediate storage).
    ///
    /// When `is_dir` is `None`, probes `local` via `symlink_metadata` so
    /// directories work even without trailing slashes (required by autopkgtest
    /// 6.x `copydown`).
    pub fn push_path(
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
        let mut stream = self.connect()?;
        Self::send_request(
            &mut stream,
            &ControllerRequest::PushTar {
                remote: remote.to_string(),
                is_dir,
                user: user.map(str::to_string),
            },
        )?;
        match Self::read_response(&stream)? {
            ControllerResponse::Ok => {}
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to push_tar handshake: {other:?}"),
        }
        crate::driver::write_local_tar(&mut stream, local, remote, is_dir)?;
        stream.shutdown(std::net::Shutdown::Write)?;
        match Self::read_response(&stream)? {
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
    pub fn pull_path(&self, remote: &str, local: &Path, is_dir: Option<bool>) -> anyhow::Result<()> {
        let mut stream = self.connect()?;
        Self::send_request(
            &mut stream,
            &ControllerRequest::PullTar {
                remote: remote.to_string(),
                is_dir,
            },
        )?;
        let mut reader = BufReader::new(stream);
        let mut header_line = String::new();
        let n = reader.read_line(&mut header_line)?;
        if n == 0 {
            bail!("environment controller closed connection before pull_tar stream");
        }
        let is_dir = match serde_json::from_str::<ControllerResponse>(header_line.trim_end())
            .context("parsing pull_tar header failed")?
        {
            ControllerResponse::Stream { is_dir } => is_dir,
            ControllerResponse::Err { message } => bail!("{message}"),
            other => bail!("unexpected controller response to pull_tar: {other:?}"),
        };
        crate::driver::unpack_local_tar(reader, remote, local, is_dir)
    }
}

// ── SCM_RIGHTS fd passing ─────────────────────────────────────────────────────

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
    use std::process::Command;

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

        fn run_command(
            &self,
            _cmd: &[&str],
            _cwd: &Path,
            _options: CommandOptions<'_>,
        ) -> io::Result<CommandResult> {
            unreachable!()
        }

        fn interactive_shell(&self, _cwd: Workdir<'_>, _user: Option<&str>) -> io::Result<i32> {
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

        fn pull_file(&self, _remote: &str, _local: &Path, _recursive: bool) -> anyhow::Result<()> {
            Ok(())
        }

        fn push_tar_stream(
            &self,
            reader: &mut dyn Read,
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
            writer: &mut dyn Write,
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
            IsolationCapability::Machine
        }

        fn reset_root(&self) -> io::Result<()> {
            Ok(())
        }

        fn probe_resource(&self) -> ResourceStatus {
            ResourceStatus::Present
        }

        fn supports_revert(&self) -> bool {
            true
        }

        fn create_snapshot(&self, name: &str) -> anyhow::Result<()> {
            self.snapshots.lock().unwrap().push(name.to_string());
            Ok(())
        }

        fn restore_snapshot(&self, name: &str) -> anyhow::Result<()> {
            self.restored.lock().unwrap().push(name.to_string());
            Ok(())
        }

        fn supports_reboot(&self) -> bool {
            true
        }

        fn reboot_resource(&self, _prepare_only: bool) -> anyhow::Result<()> {
            self.rebooted.store(true, Ordering::SeqCst);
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
        ) -> io::Result<std::process::Child> {
            Command::new(cmd[0])
                .args(&cmd[1..])
                .stdin(stdin)
                .stdout(stdout)
                .stderr(stderr)
                .spawn()
        }

        fn normal_user(&self) -> Option<String> {
            Some("ubuntu".to_string())
        }

        fn destroy_resource(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn remote_controller_roundtrips_capabilities_snapshots_exec_and_tar() -> anyhow::Result<()> {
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

        let caps = client.capabilities()?;
        assert_eq!(caps.isolation, "machine");
        assert!(caps.revert);
        assert!(caps.reboot);
        assert_eq!(caps.normal_user.as_deref(), Some("ubuntu"));

        client.snapshot("clean")?;
        client.restore("clean")?;
        client.reboot(false)?;
        assert_eq!(*fake.snapshots.lock().unwrap(), vec!["clean"]);
        assert_eq!(*fake.restored.lock().unwrap(), vec!["clean"]);
        assert!(fake.rebooted.load(Ordering::SeqCst));

        // Test SCM_RIGHTS exec with pipes for stdin/stdout/stderr.
        let (in_r, mut in_w) = std::io::pipe()?;
        let (mut out_r, out_w) = std::io::pipe()?;
        let (mut err_r, err_w) = std::io::pipe()?;
        in_w.write_all(b"hello remote\n")?;
        drop(in_w);

        let code = client.exec_with_stdio(
            &[
                "sh".into(),
                "-c".into(),
                "cat; echo err-line >&2; exit 7".into(),
            ],
            None,
            in_r.as_raw_fd(),
            out_w.as_raw_fd(),
            err_w.as_raw_fd(),
        )?;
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
        client.push_path(&src_dir, &remote_dir_str, None, None)?;
        assert_eq!(fs::read_to_string(remote_dir.join("sub/b.txt"))?, "beta");

        let pulled_dir = tmp.path().join("pulled-dir");
        client.pull_path(&remote_dir_str, &pulled_dir, None)?;
        assert_eq!(fs::read_to_string(pulled_dir.join("a.txt"))?, "alpha");
        assert_eq!(fs::read_to_string(pulled_dir.join("sub/b.txt"))?, "beta");

        let remote_file = tmp.path().join("remote-single/renamed.txt");
        let remote_file_str = remote_file.to_string_lossy().into_owned();
        client.push_path(&src_dir.join("a.txt"), &remote_file_str, None, None)?;
        let pulled_file = tmp.path().join("pulled-single/out.txt");
        client.pull_path(&remote_file_str, &pulled_file, None)?;
        assert_eq!(fs::read_to_string(&pulled_file)?, "alpha");

        server.stop();
        Ok(())
    }
}
