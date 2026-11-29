use super::content_type::{TEXT_WINDOW, is_ascii_text_byte, is_tar_archive};

/// Parsed binary classification of an Entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileType {
    /// ELF; `has_static_symbol_table` is whether `file(1)` does not say
    /// "stripped": a `SHT_SYMTAB` is present, or a `.debug_info` section
    /// (`file(1)` says "with debug_info, not stripped" for a file that has
    /// the DWARF but no symbol table, as `dwz` leaves behind).
    Elf {
        has_static_symbol_table: bool,
        executable: bool,
    },
    Pe32,
    Pe64,
    DosMz,
}

impl FileType {
    /// ELF magic, DOS/PE `MZ` prefix, or the `LZ` prefix of a file libmagic may
    /// call an MS-DOS executable: worth a full read.
    pub fn peek_classifiable(magic: &[u8]) -> bool {
        magic.starts_with(b"\x7fELF") || magic.starts_with(b"MZ") || is_lz_dos_candidate(magic)
    }

    /// Classify bytes. Unrecognized, truncated, or non-ELF/PE/MZ is `None`.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        // `file(1)` names a tar archive before the MS-DOS, LZ and ELF magic (its
        // `is_tar` runs first, and the V7 header test outranks the `MZ` root), so
        // an `MZ`-prefixed tar block is not a DOS executable.
        if is_tar_archive(bytes) {
            return None;
        }
        if is_lz_dos_candidate(bytes) {
            return is_lz_dos(bytes).then_some(Self::DosMz);
        }
        if bytes.starts_with(b"\x7fELF") {
            return match goblin::Object::parse(bytes) {
                Ok(goblin::Object::Elf(elf)) => Some(Self::from_elf(&elf)),
                _ => None,
            };
        }
        if bytes.starts_with(b"MZ") {
            // The ARM64 kernel magic comes before the PE header that an EFI stub
            // carries at `e_lfanew`, as `file(1)` checks it first.
            if is_arm64_kernel_image(bytes) {
                return None;
            }
            return match goblin::Object::parse(bytes) {
                Ok(goblin::Object::PE(pe)) => Some(if pe.is_64 { Self::Pe64 } else { Self::Pe32 }),
                _ => Some(Self::DosMz),
            };
        }
        None
    }

    /// Classify an ELF file from its headers only, without reading the whole
    /// file. Reads the ELF header, the Section header table, and the
    /// `PT_DYNAMIC` segment (for `DF_1_PIE`); that is all [`Self::from_elf`]
    /// needs. For well-formed ELF files the result equals
    /// [`Self::from_bytes`] on the file's bytes. A file whose headers are
    /// truncated or out of bounds is `None`; damage to data this does not
    /// read (symbol tables, string tables) is not detected.
    pub fn from_elf_file(file: &std::fs::File) -> Option<Self> {
        use goblin::container::{Container, Ctx, Endian};
        use goblin::elf::{Dynamic, Elf, ProgramHeader, SectionHeader, dynamic, program_header};

        let len = file.metadata().ok()?.len();

        let mut ident = [0u8; goblin::elf::header::header64::SIZEOF_EHDR];
        let read = read_at_most(file, &mut ident, 0).ok()?;
        let header = Elf::parse_header(&ident[..read]).ok()?;
        // Fails on an unknown ELF class, as a full parse does.
        let mut elf = Elf::lazy_parse(header).ok()?;
        let ctx = Ctx::new(
            if elf.is_64 {
                Container::Big
            } else {
                Container::Little
            },
            Endian::from(elf.little_endian),
        );

        let mut is_pie = false;
        if header.e_phnum != 0 {
            let table = read_table(
                file,
                len,
                header.e_phoff,
                u64::from(header.e_phnum),
                ProgramHeader::size(ctx),
            )?;
            let program_headers =
                ProgramHeader::parse(&table, 0, usize::from(header.e_phnum), ctx).ok()?;
            if let Some(dynamic_header) = program_headers
                .iter()
                .find(|program_header| program_header.p_type == program_header::PT_DYNAMIC)
            {
                let segment = if dynamic_header.p_filesz > 0 {
                    read_range(file, len, dynamic_header.p_offset, dynamic_header.p_filesz)?
                } else {
                    Vec::new()
                };
                let mut relative = dynamic_header.clone();
                relative.p_offset = 0;
                let dynamic =
                    Dynamic::parse(&segment, std::slice::from_ref(&relative), ctx).ok()?;
                is_pie =
                    dynamic.is_some_and(|dynamic| dynamic.info.flags_1 & dynamic::DF_1_PIE != 0);
            }
        }

        if header.e_shoff != 0 {
            let entry_size = SectionHeader::size(ctx);
            let mut count = u64::from(header.e_shnum);
            if count == 0 {
                // The count overflowed `e_shnum`; the null section header
                // stores it in `sh_size`.
                let first = read_range(file, len, header.e_shoff, entry_size as u64)?;
                count = SectionHeader::parse_from(&first, 0, 1, ctx)
                    .ok()?
                    .first()?
                    .sh_size;
            }
            let table = read_table(file, len, header.e_shoff, count.max(1), entry_size)?;
            elf.section_headers =
                SectionHeader::parse_from(&table, 0, usize::try_from(count).ok()?, ctx).ok()?;
        }

        elf.is_lib = elf.is_lib && !is_pie;
        let has_debug_info = has_debug_info_section(file, len, &header, &elf.section_headers);
        Some(Self::classify(&elf, has_debug_info))
    }

    fn from_elf(elf: &goblin::elf::Elf<'_>) -> Self {
        let has_debug_info = elf
            .section_headers
            .iter()
            .any(|header| elf.shdr_strtab.get_at(header.sh_name) == Some(DEBUG_INFO));
        Self::classify(elf, has_debug_info)
    }

    /// The File type of an ELF file whose Section header names say whether it
    /// has a `.debug_info` section.
    fn classify(elf: &goblin::elf::Elf<'_>, has_debug_info: bool) -> Self {
        Self::Elf {
            has_static_symbol_table: has_debug_info
                || elf
                    .section_headers
                    .iter()
                    .any(|header| header.sh_type == goblin::elf::section_header::SHT_SYMTAB),
            executable: elf.header.e_type == goblin::elf::header::ET_EXEC
                || (elf.header.e_type == goblin::elf::header::ET_DYN && !elf.is_lib),
        }
    }

    pub fn is_windows_binary(self) -> bool {
        matches!(self, Self::Pe32 | Self::Pe64 | Self::DosMz)
    }
}

/// Whether `bytes` is a Linux ARM64 kernel `Image`: an MZ stub with the
/// `ARM\x64` magic at offset 56. `file(1)` names it by that magic, so it is not
/// an MS-DOS executable.
fn is_arm64_kernel_image(bytes: &[u8]) -> bool {
    bytes.get(0x38..0x3c) == Some(b"ARMd")
}

/// Whether `magic` starts with `LZ` and not with the lzip magic `LZIP`, which
/// `file(1)` names first. Such a file is `MS-DOS executable (built-in)` when
/// [`is_lz_dos`] holds.
fn is_lz_dos_candidate(magic: &[u8]) -> bool {
    magic.starts_with(b"LZ") && !magic.starts_with(b"LZIP")
}

/// libmagic's `LZ` test as `file(1)` 5.47 applies it: an `LZ` file whose first
/// 64 KiB hold a byte that is not text is an MS-DOS executable. The bytes of text
/// are the ones [`is_ascii_text_byte`] names and every byte from 0x80 up (ISO-8859
/// and UTF-8 text), so a NUL, another control byte or DEL makes the file non-text.
fn is_lz_dos(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(TEXT_WINDOW)]
        .iter()
        .any(|&byte| byte < 0x80 && !is_ascii_text_byte(byte))
}

/// Read up to `buf.len()` bytes at `offset`; fewer only at end of file.
fn read_at_most(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;

    let mut filled = 0;
    while filled < buf.len() {
        match file.read_at(&mut buf[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// The Section header name that makes `file(1)` say "with debug_info, not
/// stripped".
const DEBUG_INFO: &str = ".debug_info";

/// Whether a Section header is named `.debug_info`, read from the Section
/// header string table in the file. False when that table cannot be read.
fn has_debug_info_section(
    file: &std::fs::File,
    len: u64,
    header: &goblin::elf::header::Header,
    sections: &[goblin::elf::SectionHeader],
) -> bool {
    use goblin::elf::section_header::SHN_XINDEX;

    let mut index = usize::from(header.e_shstrndx);
    if index == SHN_XINDEX as usize {
        // The index overflowed `e_shstrndx`; the null section links to it.
        let Some(first) = sections.first() else {
            return false;
        };
        index = first.sh_link as usize;
    }
    let Some(names) = sections.get(index) else {
        return false;
    };
    let Some(bytes) = read_range(file, len, names.sh_offset, names.sh_size) else {
        return false;
    };
    goblin::strtab::Strtab::parse(&bytes, 0, bytes.len(), 0x0).is_ok_and(|strtab| {
        sections
            .iter()
            .any(|section| strtab.get_at(section.sh_name) == Some(DEBUG_INFO))
    })
}

/// `size` bytes at `offset`, or `None` if the range is not inside a file of
/// `len` bytes or cannot be read.
fn read_range(file: &std::fs::File, len: u64, offset: u64, size: u64) -> Option<Vec<u8>> {
    if offset.checked_add(size)? > len {
        return None;
    }
    let mut bytes = vec![0u8; usize::try_from(size).ok()?];
    (read_at_most(file, &mut bytes, offset).ok()? == bytes.len()).then_some(bytes)
}

/// A table of `count` entries of `entry_size` bytes at `offset`.
fn read_table(
    file: &std::fs::File,
    len: u64,
    offset: u64,
    count: u64,
    entry_size: usize,
) -> Option<Vec<u8>> {
    read_range(file, len, offset, count.checked_mul(entry_size as u64)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peek_classifiable_elf_and_mz() {
        assert!(FileType::peek_classifiable(b"\x7fELF"));
        assert!(FileType::peek_classifiable(b"MZ"));
        assert!(!FileType::peek_classifiable(b"hi"));
        assert!(!FileType::peek_classifiable(&[]));
    }

    /// libmagic (`file(1)` 5.47) names a file that starts with `LZ` and holds a
    /// non-text byte `MS-DOS executable (built-in)`, as the xz-utils test file
    /// `bad-1-v1-magic-2.lz` is. Text stays text, and lzip (`LZIP`) keeps its own name.
    #[test]
    fn lz_prefixed_non_text_is_msdos() {
        let xz_test_file = b"LZI-\x01\x0c\x00\x24\x19\x49\x98\x6f\x05\x15\x27\x27";
        assert_eq!(FileType::from_bytes(xz_test_file), Some(FileType::DosMz));
        assert_eq!(FileType::from_bytes(b"LZ\x00"), Some(FileType::DosMz));
        assert!(FileType::peek_classifiable(b"LZI-"));
        assert_eq!(FileType::from_bytes(b"LZ"), None);
        assert_eq!(FileType::from_bytes(b"LZI-text\n"), None);
        assert_eq!(FileType::from_bytes(b"LZI-\x80 extended"), None);
        assert_eq!(FileType::from_bytes(b"LZIP\x01\x0c\x00\x24\x00"), None);
        assert!(!FileType::peek_classifiable(b"LZIP"));
    }

    #[test]
    fn mz_without_pe_is_dos_mz() {
        assert_eq!(FileType::from_bytes(b"MZ\0\0not pe"), Some(FileType::DosMz));
    }

    /// An `MZ`-prefixed tar header block is `tar archive (V7)` for `file(1)`: its
    /// V7 header test (strength 55) outranks the MS-DOS `MZ` root (50), so the
    /// block is no DOS executable (lintian's `MS-DOS` file type does not match).
    #[test]
    fn mz_prefixed_tar_block_is_not_dos_mz() {
        let mut block = vec![0u8; 512];
        block[..2].copy_from_slice(b"MZ");
        block[100..108].copy_from_slice(b"0000644\0");
        block[148..156].copy_from_slice(b"0000000\0");
        assert_eq!(FileType::from_bytes(&block), None);
        // Without the tar header bytes it is still a DOS executable.
        block[500] = 1;
        assert_eq!(FileType::from_bytes(&block), Some(FileType::DosMz));
    }

    /// A Linux ARM64 kernel `Image` starts with an MZ stub and carries the
    /// `ARM\x64` magic at offset 56. `file(1)` names it `Linux kernel ARM64 boot
    /// executable Image`, not MS-DOS, so it is no Windows binary.
    #[test]
    fn arm64_kernel_image_is_not_dos_mz() {
        let mut image = b"MZ\0\0".to_vec();
        image.resize(0x38, 0);
        image.extend_from_slice(b"ARMd");
        assert_eq!(FileType::from_bytes(&image), None);
    }

    #[test]
    fn truncated_elf_is_unrecognized() {
        assert_eq!(FileType::from_bytes(b"\x7fELF"), None);
    }

    #[test]
    fn plaintext_is_unrecognized() {
        assert_eq!(FileType::from_bytes(b"hello"), None);
    }

    /// Header-only classification must agree with a full parse.
    fn assert_header_classification_matches(path: &std::path::Path) -> anyhow::Result<()> {
        let bytes = std::fs::read(path)?;
        let file = std::fs::File::open(path)?;
        assert_eq!(
            FileType::from_elf_file(&file),
            FileType::from_bytes(&bytes),
            "{}",
            path.display()
        );
        Ok(())
    }

    #[test]
    fn header_only_classification_matches_full_parse() -> anyhow::Result<()> {
        assert_header_classification_matches(&std::env::current_exe()?)?;
        for path in [
            "/bin/sh",
            "/usr/bin/env",
            "/lib/x86_64-linux-gnu/libc.so.6",
            "/usr/lib/x86_64-linux-gnu/libc.so.6",
            "/usr/lib/x86_64-linux-gnu/libc.a",
            "/usr/lib/x86_64-linux-gnu/crt1.o",
        ] {
            let path = std::path::Path::new(path);
            if path.is_file() && std::fs::read(path)?.starts_with(b"\x7fELF") {
                assert_header_classification_matches(path)?;
            }
        }
        Ok(())
    }

    #[test]
    fn header_only_classification_rejects_truncated_elf() -> anyhow::Result<()> {
        let bytes = std::fs::read(std::env::current_exe()?)?;
        let dir = tempfile::TempDir::new()?;
        for (name, keep) in [("tiny", 4), ("header", 64), ("half", bytes.len() / 2)] {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes[..keep])?;
            assert_header_classification_matches(&path)?;
        }
        Ok(())
    }

    /// `file(1)` says "not stripped" for a `.debug_info` section with no symbol
    /// table (`dwz` output), and "stripped" for other debug sections alone.
    #[test]
    fn debug_info_counts_as_not_stripped() -> anyhow::Result<()> {
        use crate::lint::elf::TestElf;

        let dir = tempfile::TempDir::new()?;
        let cases = [
            ("dwz", TestElf::relocatable().section(".debug_info"), true),
            ("symtab", TestElf::relocatable().static_symbol_table(), true),
            ("line", TestElf::relocatable().section(".debug_line"), false),
            ("bare", TestElf::relocatable(), false),
        ];
        for (name, elf, has_static_symbol_table) in cases {
            let bytes = elf.build();
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes)?;
            let expected = Some(FileType::Elf {
                has_static_symbol_table,
                executable: false,
            });
            assert_eq!(FileType::from_bytes(&bytes), expected, "{name}");
            assert_header_classification_matches(&path)?;
        }
        Ok(())
    }

    #[test]
    fn current_exe_is_elf() -> anyhow::Result<()> {
        let bytes = std::fs::read(std::env::current_exe()?)?;
        assert!(
            matches!(
                FileType::from_bytes(&bytes),
                Some(FileType::Elf {
                    executable: true,
                    ..
                })
            ),
            "test binary should classify as an executable ELF"
        );
        Ok(())
    }
}
