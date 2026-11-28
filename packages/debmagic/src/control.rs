use std::path::Path;

use anyhow::Context;
use deb822_lossless::Paragraph;
use debian_control::lossless::changes::Changes;
use debian_control::pgp;
use debmagic_common::debian::deb822;
use sha2::Digest;

pub use debmagic_common::checksums::{
    CHECKSUM_FIELDS, Digests, Hash, child_filename, fixup_checksums, verify_checksums,
};

/// Digest `path` streaming, with every algorithm a control file's
/// checksum fields may use.
pub(crate) fn digest_file(path: &Path) -> anyhow::Result<Digests> {
    let mut sha256 = sha2::Sha256::new();
    let mut sha1 = sha1::Sha1::new();
    let mut md5 = md5::Md5::new();
    let mut file =
        std::fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        sha256.update(chunk);
        sha1.update(chunk);
        md5.update(chunk);
    }
    let to_hex = |digest: &[u8]| {
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    Ok(Digests {
        md5: to_hex(&md5.finalize()),
        sha1: to_hex(&sha1.finalize()),
        sha256: to_hex(&sha256.finalize()),
    })
}

/// Read the single deb822 paragraph of a `.changes`/`.dsc`/`.buildinfo`
/// control file, losslessly, so checksum rewrites preserve the original
/// formatting of untouched fields byte-for-byte. PGP-clearsigned files
/// (like archive `.dsc` files) have their armor stripped first.
pub(crate) fn read_control(path: &Path) -> anyhow::Result<Paragraph> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    parse_control(&content).with_context(|| format!("failed to parse {}", path.display()))
}

/// Parse the single paragraph of control file content, with the PGP
/// clearsign armor removed when present.
///
/// An indented `#` line (a changelog line in `Changes`, say) is continuation
/// text to dpkg, but `deb822-lossless` before 0.5.21 lexes it as a comment and
/// loses the fields after it. When that is the only error, the text is parsed
/// with those lines marked (see [`deb822::with_indented_hashes_marked`]), and
/// [`write_control`] turns the marks back into `#`. The Debian package builds
/// against the packaged crate, which is 0.5.20 in testing.
pub(crate) fn parse_control(content: &str) -> anyhow::Result<Paragraph> {
    let content = strip_armor(content)?;
    let deb822 = match content.parse::<deb822_lossless::Deb822>() {
        Ok(deb822) => deb822,
        Err(error) => match deb822::with_indented_hashes_marked(&content) {
            Some(marked) => marked
                .parse::<deb822_lossless::Deb822>()
                .context("invalid deb822")?,
            None => return Err(error).context("invalid deb822"),
        },
    };
    deb822.paragraphs().next().context("no paragraph")
}

/// Read a `.changes` file, losslessly, with PGP armor stripped first —
/// signed `.changes` files are the norm, not the exception.
pub(crate) fn read_changes(path: &Path) -> anyhow::Result<Changes> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let content =
        strip_armor(&content).with_context(|| format!("failed to parse {}", path.display()))?;
    Changes::read(content.as_bytes()).with_context(|| format!("failed to parse {}", path.display()))
}

/// The content with the PGP clearsign armor removed when present.
fn strip_armor(content: &str) -> anyhow::Result<std::borrow::Cow<'_, str>> {
    if content.starts_with("-----BEGIN PGP SIGNED MESSAGE-----") {
        let (payload, _) =
            pgp::strip_pgp_signature(content).context("failed to strip the signature")?;
        Ok(payload.into())
    } else {
        Ok(content.into())
    }
}

pub(crate) fn write_control(paragraph: &Paragraph, path: &Path) -> anyhow::Result<()> {
    std::fs::write(
        path,
        deb822::restore_indented_hashes(&paragraph.to_string()),
    )
    .with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indented_hash_line_parses_and_round_trips() {
        let text = "Source: example\nChanges:\n example (1.0-1) unstable; urgency=medium\n .\n   # not a comment\nFiles:\n 0123 1 misc optional example_1.0.dsc\n";
        let paragraph = parse_control(text).expect("parses");
        assert_eq!(paragraph.get("Source").as_deref(), Some("example"));
        assert!(
            paragraph
                .get("Files")
                .is_some_and(|files| files.contains("example_1.0.dsc"))
        );
        assert_eq!(
            deb822::restore_indented_hashes(&paragraph.to_string()),
            text
        );
    }

    #[test]
    fn other_errors_still_fail() {
        assert!(parse_control("Source: x\n  # ok\nnot a field\n").is_err());
    }
}
