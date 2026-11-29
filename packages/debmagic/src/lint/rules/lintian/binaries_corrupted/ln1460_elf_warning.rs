use std::path::PathBuf;

use crate::declare_rule;
use crate::lint::context::BinaryPackageContext;
use crate::lint::context::SourceContext;
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::elf::ElfFiles;
use crate::lint::rule::SourceRule;
use crate::lint::rule::{BinaryPackageRule, Severity};

pub struct ElfWarning;

declare_rule! {
    /// `readelf` printed a warning about an ELF object. Lintian quotes the
    /// warning line, prefixed with the `readelf` paragraph it came from, as the
    /// extra: `In section headers: [ 5]: Link field (0) should index a string
    /// section.`, for a `DYNAMIC` section whose `sh_link` is 0.
    ///
    /// Walks the ELF facts of Data files (regular files and hardlinks) and
    /// reports each distinct warning of [`ElfFacts::warnings`] once, in the
    /// order `readelf` prints it. Extra is the warning line; the Data files
    /// path is the Location. Not skipped for udebs or `usr/lib/debug/`, like
    /// lintian.
    ///
    /// Two `readelf` warnings are modelled. The `Link field` warning: a section
    /// of a type that names a string table in `sh_link` (`SYMTAB`, `DYNSYM`,
    /// `DYNAMIC`, `GNU_verdef`, `GNU_verneed`) whose link does not index a
    /// `STRTAB` section. And the `.dynsym` warning for each LOCAL symbol at or
    /// past its `sh_info`, under `In symbol table:`. Other `readelf` warnings,
    /// the warning for a link past the end of the section table, and the
    /// static library members (lintian's `elf_by_member`) are not reported.
    ElfWarning,
    code = "LN1460",
    tag = "elf-warning",
    default_selected = false,
    experimental = true,
}

impl BinaryPackageRule for ElfWarning {
    fn run(&self, ctx: &mut BinaryPackageContext<'_>) {
        let Some(elf_files) = ctx.data_elf_files() else {
            return;
        };
        for (path, warning) in warnings(&elf_files) {
            ctx.diagnostic(
                Diagnostic::warn(warning)
                    .with_severity(Severity::Pedantic)
                    .with_location(Location {
                        path,
                        line: None,
                        column: None,
                    }),
            );
        }
    }
}

impl SourceRule for ElfWarning {
    fn run(&self, ctx: &mut SourceContext<'_>) {
        // lintian's `visit_patched_files` pass: the patched files, not `.pc/`.
        let Some(files) = ctx.files() else {
            return;
        };
        for (path, warning) in warnings(&ElfFiles::from_tree(files)) {
            if path.starts_with(".pc") {
                continue;
            }
            ctx.diagnostic(
                Diagnostic::warn(warning)
                    .with_severity(Severity::Pedantic)
                    .with_location(Location {
                        path,
                        line: None,
                        column: None,
                    }),
            );
        }
    }
}

/// The `(path, warning)` hits, in path order, then in `readelf` order. A
/// warning repeated in one file is reported once, like lintian's `uniq`.
pub(crate) fn warnings(elf_files: &ElfFiles) -> Vec<(PathBuf, String)> {
    let mut hits = Vec::new();
    for (path, facts) in elf_files.iter() {
        let mut seen: Vec<&str> = Vec::new();
        for warning in facts.warnings() {
            if seen.contains(&warning.as_str()) {
                continue;
            }
            seen.push(warning);
            hits.push((path.to_path_buf(), warning.clone()));
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use crate::lint::elf::{TestElf, set_section_info, set_section_link};
    use crate::lint::tester::{BinaryPackageCase, BinaryPackageTester, TestFile};

    use super::*;

    fn elf(elf: TestElf) -> TestFile {
        TestFile::from_bytes(elf.build())
    }

    /// An ELF object whose section `index` has `sh_link` set to `link`.
    fn linked(elf: TestElf, index: usize, link: u32) -> TestFile {
        let mut bytes = elf.build();
        set_section_link(&mut bytes, index, link);
        TestFile::from_bytes(bytes)
    }

    /// An ELF object whose section `index` has `sh_info` set to `info`.
    fn informed(elf: TestElf, index: usize, info: u32) -> TestFile {
        let mut bytes = elf.build();
        set_section_info(&mut bytes, index, info);
        TestFile::from_bytes(bytes)
    }

    #[test]
    fn binary() {
        // Well-formed ELF objects, a hardlink, a non-ELF file and a udeb all
        // pass: no readelf warning is produced for any of them. The `.dynsym`
        // of an object with imports links to its string table.
        let pass = vec![
            BinaryPackageCase::from(Vec::<(&str, TestFile)>::new()),
            BinaryPackageCase::from(vec![("usr/bin/hello", elf(TestElf::executable()))]),
            BinaryPackageCase::from(vec![(
                "usr/bin/hello",
                elf(TestElf::executable().import("puts", None)),
            )]),
            BinaryPackageCase::from(vec![("usr/lib/libhello.so", elf(TestElf::shared_object()))]),
            BinaryPackageCase::from(vec![(
                "usr/bin/hello-link",
                elf(TestElf::executable()).hardlink(),
            )]),
            BinaryPackageCase::from(vec![(
                "usr/bin/hello.txt",
                TestFile::new("not an ELF object\n"),
            )]),
            BinaryPackageCase::from(vec![("usr/bin/hello", elf(TestElf::executable()))]).udeb(),
        ];
        // The `.dynsym` (section 1) links to the string table (section 2).
        // Linked to 0, to itself, or to a section that is not a string table,
        // readelf warns about it: the index is shown in the `[ 1]` column.
        let fail = vec![
            BinaryPackageCase::from(vec![(
                "usr/bin/hello",
                linked(TestElf::executable().import("puts", None), 1, 0),
            )]),
            BinaryPackageCase::from(vec![(
                "usr/lib/libhello.so",
                linked(TestElf::shared_object().import("puts", None), 1, 1),
            )]),
            BinaryPackageCase::from(vec![(
                "usr/bin/hello-link",
                linked(TestElf::executable().import("puts", None), 1, 0).hardlink(),
            )]),
            // A LOCAL symbol 0 at an index past `sh_info` 0 (`readelf` warns
            // for each one, here the null symbol).
            BinaryPackageCase::from(vec![(
                "usr/bin/hello",
                informed(TestElf::executable().import("puts", None), 1, 0),
            )]),
            // udebs are not skipped.
            BinaryPackageCase::from(vec![(
                "usr/bin/hello",
                linked(TestElf::executable().import("puts", None), 1, 0),
            )])
            .udeb(),
        ];
        BinaryPackageTester::new(ElfWarning, pass, fail).test_and_snapshot();
    }
}

#[cfg(test)]
mod source_side_tests {
    use crate::lint::tester::{SourceTreeTester, TestFile};

    use super::*;
    use crate::lint::elf::{TestElf, set_section_info};

    const CONTROL: &str = "Source: example\n\
         Maintainer: Example <ex@example.com>\n\
         Standards-Version: 4.7.2\n\
         \n\
         Package: example\n\
         Architecture: all\n\
         Description: example\n extra\n";

    fn elf_tree(files: Vec<(&str, TestFile)>) -> Vec<(String, TestFile)> {
        let mut all = vec![("debian/control".to_string(), TestFile::from(CONTROL))];
        all.extend(
            files
                .into_iter()
                .map(|(path, file)| (path.to_string(), file)),
        );
        all
    }

    fn elf(elf: TestElf) -> TestFile {
        TestFile::from_bytes(elf.build())
    }

    /// An ELF object whose section 1 has `sh_info` 0: its local symbols are past it.
    fn informed_bytes() -> Vec<u8> {
        let mut bytes = TestElf::executable().import("puts", None).build();
        set_section_info(&mut bytes, 1, 0);
        bytes
    }

    #[test]
    fn source_tree_patched_files() {
        let pass = vec![elf_tree(vec![("src/hello", elf(TestElf::executable()))])];
        let fail = vec![elf_tree(vec![(
            "src/hello",
            TestFile::from_bytes(informed_bytes()),
        )])];
        SourceTreeTester::new(ElfWarning, pass, fail).test();
    }
}
