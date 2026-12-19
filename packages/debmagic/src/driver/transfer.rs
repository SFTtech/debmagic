//! Tar-stream file and directory transfers shared across container drivers.

use std::fs;
use std::future::Future;
use std::io;
use std::path::Path;
use std::process::Stdio;

use anyhow::Context;
use tokio::io::{AsyncRead, AsyncWrite};

use super::PasswdEntry;

/// Trim trailing slashes from an absolute container path (preserving `"/"`).
fn normalize_remote_path(remote: &str) -> anyhow::Result<String> {
    if !remote.starts_with('/') {
        anyhow::bail!("remote path '{remote}' must be absolute");
    }
    let trimmed = remote.trim_end_matches('/');
    Ok(if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    })
}

/// Probe whether `remote` exists inside a container and is a real directory
/// (not a symlink to a directory).
pub(crate) async fn probe_remote_is_dir<F, Fut>(
    remote: &str,
    spawn_exec: &mut F,
) -> anyhow::Result<bool>
where
    F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
    Fut: Future<Output = io::Result<tokio::process::Child>>,
{
    let remote = normalize_remote_path(remote)?;
    let probe_script = format!(
        "p={}; if [ -d \"$p\" ] && [ ! -L \"$p\" ]; then printf d; elif [ -e \"$p\" ] || [ -L \"$p\" ]; then printf f; else exit 1; fi",
        crate::apt::shell_quote(&remote)
    );
    let probe = spawn_exec(
        vec!["sh".into(), "-c".into(), probe_script],
        None,
        Stdio::null(),
        Stdio::piped(),
    )
    .await
    .with_context(|| format!("checking remote path '{remote}' failed"))?;
    let probe_out = probe.wait_with_output().await?;
    if !probe_out.status.success() {
        anyhow::bail!("remote path '{remote}' does not exist in container");
    }
    Ok(probe_out.stdout.starts_with(b"d"))
}

/// Pack a local file or directory into a tar stream written to `writer`.
/// Used by both `push_via_tar` (container exec) and `EnvironmentControllerClient::push_path`.
pub(crate) fn write_local_tar<W: io::Write>(
    writer: W,
    local: &Path,
    remote: &str,
    is_dir: bool,
) -> anyhow::Result<()> {
    let mut builder = tar::Builder::new(writer);
    builder.follow_symlinks(false);
    if is_dir {
        builder
            .append_dir_all(".", local)
            .with_context(|| format!("archiving local directory '{}' failed", local.display()))?;
    } else {
        let name = Path::new(remote.trim_end_matches('/'))
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .with_context(|| format!("invalid remote file path '{remote}'"))?;
        builder
            .append_path_with_name(local, name)
            .with_context(|| format!("archiving local file '{}' failed", local.display()))?;
    }
    builder.finish().context("finalizing tar stream failed")?;
    Ok(())
}

/// Unpack a tar stream read from `reader` into `local` (directory or single file).
/// Drains trailing tar EOF padding on single-file pulls so the writer never hits EPIPE.
pub(crate) fn unpack_local_tar<R: io::Read>(
    reader: R,
    remote: &str,
    local: &Path,
    is_dir: bool,
) -> anyhow::Result<()> {
    if is_dir {
        fs::create_dir_all(local)
            .with_context(|| format!("creating '{}' failed", local.display()))?;
        let mut archive = tar::Archive::new(reader);
        archive
            .unpack(local)
            .with_context(|| format!("unpacking '{remote}' into '{}' failed", local.display()))?;
        // Drain trailing tar EOF padding/blocking records so the streaming
        // writer does not fail with EPIPE on close.
        let mut reader = archive.into_inner();
        let _ = io::copy(&mut reader, &mut io::sink());
        return Ok(());
    }
    if let Some(local_parent) = local.parent()
        && !local_parent.as_os_str().is_empty()
    {
        fs::create_dir_all(local_parent)
            .with_context(|| format!("creating '{}' failed", local_parent.display()))?;
    }
    let mut archive = tar::Archive::new(reader);
    let mut entries = archive
        .entries()
        .context("reading remote tar stream failed")?;
    let mut entry = entries
        .next()
        .context("remote tar stream was unexpectedly empty")?
        .context("reading remote tar entry failed")?;
    entry
        .unpack(local)
        .with_context(|| format!("writing '{}' failed", local.display()))?;
    let mut reader = archive.into_inner();
    let _ = io::copy(&mut reader, &mut io::sink());
    Ok(())
}

fn remote_tar_create_argv(remote: &str, is_dir: bool) -> anyhow::Result<Vec<String>> {
    if is_dir {
        return Ok(vec![
            "tar".into(),
            "-cf".into(),
            "-".into(),
            "-C".into(),
            remote.to_string(),
            ".".into(),
        ]);
    }
    let remote_path = Path::new(remote);
    let name = remote_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .with_context(|| format!("invalid remote file path '{remote}'"))?;
    let parent = remote_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/".to_string());
    Ok(vec![
        "tar".into(),
        "-cf".into(),
        "-".into(),
        "-C".into(),
        parent,
        name.to_string(),
    ])
}

fn remote_extract_target(remote: &str, is_dir: bool) -> String {
    if is_dir {
        remote.to_string()
    } else {
        Path::new(remote)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/".to_string())
    }
}

/// Create `target_dir` inside the container, owned by `user` if specified.
async fn ensure_remote_dir<F, Fut>(
    target_dir: &str,
    user: Option<&str>,
    spawn_exec: &mut F,
) -> anyhow::Result<()>
where
    F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
    Fut: Future<Output = io::Result<tokio::process::Child>>,
{
    let mkdir_as_user = spawn_exec(
        vec!["mkdir".into(), "-p".into(), "--".into(), target_dir.into()],
        user.map(str::to_string),
        Stdio::null(),
        Stdio::piped(),
    )
    .await
    .with_context(|| format!("creating target directory '{target_dir}' in container failed"))?
    .wait_with_output()
    .await?;
    if !mkdir_as_user.status.success() {
        if let Some(target_user) = user {
            let passwd_out = spawn_exec(
                vec!["getent".into(), "passwd".into(), target_user.into()],
                None,
                Stdio::null(),
                Stdio::piped(),
            )
            .await
            .with_context(|| format!("looking up user '{target_user}' in container failed"))?
            .wait_with_output()
            .await?;
            let entry =
                PasswdEntry::parse(target_user, &String::from_utf8_lossy(&passwd_out.stdout))?;
            let owner = format!("{}:{}", entry.uid, entry.gid);
            let setup_script = format!(
                "mkdir -p -- {d} && chown -- {o} {d}",
                d = crate::apt::shell_quote(target_dir),
                o = crate::apt::shell_quote(&owner),
            );
            let fallback = spawn_exec(
                vec!["sh".into(), "-ec".into(), setup_script],
                None,
                Stdio::null(),
                Stdio::piped(),
            )
            .await
            .with_context(|| {
                format!("creating target directory '{target_dir}' in container failed")
            })?
            .wait_with_output()
            .await?;
            if !fallback.status.success() {
                let stderr = String::from_utf8_lossy(&fallback.stderr);
                anyhow::bail!(
                    "creating target directory '{target_dir}' in container failed: {}",
                    stderr.trim()
                );
            }
        } else {
            let stderr = String::from_utf8_lossy(&mkdir_as_user.stderr);
            anyhow::bail!(
                "creating target directory '{target_dir}' in container failed: {}",
                stderr.trim()
            );
        }
    }
    Ok(())
}

/// Extract a caller-supplied tar stream directly into `remote` inside a
/// container (`is_dir = true` extracts into `remote`; `is_dir = false`
/// extracts into `remote`'s parent directory, expecting a single entry named
/// after `remote`'s basename).
pub(crate) async fn push_tar_stream_via_exec<R, F, Fut>(
    reader: &mut R,
    remote: &str,
    is_dir: bool,
    user: Option<&str>,
    mut spawn_exec: F,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + ?Sized,
    F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
    Fut: Future<Output = io::Result<tokio::process::Child>>,
{
    let remote = normalize_remote_path(remote)?;
    let target_dir = remote_extract_target(&remote, is_dir);
    ensure_remote_dir(&target_dir, user, &mut spawn_exec).await?;

    let mut tar_child = spawn_exec(
        vec![
            "tar".into(),
            "-xf".into(),
            "-".into(),
            "--no-same-owner".into(),
            "-C".into(),
            target_dir.clone(),
        ],
        user.map(str::to_string),
        Stdio::piped(),
        Stdio::piped(),
    )
    .await
    .with_context(|| format!("starting tar extraction into '{target_dir}' failed"))?;

    let copy_res = {
        let mut stdin = tar_child.stdin.take().expect("tar stdin is piped");
        tokio::io::copy(reader, &mut stdin)
            .await
            .with_context(|| format!("streaming tar archive into '{remote}' failed"))
    };
    let out = tar_child
        .wait_with_output()
        .await
        .context("waiting for container tar extraction failed")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!(
            "extracting tar stream to '{remote}' failed: {}",
            stderr.trim()
        );
    }
    copy_res?;
    Ok(())
}

/// Stream a tar archive of `remote` from a container directly into `writer`
/// (`is_dir = true` archives contents of `remote`; `is_dir = false` archives
/// the single file `remote`'s basename from its parent directory).
pub(crate) async fn pull_tar_stream_via_exec<W, F, Fut>(
    remote: &str,
    is_dir: bool,
    writer: &mut W,
    mut spawn_exec: F,
) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
    F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
    Fut: Future<Output = io::Result<tokio::process::Child>>,
{
    let remote = normalize_remote_path(remote)?;
    let argv = remote_tar_create_argv(&remote, is_dir)?;
    let mut tar_child = spawn_exec(argv, None, Stdio::null(), Stdio::piped())
        .await
        .with_context(|| format!("archiving remote path '{remote}' failed"))?;

    let copy_res = {
        let mut stdout = tar_child.stdout.take().expect("tar stdout is piped");
        tokio::io::copy(&mut stdout, writer)
            .await
            .with_context(|| format!("streaming tar archive from '{remote}' failed"))
    };
    let out = tar_child
        .wait_with_output()
        .await
        .context("waiting for container tar archive failed")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("archiving '{remote}' failed: {}", stderr.trim());
    }
    copy_res?;
    Ok(())
}

/// Push a host file or directory into a container over a tar stream via
/// `spawn_exec(cmd, user, stdin, stdout)`.
///
/// Always uses exact-target `cp -rT` semantics for directories (`src/a` ->
/// `dst/a`, never `dst/<basename(src)>/a`), auto-creates missing parent/target
/// directories inside the container, and owns extracted files as `user`
/// (defaulting to `root`, never leaking host numeric UIDs).
pub(super) async fn push_via_tar<F, Fut>(
    local: &Path,
    remote: &str,
    recursive: bool,
    user: Option<&str>,
    mut spawn_exec: F,
) -> anyhow::Result<()>
where
    F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
    Fut: Future<Output = io::Result<tokio::process::Child>>,
{
    let remote = normalize_remote_path(remote)?;
    let is_dir = local.is_dir();
    if is_dir && !recursive {
        anyhow::bail!(
            "'{}' is a directory; pass --recursive / -r to copy directories",
            local.display()
        );
    }
    let target_dir = remote_extract_target(&remote, is_dir);
    ensure_remote_dir(&target_dir, user, &mut spawn_exec).await?;

    let (pipe_reader, pipe_writer) = io::pipe()?;
    let tar_child = spawn_exec(
        vec![
            "tar".into(),
            "-xf".into(),
            "-".into(),
            "--no-same-owner".into(),
            "-C".into(),
            target_dir.clone(),
        ],
        user.map(str::to_string),
        Stdio::from(pipe_reader),
        Stdio::piped(),
    )
    .await
    .with_context(|| format!("starting tar extraction into '{target_dir}' failed"))?;

    let local_owned = local.to_path_buf();
    let remote_owned = remote.clone();
    let write_task = tokio::task::spawn_blocking(move || {
        write_local_tar(pipe_writer, &local_owned, &remote_owned, is_dir)
    });

    let out = tar_child
        .wait_with_output()
        .await
        .context("waiting for container tar extraction failed")?;
    let write_res = write_task
        .await
        .context("local tar archive builder task panicked")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!(
            "extracting '{}' to '{remote}' failed: {}",
            local.display(),
            stderr.trim()
        );
    }
    write_res
}

/// Pull a file or directory from a container over a tar stream via
/// `spawn_exec(cmd, user, stdin, stdout)`.
///
/// Uses exact-target `cp -rT` semantics for directories and auto-creates
/// missing parent/target directories on the host.
pub(super) async fn pull_via_tar<F, Fut>(
    remote: &str,
    local: &Path,
    recursive: bool,
    mut spawn_exec: F,
) -> anyhow::Result<()>
where
    F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
    Fut: Future<Output = io::Result<tokio::process::Child>>,
{
    let remote = normalize_remote_path(remote)?;
    let is_dir = probe_remote_is_dir(&remote, &mut spawn_exec).await?;
    if is_dir && !recursive {
        anyhow::bail!("'{remote}' is a directory; pass --recursive / -r to copy directories");
    }

    let argv = remote_tar_create_argv(&remote, is_dir)?;
    let (pipe_reader, pipe_writer) = io::pipe()?;
    let tar_child = spawn_exec(argv, None, Stdio::null(), Stdio::from(pipe_writer))
        .await
        .with_context(|| format!("archiving remote path '{remote}' failed"))?;

    let local_owned = local.to_path_buf();
    let remote_owned = remote.clone();
    let unpack_task = tokio::task::spawn_blocking(move || {
        unpack_local_tar(pipe_reader, &remote_owned, &local_owned, is_dir)
    });
    let out = tar_child
        .wait_with_output()
        .await
        .context("waiting for container tar archive failed")?;
    let unpack_res = unpack_task
        .await
        .context("local tar archive unpack task panicked")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("archiving '{remote}' failed: {}", stderr.trim());
    }
    unpack_res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_remote_path_trims_trailing_slashes_except_root() {
        assert_eq!(normalize_remote_path("/tmp/foo/").unwrap(), "/tmp/foo");
        assert_eq!(normalize_remote_path("/tmp/foo///").unwrap(), "/tmp/foo");
        assert_eq!(normalize_remote_path("/tmp/foo").unwrap(), "/tmp/foo");
        assert_eq!(normalize_remote_path("/").unwrap(), "/");
        assert_eq!(normalize_remote_path("///").unwrap(), "/");
        assert!(normalize_remote_path("relative/path").is_err());
    }

    #[tokio::test]
    async fn push_and_pull_via_tar_roundtrip_cp_rt_semantics() -> anyhow::Result<()> {
        let tmp = tempfile::Builder::new()
            .prefix("debmagic-tar-transfer-")
            .tempdir()?;
        let src_dir = tmp.path().join("src");
        fs::create_dir_all(src_dir.join("sub"))?;
        fs::write(src_dir.join("root.txt"), "root")?;
        fs::write(src_dir.join(".hidden"), "dot")?;
        fs::write(src_dir.join("sub/nested.txt"), "nested")?;

        let remote_dir = tmp.path().join("container/deep/dst");
        let remote_dir_str = remote_dir.to_string_lossy().into_owned();

        let local_exec = |cmd: Vec<String>, _user: Option<String>, stdin: Stdio, stdout: Stdio| async move {
            tokio::process::Command::new(&cmd[0])
                .args(&cmd[1..])
                .stdin(stdin)
                .stdout(stdout)
                .stderr(Stdio::piped())
                .spawn()
        };

        // Pushing a directory without -r is rejected.
        assert!(
            push_via_tar(&src_dir, &remote_dir_str, false, None, local_exec)
                .await
                .is_err()
        );

        // First push creates nested remote_dir; repeat push stays idempotent (no dst/src/).
        push_via_tar(&src_dir, &remote_dir_str, true, None, local_exec).await?;
        push_via_tar(&src_dir, &remote_dir_str, true, None, local_exec).await?;
        assert_eq!(fs::read_to_string(remote_dir.join("root.txt"))?, "root");
        assert_eq!(fs::read_to_string(remote_dir.join(".hidden"))?, "dot");
        assert_eq!(
            fs::read_to_string(remote_dir.join("sub/nested.txt"))?,
            "nested"
        );
        assert!(!remote_dir.join("src").exists());

        // Pull directory back into a non-existent nested host directory.
        let pulled_dir = tmp.path().join("pulled/a/b");
        assert!(
            pull_via_tar(&remote_dir_str, &pulled_dir, false, local_exec)
                .await
                .is_err()
        );
        pull_via_tar(&remote_dir_str, &pulled_dir, true, local_exec).await?;
        assert_eq!(fs::read_to_string(pulled_dir.join(".hidden"))?, "dot");
        assert_eq!(
            fs::read_to_string(pulled_dir.join("sub/nested.txt"))?,
            "nested"
        );

        // Single file push/pull with auto-created parents on both sides.
        let remote_file = tmp.path().join("container/one/two/renamed.txt");
        let remote_file_str = remote_file.to_string_lossy().into_owned();
        push_via_tar(
            &src_dir.join("root.txt"),
            &remote_file_str,
            false,
            None,
            local_exec,
        )
        .await?;
        let pulled_file = tmp.path().join("host/x/y/out.txt");
        pull_via_tar(&remote_file_str, &pulled_file, false, local_exec).await?;
        assert_eq!(fs::read_to_string(&pulled_file)?, "root");

        // Stream roundtrip without touching intermediate files.
        let mut tar_buf = Vec::new();
        pull_tar_stream_via_exec(&remote_dir_str, true, &mut tar_buf, local_exec).await?;
        let streamed_dir = tmp.path().join("streamed/dir");
        let streamed_dir_str = streamed_dir.to_string_lossy().into_owned();
        let mut cursor = io::Cursor::new(&tar_buf);
        push_tar_stream_via_exec(&mut cursor, &streamed_dir_str, true, None, local_exec).await?;
        assert_eq!(fs::read_to_string(streamed_dir.join("root.txt"))?, "root");
        assert_eq!(
            fs::read_to_string(streamed_dir.join("sub/nested.txt"))?,
            "nested"
        );
        Ok(())
    }
}
