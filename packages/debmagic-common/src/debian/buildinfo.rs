//! The `.buildinfo` of a build (deb-buildinfo(5)): the first Deb822
//! paragraph, with its PGP signature stripped, and the files it names.

use std::path::Path;

use anyhow::Context;

#[cfg(test)]
use super::relation::PackageRelation;

use super::control::ControlParagraph;
use crate::checksums::FileList;

/// Parsed first Deb822 paragraph of a `.buildinfo` file (deb-buildinfo(5)), and
/// the files it names. The `Files` and `Checksums-*` entries are read as
/// [`FileList`] with section and priority, as lintian reads a `.buildinfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Buildinfo {
    fields: ControlParagraph,
    files: FileList,
}

impl Buildinfo {
    /// Load from a `.buildinfo` path. A missing file or a file that is not a
    /// Deb822 paragraph is a runtime error.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let bytes =
            std::fs::read(path).with_context(|| format!("reading {} failed", path.display()))?;
        Self::parse(&String::from_utf8_lossy(&bytes))
            .with_context(|| format!("{} is not a valid buildinfo file", path.display()))
    }

    /// `Err` on PGP/Deb822 failure or a missing paragraph.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let fields = ControlParagraph::parse_first_signed(text, "Buildinfo")?;
        let files = FileList::parse(fields.paragraph(), true);
        Ok(Self { fields, files })
    }

    pub fn fields(&self) -> &ControlParagraph {
        &self.fields
    }

    /// The `Files` and `Checksums-*` entries.
    pub fn files(&self) -> &FileList {
        &self.files
    }

    pub fn source(&self) -> Option<&str> {
        self.fields.get("Source").map(str::trim)
    }

    pub fn version(&self) -> Option<&str> {
        self.fields.get("Version").map(str::trim)
    }

    pub fn architecture(&self) -> Option<&str> {
        self.fields.get("Architecture").map(str::trim)
    }

    /// The names in `Binary`.
    #[cfg(test)]
    pub fn binaries(&self) -> Vec<&str> {
        self.fields
            .get("Binary")
            .map(|value| value.split_whitespace().collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn build_architecture(&self) -> Option<&str> {
        self.fields.get("Build-Architecture").map(str::trim)
    }

    /// `Installed-Build-Depends` as a Package relation.
    #[cfg(test)]
    pub fn installed_build_depends(&self) -> Option<PackageRelation> {
        self.fields.relation("Installed-Build-Depends")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksums::Hash;

    const SAMPLE: &str = "Format: 1.0\n\
        Source: example\n\
        Binary: example\n\
        Architecture: amd64 source\n\
        Version: 1.0-1\n\
        Build-Origin: Debian\n\
        Build-Architecture: amd64\n\
        Checksums-Sha256:\n e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 0 example_1.0-1.dsc\n\
        Installed-Build-Depends:\n debhelper (= 13),\n libc6 (= 2.36)\n";

    #[test]
    fn parse_reads_fields_and_files() -> anyhow::Result<()> {
        let buildinfo = Buildinfo::parse(SAMPLE)?;
        assert_eq!(buildinfo.source(), Some("example"));
        assert_eq!(buildinfo.build_architecture(), Some("amd64"));
        assert_eq!(buildinfo.binaries(), ["example"]);
        assert_eq!(buildinfo.files().files().len(), 1);
        let depends = buildinfo.installed_build_depends().expect("declared");
        assert_eq!(depends.alternatives().count(), 2);
        Ok(())
    }

    #[test]
    fn empty_is_not_a_paragraph() {
        assert!(Buildinfo::parse("").is_err());
    }

    #[test]
    fn files_carry_their_sha256_and_size() -> anyhow::Result<()> {
        let buildinfo = Buildinfo::parse(SAMPLE)?;
        let file = buildinfo.files().get("example_1.0-1.dsc").expect("listed");
        assert_eq!(file.size(), None);
        assert!(file.checksum(Hash::Sha256).is_some());
        assert_eq!(file.checksums().len(), 1);
        Ok(())
    }

    #[test]
    fn installed_build_depends_absent_is_none() -> anyhow::Result<()> {
        let buildinfo = Buildinfo::parse("Source: example\n")?;
        assert!(buildinfo.installed_build_depends().is_none());
        assert!(buildinfo.binaries().is_empty());
        Ok(())
    }

    #[test]
    fn load_strips_pgp_and_names_the_file_on_failure() -> anyhow::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let path = dir.path().join("example_1.0-1_amd64.buildinfo");
        std::fs::write(
            &path,
            format!(
                "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n{SAMPLE}-----BEGIN PGP SIGNATURE-----\n\nfake\n-----END PGP SIGNATURE-----\n"
            ),
        )?;
        let buildinfo = Buildinfo::load(&path)?;
        assert_eq!(buildinfo.source(), Some("example"));
        let error = Buildinfo::load(std::path::Path::new("/nonexistent/x.buildinfo")).unwrap_err();
        assert!(error.to_string().contains("x.buildinfo"), "{error}");
        Ok(())
    }
}
