use std::path::PathBuf;

use crate::declare_rule;
use crate::lint::content_type::{ContentType, TAR_BLOCK, is_tar_archive, is_type1_font};
use crate::lint::context::SourceContext;
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::file_tree::{Entry, EntryKind, FileTree};
use crate::lint::file_type::FileType;
use crate::lint::rule::SourceRule;

pub struct SourceContainsPrebuiltWindowsBinary;

declare_rule! {
    /// The Source tree or Source package contains a prebuilt Microsoft Windows binary.
    ///
    /// Regular files and hardlinks whose File type is PE32, PE64, or DOS MZ
    /// are reported, as lintian's `(?:PE(?:32|64)|MS-DOS)` file type match; so
    /// is a DOS `.COM` program, which `file(1)` names `COM executable for DOS`
    /// (see [`is_com_executable`]).
    /// Walks the packaging File tree (Source tree, or Source package Patched
    /// files). Quilt `.pc/` is filtered out; `debian/missing-sources/` is
    /// skipped. The Entry path is the Location and the extra is empty, as
    /// lintian's `pointed_hint(tag, $item->pointer)` prints `tag [path]`.
    /// No path heuristic: a `.com` text file (VMS command procedure, domain
    /// welcomelist) is not a binary.
    SourceContainsPrebuiltWindowsBinary,
    code = "LN0004",
    tag = "source-contains-prebuilt-windows-binary",
    default_selected = true,
    experimental = false,
}

impl SourceRule for SourceContainsPrebuiltWindowsBinary {
    fn run(&self, ctx: &mut SourceContext<'_>) {
        let Some(files) = ctx.files() else {
            return;
        };
        for path in windows_binary_paths(files) {
            ctx.diagnostic(Diagnostic::warn("").with_location(Location {
                path,
                line: None,
                column: None,
            }));
        }
    }
}

fn windows_binary_paths(files: &FileTree) -> Vec<PathBuf> {
    files
        .query()
        .kinds([EntryKind::RegularFile, EntryKind::Hardlink])
        .into_iter()
        .filter(|entry| {
            let path = entry.path();
            !path.starts_with(".pc")
                && !path.starts_with("debian/missing-sources")
                && is_windows_binary(files, entry)
        })
        .map(|entry| entry.path().to_path_buf())
        .collect()
}

fn is_windows_binary(files: &FileTree, entry: &Entry) -> bool {
    entry.file_type().is_some_and(FileType::is_windows_binary)
        || is_com_executable(&files.read_prefix(entry, COM_HEAD).unwrap_or_default())
}

/// The bytes the COM rules need: the offsets up to 70, the search from offset
/// 6, and the whole tar header block, which outranks them.
const COM_HEAD: usize = TAR_BLOCK;

/// Whether `file(1)` 5.47 names the bytes `COM executable` (lintian's
/// `(?:MS-DOS|COM)\s executable`), by the top-level rules of `magic/Magdir/msdos`
/// that name a DOS `.COM` program, each with the strength `file(1)` gives it:
///
/// - strength 130: `W Collis` at 0x3c (Compack);
/// - strength 50, `\xcd\x21` (`int 21h`) at 2, 4, 5, 13, 23, 30 or 70; at 7
///   unless the first byte is `0xb8`; at 10 unless offset 5 is `\xcd\x21`; at
///   18 when byte 17 is 126 or more (lower bytes name nothing);
/// - strength 40: `\xfc\x57\xf3\xa4\xc3` (`movsb`) or `\xfc\x57\xf3\xa5\xc3`
///   (`movsw`) searched from offset 6 within 10 bytes, unless a first-byte
///   entry of `0 ubyte 0x8c`, `0 byte 0xe9`, `0 byte 0xeb` or `0 ubyte 0xb8`
///   names the file first, which is the `shadowed` test (the `0xb8` entry
///   fails on a memtest prefix); and the 32-bit COMBOOT, a first byte `0xb8`
///   whose little-endian word at 1 is `0x21CD4CFE` or `0x21CD4CFF`.
///
/// A rule is reached only when no magic of greater strength matches first, so
/// [`leading_magic_strength`] gates the strengths 50 and 40. The tar archive
/// tests come before all of these (see [`is_tar_archive`]). lintian's
/// `COM\s executable` matches the descriptions, so such a file is reported.
fn is_com_executable(head: &[u8]) -> bool {
    const INT21: &[u8] = b"\xcd\x21";
    const MOVSB: &[u8] = b"\xfc\x57\xf3\xa4\xc3";
    const MOVSW: &[u8] = b"\xfc\x57\xf3\xa5\xc3";
    let at =
        |offset: usize, pattern: &[u8]| head.get(offset..offset + pattern.len()) == Some(pattern);
    if is_tar_archive(head) {
        return false;
    }
    if at(0x3c, b"W Collis\0\0") {
        return true;
    }
    let strength = leading_magic_strength(head);
    let strength_50 = strength <= 50
        && ([2, 4, 5, 13, 23, 30, 70]
            .into_iter()
            .any(|offset| at(offset, INT21))
            || (at(7, INT21) && head.first() != Some(&0xb8))
            || (at(10, INT21) && head.get(5..7).is_some_and(|bytes| bytes != INT21))
            || (at(18, INT21) && head.get(17).is_some_and(|&byte| byte >= 126)));
    // The first-byte entries of `magic/Magdir/msdos` (`0 ubyte 0x8c`, `0 byte
    // 0xe9`, `0 byte 0xeb`, `0 ubyte 0xb8`) are also strength 40 and come first:
    // a file they name is `DOS executable (COM)`, so the search does not reach
    // it. The `0xb8` entry fails on a memtest prefix, which leaves the search.
    let shadowed = first_byte_entry_names(head);
    let strength_40 = strength <= 40
        && ((!shadowed && (6..=16).any(|start| at(start, MOVSB) || at(start, MOVSW)))
            || (head.first() == Some(&0xb8)
                && !at(0, b"\xb8\xc0\x07\x8e")
                && head.get(1..5).is_some_and(|bytes| {
                    let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    word & 0xFFFF_FFFE == 0x21CD_4CFE
                })));
    strength_50 || strength_40
}

/// Whether a first-byte entry of `magic/Magdir/msdos`, of strength 40 like the
/// search, names `head` before the search is reached, as `file(1)` 5.47 gives
/// `DOS executable (COM)` for it:
///
/// - `0 ubyte 0x8c`: byte 4 is above 13, and neither `O====` is at 4 nor `MAIN`
///   at 5 (`use msdos-com`);
/// - `0 byte 0xe9`: a forward jump, its displacement (the little-endian word at
///   1, below 0x8000) leaves the file's byte at displacement + 3;
/// - `0 byte 0xeb`: a forward jump, its 8-bit displacement (below 0x80) leaves
///   the byte at displacement + 2;
/// - `0 ubyte 0xb8`: any file but one with a memtest prefix `\xb8\xc0\x07\x8e`.
///
/// These are the branches that end in `use msdos-com` for the common layouts
/// (probed with `file -b`); the other branches of those entries are not ported.
fn first_byte_entry_names(head: &[u8]) -> bool {
    match head.first() {
        Some(0x8c) => {
            head.get(4).is_some_and(|&byte| byte > 13)
                && head.get(4..9).is_some_and(|bytes| bytes != b"O====")
                && head.get(5..9).is_some_and(|bytes| bytes != b"MAIN")
        }
        Some(0xe9) => {
            let Some(word) = head.get(1..3) else {
                return false;
            };
            let displacement = usize::from(u16::from_le_bytes([word[0], word[1]]));
            displacement < 0x8000 && head.get(displacement + 3).is_some()
        }
        Some(0xeb) => head
            .get(1)
            .is_some_and(|&byte| byte < 0x80 && head.get(usize::from(byte) + 2).is_some()),
        Some(0xb8) => !head.starts_with(b"\xb8\xc0\x07\x8e"),
        _ => false,
    }
}

/// The magic strength (`file(1)`'s `apprentice_magic_strength`) of the leading
/// magic that `file(1)` tries before the COM rules, 0 when there is none. Only
/// the magic debmagic recognises is here, and each strength is that of the
/// entry's leading test: ELF, ZIP and the Java key stores 70, bzip2 60, the
/// content types of [`ContentType::sniff`] 60, gzip 50.
fn leading_magic_strength(head: &[u8]) -> u32 {
    if head.starts_with(b"\x7fELF")
        || head.starts_with(b"PK\x03\x04")
        || head.starts_with(b"\xfe\xed\xfe\xed")
        || head.starts_with(b"\xce\xce\xce\xce")
    {
        70
    } else if head.starts_with(b"BZh") || ContentType::sniff(head).is_some() || is_type1_font(head)
    {
        60
    } else if head.starts_with(b"\x1f\x8b") {
        50
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use crate::lint::file_type::FileType;
    use crate::lint::tester::{
        SourcePackageCase, SourcePackageTester, SourceTreeTester, TestCase, TestFile,
    };

    use super::*;

    const CONTROL: &str = "Source: example\n\
         Maintainer: Example <ex@example.com>\n\
         Standards-Version: 4.7.2\n\
         \n\
         Package: example\n\
         Architecture: all\n\
         Description: example\n extra\n";

    #[test]
    fn test() {
        let pass = vec![
            vec![("debian/control", TestFile::from(CONTROL))],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("README", TestFile::new("hello")),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    ".pc/foo.exe",
                    TestFile::new("ignored").file_type(FileType::Pe32),
                ),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "debian/missing-sources/foo.exe",
                    TestFile::new("sourced").file_type(FileType::Pe32),
                ),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("bin/app.exe", TestFile::symlink("app.exe")),
            ],
        ];
        let fail = vec![
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("bin/app.exe", TestFile::new("pe").file_type(FileType::Pe32)),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("lib/foo.dll", TestFile::new("pe").file_type(FileType::Pe64)),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "fake-win32-bin.exe",
                    TestFile::new("mz").file_type(FileType::DosMz),
                ),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "tools/legacy.com",
                    TestFile::new("com").file_type(FileType::DosMz),
                ),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                (
                    "shared/payload.exe",
                    TestFile::new("pe").file_type(FileType::Pe32).hardlink(),
                ),
            ],
        ];
        SourceTreeTester::new(SourceContainsPrebuiltWindowsBinary, pass, fail).test_and_snapshot();
    }

    #[test]
    fn test_source_package() {
        let pe = TestFile::new("pe").file_type(FileType::Pe32);
        let pass = vec![
            SourcePackageCase::from(vec![("README", TestFile::new("hello"))]),
            SourcePackageCase::from(vec![(
                ".pc/foo.exe",
                TestFile::new("ignored").file_type(FileType::Pe32),
            )]),
            SourcePackageCase::from(vec![(
                "debian/missing-sources/foo.exe",
                TestFile::new("sourced").file_type(FileType::Pe32),
            )])
            .orig(vec![(
                "bin/app.exe",
                TestFile::new("pe").file_type(FileType::Pe32),
            )]),
        ];
        let fail = vec![
            SourcePackageCase::from(vec![("bin/app.exe", pe.clone())]),
            SourcePackageCase::from(vec![(
                "lib/foo.dll",
                TestFile::new("pe").file_type(FileType::Pe64),
            )]),
        ];
        SourcePackageTester::new(SourceContainsPrebuiltWindowsBinary, pass, fail)
            .test_and_snapshot();
    }

    /// Lintian's `visit_patched_files` reports only on the File type regex
    /// (`PE(32|64)` or `MS-DOS|COM executable`), never on the path, so a
    /// text file with a Windows-looking extension is not reported.
    #[test]
    fn extension_alone_is_not_reported() {
        let pass = vec![
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("tools/build.com", TestFile::new("$ set verify\n")),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("data/hosts/example.com", TestFile::new("example.com\n")),
            ],
            vec![
                ("debian/control", TestFile::from(CONTROL)),
                ("tools/setup.exe", TestFile::new("not a program\n")),
            ],
        ];
        let fail = vec![];
        SourceTreeTester::new(SourceContainsPrebuiltWindowsBinary, pass, fail).test();
    }

    /// Lintian's hint is `tag [path]`, so the Entry path is the pointer: the
    /// Diagnostic has it as its Location and an empty message.
    #[test]
    fn hint_points_at_the_entry_path() {
        let tester = SourceTreeTester::new(
            SourceContainsPrebuiltWindowsBinary,
            Vec::<TestCase>::new(),
            Vec::<TestCase>::new(),
        );
        let diagnostics = tester.diagnostics(vec![
            ("debian/control", TestFile::from(CONTROL)),
            ("bin/app", TestFile::new("pe").file_type(FileType::Pe32)),
        ]);
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.is_empty());
        assert_eq!(diagnostics[0].location.path, PathBuf::from("bin/app"));
    }

    /// A DOS `.COM` program has no MZ header: `file(1)` names it by the
    /// `int 21h` at offset 5 (`COM executable for DOS`), so it is reported.
    /// The same bytes in a text file are not.
    #[test]
    fn com_executable_magic_is_reported() {
        let com = b"\xeb\x05\xb8\x00\x4c\xcd\x21\xc6\x06".to_vec();
        let pass = vec![vec![
            ("debian/control", TestFile::from(CONTROL)),
            ("bin/notes", TestFile::new("int 21 is a DOS call\n")),
        ]];
        let fail = vec![vec![
            ("debian/control", TestFile::from(CONTROL)),
            ("travis/test/bintest.bin.t", TestFile::from_bytes(com)),
        ]];
        SourceTreeTester::new(SourceContainsPrebuiltWindowsBinary, pass, fail).test();
    }

    /// The File type decides regardless of the name: a PE or DOS MZ file
    /// without a Windows extension is reported.
    #[test]
    fn file_type_is_reported_without_extension() {
        let pass = vec![];
        let fail = vec![vec![
            ("debian/control", TestFile::from(CONTROL)),
            ("bin/app", TestFile::new("pe").file_type(FileType::Pe32)),
            ("bin/tool", TestFile::new("mz").file_type(FileType::DosMz)),
        ]];
        SourceTreeTester::new(SourceContainsPrebuiltWindowsBinary, pass, fail).test();
    }

    /// A file of `len` bytes filled with NOPs, with `pattern` at `offset`.
    fn filled(len: usize, offset: usize, pattern: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x90; len];
        bytes[offset..offset + pattern.len()].copy_from_slice(pattern);
        bytes
    }

    /// Each COM rule of `magic/Magdir/msdos` at its offset, with the `file -b`
    /// 5.47 description of the same bytes in the comments.
    #[test]
    fn com_rules_name_the_bytes_file_names() {
        let int21 = b"\xcd\x21";
        for offset in [2, 4, 5, 13, 23, 30, 70] {
            assert!(is_com_executable(&filled(128, offset, int21)), "{offset}");
        }
        // `COM executable for DOS` at 7, unless the first byte is 0xb8.
        assert!(is_com_executable(&filled(128, 7, int21)));
        let mut mov_ax = filled(128, 7, int21);
        mov_ax[0] = 0xb8;
        assert!(!is_com_executable(&mov_ax));
        assert!(is_com_executable(&filled(128, 10, int21)));
        // At 18 only a byte 17 of 126 or more names the program: `file -b` says
        // `COM executable for MS-DOS` for 0x7e and gives text for 0x50.
        let mut high = filled(128, 18, int21);
        high[17] = 0x7e;
        assert!(is_com_executable(&high));
        let mut low = filled(128, 18, int21);
        low[17] = 0x50;
        assert!(!is_com_executable(&low));
        // The search from offset 6 within 10 bytes, `movsb` and `movsw`.
        for start in [6, 16] {
            assert!(is_com_executable(&filled(
                128,
                start,
                b"\xfc\x57\xf3\xa4\xc3"
            )));
            assert!(is_com_executable(&filled(
                128,
                start,
                b"\xfc\x57\xf3\xa5\xc3"
            )));
        }
        assert!(!is_com_executable(&filled(
            128,
            17,
            b"\xfc\x57\xf3\xa4\xc3"
        )));
        // First-byte entries that name the file before the search, as
        // `DOS executable (COM)`: 0x8c with byte 4 above 13, 0xb8 (not a memtest),
        // and the forward jumps 0xe9 and 0xeb whose displacement is in the file.
        // A backward jump does not.
        let search = b"\xfc\x57\xf3\xa4\xc3";
        let with_first = |bytes: &[u8]| {
            let mut file = filled(128, 8, search);
            file[..bytes.len()].copy_from_slice(bytes);
            file
        };
        assert!(!is_com_executable(&with_first(b"\x8c\xc0\x90\x90\x90")));
        assert!(!is_com_executable(&with_first(b"\xb8\x90\x90")));
        assert!(!is_com_executable(&with_first(b"\xe9\x05\x00")));
        assert!(!is_com_executable(&with_first(b"\xeb\x05")));
        assert!(is_com_executable(&with_first(b"\xe9\x90\x90")));
        assert!(is_com_executable(&with_first(b"\xeb\x90")));
        assert!(is_com_executable(&with_first(b"\x90\x90")));
        assert!(is_com_executable(&filled(128, 8, search)));
        // Compack: `W Collis` at 0x3c.
        assert!(is_com_executable(&filled(128, 0x3c, b"W Collis\0\0")));
        // 32-bit COMBOOT: `mov eax, 21cd4cfeh`, and not the memtest prefix.
        assert!(is_com_executable(&filled(128, 0, b"\xb8\xfe\x4c\xcd\x21")));
        assert!(!is_com_executable(&filled(
            128,
            0,
            b"\xb8\xc0\x07\x8e\xfe\x4c\xcd\x21"
        )));
    }

    /// `file(1)` names some magic before the COM rules, so their bytes are not a
    /// COM program: a Java key store (strength 70) and bzip2 (60) carry
    /// `\xcd\x21` at 70 and 10, as in the `trustStore.jks` and
    /// `good.tar.bz2` of the ecosystem run.
    #[test]
    fn stronger_leading_magic_is_not_com() {
        let mut keystore = filled(128, 70, b"\xcd\x21");
        keystore[..4].copy_from_slice(b"\xfe\xed\xfe\xed");
        assert!(!is_com_executable(&keystore));
        let mut bzip2 = filled(128, 10, b"\xcd\x21");
        bzip2[..3].copy_from_slice(b"BZh");
        assert!(!is_com_executable(&bzip2));
        // Text is no COM program, whatever it says about `int 21h`.
        assert!(!is_com_executable(b"int 21 is a DOS call\n"));
    }

    /// A tar block outranks the COM rules: `file(1)` names a V7 tar header
    /// `tar archive (V7)` even when `int 21h` sits at offset 2.
    #[test]
    fn tar_block_is_not_com() {
        let mut block = vec![0u8; TAR_BLOCK];
        block[..2].copy_from_slice(b"MZ");
        block[2..4].copy_from_slice(b"\xcd\x21");
        block[100..108].copy_from_slice(b"0000644\0");
        block[148..156].copy_from_slice(b"0000000\0");
        assert!(!is_com_executable(&block));
    }
}
