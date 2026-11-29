use std::path::PathBuf;

use super::source_missing::is_elf;
use crate::declare_rule;
use crate::lint::context::SourceContext;
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::file_tree::{EntryKind, FileTree};
use crate::lint::rule::{Severity, SourceRule};

pub struct SourceContainsPrebuiltBinary;

declare_rule! {
    /// The Source tree or Source package contains a prebuilt ELF object: a
    /// regular file or hardlink whose File type is ELF (lintian's `\bELF\b`
    /// on `file(1)` output). Reported at pedantic severity, with the Entry path
    /// as the Location and an empty extra.
    ///
    /// Walks the packaging File tree (Source tree, or Source package Patched
    /// files). Quilt `.pc/` is filtered out, and `debian/missing-sources/` is
    /// skipped. The ELF test is lintian's `\bELF\b` on `file(1)`'s description:
    /// debmagic's File type, or, where its headers do not parse, the ELF magic,
    /// or a unified diff whose quoted first lines say ELF (see `source_missing`).
    ///
    /// The sibling `source-is-missing` (LN1390) reports the same files when no
    /// source for them is in the tree.
    SourceContainsPrebuiltBinary,
    code = "LN1387",
    tag = "source-contains-prebuilt-binary",
    default_selected = false,
    experimental = false,
}

impl SourceRule for SourceContainsPrebuiltBinary {
    fn run(&self, ctx: &mut SourceContext<'_>) {
        let Some(files) = ctx.files() else {
            return;
        };
        for path in elf_paths(files) {
            // The oracle hint is the bare `[path]` pointer, so the extra is empty.
            ctx.diagnostic(
                Diagnostic::warn("")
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

fn elf_paths(files: &FileTree) -> Vec<PathBuf> {
    files
        .query()
        .kinds([EntryKind::RegularFile, EntryKind::Hardlink])
        .into_iter()
        .filter(|entry| {
            let path = entry.path();
            !path.starts_with(".pc")
                && !path.starts_with("debian/missing-sources")
                && is_elf(files, entry)
        })
        .map(|entry| entry.path().to_path_buf())
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::lint::file_type::FileType;
    use crate::lint::tester::{SourcePackageCase, SourcePackageTester, SourceTreeTester, TestFile};

    use super::*;

    const CONTROL: &str = "Source: example\n\
         Maintainer: Example <ex@example.com>\n\
         Standards-Version: 4.7.2\n\
         \n\
         Package: example\n\
         Architecture: all\n\
         Description: example\n extra\n";

    const ELF: FileType = FileType::Elf {
        has_static_symbol_table: false,
        executable: true,
    };
    /// A patch whose leading comment says ELF: `file(1)` quotes its first three
    /// lines in the description, so lintian reads it as an ELF file.
    const ELF_COMMENT_PATCH: &str = "## Do not link against deplibs.\n\
         ## on atleast ELF systems since those already know which libs they\n\
         ## need themself.\n\
         \n\
         --- a/build-aux/ltmain.in\n\
         +++ b/build-aux/ltmain.in\n\
         @@ -1 +1 @@\n\
         -x\n\
         +y\n";

    #[test]
    fn test() {
        let pass = vec![
            vec![("debian/control", TestFile::from(CONTROL))],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("bin/tool.sh", TestFile::new("#!/bin/sh\n")),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (".pc/tool.o", TestFile::new("ignored").file_type(ELF)),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "debian/missing-sources/tool.o",
                    TestFile::new("sourced").file_type(ELF),
                ),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("bin/tool", TestFile::symlink("tool.real")),
            ],
            // A diff quoting `ELFish`, an ELF word past the third line, or one
            // that starts with `--- ` (described without its lines) is not ELF.
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "debian/patches/elfish.patch",
                    TestFile::new(ELF_COMMENT_PATCH.replace("ELF systems", "ELFish systems")),
                ),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "debian/patches/late.patch",
                    TestFile::new("a\nb\nc\nELF here\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-x\n+y\n"),
                ),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "debian/patches/minus.patch",
                    TestFile::new("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-ELF\n+y\n"),
                ),
            ],
            // A magic fragment whose quoted lines hold `ELFish`, not the word.
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "gas/testsuite/gas/arm/elfish.d",
                    TestFile::new("# x\n#name: ELFish\n#short\tz\n"),
                ),
            ],
        ];
        let fail = vec![
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("bin/tool", TestFile::new("elf").file_type(ELF)),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("lib/libfoo.so.1", TestFile::new("elf").file_type(ELF)),
            ],
            // A hardlink is a file too.
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("bin/tool", TestFile::new("elf").file_type(ELF).hardlink()),
            ],
            // Corrupt section headers: no File type, but file(1) still says ELF.
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "tests/invalid-elf/bad",
                    TestFile::from_bytes(b"\x7fELF\x02\x01\x01 corrupt headers".to_vec()),
                ),
            ],
            // An invalid class or byte order keeps the magic: `ELF invalid class`,
            // `ELF 32-bit invalid byte order`. Lintian reads the `ELF` word.
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "tests/invalid-elf/bad-class",
                    TestFile::from_bytes(b"\x7fELF\x01\x00\x01 bad class".to_vec()),
                ),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "tests/invalid-elf/bad-order",
                    TestFile::from_bytes(b"\x7fELF\x01\x01\x09 bad order".to_vec()),
                ),
            ],
            // The libtool patch: `file(1)` quotes its comment, which says ELF.
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "debian/patches/link_all_deplibs.patch",
                    TestFile::new(ELF_COMMENT_PATCH),
                ),
            ],
            // A magic fragment (a magic file, as in `gas/testsuite`): `file(1)`
            // quotes its second line, which says ELF.
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "gas/testsuite/gas/arm/mapshort-elf.d",
                    TestFile::new("# x\n#name: ARM Mapping (ELF version)\n#short\tz\n"),
                ),
            ],
        ];
        SourceTreeTester::new(SourceContainsPrebuiltBinary, pass, fail).test_and_snapshot();
    }

    #[test]
    fn test_source_package() {
        let pass = vec![SourcePackageCase::from(vec![(
            "debian/control",
            TestFile::from(CONTROL),
        )])];
        let fail = vec![SourcePackageCase::from(vec![
            ("debian/control", TestFile::from(CONTROL)),
            ("bin/tool", TestFile::new("elf").file_type(ELF)),
        ])];
        SourcePackageTester::new(SourceContainsPrebuiltBinary, pass, fail).test_and_snapshot();
    }
}
