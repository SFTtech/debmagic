//! Autopkgtest virtualisation server protocol adapter (`debmagic autopkgtest-virt`).
//!
//! Speaks the line-based autopkgtest virtualisation server protocol over
//! stdin/stdout (`README.virtualisation-server.rst`) and delegates all
//! operations to a live [`EnvironmentControllerClient`] (or directly to a
//! managed standalone Environment).

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

use crate::config::Config;
use crate::driver::config::DriverOverrides;
use crate::driver::{
    Environment, EnvironmentDriver, EnvironmentPurpose, Persistence, resolve_driver,
};
use crate::environment::remote::{
    ControllerServerOptions, EnvironmentControllerClient, EnvironmentControllerServer,
    RemoteCapabilities,
};
use crate::environment::{HostRootPolicy, Registry, acquire_environment};

/// Baseline snapshot name taken on `open` when the testbed supports revert.
pub const CLEAN_SNAPSHOT_NAME: &str = "debmagic-clean";

/// Finish snapshots left to the caller on close or by an interrupted controller.
/// Keep the baseline for recovery if restoring it fails.
pub(super) async fn finish_snapshots(
    driver: &impl EnvironmentDriver,
    snapshots: BTreeSet<String>,
    restore: bool,
) -> anyhow::Result<()> {
    if restore && snapshots.contains(CLEAN_SNAPSHOT_NAME) {
        driver
            .restore_snapshot(CLEAN_SNAPSHOT_NAME)
            .await
            .context("restoring the testbed failed; kept the clean snapshot for recovery")?;
    }
    for name in snapshots {
        driver
            .delete_snapshot(&name)
            .await
            .with_context(|| format!("deleting testbed snapshot '{name}' failed"))?;
    }
    Ok(())
}

/// Options for one `autopkgtest-virt` session.
#[derive(Debug, Clone, Default)]
pub struct VirtSessionOptions {
    /// Additional or replacement capability strings (e.g. from `--capability`).
    pub extra_capabilities: Vec<String>,
    /// When true (managed by `debmagic test`), `close` does not revert or
    /// destroy the testbed so `debmagic test` can preserve a failing testbed
    /// for post-mortem inspection (`debmagic env shell --id <id>`).
    pub preserve_on_close: bool,
    /// Executable + leading args returned by `print-execute-command` before
    /// the testbed command itself.
    pub exec_prefix: Vec<String>,
}

/// Abstract async backend driven by [`serve_autopkgtest_virt`], allowing full
/// unit testing without real sockets or containers.
pub trait VirtBackend: Send {
    fn capabilities(&mut self) -> impl Future<Output = anyhow::Result<RemoteCapabilities>> + Send;
    fn snapshot(&mut self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn restore(&mut self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn delete_snapshot(&mut self, name: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn reboot(&mut self, prepare_only: bool) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Run a small helper command on the testbed and return its
    /// `(exit_code, stdout, stderr)`.
    fn exec_capture(
        &mut self,
        cmd: &[&str],
    ) -> impl Future<Output = anyhow::Result<(i32, String, String)>> + Send;
    fn push_path(
        &mut self,
        local: &Path,
        remote: &str,
        is_dir: Option<bool>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn pull_path(
        &mut self,
        remote: &str,
        local: &Path,
        is_dir: Option<bool>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    fn shell(
        &mut self,
        cwd: Option<&str>,
        env: &[String],
    ) -> impl Future<Output = anyhow::Result<i32>> + Send;
}

impl VirtBackend for EnvironmentControllerClient {
    async fn capabilities(&mut self) -> anyhow::Result<RemoteCapabilities> {
        EnvironmentControllerClient::capabilities(self).await
    }

    async fn snapshot(&mut self, name: &str) -> anyhow::Result<()> {
        EnvironmentControllerClient::snapshot(self, name).await
    }

    async fn restore(&mut self, name: &str) -> anyhow::Result<()> {
        EnvironmentControllerClient::restore(self, name).await
    }

    async fn delete_snapshot(&mut self, name: &str) -> anyhow::Result<()> {
        EnvironmentControllerClient::delete_snapshot(self, name).await
    }

    async fn reboot(&mut self, prepare_only: bool) -> anyhow::Result<()> {
        EnvironmentControllerClient::reboot(self, prepare_only).await
    }

    async fn exec_capture(&mut self, cmd: &[&str]) -> anyhow::Result<(i32, String, String)> {
        let (in_r, in_w) = io::pipe()?;
        drop(in_w);
        let (out_r, out_w) = io::pipe()?;
        let (err_r, err_w) = io::pipe()?;
        let mut async_out = tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(out_r))
            .context("wrapping exec stdout pipe failed")?;
        let mut async_err = tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(err_r))
            .context("wrapping exec stderr pipe failed")?;
        let cmd_vec: Vec<String> = cmd.iter().map(|s| (*s).to_string()).collect();

        // Drain stdout/stderr concurrently with the remote exec so large
        // outputs cannot deadlock on OS pipe buffers.
        let out_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = async_out.read_to_string(&mut s).await;
            s
        });
        let err_task = tokio::spawn(async move {
            let mut s = String::new();
            let _ = async_err.read_to_string(&mut s).await;
            s
        });
        let code = self
            .exec_with_stdio(
                &cmd_vec,
                None,
                in_r.as_raw_fd(),
                out_w.as_raw_fd(),
                err_w.as_raw_fd(),
            )
            .await;
        drop(in_r);
        drop(out_w);
        drop(err_w);
        let stdout = out_task.await.unwrap_or_default();
        let stderr = err_task.await.unwrap_or_default();
        Ok((code?, stdout, stderr))
    }

    async fn push_path(
        &mut self,
        local: &Path,
        remote: &str,
        is_dir: Option<bool>,
    ) -> anyhow::Result<()> {
        EnvironmentControllerClient::push_path(self, local, remote, is_dir, None).await
    }

    async fn pull_path(
        &mut self,
        remote: &str,
        local: &Path,
        is_dir: Option<bool>,
    ) -> anyhow::Result<()> {
        EnvironmentControllerClient::pull_path(self, remote, local, is_dir).await
    }

    async fn shell(&mut self, cwd: Option<&str>, env: &[String]) -> anyhow::Result<i32> {
        let mut env = env.to_vec();
        if !env.iter().any(|entry| entry.starts_with("TERM="))
            && let Ok(term) = std::env::var("TERM")
        {
            env.push(format!("TERM={term}"));
        }
        // Attach the interactive terminal (`/dev/tty`) when available so
        // `autopkgtest --shell-fail` / `--shell` works even though the virt
        // protocol itself uses stdin/stdout.
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty");
        match tty {
            Ok(file) => {
                let fd = file.as_raw_fd();
                self.shell_with_stdio(cwd, &env, fd, fd, fd).await
            }
            Err(_) => {
                let stdin = io::stdin();
                let stderr = io::stderr();
                self.shell_with_stdio(
                    cwd,
                    &env,
                    stdin.as_raw_fd(),
                    stderr.as_raw_fd(),
                    stderr.as_raw_fd(),
                )
                .await
            }
        }
    }
}

/// Format the autopkgtest capability list from reported driver capabilities
/// plus any user-supplied manual overrides.
pub fn format_capabilities(caps: &RemoteCapabilities, extra: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |item: String| {
        if !out.contains(&item) {
            out.push(item);
        }
    };

    match caps.isolation.as_str() {
        "machine" => {
            push_unique("isolation-machine".to_string());
            push_unique("isolation-container".to_string());
        }
        "container" => {
            push_unique("isolation-container".to_string());
        }
        _ => {}
    }
    if caps.root_on_testbed {
        push_unique("root-on-testbed".to_string());
    }
    if let Some(user) = &caps.normal_user
        && !user.is_empty()
    {
        push_unique(format!("suggested-normal-user={user}"));
    }
    if caps.revert {
        push_unique("revert".to_string());
    }
    if caps.revert_full_system {
        push_unique("revert-full-system".to_string());
        push_unique("snapshot".to_string());
    }
    if caps.reboot {
        push_unique("reboot".to_string());
    }
    for cap in extra {
        let trimmed = cap.trim();
        if !trimmed.is_empty() {
            push_unique(trimmed.to_string());
        }
    }
    out
}

/// RFC 3986 percent-encoding as used by autopkgtest's virt protocol
/// (`urllib.parse.quote` with `safe='/_-.'`, encoding `,`, spaces, `%`, etc.).
pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'-' | b'.') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Decode a percent-encoded autopkgtest protocol token.
pub fn url_decode(input: &str) -> anyhow::Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                bail!("truncated percent-escape in '{input}'");
            }
            let hi = hex_digit(bytes[i + 1])
                .with_context(|| format!("invalid hex digit in '{input}'"))?;
            let lo = hex_digit(bytes[i + 2])
                .with_context(|| format!("invalid hex digit in '{input}'"))?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("decoded protocol token is not valid UTF-8")
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_snapshot_arg(cmd: &str, args: &[&str]) -> anyhow::Result<String> {
    if args.len() != 1 {
        bail!("{cmd} expects 1 argument, got {}", args.len());
    }
    let name = url_decode(args[0])?;
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid {
        bail!("invalid snapshot name '{name}'");
    }
    Ok(name)
}

fn user_snapshot_key(name: &str) -> String {
    format!("debmagic-adt-{name}")
}

/// Ensure the testbed scratchspace exists under `/var/tmp` (survives reboots
/// and avoids `/tmp` tmpfs limits) with mode `1777` (isolated) or `0755`.
/// Reuses `existing` if already chosen so built trees with embedded paths keep
/// working across `revert` / `close`+`open` / `reboot`.
async fn ensure_scratchspace<B: VirtBackend + ?Sized>(
    backend: &mut B,
    existing: &mut Option<String>,
    isolated: bool,
) -> anyhow::Result<String> {
    let mode = if isolated { "1777" } else { "0755" };
    if let Some(path) = existing.as_deref() {
        let script = format!(
            "mkdir -p -- {p} && chmod {mode} -- {p}",
            p = crate::apt::shell_quote(path)
        );
        let (code, _stdout, stderr) = backend.exec_capture(&["sh", "-ec", &script]).await?;
        if code != 0 {
            bail!(
                "ensuring testbed scratchspace '{path}' failed (exit {code}): {}",
                stderr.trim()
            );
        }
        return Ok(path.to_string());
    }
    let script = format!(
        "d=$(mktemp -d /var/tmp/autopkgtest.XXXXXX) && chmod {mode} \"$d\" && printf '%s' \"$d\""
    );
    let (code, stdout, stderr) = backend.exec_capture(&["sh", "-ec", &script]).await?;
    if code != 0 {
        bail!(
            "creating testbed scratchspace failed (exit {code}): {}",
            stderr.trim()
        );
    }
    let path = stdout.trim().to_string();
    if !path.starts_with('/') {
        bail!("unexpected testbed scratchspace path '{path}'");
    }
    *existing = Some(path.clone());
    Ok(path)
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

struct VirtSessionState {
    cached_caps: Option<RemoteCapabilities>,
    is_open: bool,
    snapshot_taken: bool,
    user_snapshots: Vec<String>,
    scratch_open: Option<String>,
}

impl VirtSessionState {
    fn new() -> Self {
        Self {
            cached_caps: None,
            is_open: false,
            snapshot_taken: false,
            user_snapshots: Vec::new(),
            scratch_open: None,
        }
    }

    async fn caps<B: VirtBackend + ?Sized>(
        &mut self,
        backend: &mut B,
    ) -> anyhow::Result<&RemoteCapabilities> {
        if self.cached_caps.is_none() {
            self.cached_caps = Some(backend.capabilities().await?);
        }
        Ok(self.cached_caps.as_ref().expect("populated above"))
    }

    fn is_isolated(&self, options: &VirtSessionOptions) -> bool {
        self.cached_caps.as_ref().is_some_and(|caps| {
            format_capabilities(caps, &options.extra_capabilities)
                .iter()
                .any(|c| c == "isolation-container" || c == "isolation-machine")
        })
    }

    async fn cleanup_user_snapshots<B: VirtBackend + ?Sized>(
        &mut self,
        backend: &mut B,
    ) -> anyhow::Result<()> {
        for name in self.user_snapshots.drain(..) {
            backend
                .delete_snapshot(&user_snapshot_key(&name))
                .await
                .with_context(|| format!("deleting snapshot '{name}' failed"))?;
        }
        Ok(())
    }

    async fn close<B: VirtBackend + ?Sized>(
        &mut self,
        backend: &mut B,
        preserve_on_close: bool,
    ) -> anyhow::Result<()> {
        if !self.is_open {
            return Ok(());
        }
        self.cleanup_user_snapshots(backend).await?;
        if self.snapshot_taken && !preserve_on_close {
            backend
                .restore(CLEAN_SNAPSHOT_NAME)
                .await
                .context("restoring clean testbed snapshot failed")?;
            backend
                .delete_snapshot(CLEAN_SNAPSHOT_NAME)
                .await
                .context("deleting clean testbed snapshot failed")?;
            self.snapshot_taken = false;
        }
        self.is_open = false;
        Ok(())
    }
}

/// Run the autopkgtest virtualisation server line protocol loop on
/// `reader` / `writer` backed by `backend`.
pub async fn serve_autopkgtest_virt<B, R, W>(
    backend: &mut B,
    options: &VirtSessionOptions,
    mut reader: R,
    mut writer: W,
) -> anyhow::Result<()>
where
    B: VirtBackend + ?Sized,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut state = VirtSessionState::new();
    write_line(&mut writer, "ok").await?;

    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            state.close(backend, options.preserve_on_close).await?;
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let args: Vec<&str> = parts.collect();

        if matches!(
            cmd,
            "revert"
                | "snapshot-create"
                | "snapshot-restore"
                | "snapshot-delete"
                | "reboot"
                | "print-execute-command"
                | "copydown"
                | "copyup"
                | "shell"
        ) && !state.is_open
        {
            bail!("received '{cmd}' while testbed is closed");
        }

        match cmd {
            "capabilities" => {
                let caps = state.caps(backend).await?.clone();
                let list = format_capabilities(&caps, &options.extra_capabilities);
                let reply = if list.is_empty() {
                    "ok".to_string()
                } else {
                    format!("ok {}", list.join(" "))
                };
                write_line(&mut writer, &reply).await?;
            }
            "open" => {
                let can_revert = state.caps(backend).await?.revert;
                if can_revert {
                    backend
                        .snapshot(CLEAN_SNAPSHOT_NAME)
                        .await
                        .context("creating clean testbed snapshot failed")?;
                    state.snapshot_taken = true;
                }
                let isolated = state.is_isolated(options);
                let dir = ensure_scratchspace(backend, &mut state.scratch_open, isolated).await?;
                state.is_open = true;
                write_line(&mut writer, &format!("ok {dir}")).await?;
            }
            "revert" => {
                if !state.snapshot_taken {
                    bail!("received 'revert' but testbed does not support snapshots");
                }
                state.cleanup_user_snapshots(backend).await?;
                backend
                    .restore(CLEAN_SNAPSHOT_NAME)
                    .await
                    .context("restoring clean testbed snapshot failed")?;
                let isolated = state.is_isolated(options);
                let dir = ensure_scratchspace(backend, &mut state.scratch_open, isolated).await?;
                write_line(&mut writer, &format!("ok {dir}")).await?;
            }
            "snapshot-create" => {
                let name = parse_snapshot_arg(cmd, &args)?;
                if state.user_snapshots.contains(&name) {
                    bail!("snapshot '{name}' already exists");
                }
                backend
                    .snapshot(&user_snapshot_key(&name))
                    .await
                    .with_context(|| format!("creating snapshot '{name}' failed"))?;
                state.user_snapshots.push(name);
                write_line(&mut writer, "ok").await?;
            }
            "snapshot-restore" => {
                let name = parse_snapshot_arg(cmd, &args)?;
                if !state.user_snapshots.contains(&name) {
                    bail!("unknown snapshot '{name}'");
                }
                backend
                    .restore(&user_snapshot_key(&name))
                    .await
                    .with_context(|| format!("restoring snapshot '{name}' failed"))?;
                write_line(&mut writer, "ok").await?;
            }
            "snapshot-delete" => {
                let name = parse_snapshot_arg(cmd, &args)?;
                let Some(pos) = state.user_snapshots.iter().position(|n| n == &name) else {
                    bail!("unknown snapshot '{name}'");
                };
                backend
                    .delete_snapshot(&user_snapshot_key(&name))
                    .await
                    .with_context(|| format!("deleting snapshot '{name}' failed"))?;
                state.user_snapshots.remove(pos);
                write_line(&mut writer, "ok").await?;
            }
            "reboot" => {
                let prepare_only = match args.as_slice() {
                    [] => false,
                    ["prepare-only"] => true,
                    other => bail!("unexpected arguments to 'reboot': {other:?}"),
                };
                backend
                    .reboot(prepare_only)
                    .await
                    .context("rebooting testbed failed")?;
                let isolated = state.is_isolated(options);
                ensure_scratchspace(backend, &mut state.scratch_open, isolated).await?;
                // Autopkgtest 5.x/6.x expects `ok` with 0 parameters for `reboot`.
                write_line(&mut writer, "ok").await?;
            }
            "print-execute-command" => {
                let encoded: Vec<String> = options
                    .exec_prefix
                    .iter()
                    .map(|arg| url_encode(arg))
                    .collect();
                write_line(&mut writer, &format!("ok {}", encoded.join(","))).await?;
            }
            "copydown" | "copyup" => {
                if args.len() != 2 {
                    bail!("{cmd} expects 2 arguments, got {}", args.len());
                }
                let src = url_decode(args[0])?;
                let dst = url_decode(args[1])?;
                let is_dir = (src.ends_with('/') && dst.ends_with('/')).then_some(true);
                if cmd == "copydown" {
                    backend.push_path(Path::new(&src), &dst, is_dir).await
                } else {
                    backend.pull_path(&src, Path::new(&dst), is_dir).await
                }
                .with_context(|| format!("{cmd} '{src}' -> '{dst}' failed"))?;
                write_line(&mut writer, "ok").await?;
            }
            "shell" => {
                let cwd = args.first().map(|s| url_decode(s)).transpose()?;
                let env: Vec<String> = args
                    .iter()
                    .skip(1)
                    .map(|s| url_decode(s))
                    .collect::<anyhow::Result<_>>()?;
                let _ = backend.shell(cwd.as_deref(), &env).await?;
                write_line(&mut writer, "ok").await?;
            }
            "auxverb_debug_fail" => {
                write_line(&mut writer, "ok").await?;
            }
            "close" => {
                state.close(backend, options.preserve_on_close).await?;
                write_line(&mut writer, "ok").await?;
            }
            "quit" => {
                state.close(backend, options.preserve_on_close).await?;
                // autopkgtest waits for the virt-server to exit silently with status 0.
                break;
            }
            other => bail!("unsupported autopkgtest-virt command '{other}'"),
        }
    }
    Ok(())
}

fn build_virt_options(
    self_exe: String,
    sock: &Path,
    extra_capabilities: &[String],
    preserve_on_close: bool,
) -> VirtSessionOptions {
    VirtSessionOptions {
        extra_capabilities: extra_capabilities.to_vec(),
        preserve_on_close,
        exec_prefix: vec![
            self_exe,
            "autopkgtest-virt".to_string(),
            "--env-controller".to_string(),
            sock.to_string_lossy().into_owned(),
            "--exec".to_string(),
            "--".to_string(),
        ],
    }
}

/// Entry point for `debmagic autopkgtest-virt --env-controller <sock> ...`
/// (and standalone `debmagic autopkgtest-virt --driver <d> --distro <distro>`).
pub async fn run_autopkgtest_virt_cli(
    config_file: Option<&Path>,
    args: &crate::cli::AutopkgtestVirtArgs,
) -> anyhow::Result<i32> {
    // Sub-mode 1: `print-execute-command` helper (`--exec -- <cmd...>`).
    if args.exec {
        let sock = args
            .env_controller
            .as_ref()
            .context("--exec requires --env-controller <socket>")?;
        let client = EnvironmentControllerClient::new(sock.clone());
        let stdin = io::stdin();
        let stdout = io::stdout();
        let stderr = io::stderr();
        let code = client
            .exec_with_stdio(
                &args.command,
                None,
                stdin.as_raw_fd(),
                stdout.as_raw_fd(),
                stderr.as_raw_fd(),
            )
            .await?;
        // Per autopkgtest virt spec, exit status 255 from the execute helper
        // indicates an auxverb failure; translate a testbed command's 255 to 253.
        return Ok(if code == 255 { 253 } else { code });
    }

    let self_exe = std::env::current_exe()
        .context("locating current debmagic binary failed")?
        .to_string_lossy()
        .into_owned();

    // Sub-mode 2: connected to an existing environment remote controller socket.
    if let Some(sock) = &args.env_controller {
        let mut client = EnvironmentControllerClient::new(sock.clone());
        let options =
            build_virt_options(self_exe, sock, &args.capabilities, args.preserve_on_close);
        serve_autopkgtest_virt(
            &mut client,
            &options,
            BufReader::new(tokio::io::stdin()),
            tokio::io::stdout(),
        )
        .await?;
        return Ok(0);
    }

    // Sub-mode 3: standalone invocation (`autopkgtest ... -- debmagic autopkgtest-virt --driver ... --distro ...`).
    let mut config = Config::load(None, config_file)?;
    args.environment.apt_overrides().apply(&mut config.apt);
    let driver = resolve_driver(args.driver, config.driver.default, true)?;
    let distro_name = args
        .distro
        .as_deref()
        .or(config.distro.default.as_deref())
        .context("no --distro specified and no distro.default configured")?;
    let distros = crate::distro_info::load()
        .await
        .context("loading the Debian and Ubuntu releases failed")?;
    let mode = crate::package::distro_resolve_mode_for_driver(
        driver,
        &config.driver.docker.base_images,
        &config.driver.lxd.base_images,
    );
    let distro = crate::package::lookup_distro(distro_name, &distros, mode)?;
    let apt = config
        .apt
        .plan(&distro, &config.sign)
        .await
        .context("resolving the apt archives failed")?;

    let persistence = args.environment.persistent.unwrap_or(Persistence::No);
    let environment = Environment::standalone(
        driver,
        None,
        distro,
        persistence,
        EnvironmentPurpose::Test,
        &config.environments_dir,
    );
    let overrides: DriverOverrides = args.environment.driver_overrides();
    let registry = Registry::open_default_or_ephemeral().await?;
    let claimed = acquire_environment(
        &registry,
        environment,
        &config.driver,
        &apt,
        &overrides,
        HostRootPolicy::Reset,
        async |_, _| Ok(()),
    )
    .await?;

    let sock: PathBuf = claimed.environment().temp_dir().join("env-controller.sock");
    let server = EnvironmentControllerServer::start(
        claimed.driver_arc(),
        sock.clone(),
        ControllerServerOptions::default(),
    )?;

    let mut client = EnvironmentControllerClient::new(sock.clone());
    let options = build_virt_options(
        self_exe,
        &sock,
        &args.capabilities,
        persistence != Persistence::No,
    );

    let serve_result = serve_autopkgtest_virt(
        &mut client,
        &options,
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await;

    let cleanup =
        async { finish_snapshots(claimed.driver(), server.stop().await?, false).await }.await;
    let finish_result = claimed.complete().await;
    serve_result?;
    cleanup?;
    finish_result?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBackend {
        caps: RemoteCapabilities,
        snapshots: Vec<String>,
        restores: Vec<String>,
        fail_restore: bool,
        deleted_snapshots: Vec<String>,
        reboots: Vec<bool>,
        copies_down: Vec<(PathBuf, String, Option<bool>)>,
        copies_up: Vec<(String, PathBuf, Option<bool>)>,
        shells: Vec<(Option<String>, Vec<String>)>,
        next_scratch: usize,
    }

    impl MockBackend {
        fn machine() -> Self {
            Self {
                caps: RemoteCapabilities {
                    driver: "lxd".into(),
                    isolation: "machine".into(),
                    root_on_testbed: true,
                    revert: true,
                    revert_full_system: true,
                    reboot: true,
                    normal_user: Some("ubuntu".into()),
                },
                snapshots: Vec::new(),
                restores: Vec::new(),
                fail_restore: false,
                deleted_snapshots: Vec::new(),
                reboots: Vec::new(),
                copies_down: Vec::new(),
                copies_up: Vec::new(),
                shells: Vec::new(),
                next_scratch: 0,
            }
        }
    }

    impl VirtBackend for MockBackend {
        async fn capabilities(&mut self) -> anyhow::Result<RemoteCapabilities> {
            Ok(self.caps.clone())
        }

        async fn snapshot(&mut self, name: &str) -> anyhow::Result<()> {
            self.snapshots.push(name.to_string());
            Ok(())
        }

        async fn restore(&mut self, name: &str) -> anyhow::Result<()> {
            self.restores.push(name.to_string());
            if self.fail_restore {
                bail!("restore failed");
            }
            Ok(())
        }

        async fn delete_snapshot(&mut self, name: &str) -> anyhow::Result<()> {
            self.deleted_snapshots.push(name.to_string());
            Ok(())
        }

        async fn reboot(&mut self, prepare_only: bool) -> anyhow::Result<()> {
            self.reboots.push(prepare_only);
            Ok(())
        }

        async fn exec_capture(&mut self, cmd: &[&str]) -> anyhow::Result<(i32, String, String)> {
            let joined = cmd.join(" ");
            if joined.contains("mktemp -d") {
                self.next_scratch += 1;
                return Ok((
                    0,
                    format!("/var/tmp/autopkgtest.mock{}", self.next_scratch),
                    String::new(),
                ));
            }
            Ok((0, String::new(), String::new()))
        }

        async fn push_path(
            &mut self,
            local: &Path,
            remote: &str,
            is_dir: Option<bool>,
        ) -> anyhow::Result<()> {
            self.copies_down
                .push((local.to_path_buf(), remote.to_string(), is_dir));
            Ok(())
        }

        async fn pull_path(
            &mut self,
            remote: &str,
            local: &Path,
            is_dir: Option<bool>,
        ) -> anyhow::Result<()> {
            self.copies_up
                .push((remote.to_string(), local.to_path_buf(), is_dir));
            Ok(())
        }

        async fn shell(&mut self, cwd: Option<&str>, env: &[String]) -> anyhow::Result<i32> {
            self.shells.push((cwd.map(str::to_string), env.to_vec()));
            Ok(0)
        }
    }

    #[test]
    fn url_encode_decode_roundtrips_paths_with_commas_and_spaces() -> anyhow::Result<()> {
        let original = "/tmp/my dir,v1/file%20name";
        let encoded = url_encode(original);
        assert!(!encoded.contains(','));
        assert!(!encoded.contains(' '));
        assert_eq!(url_decode(&encoded)?, original);
        Ok(())
    }

    #[test]
    fn capabilities_never_advertise_downtmp_host_and_apply_overrides() {
        let caps = RemoteCapabilities {
            driver: "bare".into(),
            isolation: "none".into(),
            root_on_testbed: true,
            revert: false,
            revert_full_system: false,
            reboot: false,
            normal_user: Some("alice".into()),
        };
        let list = format_capabilities(&caps, &["isolation-container".into(), "reboot".into()]);
        assert!(list.contains(&"root-on-testbed".to_string()));
        assert!(list.contains(&"suggested-normal-user=alice".to_string()));
        assert!(list.contains(&"isolation-container".to_string()));
        assert!(list.contains(&"reboot".to_string()));
        assert!(!list.iter().any(|c| c.starts_with("downtmp-host")));
    }

    #[tokio::test]
    async fn protocol_session_handles_full_lifecycle_and_preserve_on_close() -> anyhow::Result<()> {
        let mut backend = MockBackend::machine();
        let options = VirtSessionOptions {
            extra_capabilities: Vec::new(),
            preserve_on_close: true,
            exec_prefix: vec![
                "/usr/bin/debmagic".into(),
                "autopkgtest-virt".into(),
                "--exec".into(),
                "--".into(),
            ],
        };
        let input = "\
capabilities
open
print-execute-command
copydown /host/dir%20a/ /tmp/tb/
copyup /tmp/tb/out.log /host/out.log
reboot
reboot prepare-only
snapshot-create ready
snapshot-restore ready
snapshot-delete ready
revert
auxverb_debug_fail
shell /tmp/work FOO=bar
close
quit
";
        let mut output = Vec::new();
        serve_autopkgtest_virt(&mut backend, &options, input.as_bytes(), &mut output).await?;
        let lines: Vec<&str> = std::str::from_utf8(&output)?.lines().collect();

        assert_eq!(lines[0], "ok");
        assert!(lines[1].starts_with("ok "));
        assert!(lines[1].contains("isolation-machine"));
        assert!(lines[1].contains("revert-full-system"));
        assert!(lines[1].contains("snapshot"));
        assert!(lines[1].contains("reboot"));
        assert!(lines[1].contains("suggested-normal-user=ubuntu"));
        assert_eq!(lines[2], "ok /var/tmp/autopkgtest.mock1");
        assert_eq!(lines[3], "ok /usr/bin/debmagic,autopkgtest-virt,--exec,--");
        assert_eq!(lines[4], "ok");
        assert_eq!(lines[5], "ok");
        assert_eq!(lines[6], "ok");
        assert_eq!(lines[7], "ok");
        assert_eq!(lines[8], "ok");
        assert_eq!(lines[9], "ok");
        assert_eq!(lines[10], "ok");
        // Revert preserves the original scratch path.
        assert_eq!(lines[11], "ok /var/tmp/autopkgtest.mock1");
        assert_eq!(lines[12], "ok");
        assert_eq!(lines[13], "ok");
        assert_eq!(lines[14], "ok");
        assert_eq!(lines.len(), 15);

        assert_eq!(
            backend.snapshots,
            vec![CLEAN_SNAPSHOT_NAME, "debmagic-adt-ready"]
        );
        // Only the explicit snapshot-restore and revert restored; `close` preserved the testbed!
        assert_eq!(
            backend.restores,
            vec!["debmagic-adt-ready", CLEAN_SNAPSHOT_NAME]
        );
        assert_eq!(backend.deleted_snapshots, vec!["debmagic-adt-ready"]);
        assert_eq!(backend.reboots, vec![false, true]);
        assert_eq!(
            backend.copies_down,
            vec![(PathBuf::from("/host/dir a/"), "/tmp/tb/".into(), Some(true))]
        );
        assert_eq!(
            backend.copies_up,
            vec![(
                "/tmp/tb/out.log".into(),
                PathBuf::from("/host/out.log"),
                None
            )]
        );
        assert_eq!(
            backend.shells,
            vec![(Some("/tmp/work".into()), vec!["FOO=bar".into()])]
        );
        Ok(())
    }

    #[tokio::test]
    async fn non_preserved_close_reverts_and_deletes_snapshot() -> anyhow::Result<()> {
        let mut backend = MockBackend::machine();
        let options = VirtSessionOptions {
            preserve_on_close: false,
            ..Default::default()
        };
        let input = "open\nclose\nquit\n";
        let mut output = Vec::new();
        serve_autopkgtest_virt(&mut backend, &options, input.as_bytes(), &mut output).await?;
        assert_eq!(backend.restores, vec![CLEAN_SNAPSHOT_NAME]);
        assert_eq!(backend.deleted_snapshots, vec![CLEAN_SNAPSHOT_NAME]);
        Ok(())
    }

    #[tokio::test]
    async fn failed_close_reports_restore_error_and_keeps_baseline() {
        let mut backend = MockBackend::machine();
        backend.fail_restore = true;
        let error = serve_autopkgtest_virt(
            &mut backend,
            &VirtSessionOptions::default(),
            "open\nclose\n".as_bytes(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("restoring clean testbed snapshot")
        );
        assert!(backend.deleted_snapshots.is_empty());
    }
}
