//! ELF facts of an Entry: the object type as `file(1)` names it, the
//! `PT_INTERP` interpreter, the dynamic section's `NEEDED`, `SONAME`,
//! `RPATH`, and `RUNPATH`, and the hardening facts of the Program headers
//! (`GNU_RELRO`, `GNU_STACK`) and of the dynamic section (`BIND_NOW`,
//! `TEXTREL`), and the dynamic symbols.
//!
//! Lintian reads these from `readelf --all --wide` (`Lintian::Index::Elf`)
//! and the object type from `file(1)`. This module parses the ELF header, the
//! Program header table, and the `PT_DYNAMIC` segment from the Entry's bytes
//! and nothing else, so an ELF whose Section header table or symbol tables
//! are damaged or cut off still has facts (`file(1)` and `readelf` still name
//! it). File type is a different, cheaper classification every File tree
//! computes.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use goblin::container::{Container, Ctx};
use goblin::elf::section_header::{
    SHF_INFO_LINK, SHN_ABS, SHN_COMMON, SHT_DYNAMIC, SHT_DYNSYM, SHT_FINI_ARRAY, SHT_GNU_HASH,
    SHT_GNU_LIBLIST, SHT_GNU_VERDEF, SHT_GNU_VERNEED, SHT_GNU_VERSYM, SHT_GROUP, SHT_HASH,
    SHT_INIT_ARRAY, SHT_LOOS, SHT_NOBITS, SHT_NOTE, SHT_NULL, SHT_PREINIT_ARRAY, SHT_PROGBITS,
    SHT_REL, SHT_RELA, SHT_STRTAB, SHT_SYMTAB, SHT_SYMTAB_SHNDX,
};
use goblin::elf::sym::STB_LOCAL;
use goblin::elf::{Dynamic, Elf, ProgramHeader, dynamic, header, program_header};
use goblin::options::ParseOptions;

use super::ar;
use super::file_tree::{Entry, EntryKind, FileTree};

/// What `file(1)` calls an ELF object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ElfObjectType {
    /// `ET_EXEC` ("executable"), or `ET_DYN` with `DF_1_PIE` ("pie
    /// executable"), static-pie included.
    Executable,
    /// `ET_DYN` without `DF_1_PIE` ("shared object").
    SharedObject,
    /// `ET_REL` ("relocatable").
    Relocatable,
    /// `ET_CORE`, `ET_NONE`, or an OS- or processor-specific `e_type`.
    Other,
}

/// One dynamic symbol (`readelf --dyn-syms`), as lintian's
/// `Lintian::Elf::Symbol` keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfSymbol {
    name: String,
    undefined: bool,
    section: String,
    version: String,
}

impl ElfSymbol {
    /// The symbol's name, without a `@VERSION` suffix.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The symbol is undefined here (`st_shndx` is `SHN_UNDEF`, `readelf`
    /// section `UND`): the object imports it.
    pub fn is_undefined(&self) -> bool {
        self.undefined
    }

    /// The name of the Section header the symbol is defined in (`readelf`
    /// `Ndx`: `.text`), `UND` for an undefined symbol, `ABS` or `COM` for the
    /// absolute and common indices. Empty when the index is out of the
    /// Section header table.
    pub fn section(&self) -> &str {
        &self.section
    }

    /// The version `readelf` shows for the symbol: the name of the version
    /// it needs (`GLIBC_2.2.5`) or defines. Empty for an unversioned
    /// undefined symbol, `Base` for an unversioned defined one.
    pub fn version(&self) -> &str {
        &self.version
    }
}

/// ELF facts of one Entry.
///
/// Lists keep the order of the dynamic section. A name whose string-table
/// offset is out of range is left out; other bytes are read lossily as UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfFacts {
    object_type: ElfObjectType,
    interpreter: Option<String>,
    pie: bool,
    debug: bool,
    exec_type: bool,
    relro: bool,
    stack_flags: Option<u32>,
    textrel: bool,
    bind_now: bool,
    bad_dynamic_table: bool,
    symbols: Vec<ElfSymbol>,
    needed: Vec<String>,
    soname: Vec<String>,
    rpath: Vec<String>,
    runpath: Vec<String>,
    machine: u16,
    class: ElfClass,
    endianness: ElfEndianness,
    section_names: Vec<String>,
    section_sizes: Vec<u64>,
    errors: Vec<String>,
    warnings: Vec<String>,
}

/// `EI_CLASS` of an ELF file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ElfClass {
    /// `ELFCLASS32`.
    Elf32,
    /// `ELFCLASS64`.
    Elf64,
}

/// `EI_DATA` of an ELF file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ElfEndianness {
    /// `ELFDATA2LSB`.
    Little,
    /// `ELFDATA2MSB`.
    Big,
}

impl ElfFacts {
    /// Facts of `bytes`. `None` unless they start with the ELF magic and hold
    /// a whole ELF header of a known class and byte order.
    ///
    /// A Program header table that is cut off or out of bounds leaves the
    /// interpreter and the dynamic section empty; so does a `PT_DYNAMIC`
    /// segment that cannot be read. The object type comes from the header
    /// and `DT_FLAGS_1` only.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if !bytes.starts_with(b"\x7fELF") {
            return None;
        }
        let header = Elf::parse_header(bytes).ok()?;
        let container = header.container().ok()?;
        let endian = header.endianness().ok()?;
        let ctx = Ctx::new(container, endian);
        let little = endian.is_little();
        let class = match container {
            Container::Little => ElfClass::Elf32,
            Container::Big => ElfClass::Elf64,
        };
        let file = FileCtx {
            len: bytes.len() as u64,
            elf32: class == ElfClass::Elf32,
            e_type: header.e_type,
            machine: header.e_machine,
            osabi: header.e_ident[header::EI_OSABI],
        };
        let whole = Elf::parse_with_opts(bytes, &ParseOptions::permissive()).ok();
        let mut messages = Messages::default();

        // readelf first reads the one Section header at e_shoff (a probe that
        // reports nothing). When e_shnum is 0 that header's size is the count,
        // and when e_phnum is PN_XNUM its info is the count of program headers.
        let probe = read_first_section_header(bytes, &header, class, little);
        let shnum = match probe {
            Some(first) if header.e_shnum == 0 => first.size as u32,
            _ => u32::from(header.e_shnum),
        };
        let phnum = match probe {
            Some(first) if header.e_phnum == PN_XNUM && first.info != 0 => first.info,
            _ => u32::from(header.e_phnum),
        };

        // process_section_headers: the table, its own checks, then the
        // Section headers' sanity checks, which only run on a table that reads.
        let section_table = if shnum == 0 {
            if header.e_shoff != 0 {
                messages.warning(
                    ELF_HEADER,
                    "possibly corrupt ELF file header - it has a non-zero section header offset, but no section headers",
                );
            }
            None
        } else {
            read_section_table(bytes, &header, shnum, class, little, &file, &mut messages)
        };
        // process_section_groups, run for `readelf -g`, needs the table.
        if shnum != 0 && section_table.is_none() {
            messages.error(ELF_HEADER, "Section headers are not available!");
        }
        let section_paragraph = if section_table.is_some() {
            SECTION_HEADERS
        } else {
            ELF_HEADER
        };
        if let Some((orig, _)) = &section_table {
            section_header_warnings(orig, shnum, &file, &mut messages);
        }

        let program_headers = read_program_headers(
            bytes,
            &header,
            phnum,
            class,
            ctx,
            &file,
            section_paragraph,
            &mut messages,
        )
        .unwrap_or_default();

        if program_headers
            .iter()
            .any(|program_header| interpreter_is_unreadable(bytes, program_header))
        {
            messages.error(PROGRAM_HEADERS, "Unable to find program interpreter name");
        }
        if program_headers
            .iter()
            .any(|program_header| dynamic_runs_past_file(bytes, program_header))
        {
            messages.error(
                PROGRAM_HEADERS,
                "the dynamic segment offset + size exceeds the size of the file",
            );
        }

        let (section_names, section_sizes) = sections(whole.as_ref());
        let valid_sections = section_table.as_ref().map(|(_, valid)| valid.as_slice());
        let dynamic_size = dynamic_section_size(
            &file,
            &program_headers,
            valid_sections.map(|valid| (valid, section_names.as_slice())),
        );
        // `readelf` finds no dynamic section when its size is at most one byte
        // (`dynamic_size <= 1`); the Program header of `PT_DYNAMIC` must be
        // printed for lintian to name it.
        let has_dynamic_header = program_headers
            .iter()
            .any(|program_header| program_header.p_type == program_header::PT_DYNAMIC);

        let mut facts = Self {
            object_type: ElfObjectType::Other,
            interpreter: program_headers
                .iter()
                .find(|program_header| program_header.p_type == program_header::PT_INTERP)
                .and_then(|interp| interpreter(bytes, interp)),
            pie: false,
            debug: false,
            exec_type: header.e_type == header::ET_EXEC,
            relro: program_headers
                .iter()
                .any(|program_header| program_header.p_type == program_header::PT_GNU_RELRO),
            stack_flags: program_headers
                .iter()
                .find(|program_header| program_header.p_type == program_header::PT_GNU_STACK)
                .map(|stack| stack.p_flags),
            textrel: false,
            bind_now: false,
            bad_dynamic_table: has_dynamic_header && dynamic_size <= 1,
            symbols: dynamic_symbols(whole.as_ref()),
            needed: Vec::new(),
            soname: Vec::new(),
            rpath: Vec::new(),
            runpath: Vec::new(),
            machine: header.e_machine,
            class: match container {
                Container::Little => ElfClass::Elf32,
                Container::Big => ElfClass::Elf64,
            },
            endianness: if little {
                ElfEndianness::Little
            } else {
                ElfEndianness::Big
            },
            section_names,
            section_sizes,
            errors: Vec::new(),
            warnings: Vec::new(),
        };

        let mut is_pie = false;
        let mut versym_address = 0;
        // `readelf` shows no dynamic entries for a dynamic section it cannot
        // find (`dynamic_size <= 1`).
        let dynamic = match Dynamic::parse(bytes, &program_headers, ctx) {
            Ok(Some(dynamic)) if dynamic_size > 1 => Some(dynamic),
            _ => None,
        };
        if let Some(dynamic) = dynamic {
            is_pie = dynamic.info.flags_1 & dynamic::DF_1_PIE != 0;
            // `readelf` prints any of these as `NOW`, which lintian reads as
            // a `FLAGS_1` flag.
            facts.bind_now = dynamic.info.flags & dynamic::DF_BIND_NOW != 0
                || dynamic.info.flags_1 & dynamic::DF_1_NOW != 0;
            let strings = string_table(bytes, dynamic.info.strtab, dynamic.info.strsz);
            for entry in &dynamic.dyns {
                match entry.d_tag {
                    dynamic::DT_DEBUG => {
                        facts.debug = true;
                        continue;
                    }
                    // A `DT_FLAGS` `DF_TEXTREL` is not lintian's `TEXTREL`.
                    dynamic::DT_TEXTREL => {
                        facts.textrel = true;
                        continue;
                    }
                    dynamic::DT_BIND_NOW => {
                        facts.bind_now = true;
                        continue;
                    }
                    // `readelf` keeps the last `DT_VERSYM` (`version_info`).
                    dynamic::DT_VERSYM => {
                        versym_address = entry.d_val;
                        continue;
                    }
                    _ => {}
                }
                let Some(name) = usize::try_from(entry.d_val)
                    .ok()
                    .and_then(|offset| string_at(strings, offset))
                else {
                    continue;
                };
                match entry.d_tag {
                    dynamic::DT_NEEDED => facts.needed.push(name),
                    dynamic::DT_SONAME => facts.soname.push(name),
                    // Like PATH; lintian splits on `:`.
                    dynamic::DT_RPATH => facts.rpath.extend(name.split(':').map(String::from)),
                    dynamic::DT_RUNPATH => {
                        facts.runpath.extend(name.split(':').map(String::from));
                    }
                    _ => {}
                }
            }
        }

        if let Some(valid) = valid_sections {
            version_symbol_warnings(
                valid,
                shnum,
                &file,
                &program_headers,
                versym_address,
                &mut messages,
            );
        }
        if section_table.is_some() {
            symbol_table_warnings(whole.as_ref(), &file, &mut messages);
        }

        facts.pie = is_pie;
        facts.object_type = match header.e_type {
            header::ET_EXEC => ElfObjectType::Executable,
            header::ET_DYN if is_pie => ElfObjectType::Executable,
            header::ET_DYN => ElfObjectType::SharedObject,
            header::ET_REL => ElfObjectType::Relocatable,
            _ => ElfObjectType::Other,
        };
        facts.errors = messages.errors;
        facts.warnings = messages.warnings;
        Some(facts)
    }

    pub fn object_type(&self) -> ElfObjectType {
        self.object_type
    }

    /// `DF_1_PIE` is set in the dynamic section (`file(1)`: "pie executable").
    pub fn is_pie(&self) -> bool {
        self.pie
    }

    /// The dynamic section has a `DT_DEBUG` entry (`readelf -d`: `DEBUG`).
    pub fn has_debug_entry(&self) -> bool {
        self.debug
    }

    /// `e_type` is `ET_EXEC`: `readelf` header type `EXEC`, a fixed-address
    /// executable. A PIE is `ET_DYN`.
    pub fn is_fixed_address_executable(&self) -> bool {
        self.exec_type
    }

    /// There is a `PT_GNU_RELRO` program header (lintian's `PH{RELRO}`).
    pub fn has_relro(&self) -> bool {
        self.relro
    }

    /// Permissions of the `PT_GNU_STACK` program header as lintian writes
    /// them (`rw-`, `rwx`), `None` without that header (lintian's
    /// `PH{STACK}{flags}`).
    pub fn stack_permissions(&self) -> Option<String> {
        self.stack_flags.map(|flags| {
            [(0b100, 'r'), (0b010, 'w'), (0b001, 'x')]
                .map(|(bit, letter)| if flags & bit != 0 { letter } else { '-' })
                .into_iter()
                .collect()
        })
    }

    /// The dynamic section has a `DT_TEXTREL` entry (lintian's `TEXTREL`).
    pub fn has_textrel(&self) -> bool {
        self.textrel
    }

    /// The dynamic section binds now: `DT_BIND_NOW`, `DT_FLAGS` with
    /// `DF_BIND_NOW`, or `DT_FLAGS_1` with `DF_1_NOW` (lintian's
    /// `FLAGS_1{NOW}`).
    pub fn binds_now(&self) -> bool {
        self.bind_now
    }

    /// There is a `PT_DYNAMIC` program header, but no dynamic section in the
    /// file: its `p_filesz` is zero (as when the debugging data of a binary was
    /// split off with `objcopy --only-keep-debug`), or the file's `.dynamic`
    /// section is empty or NOBITS, and the segment has no contents of its
    /// own. `readelf` then says "There is no dynamic section in this file",
    /// and lintian reports `BAD-DYNAMIC-TABLE`.
    pub fn has_bad_dynamic_table(&self) -> bool {
        self.bad_dynamic_table
    }

    /// The dynamic symbols in table order, without the empty-named null
    /// symbol. Empty when `readelf --dyn-syms` would show none, and when the
    /// section headers, which carry the symbol versions, cannot be parsed.
    /// An archive member of a static library is not an ELF Entry, so its
    /// symbols are not here.
    pub fn symbols(&self) -> &[ElfSymbol] {
        &self.symbols
    }

    /// `PT_INTERP` up to its first NUL. `None` without that segment, or when
    /// it is empty or out of bounds (`readelf` then prints no "Requesting
    /// program interpreter").
    pub fn interpreter(&self) -> Option<&str> {
        self.interpreter.as_deref()
    }

    /// `DT_NEEDED` names. Empty is lintian's absent `NEEDED`.
    pub fn needed(&self) -> &[String] {
        &self.needed
    }

    /// `DT_SONAME` names (normally at most one).
    pub fn soname(&self) -> &[String] {
        &self.soname
    }

    /// `DT_RPATH` components, split on `:`.
    pub fn rpath(&self) -> &[String] {
        &self.rpath
    }

    /// `DT_RUNPATH` components, split on `:`.
    pub fn runpath(&self) -> &[String] {
        &self.runpath
    }

    /// Names of the Section headers in table order, the null section's empty
    /// name included (`readelf -S`: `Name`). Empty when the Section header
    /// table cannot be read; see [`ElfFacts::errors`].
    pub fn section_names(&self) -> &[String] {
        &self.section_names
    }

    /// Names of the Section headers whose size (`sh_size`, `readelf -S`:
    /// `Size`) is not zero, in table order. A `.text` or `.data` section
    /// with no bytes is not code.
    pub fn sized_section_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.section_names
            .iter()
            .zip(&self.section_sizes)
            .filter(|(_, size)| **size > 0)
            .map(|(name, _)| name.as_str())
    }

    /// A Section header named `.symtab` exists, so `file(1)` does not say
    /// "stripped" (the static symbol table is there). Names only: a file
    /// whose Section header table cannot be read has none.
    pub fn has_symbol_table(&self) -> bool {
        self.section_names.iter().any(|name| name == ".symtab")
    }

    /// `e_machine`, the processor the object is for (an `EM_*` value, such
    /// as 62 for `EM_X86_64`).
    pub fn machine(&self) -> u16 {
        self.machine
    }

    /// `EI_CLASS`: 32-bit or 64-bit objects.
    pub fn class(&self) -> ElfClass {
        self.class
    }

    /// `EI_DATA`: the byte order of the object.
    pub fn endianness(&self) -> ElfEndianness {
        self.endianness
    }

    /// The error lines lintian's ELF parser keeps from `readelf` (its
    /// `ERRORS`), each prefixed with the `readelf` paragraph it came from
    /// (`In ELF header: `, `In program headers: `), in the order `readelf`
    /// prints them, each line once. Modelled: the Section header table that
    /// cannot be read (and so "Section headers are not available!"), the
    /// Program header table that cannot be read or is too big for the file,
    /// the `e_shentsize` and `e_phentsize` values that are too small, and a
    /// `PT_INTERP` segment that is empty or not in the file.
    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    /// The warning lines lintian's ELF parser keeps from `readelf` (its
    /// `WARNINGS`), each prefixed with the `readelf` paragraph it came from
    /// (`In ELF header: `, `In section headers: `, `In symbol table: `, ...),
    /// in the order `readelf` prints them, each line once. Modelled: the
    /// checks `readelf` makes on the Section headers (`Link field`, `Info
    /// field`, the size of a section, the `sh_link` of a 32-bit object), the
    /// values it zeroes out of range (`validate_section_info`), the `e_shentsize`
    /// and `e_phentsize` that are too large, the corrupt-header notes for an
    /// offset with no headers, the `.dynsym` LOCAL symbols (`In symbol table: `,
    /// except for MIPS and Solaris objects), and the version symbols that are
    /// not in a `PT_LOAD` segment. The `Expected link to another section in
    /// info field` line, which `readelf` leaves unterminated, is not modelled.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// The paragraphs of `readelf`'s output that lintian files a message under,
/// by the text `In <paragraph>: ` it prefixes.
const ELF_HEADER: &str = "ELF header";
const PROGRAM_HEADERS: &str = "program headers";
const SECTION_HEADERS: &str = "section headers";
const SYMBOL_TABLE: &str = "symbol table";
const VERSION_SYMBOLS: &str = "version symbols";

/// `e_phnum` value that stands for an extended count in the first Section
/// header's `sh_info` (`PN_XNUM`).
const PN_XNUM: u16 = 0xffff;

const SHT_RELR: u32 = 19;
const SHF_GNU_MBIND: u64 = 0x0100_0000;
const ELFOSABI_OPENVMS: u8 = 13;

// `e_machine` values readelf treats specially.
const EM_SPARC: u16 = 2;
const EM_386: u16 = 3;
const EM_IAMCU: u16 = 6;
const EM_MIPS: u16 = 8;
const EM_OLD_SPARCV9: u16 = 11;
const EM_SPARC32PLUS: u16 = 18;
const EM_IA_64: u16 = 50;
const EM_SPARCV9: u16 = 43;
const EM_X86_64: u16 = 62;
const EM_TI_C6000: u16 = 140;
const EM_L1OM: u16 = 180;
const EM_K1OM: u16 = 181;

/// The messages of one ELF file, each under its paragraph, in the order
/// `readelf` prints them. lintian keeps each distinct line once (`uniq`).
#[derive(Debug, Default)]
struct Messages {
    errors: Vec<String>,
    warnings: Vec<String>,
}

impl Messages {
    fn error(&mut self, paragraph: &str, text: impl std::fmt::Display) {
        push_unique(&mut self.errors, format!("In {paragraph}: {text}"));
    }

    fn warning(&mut self, paragraph: &str, text: impl std::fmt::Display) {
        push_unique(&mut self.warnings, format!("In {paragraph}: {text}"));
    }
}

fn push_unique(list: &mut Vec<String>, line: String) {
    if !list.contains(&line) {
        list.push(line);
    }
}

/// A Section header as `readelf` holds it (`Elf_Internal_Shdr`), with the
/// fields its checks read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shdr {
    sh_type: u32,
    flags: u64,
    offset: u64,
    size: u64,
    link: u32,
    info: u32,
    entsize: u64,
}

/// The file-wide values the Section header checks read.
#[derive(Debug, Clone, Copy)]
struct FileCtx {
    len: u64,
    elf32: bool,
    e_type: u16,
    machine: u16,
    osabi: u8,
}

/// `sizeof(Elf32_Shdr)` or `sizeof(Elf64_Shdr)`: the size `e_shentsize` must
/// be at least.
fn shdr_size(class: ElfClass) -> u64 {
    match class {
        ElfClass::Elf32 => 40,
        ElfClass::Elf64 => 64,
    }
}

/// `sizeof(Elf32_Phdr)` or `sizeof(Elf64_Phdr)`.
fn phdr_size(class: ElfClass) -> u64 {
    match class {
        ElfClass::Elf32 => 32,
        ElfClass::Elf64 => 56,
    }
}

/// The unsigned integer of `width` bytes at `at`, in the file's byte order.
fn read_uint(bytes: &[u8], at: usize, width: usize, little: bool) -> u64 {
    bytes[at..at + width]
        .iter()
        .enumerate()
        .fold(0, |value, (index, &byte)| {
            let shift = if little {
                8 * index
            } else {
                8 * (width - 1 - index)
            };
            value | (u64::from(byte) << shift)
        })
}

/// The Section header at `at`; the caller has checked it is in the file.
fn read_shdr(bytes: &[u8], at: usize, class: ElfClass, little: bool) -> Shdr {
    let word = |offset: usize| read_uint(bytes, at + offset, 4, little);
    match class {
        ElfClass::Elf32 => Shdr {
            sh_type: word(4) as u32,
            flags: word(8),
            offset: word(16),
            size: word(20),
            link: word(24) as u32,
            info: word(28) as u32,
            entsize: word(36),
        },
        ElfClass::Elf64 => Shdr {
            sh_type: word(4) as u32,
            flags: read_uint(bytes, at + 8, 8, little),
            offset: read_uint(bytes, at + 24, 8, little),
            size: read_uint(bytes, at + 32, 8, little),
            link: word(40) as u32,
            info: word(44) as u32,
            entsize: read_uint(bytes, at + 56, 8, little),
        },
    }
}

/// `readelf`'s probe of the first Section header (`get_section_headers` with
/// `probe` set): silent, and it reads only that one header.
fn read_first_section_header(
    bytes: &[u8],
    header: &header::Header,
    class: ElfClass,
    little: bool,
) -> Option<Shdr> {
    let entsize = u64::from(header.e_shentsize);
    let offset = header.e_shoff;
    if entsize == 0 || offset == 0 || entsize < shdr_size(class) {
        return None;
    }
    let len = bytes.len() as u64;
    if offset > len || entsize > len - offset {
        return None;
    }
    Some(read_shdr(bytes, offset as usize, class, little))
}

/// `readelf`'s `get_section_headers` for the whole table: the headers as the
/// file has them, and those after `validate_section`. `None` when the table
/// cannot be read, with the reason in `messages`.
fn read_section_table(
    bytes: &[u8],
    header: &header::Header,
    shnum: u32,
    class: ElfClass,
    little: bool,
    file: &FileCtx,
    messages: &mut Messages,
) -> Option<(Vec<Shdr>, Vec<Shdr>)> {
    let entry = shdr_size(class);
    let entsize = u64::from(header.e_shentsize);
    if entsize == 0 || header.e_shoff == 0 {
        return None;
    }
    if entsize < entry {
        messages.error(
            ELF_HEADER,
            "The e_shentsize field in the ELF header is less than the size of an ELF section header",
        );
        return None;
    }
    if entsize > entry {
        messages.warning(
            ELF_HEADER,
            "The e_shentsize field in the ELF header is larger than the size of an ELF section header",
        );
    }
    let amount = entsize * u64::from(shnum);
    let offset = header.e_shoff;
    if offset > file.len || amount > file.len - offset {
        messages.error(
            ELF_HEADER,
            format!("Reading {amount} bytes extends past end of file for section headers"),
        );
        return None;
    }
    // readelf reads the entries `sizeof` apart, within the `e_shentsize` ones
    // it checked the size of.
    let orig: Vec<Shdr> = (0..u64::from(shnum))
        .map(|index| read_shdr(bytes, (offset + index * entry) as usize, class, little))
        .collect();
    let mut valid = orig.clone();
    for (index, section) in valid.iter_mut().enumerate() {
        validate_section(section, index, file, shnum, messages);
    }
    Some((orig, valid))
}

/// `readelf`'s `validate_section_info`, run on each header as it is read.
/// It zeroes what is out of range, as readelf does, and reports it under the
/// ELF header paragraph.
fn validate_section(
    section: &mut Shdr,
    index: usize,
    file: &FileCtx,
    shnum: u32,
    messages: &mut Messages,
) {
    if section.link >= shnum && !special_section_index(file, section.link) {
        messages.warning(
            ELF_HEADER,
            format!(
                "out of range sh_link ({}) for section {index}",
                section.link
            ),
        );
        section.link = 0;
    }
    if section.flags & u64::from(SHF_INFO_LINK) != 0 && section.info > shnum {
        messages.warning(
            ELF_HEADER,
            format!(
                "out of range sh_info ({}) for section {index}",
                section.info
            ),
        );
        section.info = 0;
    }
    if section.entsize > file.len {
        messages.warning(
            ELF_HEADER,
            format!(
                "out of range sh_entsize ({}) for section {index}",
                section.entsize
            ),
        );
        section.entsize = 0;
    }
    if section.sh_type != SHT_NOBITS {
        if section.offset > file.len {
            messages.warning(
                ELF_HEADER,
                format!(
                    "out of range sh_offset ({}) for section {index}",
                    section.offset
                ),
            );
            section.offset = 0;
            section.size = 0;
        } else if section.size > file.len - section.offset {
            messages.warning(
                ELF_HEADER,
                format!(
                    "out of range sh_size ({}) for section {index}",
                    section.size
                ),
            );
            section.size = 0;
        }
    }
}

/// `readelf`'s `special_defined_section_index`: a `sh_link` value that names
/// no section but is a valid special index for the object.
fn special_section_index(file: &FileCtx, index: u32) -> bool {
    if index == SHN_ABS || index == SHN_COMMON {
        return true;
    }
    match file.machine {
        EM_MIPS => index == 0xff03,
        EM_TI_C6000 => index == 0xff00,
        EM_X86_64 | EM_L1OM | EM_K1OM => index == 0xff02,
        EM_IA_64 => {
            (file.osabi == header::ELFOSABI_HPUX && index == 0xff00)
                || (file.osabi == ELFOSABI_OPENVMS && index == 0xff20)
        }
        _ => false,
    }
}

/// The checks `readelf`'s `process_section_headers` makes on each Section
/// header, in table order, on the values the file has. A table that cannot
/// be read has none. Under "section headers".
fn section_header_warnings(orig: &[Shdr], shnum: u32, file: &FileCtx, messages: &mut Messages) {
    for (index, section) in orig.iter().enumerate() {
        if let Some(text) = link_check(orig, index, shnum, file) {
            messages.warning(SECTION_HEADERS, text);
        }
        if let Some(text) = info_check(orig, index, shnum, file) {
            messages.warning(SECTION_HEADERS, text);
        }
        if section.size > file.len
            && section.sh_type != SHT_NOBITS
            && section.sh_type != SHT_NULL
            && section.sh_type < SHT_LOOS
        {
            messages.warning(
                SECTION_HEADERS,
                format!("Size of section {index} is larger than the entire file!"),
            );
        }
        // readelf prints this with the row only in the ELF32 layout.
        if file.elf32
            && !special_section_index(file, section.link)
            && section.link >= shnum
            && !is_before_or_after(file, section.link)
        {
            messages.warning(
                SECTION_HEADERS,
                format!(
                    "section {index}: sh_link value of {} is larger than the number of sections",
                    section.link
                ),
            );
        }
    }
}

/// The `SHN_BEFORE` and `SHN_AFTER` link values readelf accepts on x86 and
/// SPARC objects.
fn is_before_or_after(file: &FileCtx, link: u32) -> bool {
    let accepted = matches!(
        file.machine,
        EM_386
            | EM_IAMCU
            | EM_X86_64
            | EM_L1OM
            | EM_K1OM
            | EM_OLD_SPARCV9
            | EM_SPARC32PLUS
            | EM_SPARCV9
            | EM_SPARC
    );
    accepted && (link == 0xff00 || link == 0xff01)
}

/// `readelf`'s `Link field` check for the Section header at `index`.
fn link_check(orig: &[Shdr], index: usize, shnum: u32, file: &FileCtx) -> Option<String> {
    let section = orig[index];
    let warn = |what: &str| {
        Some(format!(
            "[{index:>2}]: Link field ({}) should index a {what} section.",
            section.link
        ))
    };
    let symtab_link = |link: u32| {
        link == 0
            || link >= shnum
            || !matches!(orig[link as usize].sh_type, SHT_SYMTAB | SHT_DYNSYM)
    };
    let string_link =
        |link: u32| link == 0 || link >= shnum || orig[link as usize].sh_type != SHT_STRTAB;
    match section.sh_type {
        SHT_REL | SHT_RELR | SHT_RELA => {
            if section.link == 0 && matches!(file.e_type, header::ET_EXEC | header::ET_DYN) {
                None
            } else if symtab_link(section.link) {
                warn("symtab")
            } else {
                None
            }
        }
        SHT_SYMTAB_SHNDX | SHT_GROUP | SHT_HASH | SHT_GNU_HASH | SHT_GNU_VERSYM => {
            if symtab_link(section.link) {
                warn("symtab")
            } else {
                None
            }
        }
        SHT_DYNAMIC | SHT_SYMTAB | SHT_DYNSYM | SHT_GNU_VERNEED | SHT_GNU_VERDEF
        | SHT_GNU_LIBLIST => {
            if string_link(section.link) {
                warn("string")
            } else {
                None
            }
        }
        SHT_INIT_ARRAY | SHT_FINI_ARRAY | SHT_PREINIT_ARRAY => {
            (section.sh_type < SHT_LOOS && section.link != 0).then(|| {
                format!(
                    "[{index:>2}]: Unexpected value ({}) in link field.",
                    section.link
                )
            })
        }
        _ => None,
    }
}

/// `readelf`'s `Info field` checks for the Section header at `index`.
///
/// The one check left out is `[%2u]: Expected link to another section in
/// info field`, which readelf prints without a newline, so the row that
/// follows it lands on the same line.
fn info_check(orig: &[Shdr], index: usize, shnum: u32, file: &FileCtx) -> Option<String> {
    let section = orig[index];
    let unexpected = || {
        Some(format!(
            "[{index:>2}]: Unexpected value ({}) in info field.",
            section.info
        ))
    };
    match section.sh_type {
        SHT_REL | SHT_RELA => {
            if section.info == 0 && matches!(file.e_type, header::ET_EXEC | header::ET_DYN) {
                return None;
            }
            // readelf accepts a section of these types, or any OS-specific one.
            let target = (section.info != 0 && section.info < shnum)
                .then(|| orig[section.info as usize].sh_type);
            let indexes_relocatable = target.is_some_and(|sh_type| {
                matches!(
                    sh_type,
                    SHT_PROGBITS
                        | SHT_NOBITS
                        | SHT_NOTE
                        | SHT_INIT_ARRAY
                        | SHT_FINI_ARRAY
                        | SHT_PREINIT_ARRAY
                ) || sh_type >= SHT_LOOS
            });
            (!indexes_relocatable).then(|| {
                format!(
                    "[{index:>2}]: Info field ({}) should index a relocatable section.",
                    section.info
                )
            })
        }
        SHT_DYNAMIC | SHT_HASH | SHT_SYMTAB_SHNDX | SHT_INIT_ARRAY | SHT_FINI_ARRAY
        | SHT_PREINIT_ARRAY => {
            if section.info != 0 {
                unexpected()
            } else {
                None
            }
        }
        SHT_GROUP | SHT_SYMTAB | SHT_DYNSYM => None,
        _ => {
            if section.sh_type == SHT_NOBITS || section.flags & u64::from(SHF_INFO_LINK) != 0 {
                None
            } else if section.sh_type < SHT_LOOS
                && section.flags & SHF_GNU_MBIND == 0
                && section.info != 0
            {
                unexpected()
            } else {
                None
            }
        }
    }
}

/// `readelf`'s `dynamic_size` after `locate_dynamic_section`: the size of the
/// dynamic section, or 1 when there is none. The `PT_DYNAMIC` segment gives
/// the place and size, unless the file's `.dynamic` section is empty or
/// NOBITS (a split-off debug file's), and a place past the end of the file
/// gives none.
fn dynamic_section_size(
    file: &FileCtx,
    program_headers: &[ProgramHeader],
    sections: Option<(&[Shdr], &[String])>,
) -> u64 {
    let Some(segment) = program_headers
        .iter()
        .find(|program_header| program_header.p_type == program_header::PT_DYNAMIC)
    else {
        return 1;
    };
    let mut address = segment.p_offset;
    let mut size = segment.p_filesz;
    if let Some((valid, names)) = sections
        && let Some(index) = names.iter().position(|name| name == ".dynamic")
        && let Some(section) = valid.get(index)
    {
        if section.size == 0 || section.sh_type == SHT_NOBITS {
            address = 0;
            size = 0;
        } else {
            address = section.offset;
            size = section.size;
        }
    }
    if address > file.len || size > file.len - address {
        size = 0;
    }
    if size == 0 { 1 } else { size }
}

/// `readelf`'s `get_program_headers`: the Program headers of `phnum` entries,
/// or `None` when they cannot be read, with the reason in `messages`. A
/// `None` for no Program headers at all is silent.
#[allow(clippy::too_many_arguments)]
fn read_program_headers(
    bytes: &[u8],
    header: &header::Header,
    phnum: u32,
    class: ElfClass,
    ctx: Ctx,
    file: &FileCtx,
    paragraph: &str,
    messages: &mut Messages,
) -> Option<Vec<ProgramHeader>> {
    if phnum == 0 {
        if header.e_phoff != 0 {
            messages.warning(
                paragraph,
                "possibly corrupt ELF header - it has a non-zero program header offset, but no program headers",
            );
        }
        return None;
    }
    let entry = phdr_size(class);
    if u64::from(phnum) * entry >= file.len {
        messages.error(
            paragraph,
            format!("Too many program headers - {phnum:#x} - the file is not that big"),
        );
        return None;
    }
    let entsize = u64::from(header.e_phentsize);
    if entsize == 0 {
        return None;
    }
    if entsize < entry {
        messages.error(
            paragraph,
            "The e_phentsize field in the ELF header is less than the size of an ELF program header",
        );
        return None;
    }
    if entsize > entry {
        messages.warning(
            paragraph,
            "The e_phentsize field in the ELF header is larger than the size of an ELF program header",
        );
    }
    let amount = entsize * u64::from(phnum);
    if header.e_phoff > file.len || amount > file.len - header.e_phoff {
        messages.error(
            paragraph,
            format!("Reading {amount} bytes extends past end of file for program headers"),
        );
        return None;
    }
    ProgramHeader::parse(bytes, header.e_phoff as usize, phnum as usize, ctx).ok()
}

/// `readelf`'s `offset_from_vma` for the version symbols: the address
/// `versym_address` must lie in a `PT_LOAD` segment, or readelf warns.
fn version_symbol_warnings(
    valid: &[Shdr],
    shnum: u32,
    file: &FileCtx,
    program_headers: &[ProgramHeader],
    versym_address: u64,
    messages: &mut Messages,
) {
    for section in valid
        .iter()
        .filter(|section| section.sh_type == SHT_GNU_VERSYM)
    {
        if section.link >= shnum {
            continue;
        }
        let link_section = valid[section.link as usize];
        if link_section.link >= shnum {
            continue;
        }
        // readelf needs the string table to read: a non-empty one in the file.
        let string_table = valid[link_section.link as usize];
        if string_table.size == 0
            || string_table.offset > file.len
            || string_table.size > file.len - string_table.offset
        {
            continue;
        }
        if program_headers.is_empty() {
            messages.warning(
                VERSION_SYMBOLS,
                "Cannot interpret virtual addresses without program headers.",
            );
            continue;
        }
        let size = section.size / 2 * 2;
        let located = program_headers.iter().any(|segment| {
            segment.p_type == program_header::PT_LOAD
                && versym_address >= (segment.p_vaddr & segment.p_align.wrapping_neg())
                && versym_address + size <= segment.p_vaddr + segment.p_filesz
        });
        if !located {
            let shown = if versym_address == 0 {
                "0".to_string()
            } else {
                format!("{versym_address:#x}")
            };
            messages.warning(
                VERSION_SYMBOLS,
                format!("Virtual address {shown} not located in any PT_LOAD segment."),
            );
        }
    }
}

/// The `readelf --dyn-syms` warning for each LOCAL symbol at an index at or
/// past the `sh_info` of `.dynsym` (the first non-local symbol): `local symbol
/// N found at index >= .dynsym's sh_info value of M`. readelf skips the check
/// for MIPS objects and for Solaris ones.
fn symbol_table_warnings(elf: Option<&Elf>, file: &FileCtx, messages: &mut Messages) {
    let Some(elf) = elf else {
        return;
    };
    if file.machine == EM_MIPS || file.osabi == header::ELFOSABI_SOLARIS {
        return;
    }
    let Some(dynsym) = elf
        .section_headers
        .iter()
        .find(|section| section.sh_type == SHT_DYNSYM)
    else {
        return;
    };
    let name = elf.shdr_strtab.get_at(dynsym.sh_name).unwrap_or_default();
    let info = dynsym.sh_info;
    for (index, symbol) in elf.dynsyms.iter().enumerate() {
        if symbol.st_bind() == STB_LOCAL && index as u64 >= u64::from(info) {
            messages.warning(
                SYMBOL_TABLE,
                format!("local symbol {index} found at index >= {name}'s sh_info value of {info}"),
            );
        }
    }
}

/// Whether a `PT_DYNAMIC` segment with contents runs past the end of the file:
/// `readelf`'s "the dynamic segment offset + size exceeds the size of the file",
/// after which it shows no dynamic section.
fn dynamic_runs_past_file(bytes: &[u8], segment: &ProgramHeader) -> bool {
    if segment.p_type != program_header::PT_DYNAMIC || segment.p_filesz == 0 {
        return false;
    }
    let in_file = usize::try_from(segment.p_offset)
        .ok()
        .zip(usize::try_from(segment.p_filesz).ok())
        .and_then(|(offset, size)| offset.checked_add(size))
        .is_some_and(|end| end <= bytes.len());
    !in_file
}

/// A `PT_INTERP` segment that `readelf` cannot name the interpreter of: its
/// `p_filesz` is zero (a split-off debug file keeps the header with no
/// contents), or its bytes are not in the file.
fn interpreter_is_unreadable(bytes: &[u8], interp: &ProgramHeader) -> bool {
    if interp.p_type != program_header::PT_INTERP {
        return false;
    }
    if interp.p_filesz == 0 {
        return true;
    }
    let in_file = usize::try_from(interp.p_offset)
        .ok()
        .zip(usize::try_from(interp.p_filesz).ok())
        .and_then(|(offset, size)| offset.checked_add(size))
        .is_some_and(|end| end <= bytes.len());
    !in_file
}

/// Section names and sizes, in table order, from a permissive whole-file
/// parse.
fn sections(elf: Option<&Elf>) -> (Vec<String>, Vec<u64>) {
    let Some(elf) = elf else {
        return (Vec::new(), Vec::new());
    };
    elf.section_headers
        .iter()
        .map(|section| {
            let name = elf
                .shdr_strtab
                .get_at(section.sh_name)
                .unwrap_or_default()
                .to_string();
            (name, section.sh_size)
        })
        .unzip()
}

/// Dynamic symbols with their versions, from a permissive whole-file parse.
fn dynamic_symbols(elf: Option<&Elf>) -> Vec<ElfSymbol> {
    let Some(elf) = elf else {
        return Vec::new();
    };
    let version_name = |version: u16| -> Option<String> {
        if let Some(verneed) = &elf.verneed {
            for need in verneed.iter() {
                for aux in need.iter() {
                    if aux.vna_other & 0x7fff == version {
                        return elf.dynstrtab.get_at(aux.vna_name).map(String::from);
                    }
                }
            }
        }
        if let Some(verdef) = &elf.verdef {
            for definition in verdef.iter() {
                if definition.vd_ndx & 0x7fff == version {
                    let aux = definition.iter().next()?;
                    return elf.dynstrtab.get_at(aux.vda_name).map(String::from);
                }
            }
        }
        None
    };
    elf.dynsyms
        .iter()
        .enumerate()
        .filter_map(|(index, symbol)| {
            let name = elf.dynstrtab.get_at(symbol.st_name)?;
            if name.is_empty() {
                return None;
            }
            let undefined = symbol.st_shndx == 0;
            let version = match elf.versym.as_ref().and_then(|versym| versym.get_at(index)) {
                None => String::new(),
                Some(entry) if entry.is_local() || entry.is_global() => {
                    if undefined { "" } else { "Base" }.to_string()
                }
                Some(entry) => version_name(entry.version()).unwrap_or_default(),
            };
            let section = if undefined {
                "UND".to_string()
            } else {
                section_name_at(elf, symbol.st_shndx)
            };
            Some(ElfSymbol {
                name: name.to_string(),
                undefined,
                section,
                version,
            })
        })
        .collect()
}

/// The name `readelf` shows in the `Ndx` column for section index `index`.
fn section_name_at(elf: &Elf, index: usize) -> String {
    match index {
        0xfff1 => "ABS".to_string(),
        0xfff2 => "COM".to_string(),
        _ => elf
            .section_headers
            .get(index)
            .and_then(|section| elf.shdr_strtab.get_at(section.sh_name))
            .unwrap_or_default()
            .to_string(),
    }
}

fn interpreter(bytes: &[u8], interp: &ProgramHeader) -> Option<String> {
    let offset = usize::try_from(interp.p_offset).ok()?;
    let size = usize::try_from(interp.p_filesz).ok()?;
    let segment = bytes.get(offset..offset.checked_add(size)?)?;
    let name = segment.split(|&byte| byte == 0).next().unwrap_or_default();
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

/// The dynamic string table, clipped to the file.
fn string_table(bytes: &[u8], offset: usize, size: usize) -> &[u8] {
    let start = offset.min(bytes.len());
    let end = offset.saturating_add(size).min(bytes.len());
    &bytes[start..end]
}

fn string_at(strings: &[u8], offset: usize) -> Option<String> {
    let rest = strings.get(offset..)?;
    let name = rest.split(|&byte| byte == 0).next().unwrap_or_default();
    Some(String::from_utf8_lossy(name).into_owned())
}

/// ELF facts of every regular file and hardlink in a File tree whose bytes
/// parse as ELF ([`ElfFacts::from_bytes`]), by path.
#[derive(Debug, Default)]
pub struct ElfFiles {
    facts: BTreeMap<PathBuf, ElfFacts>,
}

impl ElfFiles {
    /// Entries that cannot be read are left out, as for any other non-ELF.
    pub fn from_tree(files: &FileTree) -> Self {
        let facts = files
            .query()
            .kinds([EntryKind::RegularFile, EntryKind::Hardlink])
            .into_iter()
            .filter_map(|entry| {
                let facts = ElfFacts::from_bytes(&entry_bytes(files, entry)?)?;
                Some((entry.path().to_path_buf(), facts))
            })
            .collect();
        Self { facts }
    }

    pub fn get(&self, path: impl AsRef<Path>) -> Option<&ElfFacts> {
        self.facts.get(path.as_ref())
    }

    /// In path order.
    pub fn iter(&self) -> impl Iterator<Item = (&Path, &ElfFacts)> {
        self.facts
            .iter()
            .map(|(path, facts)| (path.as_path(), facts))
    }
}

/// One ELF member of a static library (`ar` archive): its name as `ar t`
/// prints it, and its ELF facts.
#[derive(Debug, Clone)]
pub struct ElfArchiveMember {
    name: String,
    facts: ElfFacts,
}

impl ElfArchiveMember {
    /// The member's name as `ar t` prints it (`code.o`).
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn facts(&self) -> &ElfFacts {
        &self.facts
    }
}

/// Whether lintian reads the members of an archive at `path`: only a path
/// ending in `.a` is indexed (`Lintian::Index::Elf::add_elf`). An `.rlib` or
/// other `ar` file has no members as far as lintian is concerned.
pub(crate) fn is_static_library_name(path: &Path) -> bool {
    path.as_os_str().as_bytes().ends_with(b".a")
}

/// The ELF members of every `ar` archive among the regular files and
/// hardlinks of a File tree, by archive path (lintian's `elf_by_member`).
/// Only archives named `*.a` have members ([`is_static_library_name`]).
/// Members that are not ELF are left out. A name that occurs twice keeps
/// the last member's facts, as lintian's hash does, at the first position.
#[derive(Debug, Default)]
pub struct ElfArchiveMembers {
    archives: BTreeMap<PathBuf, Vec<ElfArchiveMember>>,
}

impl ElfArchiveMembers {
    pub fn from_tree(files: &FileTree) -> Self {
        let archives = files
            .query()
            .kinds([EntryKind::RegularFile, EntryKind::Hardlink])
            .into_iter()
            .filter(|entry| is_static_library_name(entry.path()))
            .filter_map(|entry| {
                let bytes = entry_bytes(files, entry)?;
                if !ar::is_archive(&bytes) {
                    return None;
                }
                let mut members: Vec<ElfArchiveMember> = Vec::new();
                for member in ar::members(&bytes) {
                    let Some(facts) = ElfFacts::from_bytes(member.data) else {
                        continue;
                    };
                    match members.iter_mut().find(|known| known.name == member.name) {
                        Some(known) => known.facts = facts,
                        None => members.push(ElfArchiveMember {
                            name: member.name,
                            facts,
                        }),
                    }
                }
                Some((entry.path().to_path_buf(), members))
            })
            .collect();
        Self { archives }
    }

    /// The ELF members of the archive at `path`, in archive order. `None`
    /// when there is no archive there; empty when it has no ELF member.
    #[cfg(test)]
    pub fn get(&self, path: impl AsRef<Path>) -> Option<&[ElfArchiveMember]> {
        self.archives.get(path.as_ref()).map(Vec::as_slice)
    }

    /// Archive paths in path order, with their ELF members.
    pub fn iter(&self) -> impl Iterator<Item = (&Path, &[ElfArchiveMember])> {
        self.archives
            .iter()
            .map(|(path, members)| (path.as_path(), members.as_slice()))
    }
}

/// Bytes of a file Entry, borrowed when the tree holds them in memory, so
/// non-ELF files are not copied just to look at their magic.
pub(crate) fn entry_bytes<'a>(files: &FileTree, entry: &'a Entry) -> Option<Cow<'a, [u8]>> {
    match entry {
        Entry::RegularFile {
            content: Some(bytes),
            ..
        }
        | Entry::Hardlink {
            content: Some(bytes),
            ..
        } => Some(Cow::Borrowed(bytes)),
        _ => files.read(entry).ok().map(Cow::Owned),
    }
}

/// An ELF header of `class` and byte order for `machine` with no program
/// or section headers: enough for the class, byte order and machine facts.
#[cfg(test)]
pub(crate) fn header_only(class: ElfClass, endianness: ElfEndianness, machine: u16) -> Vec<u8> {
    let (len, bits) = match class {
        ElfClass::Elf32 => (52, 1u8),
        ElfClass::Elf64 => (64, 2u8),
    };
    let little = endianness == ElfEndianness::Little;
    let mut out = vec![0u8; len];
    out[..4].copy_from_slice(b"\x7fELF");
    out[4] = bits;
    out[5] = if little { 1 } else { 2 };
    out[6] = 1;
    let put16 = |out: &mut Vec<u8>, at: usize, value: u16| {
        let bytes = if little {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        };
        out[at..at + 2].copy_from_slice(&bytes);
    };
    put16(&mut out, 16, header::ET_EXEC);
    put16(&mut out, 18, machine);
    let ehsize = if class == ElfClass::Elf32 { 40 } else { 52 };
    put16(&mut out, ehsize, len as u16);
    out
}

/// Builds small, well-formed 64-bit little-endian ELF files for tests.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct TestElf {
    e_type: u16,
    pie: bool,
    interpreter: Option<String>,
    needed: Vec<String>,
    soname: Option<String>,
    rpath: Option<String>,
    runpath: Option<String>,
    debug: bool,
    relro: bool,
    stack_flags: Option<u32>,
    textrel: bool,
    bind_now: bool,
    flags_1_now: bool,
    /// `PT_DYNAMIC` with no content in the file, as in a split-off debug file.
    no_dynamic_content: bool,
    /// Imported dynamic symbols and the version each needs.
    imports: Vec<(String, Option<String>)>,
    /// Defined dynamic symbols and the section (of `sections`) each is in.
    defined: Vec<(String, String)>,
    /// Point `e_shoff` past the end of the file, as a cut-off ELF does.
    missing_section_headers: bool,
    /// Extra sections with these names and sizes (`.note`, `.comment`, ...).
    sections: Vec<(String, u64)>,
}

#[cfg(test)]
impl TestElf {
    fn new(e_type: u16) -> Self {
        Self {
            e_type,
            pie: false,
            interpreter: None,
            needed: Vec::new(),
            soname: None,
            rpath: None,
            runpath: None,
            debug: false,
            relro: false,
            stack_flags: None,
            textrel: false,
            bind_now: false,
            flags_1_now: false,
            no_dynamic_content: false,
            imports: Vec::new(),
            defined: Vec::new(),
            missing_section_headers: false,
            sections: Vec::new(),
        }
    }

    /// `ET_EXEC` without a dynamic section: a static executable.
    pub fn executable() -> Self {
        Self::new(header::ET_EXEC)
    }

    /// `ET_DYN` with `DF_1_PIE`: a PIE (static-pie without NEEDED).
    pub fn pie_executable() -> Self {
        Self {
            pie: true,
            ..Self::new(header::ET_DYN)
        }
    }

    /// `ET_DYN` without `DF_1_PIE`.
    pub fn shared_object() -> Self {
        Self::new(header::ET_DYN)
    }

    /// `ET_REL`.
    pub fn relocatable() -> Self {
        Self::new(header::ET_REL)
    }

    pub fn interpreter(mut self, interpreter: &str) -> Self {
        self.interpreter = Some(interpreter.to_string());
        self
    }

    pub fn needed(mut self, name: &str) -> Self {
        self.needed.push(name.to_string());
        self
    }

    pub fn soname(mut self, name: &str) -> Self {
        self.soname = Some(name.to_string());
        self
    }

    pub fn rpath(mut self, path: &str) -> Self {
        self.rpath = Some(path.to_string());
        self
    }

    pub fn runpath(mut self, path: &str) -> Self {
        self.runpath = Some(path.to_string());
        self
    }

    /// Adds `DT_DEBUG`, as glibc links executables.
    pub fn debug(mut self) -> Self {
        self.debug = true;
        self
    }

    /// Adds a `PT_GNU_RELRO` program header.
    pub fn relro(mut self) -> Self {
        self.relro = true;
        self
    }

    /// Adds a `PT_GNU_STACK` program header with these `p_flags` (`6` is
    /// `RW`, `7` is `RWE`).
    pub fn stack(mut self, flags: u32) -> Self {
        self.stack_flags = Some(flags);
        self
    }

    /// Adds a `DT_TEXTREL` entry.
    pub fn textrel(mut self) -> Self {
        self.textrel = true;
        self
    }

    /// Adds `DT_FLAGS` with `DF_BIND_NOW`.
    pub fn bind_now(mut self) -> Self {
        self.bind_now = true;
        self
    }

    /// Adds `DF_1_NOW` to `DT_FLAGS_1`, as `-z now` does.
    pub fn flags_1_now(mut self) -> Self {
        self.flags_1_now = true;
        self
    }

    /// A `PT_DYNAMIC` program header whose `p_filesz` is zero.
    pub fn no_dynamic_content(mut self) -> Self {
        self.no_dynamic_content = true;
        self
    }

    /// Imports `name` (an undefined dynamic symbol), needing `version` from
    /// `libc.so.6` when given. Adds a `DT_HASH`, the dynamic symbol table,
    /// and the version sections with their Section headers.
    pub fn import(mut self, name: &str, version: Option<&str>) -> Self {
        self.imports
            .push((name.to_string(), version.map(String::from)));
        self
    }

    /// Defines the dynamic symbol `name` in the section `section`, which must
    /// have been added with [`Self::section`] or [`Self::sized_section`].
    pub fn defined(mut self, name: &str, section: &str) -> Self {
        self.defined.push((name.to_string(), section.to_string()));
        self
    }

    pub fn missing_section_headers(mut self) -> Self {
        self.missing_section_headers = true;
        self
    }

    /// Adds an empty section named `name`, after the dynamic symbol sections
    /// and before `.shstrtab`. Sections are written in the order added.
    pub fn section(mut self, name: &str) -> Self {
        self.sections.push((name.to_string(), 0));
        self
    }

    /// Adds an empty `.symtab` (`SHT_SYMTAB`): the static symbol table of an
    /// unstripped object.
    pub fn static_symbol_table(mut self) -> Self {
        self.sections.push((".symtab".to_string(), 0));
        self
    }

    /// Adds a section named `name` that `readelf` shows with a size of one
    /// byte (its contents are not in the file).
    pub fn sized_section(mut self, name: &str) -> Self {
        self.sections.push((name.to_string(), 1));
        self
    }

    /// One `PT_LOAD` maps the whole file at address 0, so addresses in the
    /// dynamic section equal file offsets.
    pub fn build(&self) -> Vec<u8> {
        const EHDR: usize = 64;
        const PHDR: usize = 56;
        const SHDR: usize = 64;
        const SYM: usize = 24;

        let mut strings = vec![0u8];
        let mut add_string = |text: &str| {
            let offset = strings.len() as u64;
            strings.extend_from_slice(text.as_bytes());
            strings.push(0);
            offset
        };
        let mut dyns: Vec<(u64, u64)> = Vec::new();
        for name in &self.needed {
            dyns.push((dynamic::DT_NEEDED, add_string(name)));
        }
        if let Some(name) = &self.soname {
            dyns.push((dynamic::DT_SONAME, add_string(name)));
        }
        if let Some(path) = &self.rpath {
            dyns.push((dynamic::DT_RPATH, add_string(path)));
        }
        if let Some(path) = &self.runpath {
            dyns.push((dynamic::DT_RUNPATH, add_string(path)));
        }
        if self.pie || self.flags_1_now {
            let pie = if self.pie { dynamic::DF_1_PIE } else { 0 };
            let now = if self.flags_1_now {
                dynamic::DF_1_NOW
            } else {
                0
            };
            dyns.push((dynamic::DT_FLAGS_1, pie | now));
        }
        if self.debug {
            dyns.push((dynamic::DT_DEBUG, 0));
        }
        if self.textrel {
            dyns.push((dynamic::DT_TEXTREL, 0));
        }
        if self.bind_now {
            dyns.push((dynamic::DT_FLAGS, dynamic::DF_BIND_NOW));
        }

        // Symbol names with their st_shndx: imports, then defined symbols.
        // A defined symbol's section is the extra section of that name, at
        // index 5 after the null section and the four dynamic symbol sections.
        let mut symbols: Vec<(u64, u16)> = self
            .imports
            .iter()
            .map(|(name, _)| (add_string(name), 0))
            .collect();
        for (name, section) in &self.defined {
            let position = self
                .sections
                .iter()
                .position(|(known, _)| known == section)
                .expect("a defined symbol names a section added with section()");
            symbols.push((add_string(name), 5 + position as u16));
        }
        // The distinct versions in order of first need.
        let mut versions: Vec<(&str, u64)> = Vec::new();
        let mut version_index: Vec<u16> = Vec::new();
        for (_, version) in &self.imports {
            let Some(version) = version else {
                version_index.push(1);
                continue;
            };
            let position = match versions.iter().position(|(known, _)| known == version) {
                Some(position) => position,
                None => {
                    versions.push((version, add_string(version)));
                    versions.len() - 1
                }
            };
            version_index.push(2 + position as u16);
        }
        version_index.extend(self.defined.iter().map(|_| 1));
        let libc_name = add_string("libc.so.6");
        let has_symbols = !symbols.is_empty();
        let has_dynamic = !dyns.is_empty() || has_symbols || self.no_dynamic_content;
        let has_section_headers = has_symbols || !self.sections.is_empty();

        // Section names: the null section, the dynamic symbol sections, the
        // extra sections, and `.shstrtab` last.
        let mut section_names = vec![String::new()];
        if has_symbols {
            section_names
                .extend([".dynsym", ".dynstr", ".gnu.version", ".gnu.version_r"].map(String::from));
        }
        section_names.extend(self.sections.iter().map(|(name, _)| name.clone()));
        section_names.push(".shstrtab".to_string());
        let mut shstrtab = vec![0u8];
        let name_offsets: Vec<u32> = section_names
            .iter()
            .map(|name| {
                if name.is_empty() {
                    return 0;
                }
                let offset = shstrtab.len() as u32;
                shstrtab.extend_from_slice(name.as_bytes());
                shstrtab.push(0);
                offset
            })
            .collect();

        let phnum = 1
            + usize::from(self.interpreter.is_some())
            + usize::from(has_dynamic)
            + usize::from(self.relro)
            + usize::from(self.stack_flags.is_some());
        let interp_offset = EHDR + phnum * PHDR;
        let interp = self
            .interpreter
            .as_ref()
            .map(|name| {
                let mut bytes = name.as_bytes().to_vec();
                bytes.push(0);
                bytes
            })
            .unwrap_or_default();
        let strtab_offset = interp_offset + interp.len();
        let mut end = strtab_offset + strings.len();

        // Tail: dynsym, hash, versym, verneed (when there are imports).
        let nsyms = symbols.len() + 1;
        let dynsym_offset = end.next_multiple_of(8);
        let hash_offset = dynsym_offset + nsyms * SYM;
        let versym_offset = hash_offset + 4 * (3 + nsyms);
        let verneed_offset = (versym_offset + 2 * nsyms).next_multiple_of(8);
        let verneed_size = if versions.is_empty() {
            0
        } else {
            16 + 16 * versions.len()
        };
        if has_symbols {
            end = verneed_offset + verneed_size;
        }
        let dynamic_offset = end.next_multiple_of(8);
        if has_dynamic {
            dyns.push((dynamic::DT_STRTAB, strtab_offset as u64));
            dyns.push((dynamic::DT_STRSZ, strings.len() as u64));
            if has_symbols {
                dyns.push((dynamic::DT_SYMTAB, dynsym_offset as u64));
                dyns.push((dynamic::DT_SYMENT, SYM as u64));
                dyns.push((dynamic::DT_HASH, hash_offset as u64));
            }
            dyns.push((dynamic::DT_NULL, 0));
        }
        let dynamic_size = dyns.len() * 16;
        let shstr_offset = dynamic_offset + dynamic_size;
        let shdr_offset = (shstr_offset + shstrtab.len()).next_multiple_of(8);
        let shnum: usize = if has_section_headers {
            section_names.len()
        } else {
            0
        };
        let total = if has_section_headers {
            shdr_offset + shnum * SHDR
        } else {
            dynamic_offset + dynamic_size
        };

        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"\x7fELF");
        out.extend_from_slice(&[2, 1, 1, 0]);
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&self.e_type.to_le_bytes());
        out.extend_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes()); // e_entry
        out.extend_from_slice(&(EHDR as u64).to_le_bytes()); // e_phoff
        let (shoff, shnum, shstrndx): (u64, u16, u16) = if self.missing_section_headers {
            (total as u64 + 4096, 8, 0)
        } else if has_section_headers {
            (shdr_offset as u64, shnum as u16, (shnum - 1) as u16)
        } else {
            (0, 0, 0)
        };
        out.extend_from_slice(&shoff.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // e_flags
        out.extend_from_slice(&(EHDR as u16).to_le_bytes());
        out.extend_from_slice(&(PHDR as u16).to_le_bytes());
        out.extend_from_slice(&(phnum as u16).to_le_bytes());
        out.extend_from_slice(&(SHDR as u16).to_le_bytes()); // e_shentsize
        out.extend_from_slice(&shnum.to_le_bytes());
        out.extend_from_slice(&shstrndx.to_le_bytes()); // e_shstrndx

        let mut program_header = |p_type: u32, flags: u32, offset: usize, size: usize| {
            out.extend_from_slice(&p_type.to_le_bytes());
            out.extend_from_slice(&flags.to_le_bytes());
            for value in [offset, offset, offset, size, size, 8] {
                out.extend_from_slice(&(value as u64).to_le_bytes());
            }
        };
        program_header(program_header::PT_LOAD, 5, 0, total);
        if self.interpreter.is_some() {
            program_header(program_header::PT_INTERP, 4, interp_offset, interp.len());
        }
        if has_dynamic {
            let size = if self.no_dynamic_content {
                0
            } else {
                dynamic_size
            };
            program_header(program_header::PT_DYNAMIC, 6, dynamic_offset, size);
        }
        if self.relro {
            program_header(program_header::PT_GNU_RELRO, 4, 0, 0);
        }
        if let Some(flags) = self.stack_flags {
            program_header(program_header::PT_GNU_STACK, flags, 0, 0);
        }
        out.extend_from_slice(&interp);
        out.extend_from_slice(&strings);
        if has_symbols {
            out.resize(dynsym_offset, 0);
            out.extend_from_slice(&[0; SYM]); // the null symbol
            for (name, shndx) in &symbols {
                out.extend_from_slice(&(*name as u32).to_le_bytes()); // st_name
                out.push(0x12); // STB_GLOBAL, STT_FUNC
                out.push(0); // st_other
                out.extend_from_slice(&shndx.to_le_bytes()); // st_shndx: SHN_UNDEF for imports
                out.extend_from_slice(&0u64.to_le_bytes()); // st_value
                out.extend_from_slice(&0u64.to_le_bytes()); // st_size
            }
            // DT_HASH: one bucket, every symbol on the chain's end.
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&(nsyms as u32).to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&vec![0u8; 4 * nsyms]);
            out.extend_from_slice(&0u16.to_le_bytes()); // versym[0]: local
            for index in &version_index {
                out.extend_from_slice(&index.to_le_bytes());
            }
            out.resize(verneed_offset, 0);
            if !versions.is_empty() {
                out.extend_from_slice(&1u16.to_le_bytes()); // vn_version
                out.extend_from_slice(&(versions.len() as u16).to_le_bytes());
                out.extend_from_slice(&(libc_name as u32).to_le_bytes());
                out.extend_from_slice(&16u32.to_le_bytes()); // vn_aux
                out.extend_from_slice(&0u32.to_le_bytes()); // vn_next
                for (position, (_, name)) in versions.iter().enumerate() {
                    out.extend_from_slice(&0u32.to_le_bytes()); // vna_hash
                    out.extend_from_slice(&0u16.to_le_bytes()); // vna_flags
                    out.extend_from_slice(&(2 + position as u16).to_le_bytes());
                    out.extend_from_slice(&(*name as u32).to_le_bytes());
                    let next = if position + 1 == versions.len() {
                        0
                    } else {
                        16u32
                    };
                    out.extend_from_slice(&next.to_le_bytes());
                }
            }
        }
        out.resize(dynamic_offset, 0);
        for (tag, value) in dyns {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        if has_section_headers && !self.missing_section_headers {
            out.extend_from_slice(&shstrtab);
            out.resize(shdr_offset, 0);
            // (type, offset, size, link, info, entsize) per section, in order.
            let mut headers: Vec<(u32, usize, usize, u32, u32, u64)> = vec![(0, 0, 0, 0, 0, 0)];
            if has_symbols {
                headers.push((11, dynsym_offset, nsyms * SYM, 2, 1, SYM as u64)); // SHT_DYNSYM
                headers.push((3, strtab_offset, strings.len(), 0, 0, 0)); // SHT_STRTAB
                headers.push((0x6fff_ffff, versym_offset, 2 * nsyms, 1, 0, 2)); // SHT_GNU_versym
                headers.push((
                    0x6fff_fffe, // SHT_GNU_verneed
                    verneed_offset,
                    verneed_size,
                    2,
                    versions.len() as u32,
                    0,
                ));
            }
            for (name, size) in &self.sections {
                if name == ".symtab" {
                    // SHT_SYMTAB, linked to `.shstrtab` (the last section), so
                    // its link names a string table.
                    let last = (section_names.len() - 1) as u32;
                    headers.push((2, 0, 0, last, 0, SYM as u64));
                } else {
                    headers.push((1, 0, *size as usize, 0, 0, 0)); // SHT_PROGBITS
                }
            }
            headers.push((3, shstr_offset, shstrtab.len(), 0, 0, 0)); // SHT_STRTAB
            for (name, (sh_type, offset, size, link, info, entsize)) in
                name_offsets.iter().zip(headers)
            {
                out.extend_from_slice(&name.to_le_bytes()); // sh_name
                out.extend_from_slice(&sh_type.to_le_bytes());
                out.extend_from_slice(&2u64.to_le_bytes()); // SHF_ALLOC
                out.extend_from_slice(&(offset as u64).to_le_bytes()); // sh_addr
                out.extend_from_slice(&(offset as u64).to_le_bytes()); // sh_offset
                out.extend_from_slice(&(size as u64).to_le_bytes());
                out.extend_from_slice(&link.to_le_bytes());
                out.extend_from_slice(&info.to_le_bytes());
                out.extend_from_slice(&8u64.to_le_bytes()); // sh_addralign
                out.extend_from_slice(&entsize.to_le_bytes());
            }
        }
        out
    }
}

/// Sets `sh_link` of the Section header at `index` of a 64-bit ELF object
/// built by [`TestElf::build`], which lays its headers out in a table.
#[cfg(test)]
pub(crate) fn set_section_link(elf: &mut [u8], index: usize, link: u32) {
    let shoff = usize::try_from(u64::from_le_bytes(
        elf[0x28..0x30].try_into().expect("e_shoff"),
    ))
    .expect("e_shoff fits");
    // Elf64_Shdr is 64 bytes; sh_link is at offset 40.
    let at = shoff + index * 64 + 40;
    elf[at..at + 4].copy_from_slice(&link.to_le_bytes());
}

/// Sets `sh_info` of the Section header at `index` of a 64-bit ELF object
/// built by [`TestElf::build`].
#[cfg(test)]
pub(crate) fn set_section_info(elf: &mut [u8], index: usize, info: u32) {
    let shoff = usize::try_from(u64::from_le_bytes(
        elf[0x28..0x30].try_into().expect("e_shoff"),
    ))
    .expect("e_shoff fits");
    // Elf64_Shdr is 64 bytes; sh_info is at offset 44.
    let at = shoff + index * 64 + 44;
    elf[at..at + 4].copy_from_slice(&info.to_le_bytes());
}

#[cfg(test)]
mod tests {

    /// Sets `p_filesz` of the `PT_DYNAMIC` program header of a 64-bit little-endian object.
    fn set_dynamic_filesz(bytes: &mut [u8], size: u64) {
        let phoff = usize::try_from(u64::from_le_bytes(bytes[32..40].try_into().unwrap())).unwrap();
        let phnum = usize::from(u16::from_le_bytes(bytes[56..58].try_into().unwrap()));
        for index in 0..phnum {
            let entry = phoff + index * 56;
            if u32::from_le_bytes(bytes[entry..entry + 4].try_into().unwrap()) == 2 {
                bytes[entry + 32..entry + 40].copy_from_slice(&size.to_le_bytes());
                return;
            }
        }
        panic!("no PT_DYNAMIC program header");
    }

    #[test]
    fn program_header_table_past_the_end_of_the_file_is_an_error() {
        let mut bytes = TestElf::executable().build();
        // e_phnum (at offset 56) claims more program headers than the file holds.
        bytes[56..58].copy_from_slice(&8u16.to_le_bytes());
        let facts = ElfFacts::from_bytes(&bytes).expect("an ELF object");
        assert_eq!(
            facts.errors(),
            ["In ELF header: Too many program headers - 0x8 - the file is not that big"]
        );
    }

    #[test]
    fn dynamic_segment_past_the_end_of_the_file_is_an_error_and_a_bad_table() {
        let mut bytes = TestElf::shared_object().needed("libc.so.6").build();
        let past_the_end = u64::try_from(bytes.len()).unwrap() + 64;
        set_dynamic_filesz(&mut bytes, past_the_end);
        let facts = ElfFacts::from_bytes(&bytes).expect("an ELF object");
        assert!(facts.has_bad_dynamic_table());
        assert_eq!(
            facts.errors(),
            ["In program headers: the dynamic segment offset + size exceeds the size of the file"]
        );
    }
    use super::*;
    use crate::lint::file_type::FileType;

    #[test]
    fn not_elf_has_no_facts() {
        assert_eq!(ElfFacts::from_bytes(b""), None);
        assert_eq!(ElfFacts::from_bytes(b"hello"), None);
        assert_eq!(ElfFacts::from_bytes(b"MZ\0\0"), None);
        assert_eq!(ElfFacts::from_bytes(b"\x7fELF"), None);
    }

    #[test]
    fn static_executable_has_no_dynamic_facts() {
        let facts = ElfFacts::from_bytes(&TestElf::executable().build()).expect("ELF");
        assert_eq!(facts.object_type(), ElfObjectType::Executable);
        assert_eq!(facts.interpreter(), None);
        assert!(facts.needed().is_empty());
        assert!(facts.soname().is_empty());
        assert!(facts.rpath().is_empty());
        assert!(facts.runpath().is_empty());
    }

    #[test]
    fn object_type_follows_e_type_and_pie_flag() {
        for (elf, expected) in [
            (TestElf::executable(), ElfObjectType::Executable),
            (TestElf::pie_executable(), ElfObjectType::Executable),
            (TestElf::shared_object(), ElfObjectType::SharedObject),
            (
                TestElf::shared_object().needed("libc.so.6"),
                ElfObjectType::SharedObject,
            ),
            (TestElf::relocatable(), ElfObjectType::Relocatable),
            (TestElf::new(header::ET_CORE), ElfObjectType::Other),
        ] {
            let facts = ElfFacts::from_bytes(&elf.build()).expect("ELF");
            assert_eq!(facts.object_type(), expected, "{elf:?}");
        }
    }

    #[test]
    fn section_names_follow_the_table_with_the_null_section_first() {
        let facts = ElfFacts::from_bytes(
            &TestElf::shared_object()
                .import("puts", Some("GLIBC_2.2.5"))
                .section(".note")
                .section(".comment")
                .build(),
        )
        .expect("ELF");
        assert_eq!(
            facts.section_names(),
            [
                "",
                ".dynsym",
                ".dynstr",
                ".gnu.version",
                ".gnu.version_r",
                ".note",
                ".comment",
                ".shstrtab",
            ]
        );
    }

    #[test]
    fn section_names_are_empty_without_a_section_table() {
        let facts = ElfFacts::from_bytes(&TestElf::executable().build()).expect("ELF");
        assert!(facts.section_names().is_empty());
        assert!(facts.errors().is_empty());
    }

    #[test]
    fn section_table_past_end_of_file_is_a_readelf_error() {
        let facts = ElfFacts::from_bytes(
            &TestElf::shared_object()
                .import("puts", None)
                .missing_section_headers()
                .build(),
        )
        .expect("ELF");
        assert!(facts.section_names().is_empty());
        assert_eq!(
            facts.errors(),
            [
                "In ELF header: Reading 512 bytes extends past end of file for section headers"
                    .to_string(),
                "In ELF header: Section headers are not available!".to_string(),
            ]
        );
    }

    #[test]
    fn interpreter_outside_the_file_is_a_readelf_error() {
        let mut elf = TestElf::executable()
            .interpreter("/lib64/ld-linux-x86-64.so.2")
            .build();
        // PT_INTERP is the second program header (offset 64 + 56); set its
        // p_filesz past the end of the file, as a stripped debug file with
        // no contents at that offset has it.
        elf[64 + 56 + 32..64 + 56 + 40].copy_from_slice(&0x1000u64.to_le_bytes());
        let facts = ElfFacts::from_bytes(&elf).expect("ELF");
        assert_eq!(
            facts.errors(),
            ["In program headers: Unable to find program interpreter name".to_string()]
        );
    }

    #[test]
    fn empty_interpreter_segment_is_a_readelf_error() {
        let mut elf = TestElf::executable()
            .interpreter("/lib64/ld-linux-x86-64.so.2")
            .build();
        // PT_INTERP's p_filesz is zero, as in `objcopy --only-keep-debug`
        // output; its p_memsz is left alone.
        elf[64 + 56 + 32..64 + 56 + 40].copy_from_slice(&0u64.to_le_bytes());
        let facts = ElfFacts::from_bytes(&elf).expect("ELF");
        assert_eq!(
            facts.errors(),
            ["In program headers: Unable to find program interpreter name".to_string()]
        );
    }

    #[test]
    fn link_field_warning_names_the_section_and_its_link() {
        // Section 1 is the `.dynsym` of an object with imports; its link to
        // the string table (section 2) is what readelf checks.
        let mut bytes = TestElf::executable().import("puts", None).build();
        assert!(
            ElfFacts::from_bytes(&bytes)
                .expect("ELF")
                .warnings()
                .is_empty()
        );
        set_section_link(&mut bytes, 1, 0);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.warnings(),
            ["In section headers: [ 1]: Link field (0) should index a string section."]
        );
        assert!(facts.errors().is_empty());
    }

    #[test]
    fn link_field_is_checked_only_for_string_and_symbol_table_types() {
        // A string table (the last section, `.shstrtab`) is a valid link
        // target, and a PROGBITS section (type 1) is not checked at all.
        let mut bytes = TestElf::executable().import("puts", None).build();
        let shstrtab = usize::from(u16::from_le_bytes([bytes[0x3c], bytes[0x3d]])) - 1;
        set_section_link(&mut bytes, 1, u32::try_from(shstrtab).expect("index"));
        assert!(
            ElfFacts::from_bytes(&bytes)
                .expect("ELF")
                .warnings()
                .is_empty()
        );

        let mut bytes = TestElf::executable().section("note").build();
        set_section_link(&mut bytes, 1, 0);
        assert!(
            ElfFacts::from_bytes(&bytes)
                .expect("ELF")
                .warnings()
                .is_empty()
        );
    }

    #[test]
    fn class_endianness_and_machine_come_from_the_header() {
        let facts = ElfFacts::from_bytes(&header_only(ElfClass::Elf32, ElfEndianness::Big, 8))
            .expect("ELF");
        assert_eq!(facts.class(), ElfClass::Elf32);
        assert_eq!(facts.endianness(), ElfEndianness::Big);
        assert_eq!(facts.machine(), 8);

        let x86 = ElfFacts::from_bytes(&TestElf::executable().build()).expect("ELF");
        assert_eq!(x86.class(), ElfClass::Elf64);
        assert_eq!(x86.endianness(), ElfEndianness::Little);
        assert_eq!(x86.machine(), 62);
    }

    #[test]
    fn dynamic_facts_in_order() {
        let bytes = TestElf::pie_executable()
            .interpreter("/lib64/ld-linux-x86-64.so.2")
            .needed("libfoo.so.1")
            .needed("libc.so.6")
            .soname("libbar.so.2")
            .rpath("/usr/lib/foo:$ORIGIN/../lib")
            .runpath("/opt/lib")
            .build();
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(facts.object_type(), ElfObjectType::Executable);
        assert_eq!(facts.interpreter(), Some("/lib64/ld-linux-x86-64.so.2"));
        assert_eq!(facts.needed(), ["libfoo.so.1", "libc.so.6"]);
        assert_eq!(facts.soname(), ["libbar.so.2"]);
        assert_eq!(facts.rpath(), ["/usr/lib/foo", "$ORIGIN/../lib"]);
        assert_eq!(facts.runpath(), ["/opt/lib"]);
    }

    #[test]
    fn hardening_facts() {
        let plain =
            ElfFacts::from_bytes(&TestElf::executable().needed("libc.so.6").build()).expect("ELF");
        assert!(plain.is_fixed_address_executable());
        assert!(!plain.has_relro());
        assert_eq!(plain.stack_permissions(), None);
        assert!(!plain.has_textrel());
        assert!(!plain.binds_now());

        let hardened = ElfFacts::from_bytes(
            &TestElf::pie_executable()
                .needed("libc.so.6")
                .relro()
                .stack(6)
                .bind_now()
                .build(),
        )
        .expect("ELF");
        assert!(!hardened.is_fixed_address_executable());
        assert!(hardened.has_relro());
        assert_eq!(hardened.stack_permissions().as_deref(), Some("rw-"));
        assert!(hardened.binds_now());

        let executable_stack = ElfFacts::from_bytes(
            &TestElf::shared_object()
                .soname("libx.so.1")
                .stack(7)
                .textrel()
                .build(),
        )
        .expect("ELF");
        assert_eq!(executable_stack.stack_permissions().as_deref(), Some("rwx"));
        assert!(executable_stack.has_textrel());
    }

    #[test]
    fn dynamic_segment_without_content_is_a_bad_dynamic_table() {
        let good = ElfFacts::from_bytes(&TestElf::shared_object().needed("libc.so.6").build())
            .expect("ELF");
        assert!(!good.has_bad_dynamic_table());
        let none = ElfFacts::from_bytes(&TestElf::executable().build()).expect("ELF");
        assert!(!none.has_bad_dynamic_table());
        let split = ElfFacts::from_bytes(&TestElf::shared_object().no_dynamic_content().build())
            .expect("ELF");
        assert!(split.has_bad_dynamic_table());
        assert!(split.needed().is_empty());
    }

    #[test]
    fn bind_now_from_the_dt_flags_1_now_flag() {
        let bytes = TestElf::shared_object().needed("libc.so.6").build();
        assert!(!ElfFacts::from_bytes(&bytes).expect("ELF").binds_now());
        // `-z now -pie` writes `DT_FLAGS_1` with `DF_1_NOW | DF_1_PIE`.
        let bytes = TestElf::pie_executable().flags_1_now().build();
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert!(facts.binds_now());
        assert!(facts.is_pie());
    }

    /// `file(1)` and `readelf` still name an ELF whose Section header table
    /// is cut off; File type (a full goblin parse) does not.
    #[test]
    fn missing_section_headers_keep_facts() {
        let bytes = TestElf::executable()
            .interpreter("/lib/klibc-abc.so")
            .missing_section_headers()
            .build();
        assert_eq!(FileType::from_bytes(&bytes), None);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(facts.object_type(), ElfObjectType::Executable);
        assert_eq!(facts.interpreter(), Some("/lib/klibc-abc.so"));
    }

    #[test]
    fn cut_off_program_headers_leave_dynamic_facts_empty() {
        let bytes = TestElf::shared_object().needed("libc.so.6").build();
        let facts = ElfFacts::from_bytes(&bytes[..80]).expect("ELF header is whole");
        assert_eq!(facts.object_type(), ElfObjectType::SharedObject);
        assert!(facts.needed().is_empty());
    }

    #[test]
    fn host_binaries() -> anyhow::Result<()> {
        let bytes = std::fs::read(std::env::current_exe()?)?;
        let facts = ElfFacts::from_bytes(&bytes).expect("test binary is ELF");
        assert_eq!(facts.object_type(), ElfObjectType::Executable);
        assert!(facts.interpreter().is_some(), "{facts:?}");
        assert!(
            facts
                .needed()
                .iter()
                .any(|name| name.starts_with("libc.so")),
            "{facts:?}"
        );
        for path in [
            "/lib/x86_64-linux-gnu/libc.so.6",
            "/usr/lib/x86_64-linux-gnu/libc.so.6",
        ] {
            let path = Path::new(path);
            if path.is_file() {
                let facts = ElfFacts::from_bytes(&std::fs::read(path)?).expect("libc is ELF");
                assert_eq!(facts.soname(), ["libc.so.6"], "{}", path.display());
            }
        }
        Ok(())
    }

    /// The test binary imports libc functions, each with the version it needs.
    #[test]
    fn host_binary_dynamic_symbols_carry_versions() -> anyhow::Result<()> {
        let bytes = std::fs::read(std::env::current_exe()?)?;
        let facts = ElfFacts::from_bytes(&bytes).expect("test binary is ELF");
        let imported: Vec<_> = facts
            .symbols()
            .iter()
            .filter(|symbol| symbol.is_undefined() && symbol.version().starts_with("GLIBC_"))
            .collect();
        assert!(!imported.is_empty(), "{:?}", facts.symbols());
        assert!(
            facts
                .symbols()
                .iter()
                .all(|symbol| !symbol.name().is_empty() && !symbol.name().contains('@')),
            "{:?}",
            facts.symbols()
        );
        Ok(())
    }

    #[test]
    fn imported_symbols_carry_the_version_they_need() {
        let bytes = TestElf::executable()
            .needed("libc.so.6")
            .import("printf", Some("GLIBC_2.2.5"))
            .import("__fentry__", Some("GLIBC_2.13"))
            .import("weak_thing", None)
            .import("puts", Some("GLIBC_2.2.5"))
            .build();
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        let symbols: Vec<_> = facts
            .symbols()
            .iter()
            .map(|symbol| (symbol.name(), symbol.is_undefined(), symbol.version()))
            .collect();
        assert_eq!(
            symbols,
            [
                ("printf", true, "GLIBC_2.2.5"),
                ("__fentry__", true, "GLIBC_2.13"),
                ("weak_thing", true, ""),
                ("puts", true, "GLIBC_2.2.5"),
            ]
        );
        assert_eq!(facts.needed(), ["libc.so.6"]);
    }

    #[test]
    fn symbols_are_empty_without_a_dynamic_symbol_table() {
        let facts =
            ElfFacts::from_bytes(&TestElf::executable().needed("libc.so.6").build()).expect("ELF");
        assert!(facts.symbols().is_empty());
    }

    #[test]
    fn elf_files_index_regular_files_and_hardlinks() {
        let elf = TestElf::executable().build();
        let tree = FileTree::from_entries(
            None,
            vec![
                Entry::regular_file("usr/bin/static", None, Some(elf.clone().into())),
                Entry::hardlink("usr/bin/link", None, Some(elf.into())),
                Entry::regular_file("usr/share/doc/README", None, Some(b"text".to_vec().into())),
                Entry::symlink("usr/bin/alias", "static"),
            ],
        );
        let files = ElfFiles::from_tree(&tree);
        let paths: Vec<_> = files.iter().map(|(path, _)| path.to_path_buf()).collect();
        assert_eq!(
            paths,
            [
                PathBuf::from("usr/bin/link"),
                PathBuf::from("usr/bin/static")
            ]
        );
        assert!(files.get("usr/share/doc/README").is_none());
    }

    #[test]
    fn defined_symbols_name_their_section_and_imports_are_undefined() {
        let bytes = TestElf::executable()
            .sized_section(".text")
            .import("printf", None)
            .defined("main", ".text")
            .build();
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        let symbols: Vec<_> = facts
            .symbols()
            .iter()
            .map(|symbol| (symbol.name(), symbol.section(), symbol.version()))
            .collect();
        assert_eq!(symbols, [("printf", "UND", ""), ("main", ".text", "Base")]);
    }

    #[test]
    fn symbol_table_section_marks_an_unstripped_object() {
        let with =
            ElfFacts::from_bytes(&TestElf::executable().section(".symtab").build()).expect("ELF");
        assert!(with.has_symbol_table());
        let without =
            ElfFacts::from_bytes(&TestElf::executable().section(".text").build()).expect("ELF");
        assert!(!without.has_symbol_table());
    }

    /// An `ar` archive whose members are `(name, data)`, as GNU `ar` writes it.
    fn archive_bytes(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut bytes = b"!<arch>\n".to_vec();
        for (name, data) in members {
            bytes.extend(
                format!(
                    "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                    format!("{name}/"),
                    0,
                    0,
                    0,
                    644,
                    data.len()
                )
                .into_bytes(),
            );
            bytes.extend_from_slice(data);
            if data.len() % 2 == 1 {
                bytes.push(b'\n');
            }
        }
        bytes
    }

    #[test]
    fn archive_members_keep_their_elf_facts_by_archive_path() {
        let text = TestElf::executable().sized_section(".text").build();
        let data = TestElf::executable().sized_section(".data").build();
        let archive = archive_bytes(&[
            ("foo.o", text.clone()),
            ("README", b"text\n".to_vec()),
            ("bar.o", data.clone()),
            ("foo.o", data),
        ]);
        let tree = FileTree::from_entries(
            None,
            vec![
                Entry::regular_file("usr/lib/libfoo.a", None, Some(archive.into())),
                Entry::regular_file("usr/lib/libbar.so", None, Some(text.into())),
            ],
        );
        let members = ElfArchiveMembers::from_tree(&tree);
        let foo = members.get("usr/lib/libfoo.a").expect("an archive");
        let names: Vec<_> = foo.iter().map(ElfArchiveMember::name).collect();
        assert_eq!(names, ["foo.o", "bar.o"]);
        // The second foo.o replaced the first one, at its position.
        assert!(
            foo[0]
                .facts()
                .sized_section_names()
                .any(|name| name == ".data")
        );
        assert!(members.get("usr/lib/libbar.so").is_none());
    }

    /// lintian reads archive members only for names ending in `.a`; an
    /// `.rlib` is an `ar` archive with no members for it.
    #[test]
    fn archive_members_are_read_only_for_dot_a_names() {
        let text = TestElf::executable().sized_section(".text").build();
        let archive = archive_bytes(&[("code.o", text)]);
        let tree = FileTree::from_entries(
            None,
            vec![
                Entry::regular_file("usr/lib/libfoo.a", None, Some(archive.clone().into())),
                Entry::regular_file("usr/share/cargo/libfoo-1.rlib", None, Some(archive.into())),
            ],
        );
        let members = ElfArchiveMembers::from_tree(&tree);
        assert!(members.get("usr/lib/libfoo.a").is_some());
        assert!(members.get("usr/share/cargo/libfoo-1.rlib").is_none());
    }

    /// Writes `value` as a little-endian `u16` at `at`.
    fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
        bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    /// Writes `value` as a little-endian `u32` at `at`.
    fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// Writes `value` as a little-endian `u64` at `at`.
    fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    /// The file offset of the Section header `index` of a 64-bit
    /// little-endian object built by [`TestElf::build`].
    fn shdr_at(bytes: &[u8], index: usize) -> usize {
        let shoff = usize::try_from(u64::from_le_bytes(bytes[0x28..0x30].try_into().unwrap()))
            .expect("e_shoff fits");
        shoff + index * 64
    }

    #[test]
    fn section_headers_without_an_offset_are_not_available() {
        // e_shnum is 3 but e_shoff is 0: readelf cannot read the table.
        let mut bytes = TestElf::executable().build();
        put_u16(&mut bytes, 60, 3);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.errors(),
            ["In ELF header: Section headers are not available!"]
        );
        assert!(facts.warnings().is_empty());
    }

    #[test]
    fn section_entry_size_smaller_than_a_section_header_is_an_error() {
        let mut bytes = TestElf::shared_object().import("puts", None).build();
        put_u16(&mut bytes, 58, 40 - 1);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.errors(),
            [
                "In ELF header: The e_shentsize field in the ELF header is less than the size of an ELF section header",
                "In ELF header: Section headers are not available!",
            ]
        );
        assert!(facts.warnings().is_empty());
    }

    #[test]
    fn section_entry_size_larger_than_a_section_header_is_a_warning() {
        // readelf still reads the table, `sizeof` bytes apart, when the
        // entries are larger than a Section header.
        let mut bytes = TestElf::shared_object().import("puts", None).build();
        bytes.extend_from_slice(&[0; 64]);
        put_u16(&mut bytes, 58, 72);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert!(facts.errors().is_empty());
        assert_eq!(
            facts.warnings(),
            [
                "In ELF header: The e_shentsize field in the ELF header is larger than the size of an ELF section header"
            ]
        );
        assert_eq!(facts.section_names().len(), 6);
    }

    #[test]
    fn section_header_offset_without_section_headers_is_a_corrupt_header() {
        let mut bytes = TestElf::executable().build();
        // e_shnum stays 0; e_shoff points past the end of the file, so the
        // probe of the first Section header reads nothing.
        put_u64(&mut bytes, 40, 0x1000);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.warnings(),
            [
                "In ELF header: possibly corrupt ELF file header - it has a non-zero section header offset, but no section headers"
            ]
        );
        assert!(facts.errors().is_empty());
    }

    #[test]
    fn program_header_offset_without_program_headers_is_a_corrupt_header() {
        let mut bytes = TestElf::executable().build();
        put_u16(&mut bytes, 56, 0);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.warnings(),
            [
                "In ELF header: possibly corrupt ELF header - it has a non-zero program header offset, but no program headers"
            ]
        );
        assert!(facts.errors().is_empty());
        assert_eq!(facts.object_type(), ElfObjectType::Executable);
    }

    #[test]
    fn info_field_of_a_progbits_section_must_be_zero() {
        let mut bytes = TestElf::executable().section("note").build();
        set_section_info(&mut bytes, 1, 5);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.warnings(),
            ["In section headers: [ 1]: Unexpected value (5) in info field."]
        );
    }

    #[test]
    fn section_size_past_the_file_is_out_of_range_and_larger_than_it() {
        let mut bytes = TestElf::executable().section("note").build();
        let at = shdr_at(&bytes, 1);
        put_u64(&mut bytes, at + 32, 0x1000);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        // readelf zeroes the size it checks, but the row's check reads the
        // size the file has.
        assert_eq!(
            facts.warnings(),
            [
                "In ELF header: out of range sh_size (4096) for section 1",
                "In section headers: Size of section 1 is larger than the entire file!",
            ]
        );
    }

    #[test]
    fn section_entry_size_past_the_file_is_out_of_range() {
        let mut bytes = TestElf::executable().section("note").build();
        let at = shdr_at(&bytes, 1);
        put_u64(&mut bytes, at + 56, 0x0100_0000);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.warnings(),
            ["In ELF header: out of range sh_entsize (16777216) for section 1"]
        );
    }

    #[test]
    fn link_of_a_gnu_liblist_section_must_index_a_string_table() {
        // SHT_GNU_LIBLIST (0x6ffffff7, the same value as SHT_SUNW_ANNOTATE)
        // is checked like the other string table users.
        let mut bytes = TestElf::executable().section(".liblist").build();
        let at = shdr_at(&bytes, 1);
        put_u32(&mut bytes, at + 4, 0x6fff_fff7);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.warnings(),
            ["In section headers: [ 1]: Link field (0) should index a string section."]
        );
    }

    #[test]
    fn elf32_link_past_the_section_table_is_reported_on_its_row() {
        // A 32-bit object: a header of 52 bytes, then two 40-byte Section
        // headers. Section 1 is PROGBITS with an sh_link of 9.
        let mut bytes = vec![0u8; 52 + 2 * 40];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 1; // ELFCLASS32
        bytes[5] = 1; // ELFDATA2LSB
        bytes[6] = 1;
        put_u16(&mut bytes, 16, 2); // ET_EXEC
        put_u16(&mut bytes, 18, 3); // EM_386
        put_u32(&mut bytes, 20, 1);
        put_u32(&mut bytes, 32, 52); // e_shoff
        put_u16(&mut bytes, 40, 52); // e_ehsize
        put_u16(&mut bytes, 42, 32); // e_phentsize
        put_u16(&mut bytes, 46, 40); // e_shentsize
        put_u16(&mut bytes, 48, 2); // e_shnum
        put_u32(&mut bytes, 52 + 40 + 4, 1); // sh_type: PROGBITS
        put_u32(&mut bytes, 52 + 40 + 24, 9); // sh_link
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(facts.class(), ElfClass::Elf32);
        assert_eq!(
            facts.warnings(),
            [
                "In ELF header: out of range sh_link (9) for section 1",
                "In section headers: section 1: sh_link value of 9 is larger than the number of sections",
            ]
        );
        assert!(facts.errors().is_empty());
    }

    #[test]
    fn local_dynsym_symbols_are_not_reported_for_mips_or_solaris_objects() {
        let mut bytes = TestElf::shared_object().import("puts", None).build();
        // The `.dynsym` (section 1) claims no non-local symbols, so the null
        // symbol at index 0 is a LOCAL one past its sh_info.
        set_section_info(&mut bytes, 1, 0);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.warnings(),
            ["In symbol table: local symbol 0 found at index >= .dynsym's sh_info value of 0",]
        );

        let mut mips = bytes.clone();
        put_u16(&mut mips, 18, 8); // EM_MIPS
        let facts = ElfFacts::from_bytes(&mips).expect("ELF");
        assert!(facts.warnings().is_empty());

        let mut solaris = bytes;
        solaris[7] = header::ELFOSABI_SOLARIS;
        let facts = ElfFacts::from_bytes(&solaris).expect("ELF");
        assert!(facts.warnings().is_empty());
    }

    #[test]
    fn a_dynamic_section_that_is_empty_or_nobits_makes_a_bad_dynamic_table() {
        // A `.dynamic` section of no bytes, or NOBITS, has readelf find no
        // dynamic section, whatever the PT_DYNAMIC segment says.
        let mut bytes = TestElf::shared_object()
            .needed("libc.so.6")
            .section(".dynamic")
            .build();
        assert!(
            ElfFacts::from_bytes(&bytes)
                .expect("ELF")
                .has_bad_dynamic_table()
        );

        let at = shdr_at(&bytes, 1);

        put_u64(&mut bytes, at + 32, 0x10);
        let at = shdr_at(&bytes, 1);
        put_u32(&mut bytes, at + 4, 8); // SHT_NOBITS
        assert!(
            ElfFacts::from_bytes(&bytes)
                .expect("ELF")
                .has_bad_dynamic_table()
        );

        let at = shdr_at(&bytes, 1);

        put_u32(&mut bytes, at + 4, 1); // SHT_PROGBITS
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert!(!facts.has_bad_dynamic_table());
        assert_eq!(facts.needed(), ["libc.so.6"]);
    }

    #[test]
    fn version_symbols_outside_every_pt_load_segment_are_reported() {
        // Without DT_VERSYM the address is 0, which the one PT_LOAD of the
        // test object maps. An empty PT_LOAD does not.
        let mut bytes = TestElf::shared_object()
            .import("puts", Some("GLIBC_2.2.5"))
            .build();
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert!(facts.warnings().is_empty());

        // p_filesz of the PT_LOAD program header (the first one, at 64).
        put_u64(&mut bytes, 64 + 32, 0);
        let facts = ElfFacts::from_bytes(&bytes).expect("ELF");
        assert_eq!(
            facts.warnings(),
            ["In version symbols: Virtual address 0 not located in any PT_LOAD segment."]
        );
    }
}
