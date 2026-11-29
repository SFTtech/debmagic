//! The `.changes` of an upload (Policy 5.5): the first Deb822 paragraph, with
//! its PGP signature stripped, and the files it names.
//!
//! This is the lint reading. The upload path reads with
//! `debian_control::lossless::changes::Changes` (`control::read_changes` in the
//! main crate) and adds `orig` entries to the lossless paragraph with
//! [`set_changes_orig_entries`](crate::changes::set_changes_orig_entries); that
//! reading is not this one. It is strict about UTF-8, this reading is lossy.

use std::path::Path;

use anyhow::Context;

use super::control::ControlParagraph;
use crate::artifact::is_orig_tarball;
use crate::checksums::FileList;

/// Parsed first Deb822 paragraph of a `.changes` file (Policy 5.5), and the
/// files it names. A file that is not UTF-8 is read lossily.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    fields: ControlParagraph,
    files: FileList,
    signed: bool,
}

impl Changes {
    /// Load from a `.changes` path. A missing file or a file that is not a
    /// Deb822 paragraph is a runtime error.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let bytes =
            std::fs::read(path).with_context(|| format!("reading {} failed", path.display()))?;
        Self::parse(&String::from_utf8_lossy(&bytes))
            .with_context(|| format!("{} is not a valid changes file", path.display()))
    }

    /// `Err` on PGP/Deb822 failure or a missing paragraph.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let fields = ControlParagraph::parse_first_signed(text, "Changes")?;
        let files = FileList::parse(fields.paragraph(), true);
        Ok(Self {
            fields,
            files,
            signed: has_signature_block(text),
        })
    }

    /// Whether the file as read carries a PGP signature block: lintian's
    /// `BEGIN PGP SIGNATURE.*END PGP SIGNATURE` over the raw contents.
    pub fn is_signed(&self) -> bool {
        self.signed
    }

    pub fn fields(&self) -> &ControlParagraph {
        &self.fields
    }

    /// The `Files` and `Checksums-*` entries.
    pub fn files(&self) -> &FileList {
        &self.files
    }

    /// The names in [`Changes::files`] that are `orig` tarballs:
    /// `<source>_<version>.orig.tar.<ext>` and component origs
    /// `<source>_<version>.orig-<component>.tar.<ext>`.
    pub fn orig_tarballs(&self) -> Vec<&str> {
        self.files
            .files()
            .iter()
            .map(|file| file.name())
            .filter(|name| is_orig_tarball(name))
            .collect()
    }

    /// `Source`, trimmed. A binNMU changes file has `name (version)` here.
    pub fn source(&self) -> Option<&str> {
        self.fields.get("Source").map(str::trim)
    }

    pub fn version(&self) -> Option<&str> {
        self.fields.get("Version").map(str::trim)
    }

    pub fn architecture(&self) -> Option<&str> {
        self.fields.get("Architecture").map(str::trim)
    }

    /// `Distribution` as written.
    pub fn distribution(&self) -> Option<&str> {
        self.fields.get("Distribution").map(str::trim)
    }

    /// The words of `Distribution`.
    pub fn distributions(&self) -> Vec<&str> {
        self.distribution()
            .map(|value| value.split_whitespace().collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn urgency(&self) -> Option<&str> {
        self.fields.get("Urgency").map(str::trim)
    }

    pub fn changed_by(&self) -> Option<&str> {
        self.fields.get("Changed-By").map(str::trim)
    }

    /// The names in `Binary`.
    #[cfg(test)]
    pub fn binaries(&self) -> Vec<&str> {
        self.fields
            .get("Binary")
            .map(|value| value.split_whitespace().collect())
            .unwrap_or_default()
    }

    pub fn format(&self) -> Option<&str> {
        self.fields.get("Format").map(str::trim)
    }
}

/// Whether `text` has a `BEGIN PGP SIGNATURE` line followed later by an
/// `END PGP SIGNATURE` (the first `BEGIN` decides: a later one has no
/// earlier `END` that the first does not).
fn has_signature_block(text: &str) -> bool {
    text.find("BEGIN PGP SIGNATURE")
        .is_some_and(|start| text[start..].contains("END PGP SIGNATURE"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    const SAMPLE: &str = "Format: 1.8\n\
        Source: example\n\
        Binary: example example-doc\n\
        Architecture: source all\n\
        Version: 1.0-1\n\
        Distribution: unstable experimental\n\
        Urgency: low\n\
        Maintainer: A <a@example.org>\n\
        Changed-By: B <b@example.org>\n\
        Description:\n example - one\n example-doc - two\n\
        Files:\n d41d8cd98f00b204e9800998ecf8427e 0 doc optional example_1.0-1.dsc\n\
        Checksums-Sha1:\n da39a3ee5e6b4b0d3255bfef95601890afd80709 0 example_1.0-1.dsc\n";

    #[test]
    fn parse_reads_fields_and_files() -> anyhow::Result<()> {
        let changes = Changes::parse(SAMPLE)?;
        assert_eq!(changes.source(), Some("example"));
        assert_eq!(changes.version(), Some("1.0-1"));
        assert_eq!(changes.distributions(), ["unstable", "experimental"]);
        assert_eq!(changes.urgency(), Some("low"));
        assert_eq!(changes.changed_by(), Some("B <b@example.org>"));
        assert_eq!(changes.binaries(), ["example", "example-doc"]);
        let file = changes.files().get("example_1.0-1.dsc").expect("dsc");
        assert_eq!(file.section(), Some("doc"));
        assert_eq!(file.size(), Some(0));
        assert_eq!(file.checksums().len(), 2);
        Ok(())
    }

    #[test]
    fn is_signed_needs_a_signature_block() -> anyhow::Result<()> {
        assert!(!Changes::parse(SAMPLE)?.is_signed());
        let signed = format!(
            "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n{SAMPLE}-----BEGIN PGP SIGNATURE-----\n\nfake\n-----END PGP SIGNATURE-----\n"
        );
        assert!(Changes::parse(&signed)?.is_signed());
        Ok(())
    }

    #[test]
    fn signature_block_needs_its_end_line() {
        assert!(!has_signature_block(
            "-----BEGIN PGP SIGNATURE-----\nfake\n"
        ));
        assert!(!has_signature_block(
            "-----END PGP SIGNATURE-----\n-----BEGIN PGP SIGNATURE-----\n"
        ));
        assert!(has_signature_block(
            "-----BEGIN PGP SIGNATURE-----\n-----END PGP SIGNATURE-----\n"
        ));
    }

    #[test]
    fn empty_is_not_a_paragraph() {
        assert!(Changes::parse("").is_err());
    }

    #[test]
    fn short_files_line_stays_readable_and_is_an_error() -> anyhow::Result<()> {
        let changes = Changes::parse(
            "Source: example\n\
             Files:\n d41d8cd98f00b204e9800998ecf8427e 0 doc optional example_1.0-1.dsc\n\
             \x20d41d8cd98f00b204e9800998ecf8427e 0 example_1.0-1.tar.xz\n",
        )?;
        let file = changes.files().get("example_1.0-1.tar.xz").expect("listed");
        assert_eq!(file.size(), Some(0));
        assert_eq!(file.priority(), None);
        assert_eq!(
            changes.files().errors(),
            ["Files line has 3 fields: d41d8cd98f00b204e9800998ecf8427e 0 example_1.0-1.tar.xz"]
        );
        Ok(())
    }

    #[test]
    fn missing_distribution_is_no_distributions() -> anyhow::Result<()> {
        let changes = Changes::parse("Source: example\n")?;
        assert_eq!(changes.distribution(), None);
        assert!(changes.distributions().is_empty());
        Ok(())
    }

    #[test]
    fn armour_after_a_blank_line_is_not_stripped() {
        let text = "\n-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSource: example\n\n-----BEGIN PGP SIGNATURE-----\n\nfake\n-----END PGP SIGNATURE-----\n";
        assert!(Changes::parse(text).is_err());
    }

    #[test]
    fn load_strips_pgp_and_reads_national_encoding() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("example_1.0-1_source.changes");
        let bytes = b"-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSource: example\nChanges:\n example (1.0-1) unstable; urgency=low\n .\n   * Bokm\xe5l\n\n-----BEGIN PGP SIGNATURE-----\n\nfakesig\n-----END PGP SIGNATURE-----\n".to_vec();
        fs::write(&path, bytes)?;
        let changes = Changes::load(&path)?;
        assert_eq!(changes.source(), Some("example"));
        Ok(())
    }

    #[test]
    fn orig_tarballs_are_the_orig_names_of_the_file_list() -> anyhow::Result<()> {
        let changes = Changes::parse(
            "Source: pkg\n\
             Files:\n d41d8cd98f00b204e9800998ecf8427e 0 devel optional pkg_1.0.orig.tar.xz\n\
             \x20d41d8cd98f00b204e9800998ecf8427e 0 devel optional pkg_1.0.orig-bar.tar.xz\n\
             \x20d41d8cd98f00b204e9800998ecf8427e 0 devel optional pkg_1.0-1.debian.tar.xz\n\
             \x20d41d8cd98f00b204e9800998ecf8427e 0 devel optional pkg_1.0-1.dsc\n\
             Checksums-Sha256:\n e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 0 pkg_1.0.orig.tar.xz\n",
        )?;
        assert_eq!(
            changes.orig_tarballs(),
            ["pkg_1.0.orig.tar.xz", "pkg_1.0.orig-bar.tar.xz"]
        );
        Ok(())
    }

    #[test]
    fn load_names_the_file_on_failure() {
        let error = Changes::load(Path::new("/nonexistent/x.changes")).unwrap_err();
        assert!(error.to_string().contains("x.changes"), "{error}");
    }
}
