use crate::declare_rule;
use crate::lint::context::BinaryPackageContext;
use crate::lint::context::SourceContext;
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::elf::ElfFiles;
use crate::lint::rule::BinaryPackageRule;
use crate::lint::rule::SourceRule;

pub struct ElfError;

declare_rule! {
    /// `readelf` could not parse part of an ELF object. Lintian quotes the
    /// error line, prefixed with the `readelf` paragraph it came from, as the
    /// extra: `In ELF header: Section headers are not available!`.
    ///
    /// Walks the ELF facts of Data files (regular files and hardlinks) and
    /// reports each distinct error of [`ElfFacts::errors`] once, in the order
    /// `readelf` prints it. The missing interpreter of a split-off debug file
    /// (`PT_INTERP` with no contents) is not an error under `usr/lib/debug/`. Extra is the error line; the Data files path
    /// is the Location. Not skipped for udebs, like lintian.
    ///
    /// Modelled: a Section header table that cannot be read ("Section headers
    /// are not available!" and the reason), a Program header table that is too
    /// big for the file or cannot be read, an `e_shentsize` or `e_phentsize`
    /// smaller than the structure, and a `PT_INTERP` outside the file. Other
    /// `readelf` errors are not. lintian's per-member errors of static
    /// libraries are not covered. Its Source tree (`visit_patched_files`) pass
    /// is, over the patched files.
    ElfError,
    code = "LN1292",
    tag = "elf-error",
    default_selected = true,
    experimental = false,
}

impl BinaryPackageRule for ElfError {
    fn run(&self, ctx: &mut BinaryPackageContext<'_>) {
        let Some(elf_files) = ctx.data_elf_files() else {
            return;
        };
        for (path, error) in errors(&elf_files) {
            ctx.diagnostic(Diagnostic::warn(error).with_location(Location {
                path,
                line: None,
                column: None,
            }));
        }
    }
}

impl SourceRule for ElfError {
    fn run(&self, ctx: &mut SourceContext<'_>) {
        // lintian's `visit_patched_files` pass: the patched files, not `.pc/`.
        let Some(files) = ctx.files() else {
            return;
        };
        for (path, error) in errors(&ElfFiles::from_tree(files)) {
            if path.starts_with(".pc") {
                continue;
            }
            ctx.diagnostic(Diagnostic::warn(error).with_location(Location {
                path,
                line: None,
                column: None,
            }));
        }
    }
}

const DEBUG_INTERPRETER_ERROR: &str = "In program headers: Unable to find program interpreter name";

/// The `(path, error)` hits, in path order, then in `readelf` order.
pub(crate) fn errors(elf_files: &ElfFiles) -> Vec<(std::path::PathBuf, String)> {
    let mut hits = Vec::new();
    for (path, facts) in elf_files.iter() {
        let in_debug_tree = path.starts_with("usr/lib/debug");
        let mut seen: Vec<&str> = Vec::new();
        for error in facts.errors() {
            if seen.contains(&error.as_str()) {
                continue;
            }
            seen.push(error);
            if in_debug_tree && error == DEBUG_INTERPRETER_ERROR {
                continue;
            }
            hits.push((path.to_path_buf(), error.clone()));
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use crate::lint::elf::TestElf;
    use crate::lint::tester::{BinaryPackageCase, BinaryPackageTester, TestFile};

    use super::*;

    fn elf(elf: TestElf) -> TestFile {
        TestFile::from_bytes(elf.build())
    }

    /// A PT_INTERP with no contents, as in a split-off debug file made by
    /// `objcopy --only-keep-debug`.
    fn interp_without_contents() -> TestFile {
        let mut bytes = TestElf::executable()
            .interpreter("/lib64/ld-linux-x86-64.so.2")
            .build();
        bytes[64 + 56 + 32..64 + 56 + 40].copy_from_slice(&0u64.to_le_bytes());
        TestFile::from_bytes(bytes)
    }

    #[test]
    fn test() {
        let pass = vec![
            BinaryPackageCase::from(Vec::<(&str, TestFile)>::new()),
            BinaryPackageCase::from(vec![("usr/bin/hello", elf(TestElf::executable()))]),
            // A complete section table is not an error.
            BinaryPackageCase::from(vec![(
                "usr/bin/hello",
                elf(TestElf::executable().import("puts", None)),
            )]),
            // Not an ELF object.
            BinaryPackageCase::from(vec![(
                "usr/bin/hello.txt",
                TestFile::new("Section headers are not available!\n"),
            )]),
            // The interpreter of a split-off debug file is expected to be missing.
            BinaryPackageCase::from(vec![(
                "usr/lib/debug/usr/bin/hello",
                interp_without_contents(),
            )]),
        ];
        let fail = vec![
            BinaryPackageCase::from(vec![(
                "usr/bin/elfobject",
                elf(TestElf::executable().missing_section_headers()),
            )]),
            BinaryPackageCase::from(vec![(
                "usr/lib/foo/fake-guile-object.go",
                elf(TestElf::shared_object().missing_section_headers()),
            )]),
            BinaryPackageCase::from(vec![("usr/bin/hello.dbg", interp_without_contents())]),
            // A hardlink counts as a file, like lintian's `is_file`.
            BinaryPackageCase::from(vec![(
                "usr/bin/elfobject-link",
                elf(TestElf::executable().missing_section_headers()).hardlink(),
            )]),
            // udebs are not skipped.
            BinaryPackageCase::from(vec![(
                "usr/bin/elfobject",
                elf(TestElf::executable().missing_section_headers()),
            )])
            .udeb(),
        ];
        BinaryPackageTester::new(ElfError, pass, fail).test_and_snapshot();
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
            elf_tree(vec![("src/hello", elf(TestElf::executable()))]),
            // Quilt's `.pc/` copies are not patched files.
            elf_tree(vec![(
                ".pc/hello/elfobject",
                elf(TestElf::executable().missing_section_headers()),
            )]),
            elf_tree(vec![(
                "src/hello.txt",
                TestFile::new("Section headers are not available!\n"),
            )]),
        ];
        let fail = vec![elf_tree(vec![(
            "src/elfobject",
            elf(TestElf::executable().missing_section_headers()),
        )])];
        SourceTreeTester::new(ElfError, pass, fail).test();
    }
}
