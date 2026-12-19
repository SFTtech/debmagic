use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use tokio::io::AsyncWriteExt;

/// Check a path as given, or find the first executable of that name on `PATH`.
pub(crate) fn find_executable(program: &str) -> Option<PathBuf> {
    let executable = |path: &Path| {
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let path = PathBuf::from(program);
        return executable(&path).then_some(path);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|candidate| executable(candidate))
}

/// How a command's stdout/stderr streams are wired.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Capture {
    /// Both streams pass through to the parent's terminal.
    #[default]
    None,
    /// Capture stdout into [`CommandResult::stdout`]; stderr passes through.
    Stdout,
    /// Capture stderr into [`CommandResult::stderr`]; stdout passes through.
    Stderr,
    /// Capture stdout and stderr into separate buffers.
    All,
    /// Route stdout to the parent's stderr so uncaptured command output never
    /// pollutes machine-readable stdout (e.g. `--json`).
    ToStderr,
    /// Capture stdout and stderr merged chronologically into a single pipe,
    /// returned in [`CommandResult::stdout`].
    Merged,
}

impl Capture {
    pub const NONE: Self = Self::None;
    pub const STDOUT: Self = Self::Stdout;
    pub const STDERR: Self = Self::Stderr;
    pub const ALL: Self = Self::All;

    pub fn captures_stdout(self) -> bool {
        matches!(self, Self::Stdout | Self::All | Self::Merged)
    }

    pub fn captures_stderr(self) -> bool {
        matches!(self, Self::Stderr | Self::All | Self::Merged)
    }
}

/// Result of one command run, like Python's `CompletedProcess`: the exit
/// code, plus each stream the caller asked to capture via [`Capture`].
#[derive(Debug, Clone)]
pub struct CommandResult {
    pub exit_code: i32,
    /// Captured stdout (or combined stdout+stderr for [`Capture::Merged`]);
    /// `None` unless the caller captured it.
    pub stdout: Option<String>,
    /// Captured stderr; `None` unless captured separately.
    pub stderr: Option<String>,
}

/// The exit code a shell reports for `status`: 128 + signal when killed.
pub fn shell_exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// Run `command` with stdout and stderr merged into a single OS pipe so their
/// lines stay in chronological order, preserving inherited stdin unless the
/// caller explicitly replaced it.
pub fn run_merged(command: &mut Command) -> std::io::Result<(std::process::ExitStatus, Vec<u8>)> {
    run_merged_with_input(command, None)
}

/// Async version of [`run_merged`] for [`tokio::process::Command`].
pub async fn run_merged_async(
    command: &mut tokio::process::Command,
) -> std::io::Result<(std::process::ExitStatus, Vec<u8>)> {
    run_merged_async_with_input(command, None).await
}

async fn run_merged_async_with_input(
    command: &mut tokio::process::Command,
    input: Option<&[u8]>,
) -> std::io::Result<(std::process::ExitStatus, Vec<u8>)> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let (mut reader, writer) = std::io::pipe()?;
    let writer_err = writer.try_clone()?;
    command.stdout(Stdio::from(writer));
    command.stderr(Stdio::from(writer_err));
    let mut child = command.spawn()?;
    // Reset parent-side stdio config so the write ends close when the child exits.
    command.stdout(Stdio::inherit());
    command.stderr(Stdio::inherit());
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin.write_all(input).await?;
        drop(stdin);
    }
    let read_task = tokio::task::spawn_blocking(move || {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        Ok::<_, std::io::Error>(buf)
    });
    let status = child.wait().await?;
    let buf = read_task
        .await
        .map_err(|e| std::io::Error::other(format!("merged pipe reader panicked: {e}")))??;
    Ok((status, buf))
}

fn run_merged_with_input(
    command: &mut Command,
    input: Option<&[u8]>,
) -> std::io::Result<(std::process::ExitStatus, Vec<u8>)> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let (mut reader, writer) = std::io::pipe()?;
    let writer_err = writer.try_clone()?;
    command.stdout(Stdio::from(writer));
    command.stderr(Stdio::from(writer_err));
    let mut child = command.spawn()?;
    // Drop the parent's copies of the write end (held inside `command`'s stdio
    // config) by resetting them before reading, otherwise `read_to_end` blocks
    // waiting for EOF forever.
    command.stdout(Stdio::inherit());
    command.stderr(Stdio::inherit());
    if let Some(input) = input {
        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(input)?;
    }
    let mut buf = Vec::new();
    let read_res = reader.read_to_end(&mut buf);
    let status = child.wait()?;
    read_res?;
    Ok((status, buf))
}

/// Pipe the streams selected by `capture`; the rest stay inherited.
fn pipe_streams(command: &mut Command, capture: Capture) {
    match capture {
        Capture::None => {}
        Capture::Stdout => {
            command.stdout(Stdio::piped());
        }
        Capture::Stderr => {
            command.stderr(Stdio::piped());
        }
        Capture::All => {
            command.stdout(Stdio::piped());
            command.stderr(Stdio::piped());
        }
        Capture::ToStderr => {
            command.stdout(std::io::stderr());
        }
        Capture::Merged => {
            unreachable!("Capture::Merged is handled via std::io::pipe")
        }
    }
}

fn pipe_streams_async(command: &mut tokio::process::Command, capture: Capture) {
    match capture {
        Capture::None => {}
        Capture::Stdout => {
            command.stdout(Stdio::piped());
        }
        Capture::Stderr => {
            command.stderr(Stdio::piped());
        }
        Capture::All => {
            command.stdout(Stdio::piped());
            command.stderr(Stdio::piped());
        }
        Capture::ToStderr => {
            command.stdout(std::io::stderr());
        }
        Capture::Merged => {
            unreachable!("Capture::Merged is handled via std::io::pipe")
        }
    }
}

/// Collect the piped streams of a finished child into a [`CommandResult`].
fn finish(child: Child, capture: Capture) -> std::io::Result<CommandResult> {
    let output = child.wait_with_output()?;
    Ok(CommandResult {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: capture
            .captures_stdout()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned()),
        stderr: capture
            .captures_stderr()
            .then(|| String::from_utf8_lossy(&output.stderr).into_owned()),
    })
}

async fn finish_async(
    child: tokio::process::Child,
    capture: Capture,
) -> std::io::Result<CommandResult> {
    let output = child.wait_with_output().await?;
    Ok(CommandResult {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: capture
            .captures_stdout()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned()),
        stderr: capture
            .captures_stderr()
            .then(|| String::from_utf8_lossy(&output.stderr).into_owned()),
    })
}

/// Start building a subprocess run of `command`: pick the streams to
/// [`capture`](CommandBuilder::capture), optionally provide
/// [`input`](CommandBuilder::input), then [`run`](CommandBuilder::run) it
/// to completion or [`spawn`](CommandBuilder::spawn) it and handle the
/// child yourself.
///
/// This is the opt-in capture API: `Command::output()` pipes *every*
/// stream left at its default, silently swallowing uncaptured output,
/// while here uncaptured streams stay inherited and pass through to
/// the user's terminal.
pub fn command(command: Command) -> CommandBuilder<'static> {
    CommandBuilder {
        command,
        input: None,
        capture: Capture::None,
    }
}

/// Async counterpart to [`command`] for [`tokio::process::Command`].
pub fn command_async(command: tokio::process::Command) -> AsyncCommandBuilder<'static> {
    AsyncCommandBuilder {
        command,
        input: None,
        capture: Capture::None,
    }
}

/// A [`tokio::process::Command`] configured through [`command_async`].
pub struct AsyncCommandBuilder<'a> {
    command: tokio::process::Command,
    input: Option<&'a [u8]>,
    capture: Capture,
}

impl AsyncCommandBuilder<'_> {
    pub fn input<'b>(self, input: &'b [u8]) -> AsyncCommandBuilder<'b> {
        AsyncCommandBuilder {
            input: Some(input),
            ..self
        }
    }

    pub fn capture(mut self, capture: Capture) -> Self {
        self.capture = capture;
        self
    }

    pub async fn run(self) -> std::io::Result<CommandResult> {
        let Self {
            mut command,
            input,
            capture,
        } = self;
        if capture == Capture::Merged {
            let (status, buf) = run_merged_async_with_input(&mut command, input).await?;
            return Ok(CommandResult {
                exit_code: status.code().unwrap_or(-1),
                stdout: Some(String::from_utf8_lossy(&buf).into_owned()),
                stderr: None,
            });
        }
        finish_async(spawn_async(command, input, capture).await?, capture).await
    }

    pub async fn spawn(self) -> std::io::Result<tokio::process::Child> {
        let Self {
            command,
            input,
            capture,
        } = self;
        spawn_async(command, input, capture).await
    }
}

async fn spawn_async(
    mut command: tokio::process::Command,
    input: Option<&[u8]>,
    capture: Capture,
) -> std::io::Result<tokio::process::Child> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    pipe_streams_async(&mut command, capture);
    let mut child = command.spawn()?;
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin.write_all(input).await?;
        drop(stdin);
    }
    Ok(child)
}

/// A [`Command`] configured through [`command`], waiting to be run.
pub struct CommandBuilder<'a> {
    command: Command,
    input: Option<&'a [u8]>,
    capture: Capture,
}

impl CommandBuilder<'_> {
    /// Write `input` to the command's piped stdin; without it the
    /// parent's stdin is inherited.
    ///
    /// The whole input is written before the child is returned, so a
    /// command that answers on stdout before consuming all of stdin can
    /// deadlock once its output outgrows the pipe buffer.
    pub fn input<'b>(self, input: &'b [u8]) -> CommandBuilder<'b> {
        CommandBuilder {
            input: Some(input),
            ..self
        }
    }

    /// Configure stdout/stderr routing or capture via [`Capture`].
    pub fn capture(mut self, capture: Capture) -> Self {
        self.capture = capture;
        self
    }

    /// Run `cmd` in `environment` with `options`.
    ///
    /// A [`Capture::Merged`] run uses [`run_merged_io`] so stdout and stderr
    /// stay chronologically interleaved on one OS pipe.
    pub fn run(self) -> std::io::Result<CommandResult> {
        let Self {
            mut command,
            input,
            capture,
        } = self;
        if capture == Capture::Merged {
            let (status, buf) = run_merged_with_input(&mut command, input)?;
            return Ok(CommandResult {
                exit_code: status.code().unwrap_or(-1),
                stdout: Some(String::from_utf8_lossy(&buf).into_owned()),
                stderr: None,
            });
        }
        finish(spawn(command, input, capture)?, capture)
    }

    /// Spawn the command and return the running child, so the caller
    /// can stream its output while it runs.
    pub fn spawn(self) -> std::io::Result<Child> {
        let Self {
            command,
            input,
            capture,
        } = self;
        spawn(command, input, capture)
    }
}

fn spawn(mut command: Command, input: Option<&[u8]>, capture: Capture) -> std::io::Result<Child> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    pipe_streams(&mut command, capture);
    let mut child = command.spawn()?;
    if let Some(input) = input {
        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(input)?;
    }
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncaptured_streams_pass_through() {
        let result = command(Command::new("true")).run().unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, None);
        assert_eq!(result.stderr, None);
    }

    #[test]
    fn input_is_written_to_stdin() {
        let result = command(Command::new("cat"))
            .input(b"piped")
            .capture(Capture::STDOUT)
            .run()
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout.as_deref(), Some("piped"));
    }

    #[test]
    fn stdout_capture_collects_only_stdout() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2"]);
        let result = command(cmd).capture(Capture::STDOUT).run().unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout.as_deref(), Some("out\n"));
        assert_eq!(result.stderr, None);
    }

    #[test]
    fn stderr_capture_collects_only_stderr() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2"]);
        let result = command(cmd).capture(Capture::STDERR).run().unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, None);
        assert_eq!(result.stderr.as_deref(), Some("err\n"));
    }

    #[test]
    fn all_capture_collects_both_streams() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2"]);
        let result = command(cmd).capture(Capture::ALL).run().unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout.as_deref(), Some("out\n"));
        assert_eq!(result.stderr.as_deref(), Some("err\n"));
    }

    #[test]
    fn exit_code_is_reported_regardless_of_capture() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 3"]);
        let result = command(cmd).capture(Capture::STDOUT).run().unwrap();
        assert_eq!(result.exit_code, 3);
    }

    #[test]
    fn spawn_without_input_leaves_stdin_inherited() {
        // `true`, not `cat`: inherited stdin is the test runner's, which
        // never reaches EOF, so a reading child would hang forever
        let mut child = command(Command::new("true")).spawn().unwrap();
        assert!(child.stdin.is_none());
        assert!(child.stdout.is_none());
        assert!(child.stderr.is_none());
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn merged_capture_preserves_interleaved_order() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo one; echo two >&2; echo three"]);
        let result = command(cmd).capture(Capture::Merged).run().unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout.as_deref(), Some("one\ntwo\nthree\n"));
        assert_eq!(result.stderr, None);
    }

    #[test]
    fn spawn_with_input_leaves_uncaptured_streams_inherited() {
        let mut child = command(Command::new("cat")).input(b"x").spawn().unwrap();
        assert!(child.stdout.is_none());
        assert!(child.stderr.is_none());
        assert!(child.wait().unwrap().success());
    }
}
