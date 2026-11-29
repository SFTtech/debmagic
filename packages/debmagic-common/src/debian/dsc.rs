//! The `.dsc` of a Source package (Policy 5.4): one Deb822 paragraph, with
//! its PGP signature stripped, and the files it names.

use std::path::Path;

use anyhow::Context;

use super::control::ControlParagraph;
use crate::checksums;

/// Parsed single Deb822 paragraph of a Source package's `.dsc` (Policy 5.4).
/// It is not Debian control: a `.dsc` has no `debian/` directory behind it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dsc {
    fields: ControlParagraph,
}

impl Dsc {
    /// Load from a `.dsc` path. A missing paragraph or Deb822/PGP failure is
    /// a runtime error, not an empty Debian control.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading {} failed", path.display()))?;
        Self::parse(&text).with_context(|| format!("{} is not a readable .dsc", path.display()))
    }

    /// `Err` on PGP/Deb822 failure or a missing paragraph.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        Ok(Self {
            fields: ControlParagraph::parse_first_signed(text, "Dsc")?,
        })
    }

    pub fn fields(&self) -> &ControlParagraph {
        &self.fields
    }

    /// The names in the `Files` and `Checksums-Sha1`/`Checksums-Sha256`
    /// fields, sorted, as lintian's `Processable::Fields::Files` keys them
    /// (the lintian reading). The names `dpkg-source` needs are a different
    /// reading: see [`checksums::filenames`].
    pub fn files(&self) -> Vec<String> {
        checksums::lintian_files(self.fields.paragraph())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn parse_reads_fields() -> anyhow::Result<()> {
        let dsc = Dsc::parse(
            "Format: 3.0 (native)\n\
             Source: example\n\
             Version: 1.0\n\
             Files:\n d41d8cd98f00b204e9800998ecf8427e 1 empty\n",
        )?;
        assert_eq!(dsc.fields().get("Source"), Some("example"));
        assert!(dsc.fields().declares("Files"));
        assert!(!dsc.fields().declares("Standards-Version"));
        Ok(())
    }

    #[test]
    fn files_are_lintians_listed_names() {
        let dsc = Dsc::parse(
            "Source: example\n\
             Files:\n 0 1 b.tar.xz\n 0 1 ../escape.tar.xz\n\
             Checksums-Sha256:\n 0 1 c.asc extra\n 0 1 b.tar.xz\n short line\n",
        )
        .expect("dsc");
        // Checksums lines give their third word, not their last.
        assert_eq!(dsc.files(), ["b.tar.xz", "c.asc"]);
    }

    #[test]
    fn empty_is_not_a_paragraph() {
        assert!(Dsc::parse("").is_err());
    }

    #[test]
    fn files_read_sha1_by_third_word_and_files_by_last_word() {
        let dsc = Dsc::parse(
            "Source: example\n\
             Files:\n 0 1 a_1.0.orig.tar.gz\n 0 1 a_1.0-1.debian.tar.xz extra\n\
             Checksums-Sha1:\n 0 1 c.asc\n 0 1 a_1.0.orig.tar.gz\n\
             Checksums-Sha256:\n 0 1 ../up.tar\n",
        )
        .expect("dsc");
        // Sorted and deduplicated; a name with `/` is left out. A `Files`
        // line gives its last word (`extra`), a Checksums line its third.
        assert_eq!(dsc.files(), ["a_1.0.orig.tar.gz", "c.asc", "extra"]);
    }

    #[test]
    fn parse_reads_only_the_first_paragraph() {
        let dsc = Dsc::parse("Source: first\n\nSource: second\n").expect("dsc");
        assert_eq!(dsc.fields().get("Source"), Some("first"));
    }

    #[test]
    fn parse_rejects_a_truncated_signature() {
        let text = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSource: example\n";
        assert!(Dsc::parse(text).is_err());
    }

    #[test]
    fn load_names_the_file_on_failure() {
        let error = Dsc::load(Path::new("/nonexistent/x.dsc")).unwrap_err();
        assert!(error.to_string().contains("x.dsc"), "{error}");
    }

    #[test]
    fn load_strips_pgp() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("example.dsc");
        fs::write(
            &path,
            "-----BEGIN PGP SIGNED MESSAGE-----\n\
             Hash: SHA256\n\
             \n\
             Format: 3.0 (native)\n\
             Source: example\n\
             \n\
             -----BEGIN PGP SIGNATURE-----\n\
             \n\
             fakesig\n\
             -----END PGP SIGNATURE-----\n",
        )?;
        let dsc = Dsc::load(&path)?;
        assert_eq!(dsc.fields().get("Source"), Some("example"));
        Ok(())
    }
}
