use crate::declare_rule;
use crate::lint::context::BinaryPackageContext;
use crate::lint::context::SourceContext;
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::elf::ElfFiles;
use crate::lint::rule::BinaryPackageRule;
use crate::lint::rule::SourceRule;

pub struct BinaryWithBadDynamicTable;

declare_rule! {
    /// An ELF file has a `PT_DYNAMIC` program header but no dynamic section in
    /// the file.
    ///
    /// This is what a debug file looks like when it was copied from a split-off
    /// debugging package into a place it does not belong: `PT_DYNAMIC` is
    /// there, with a `p_filesz` of zero, or with the file's `.dynamic` section
    /// empty or NOBITS, so `readelf` says "There is no dynamic section in this
    /// file". Walks the Data files ELF Entries (regular files and hardlinks, of
    /// any `e_type`) and skips paths under `usr/lib/debug/`. Lintian also reads
    /// the patched files of a Source tree with the same Check, skipping `.pc/`.
    /// The `elf-error` and `elf-warning` lines of the same Check are the
    /// `ln1292` and `ln1460` rules. Extra is empty; the Data files path is the
    /// Location.
    BinaryWithBadDynamicTable,
    code = "LN1162",
    tag = "binary-with-bad-dynamic-table",
    default_selected = true,
    experimental = false,
}

impl BinaryPackageRule for BinaryWithBadDynamicTable {
    fn run(&self, ctx: &mut BinaryPackageContext<'_>) {
        let Some(elf_files) = ctx.data_elf_files() else {
            return;
        };
        for diagnostic in bad_dynamic_tables(&elf_files, false) {
            ctx.diagnostic(diagnostic);
        }
    }
}

impl SourceRule for BinaryWithBadDynamicTable {
    fn run(&self, ctx: &mut SourceContext<'_>) {
        // lintian's `visit_patched_files` pass: the patched files, not `.pc/`.
        let Some(files) = ctx.files() else {
            return;
        };
        for diagnostic in bad_dynamic_tables(&ElfFiles::from_tree(files), true) {
            ctx.diagnostic(diagnostic);
        }
    }
}

/// One Diagnostic per file whose ELF dynamic table is bad, except files under
/// `usr/lib/debug/` (and `.pc/` on a source tree).
fn bad_dynamic_tables(elf_files: &ElfFiles, skip_quilt: bool) -> Vec<Diagnostic> {
    elf_files
        .iter()
        .filter(|(path, facts)| {
            facts.has_bad_dynamic_table()
                && !path.starts_with("usr/lib/debug")
                && !(skip_quilt && path.starts_with(".pc"))
        })
        .map(|(path, _)| {
            Diagnostic::error("").with_location(Location {
                path: path.to_path_buf(),
                line: None,
                column: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::lint::elf::TestElf;
    use crate::lint::tester::{BinaryPackageCase, BinaryPackageTester, TestFile};

    use super::*;

    fn case(path: &str, elf: TestElf) -> BinaryPackageCase {
        BinaryPackageCase::from(vec![(path, TestFile::from_bytes(elf.build()))])
    }

    #[test]
    fn binary() {
        let pass = vec![
            case(
                "usr/lib/libfoo.so.1",
                TestElf::shared_object().needed("libc.so.6"),
            ),
            // A static executable has no dynamic segment at all.
            case("usr/bin/static", TestElf::executable()),
            // Debug files belong under `usr/lib/debug/`.
            case(
                "usr/lib/debug/usr/lib/libfoo.so.1",
                TestElf::shared_object().no_dynamic_content(),
            ),
            case(
                "usr/lib/debug/.build-id/ab/cdef.debug",
                TestElf::executable().no_dynamic_content(),
            ),
            BinaryPackageCase::from(vec![("usr/lib/libfoo.so.dbg", TestFile::new("text"))]),
        ];
        let fail = vec![
            case(
                "usr/lib/libfoo.so.dbg",
                TestElf::shared_object().no_dynamic_content(),
            ),
            case(
                "usr/bin/hello.dbg",
                TestElf::executable().no_dynamic_content(),
            ),
            case(
                "usr/bin/hello",
                TestElf::pie_executable().no_dynamic_content(),
            ),
            // Only `usr/lib/debug/` is exempt.
            case(
                "usr/lib/debugging/x.so",
                TestElf::shared_object().no_dynamic_content(),
            ),
            case(
                "lib/debug/libfoo.so.1",
                TestElf::shared_object().no_dynamic_content(),
            ),
            BinaryPackageCase::from(vec![(
                "usr/bin/hello.dbg",
                TestFile::from_bytes(TestElf::executable().no_dynamic_content().build()).hardlink(),
            )]),
            case(
                "usr/lib/libfoo.so.dbg",
                TestElf::shared_object().no_dynamic_content(),
            )
            .udeb(),
        ];
        BinaryPackageTester::new(BinaryWithBadDynamicTable, pass, fail).test_and_snapshot();
    }
}

#[cfg(test)]
mod source_side_tests {
    use crate::lint::tester::{SourceTreeTester, TestFile};

    use super::*;
    use crate::lint::elf::TestElf;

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

    #[test]
    fn source_tree_patched_files() {
        let pass = vec![
            elf_tree(vec![("src/static", elf(TestElf::executable()))]),
            elf_tree(vec![(
                ".pc/hello",
                elf(TestElf::pie_executable().no_dynamic_content()),
            )]),
            elf_tree(vec![(
                "usr/lib/debug/hello",
                elf(TestElf::pie_executable().no_dynamic_content()),
            )]),
        ];
        let fail = vec![elf_tree(vec![(
            "src/hello",
            elf(TestElf::pie_executable().no_dynamic_content()),
        )])];
        SourceTreeTester::new(BinaryWithBadDynamicTable, pass, fail).test();
    }
}
