//! Extracting a Debian source package: `dpkg-source` for the patched tree,
//! `tar` for orig tarballs, and the merge of orig component tarballs
//! (`{name}_{version}.orig-{component}.tar.*` lands in `{component}/`).
//!
//! Which tarballs are orig components, and what the tools' messages mean, is
//! the caller's decision.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

/// `Err` naming the first of `names` that is not a file in `dir`.
pub fn ensure_files_present(dir: &Path, names: &[String]) -> anyhow::Result<()> {
    for name in names {
        let path = dir.join(name);
        if !path.is_file() {
            bail!("missing file {}", path.display());
        }
    }
    Ok(())
}

/// Unpack the source package `dsc` into `dest` with
/// `dpkg-source -q --no-check --extract`, and return what it printed on
/// stderr.
pub fn dpkg_source_extract(dsc: &Path, dest: &Path) -> anyhow::Result<Vec<u8>> {
    let output = Command::new("dpkg-source")
        .args(["-q", "--no-check", "--extract"])
        .arg(dsc)
        .arg(dest)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                anyhow::anyhow!("dpkg-source is unavailable")
            } else {
                anyhow::anyhow!("running dpkg-source failed: {error}")
            }
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "dpkg-source --extract {} failed{}",
            dsc.display(),
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        );
    }
    Ok(output.stderr)
}

/// Extract each `(tarball, component)` in order from `dir` into `orig_root`:
/// the tarball is unpacked into its own stage beside `orig_root`, its single
/// top directory (if any) is dropped, and the rest moves into `orig_root`, or
/// `orig_root/{component}` for a non-empty component. Returns what tar
/// printed for each tarball.
pub fn extract_orig_components(
    dir: &Path,
    components: &[(String, String)],
    orig_root: &Path,
) -> anyhow::Result<Vec<Vec<u8>>> {
    Ok(extract_orig_components_checked(dir, components, orig_root)?
        .into_iter()
        .map(|extracted| extracted.stderr)
        .collect())
}

/// What extracting one orig component reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrigComponentExtract {
    /// What tar printed for the tarball.
    pub stderr: Vec<u8>,
    /// The static libraries (`*.a`) of the tarball that `ar t` rejects, by
    /// their path inside the tarball (its top directory included), sorted.
    pub malformed_archives: Vec<PathBuf>,
}

/// [`extract_orig_components`], also reporting the malformed static libraries
/// of each tarball.
pub fn extract_orig_components_checked(
    dir: &Path,
    components: &[(String, String)],
    orig_root: &Path,
) -> anyhow::Result<Vec<OrigComponentExtract>> {
    let mut extracted = Vec::new();
    for (index, (filename, component)) in components.iter().enumerate() {
        let stage = orig_root
            .parent()
            .unwrap_or(orig_root)
            .join(format!("orig-stage-{index}"));
        let stderr = extract_tarball(&dir.join(filename), &stage)?;
        let malformed_archives = malformed_archives(&stage)?;
        let stripped = single_top_directory(&stage)?;
        let dest = if component.is_empty() {
            orig_root.to_path_buf()
        } else {
            orig_root.join(component)
        };
        merge_tree(&stripped, &dest)?;
        extracted.push(OrigComponentExtract {
            stderr,
            malformed_archives,
        });
    }
    Ok(extracted)
}

/// The regular files under `root` named `*.a` that `ar t` rejects, by their
/// path under `root`, sorted. Symlinks are not followed, as lintian's
/// `is_regular_file` does not count them.
fn malformed_archives(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;

    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file() && entry.file_name().as_bytes().ends_with(b".a") {
                let bytes =
                    fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                if !bytes.is_empty() && crate::debian::binary::ar_is_malformed(&bytes) {
                    found.push(path.strip_prefix(root).unwrap_or(&path).to_path_buf());
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Extracts `tarball` into `dest` and returns the stderr lines tar printed.
/// `--touch` keeps the header time stamps off the extracted files, so tar
/// does not warn about ancient ones; owners are not restored.
pub fn extract_tarball(tarball: &Path, dest: &Path) -> anyhow::Result<Vec<u8>> {
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let output = Command::new("tar")
        .arg("-C")
        .arg(dest)
        .args(["--no-same-owner", "--touch", "-xf"])
        .arg(tarball)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                anyhow::anyhow!("tar is unavailable")
            } else {
                anyhow::anyhow!("running tar failed: {error}")
            }
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "extracting {} failed{}",
            tarball.display(),
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        );
    }
    Ok(output.stderr)
}

/// The one directory `extract_dir` holds when it holds nothing else (the
/// usual `{name}-{version}/` top level of a tarball), else `extract_dir`
/// itself.
pub fn single_top_directory(extract_dir: &Path) -> anyhow::Result<PathBuf> {
    let mut dirs = Vec::new();
    let mut other = 0usize;
    let read =
        fs::read_dir(extract_dir).with_context(|| format!("reading {}", extract_dir.display()))?;
    for entry in read {
        let entry = entry.with_context(|| format!("reading {}", extract_dir.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", entry.path().display()))?;
        if file_type.is_dir() && !file_type.is_symlink() {
            dirs.push(entry.path());
        } else {
            other += 1;
        }
    }
    if other == 0 && dirs.len() == 1 {
        Ok(dirs.remove(0))
    } else {
        Ok(extract_dir.to_path_buf())
    }
}

/// Move every entry of `src` into `dest`, creating `dest`. A directory that
/// both trees hold is merged entry by entry, as lintian's orig index merge
/// does (a later orig component overlays an earlier one). Any other entry
/// already in `dest` is replaced by the one from `src`.
pub fn merge_tree(src: &Path, dest: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let read = fs::read_dir(src).with_context(|| format!("reading {}", src.display()))?;
    for entry in read {
        let entry = entry.with_context(|| format!("reading {}", src.display()))?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        // `file_type` does not follow symlinks, and neither does `symlink_metadata`.
        let src_is_dir = entry
            .file_type()
            .with_context(|| format!("stat {}", from.display()))?
            .is_dir();
        match fs::symlink_metadata(&to) {
            Ok(existing) if src_is_dir && existing.is_dir() => merge_tree(&from, &to)?,
            Ok(existing) => {
                let removed = if existing.is_dir() {
                    fs::remove_dir_all(&to)
                } else {
                    fs::remove_file(&to)
                };
                removed.with_context(|| format!("replacing {}", to.display()))?;
                move_entry(&from, &to)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => move_entry(&from, &to)?,
            Err(error) => {
                return Err(error).with_context(|| format!("stat {}", to.display()));
            }
        }
    }
    Ok(())
}

fn move_entry(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::rename(from, to).with_context(|| format!("moving {} to {}", from.display(), to.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `name` in `dir`, a tarball of `top` (relative to `root`).
    fn tarball(root: &Path, top: &str, dir: &Path, name: &str) -> anyhow::Result<()> {
        let status = Command::new("tar")
            .current_dir(root)
            .args(["-czf"])
            .arg(dir.join(name))
            .arg(top)
            .status()?;
        anyhow::ensure!(status.success(), "tar -c failed");
        Ok(())
    }

    /// A static library that `ar t` rejects is named by its path inside the
    /// tarball, top directory included; a well-formed one is not.
    #[test]
    fn malformed_static_library_is_named_by_its_tarball_path() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let src = work.path().join("src");
        fs::create_dir_all(src.join("pkg-1.0/lib"))?;
        // A header whose terminator is not a backquote and a newline.
        let bad = format!(
            "!<arch>\n{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}  abcd",
            "a.o/", 0, 0, 0, 644, 4
        );
        fs::write(src.join("pkg-1.0/lib/bad.a"), bad)?;
        let good = format!(
            "!<arch>\n{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\nabcd",
            "a.o/", 0, 0, 0, 644, 4
        );
        fs::write(src.join("pkg-1.0/lib/good.a"), good)?;
        let dir = work.path().join("debs");
        fs::create_dir_all(&dir)?;
        tarball(&src, "pkg-1.0", &dir, "pkg_1.0.orig.tar.gz")?;
        let orig_root = work.path().join("out/orig");
        fs::create_dir_all(&orig_root)?;
        let components = [("pkg_1.0.orig.tar.gz".to_string(), String::new())];
        let extracted = extract_orig_components_checked(&dir, &components, &orig_root)?;
        assert_eq!(
            extracted[0].malformed_archives,
            [PathBuf::from("pkg-1.0/lib/bad.a")]
        );
        Ok(())
    }

    #[test]
    fn orig_components_merge_below_their_names() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let src = work.path().join("src");
        fs::create_dir_all(src.join("pkg-1.0/sub"))?;
        fs::write(src.join("pkg-1.0/sub/main.c"), "main")?;
        fs::create_dir_all(src.join("docs-1.0"))?;
        fs::write(src.join("docs-1.0/guide.txt"), "guide")?;
        // Two top-level entries: nothing is dropped.
        fs::create_dir_all(src.join("flat"))?;
        fs::write(src.join("flat/a"), "a")?;
        fs::write(src.join("flat/b"), "b")?;
        let dir = work.path().join("dsc");
        fs::create_dir_all(&dir)?;
        tarball(&src, "pkg-1.0", &dir, "pkg_1.0.orig.tar.gz")?;
        tarball(&src, "docs-1.0", &dir, "pkg_1.0.orig-docs.tar.gz")?;
        tarball(&src.join("flat"), ".", &dir, "pkg_1.0.orig-flat.tar.gz")?;

        let orig_root = work.path().join("out/orig");
        fs::create_dir_all(&orig_root)?;
        let components = [
            ("pkg_1.0.orig.tar.gz".to_string(), String::new()),
            ("pkg_1.0.orig-docs.tar.gz".to_string(), "docs".to_string()),
            ("pkg_1.0.orig-flat.tar.gz".to_string(), "flat".to_string()),
        ];
        let stderr = extract_orig_components(&dir, &components, &orig_root)?;
        assert_eq!(stderr.len(), 3);
        assert_eq!(fs::read_to_string(orig_root.join("sub/main.c"))?, "main");
        assert_eq!(
            fs::read_to_string(orig_root.join("docs/guide.txt"))?,
            "guide"
        );
        assert_eq!(fs::read_to_string(orig_root.join("flat/a"))?, "a");
        assert_eq!(fs::read_to_string(orig_root.join("flat/b"))?, "b");
        Ok(())
    }

    /// glew: the main tarball holds `auto/core/...`, and the `auto` component
    /// has no top directory (its entries start at `./core/...`). The component
    /// must overlay the directories the main tarball already created.
    #[test]
    fn component_overlays_directories_of_the_main_tarball() -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let src = work.path().join("src");
        fs::create_dir_all(src.join("pkg-1.0/auto/core/gl"))?;
        fs::write(src.join("pkg-1.0/auto/core/gl/x.h"), "main")?;
        fs::write(src.join("pkg-1.0/auto/core/gl/only-main.h"), "kept")?;
        fs::write(src.join("pkg-1.0/auto/Makefile"), "main make")?;
        let component = work.path().join("component");
        fs::create_dir_all(component.join("core/gl"))?;
        fs::write(component.join("core/gl/x.h"), "component")?;
        fs::write(component.join("core/gl/y.h"), "new")?;
        // A second top entry: the component has no single top directory to drop.
        fs::write(component.join("Makefile"), "component make")?;
        let dir = work.path().join("dsc");
        fs::create_dir_all(&dir)?;
        tarball(&src, "pkg-1.0", &dir, "pkg_1.0.orig.tar.gz")?;
        tarball(&component, ".", &dir, "pkg_1.0.orig-auto.tar.gz")?;

        let orig_root = work.path().join("out/orig");
        fs::create_dir_all(&orig_root)?;
        let components = [
            ("pkg_1.0.orig.tar.gz".to_string(), String::new()),
            ("pkg_1.0.orig-auto.tar.gz".to_string(), "auto".to_string()),
        ];
        extract_orig_components(&dir, &components, &orig_root)?;
        assert_eq!(
            fs::read_to_string(orig_root.join("auto/core/gl/x.h"))?,
            "component"
        );
        assert_eq!(
            fs::read_to_string(orig_root.join("auto/core/gl/y.h"))?,
            "new"
        );
        assert_eq!(
            fs::read_to_string(orig_root.join("auto/Makefile"))?,
            "component make"
        );
        // Only the main tarball has this one: it stays.
        assert_eq!(
            fs::read_to_string(orig_root.join("auto/core/gl/only-main.h"))?,
            "kept"
        );
        Ok(())
    }

    #[test]
    fn a_missing_file_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let error = ensure_files_present(dir.path(), &["absent.tar.xz".to_string()])
            .unwrap_err()
            .to_string();
        assert!(error.contains("absent.tar.xz"), "{error}");
    }
}
