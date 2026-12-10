//! Tar-stream file and directory transfers shared across container drivers.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Stdio;

use anyhow::Context;

use super::PasswdEntry;

/// Trim trailing slashes from an absolute container path (preserving `"/"`).
fn normalize_remote_path(remote: &str) -> String {
    let trimmed = remote.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Push a host file or directory into a container over a tar stream via
/// `spawn_exec(cmd, user, stdin, stdout)`.
///
/// Always uses exact-target `cp -rT` semantics for directories (`src/a` ->
/// `dst/a`, never `dst/<basename(src)>/a`), auto-creates missing parent/target
/// directories inside the container, and owns extracted files as `user`
/// (defaulting to `root`, never leaking host numeric UIDs).
pub(super) fn push_via_tar<F>(
    local: &Path,
    remote: &str,
    recursive: bool,
    user: Option<&str>,
    mut spawn_exec: F,
) -> anyhow::Result<()>
where
    F: FnMut(&[&str], Option<&str>, Stdio, Stdio) -> io::Result<std::process::Child>,
{
    if !remote.starts_with('/') {
        anyhow::bail!("remote path '{remote}' must be absolute");
    }
    let remote = normalize_remote_path(remote);
    let is_dir = local.is_dir();
    if is_dir && !recursive {
        anyhow::bail!(
            "'{}' is a directory; pass --recursive / -r to copy directories",
            local.display()
        );
    }
    let (target_dir, single_name) = if is_dir {
        (remote.clone(), None)
    } else {
        let path = Path::new(&remote);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .with_context(|| format!("invalid remote file path '{remote}'"))?;
        let parent = path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/".to_string());
        (parent, Some(name.to_string()))
    };

    // Create `target_dir` inside the container: try running `mkdir -p` as
    // `user` first so new directories are naturally owned by `user` (and fail
    // early on unknown user names/UIDs). If `user` cannot create missing
    // parent dirs (e.g. under `/opt`), fall back to root `mkdir -p` + `chown`
    // using the user's resolved `uid:gid` (works for both usernames and
    // numeric UIDs, on both GNU and uutils coreutils).
    let mkdir_as_user = spawn_exec(
        &["mkdir", "-p", "--", &target_dir],
        user,
        Stdio::null(),
        Stdio::piped(),
    )
    .with_context(|| format!("creating target directory '{target_dir}' in container failed"))?
    .wait_with_output()?;
    if !mkdir_as_user.status.success() {
        if let Some(target_user) = user {
            let passwd_out = spawn_exec(
                &["getent", "passwd", target_user],
                None,
                Stdio::null(),
                Stdio::piped(),
            )
            .with_context(|| format!("looking up user '{target_user}' in container failed"))?
            .wait_with_output()?;
            let entry =
                PasswdEntry::parse(target_user, &String::from_utf8_lossy(&passwd_out.stdout))?;
            let owner = format!("{}:{}", entry.uid, entry.gid);
            let setup_script = format!(
                "mkdir -p -- {d} && chown -- {o} {d}",
                d = crate::apt::shell_quote(&target_dir),
                o = crate::apt::shell_quote(&owner),
            );
            let fallback = spawn_exec(
                &["sh", "-ec", &setup_script],
                None,
                Stdio::null(),
                Stdio::piped(),
            )
            .with_context(|| {
                format!("creating target directory '{target_dir}' in container failed")
            })?
            .wait_with_output()?;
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

    let mut tar_child = spawn_exec(
        &["tar", "-xf", "-", "--no-same-owner", "-C", &target_dir],
        user,
        Stdio::piped(),
        Stdio::piped(),
    )
    .with_context(|| format!("starting tar extraction into '{target_dir}' failed"))?;

    let write_res: anyhow::Result<()> = (|| {
        let stdin = tar_child.stdin.take().expect("tar stdin is piped");
        let mut builder = tar::Builder::new(stdin);
        builder.follow_symlinks(false);
        if is_dir {
            builder.append_dir_all(".", local).with_context(|| {
                format!("archiving local directory '{}' failed", local.display())
            })?;
        } else {
            let name = single_name.as_deref().expect("single file has name");
            builder
                .append_path_with_name(local, name)
                .with_context(|| format!("archiving local file '{}' failed", local.display()))?;
        }
        builder.finish().context("finalizing tar stream failed")?;
        Ok(())
    })();

    let out = tar_child
        .wait_with_output()
        .context("waiting for container tar extraction failed")?;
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
pub(super) fn pull_via_tar<F>(
    remote: &str,
    local: &Path,
    recursive: bool,
    mut spawn_exec: F,
) -> anyhow::Result<()>
where
    F: FnMut(&[&str], Option<&str>, Stdio, Stdio) -> io::Result<std::process::Child>,
{
    if !remote.starts_with('/') {
        anyhow::bail!("remote path '{remote}' must be absolute");
    }
    let remote = normalize_remote_path(remote);

    // Probe whether the remote path exists and whether it is a directory.
    let probe_script = format!(
        "p={}; if [ -d \"$p\" ]; then printf d; elif [ -e \"$p\" ] || [ -L \"$p\" ]; then printf f; else exit 1; fi",
        crate::apt::shell_quote(&remote)
    );
    let probe = spawn_exec(
        &["sh", "-c", &probe_script],
        None,
        Stdio::null(),
        Stdio::piped(),
    )
    .with_context(|| format!("checking remote path '{remote}' failed"))?;
    let probe_out = probe.wait_with_output()?;
    if !probe_out.status.success() {
        anyhow::bail!("remote path '{remote}' does not exist in container");
    }
    let is_dir = probe_out.stdout.starts_with(b"d");
    if is_dir && !recursive {
        anyhow::bail!("'{remote}' is a directory; pass --recursive / -r to copy directories");
    }

    if is_dir {
        fs::create_dir_all(local)
            .with_context(|| format!("creating '{}' failed", local.display()))?;
        let mut tar_child = spawn_exec(
            &["tar", "-cf", "-", "-C", &remote, "."],
            None,
            Stdio::null(),
            Stdio::piped(),
        )
        .with_context(|| format!("archiving remote directory '{remote}' failed"))?;
        let stdout = tar_child.stdout.take().expect("tar stdout is piped");
        let unpack_res = tar::Archive::new(stdout)
            .unpack(local)
            .with_context(|| format!("unpacking '{remote}' into '{}' failed", local.display()));
        let out = tar_child
            .wait_with_output()
            .context("waiting for container tar archive failed")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("archiving '{remote}' failed: {}", stderr.trim());
        }
        return unpack_res;
    }

    let remote_path = Path::new(&remote);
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

    if let Some(local_parent) = local.parent()
        && !local_parent.as_os_str().is_empty()
    {
        fs::create_dir_all(local_parent)
            .with_context(|| format!("creating '{}' failed", local_parent.display()))?;
    }

    let mut tar_child = spawn_exec(
        &["tar", "-cf", "-", "-C", &parent, name],
        None,
        Stdio::null(),
        Stdio::piped(),
    )
    .with_context(|| format!("archiving remote file '{remote}' failed"))?;
    let stdout = tar_child.stdout.take().expect("tar stdout is piped");
    let unpack_res: anyhow::Result<()> = (|| {
        let mut archive = tar::Archive::new(stdout);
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
        Ok(())
    })();
    let out = tar_child
        .wait_with_output()
        .context("waiting for container tar archive failed")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("archiving '{remote}' failed: {}", stderr.trim());
    }
    unpack_res
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn normalize_remote_path_trims_trailing_slashes_except_root() {
        assert_eq!(normalize_remote_path("/tmp/foo/"), "/tmp/foo");
        assert_eq!(normalize_remote_path("/tmp/foo///"), "/tmp/foo");
        assert_eq!(normalize_remote_path("/tmp/foo"), "/tmp/foo");
        assert_eq!(normalize_remote_path("/"), "/");
        assert_eq!(normalize_remote_path("///"), "/");
    }

    #[test]
    fn push_and_pull_via_tar_roundtrip_cp_rt_semantics() -> anyhow::Result<()> {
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

        let local_exec = |cmd: &[&str], _user: Option<&str>, stdin: Stdio, stdout: Stdio| {
            Command::new(cmd[0])
                .args(&cmd[1..])
                .stdin(stdin)
                .stdout(stdout)
                .stderr(Stdio::piped())
                .spawn()
        };

        // Pushing a directory without -r is rejected.
        assert!(push_via_tar(&src_dir, &remote_dir_str, false, None, local_exec).is_err());

        // First push creates nested remote_dir; repeat push stays idempotent (no dst/src/).
        push_via_tar(&src_dir, &remote_dir_str, true, None, local_exec)?;
        push_via_tar(&src_dir, &remote_dir_str, true, None, local_exec)?;
        assert_eq!(fs::read_to_string(remote_dir.join("root.txt"))?, "root");
        assert_eq!(fs::read_to_string(remote_dir.join(".hidden"))?, "dot");
        assert_eq!(
            fs::read_to_string(remote_dir.join("sub/nested.txt"))?,
            "nested"
        );
        assert!(!remote_dir.join("src").exists());

        // Pull directory back into a non-existent nested host directory.
        let pulled_dir = tmp.path().join("pulled/a/b");
        assert!(pull_via_tar(&remote_dir_str, &pulled_dir, false, local_exec).is_err());
        pull_via_tar(&remote_dir_str, &pulled_dir, true, local_exec)?;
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
        )?;
        let pulled_file = tmp.path().join("host/x/y/out.txt");
        pull_via_tar(&remote_file_str, &pulled_file, false, local_exec)?;
        assert_eq!(fs::read_to_string(&pulled_file)?, "root");
        Ok(())
    }
}
