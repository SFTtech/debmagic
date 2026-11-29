//! What the Rules of lintian's `files/source-missing` Check share: which files
//! it visits, the byte sniffs that stand in for `file(1)`, and `find_source`.
//!
//! lintian's Check walks the Patched files once and reports several Tags per
//! file. Here each Tag is a Rule, so each Rule asks one question of an Entry:
//! [`is_prebuilt_javascript`], [`is_prebuilt_python`], [`source_is_missing`].
//! The questions follow the Check's control flow, including its early returns.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::lint::content_type::{
    MAGIC_WINDOW, UNIFIED_DIFF_WINDOW, magic_fragment_description, unified_diff_quoted_lines,
};
use crate::lint::context::follow_symlinks;
use crate::lint::file_tree::{Entry, EntryKind, FileTree};
use crate::lint::file_type::FileType;

/// `$VERY_LONG_LINE_LENGTH`: a longer line marks a script or page as generated.
const VERY_LONG_LINE_LENGTH: usize = 512;

/// Bytes read to sniff a magic number: the pcapng byte-order magic ends at 12.
const MAGIC_LEN: usize = 12;

/// The regular files and hardlinks of `files` the Check visits: lintian's
/// `visit_patched_files` drops quilt's `.pc/`, and the Check itself skips
/// `debian/missing-sources/`, where the sources it looks for are kept.
pub(super) fn visited_files(files: &FileTree) -> impl Iterator<Item = &Entry> {
    files
        .query()
        .kinds([EntryKind::RegularFile, EntryKind::Hardlink])
        .into_iter()
        .filter(|entry| {
            let path = entry.path();
            !path.starts_with(".pc")
                && !path
                    .parent()
                    .is_some_and(|dir| dir.starts_with("debian/missing-sources"))
        })
}

/// lintian's `$JS_SUFFIX` and `$HTML_SUFFIX` are `qr//` objects without the `i`
/// flag. Matched as `/$JS_SUFFIX/i`, the object keeps its own flags, so the
/// match is case-sensitive: `0_WARNING.HTM` and `FOO.JS` are not checked.
static JS_SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.js$").expect("valid regex"));
static HTML_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.(?:x?html?\d?|xht)$").expect("valid regex"));
/// A name that says the script is minified, packed or otherwise built.
static PREBUILT_JS_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[-._](?:compiled|compressed|lite|min|pack(?:ed)?|prod|umd|yc)\.js$")
        .expect("valid regex")
});
static DEPLOY_JAVA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\A|[\n\x0B\x0C\r\x{85}\x{2028}\x{2029}])\s*var\s+deployJava\s*=\s*function")
        .expect("valid regex")
});

fn name_bytes(entry: &Entry) -> String {
    entry.path().to_string_lossy().into_owned()
}

fn base_name(entry: &Entry) -> String {
    entry
        .path()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The 16-bit magic numbers (little-endian, then `\r\n`) that `file(1)` 5.47
/// describes as `python N[.N] byte-compiled`, which is lintian's
/// `file_type =~ m{^python \s \d(\.\d+)? \s byte-compiled}x`. Probed against
/// file 5.47 for every magic from 0 to 63499. The CPython 3.8 and later magics
/// are described as `Byte-compiled Python module for CPython N.N`, which the
/// Check does not match, so they are not listed (a file of such a release reads
/// as data for this Tag). Also not listed: the pcapng Section Header Block,
/// which starts `0A 0D 0D 0A`, reads as the magic 3338 with `\r\n`, and is named
/// by its own magic.
const PYTHON_BYTE_COMPILED_MAGICS: [u16; 81] = [
    3000, 3010, 3020, 3030, 3040, 3050, 3060, 3061, 3071, 3081, 3091, 3101, 3103, 3111, 3131, 3141,
    3151, 3160, 3170, 3180, 3190, 3200, 3210, 3220, 3230, 3250, 3260, 3270, 3280, 3290, 3300, 3310,
    3360, 3361, 3370, 3371, 3372, 3373, 3375, 3376, 3377, 3378, 3379, 3390, 3391,
    // 1.3 to 2.x
    5892, 11913, 20121, 50428, 50429, 50823, 50824, 60202, 60203, 60717, 60718, 62011, 62012, 62021,
    62041, 62051, 62061, 62062, 62071, 62081, 62091, 62092, 62101, 62111, 62121, 62131, 62132,
    62151, 62161, 62162, 62171, 62181, 62191, 62201, 62211, 62212,
];

/// Whether `prefix` starts with a CPython code object magic that `file(1)`
/// describes as `python N byte-compiled` (see [`PYTHON_BYTE_COMPILED_MAGICS`]).
pub(super) fn is_python_byte_code(prefix: &[u8]) -> bool {
    let [low, high, b'\r', b'\n', ..] = *prefix else {
        return false;
    };
    if is_pcapng(prefix) {
        return false;
    }
    let magic = u16::from_le_bytes([low, high]);
    PYTHON_BYTE_COMPILED_MAGICS.contains(&magic)
}

/// Whether `file(1)` says `ELF` for the file: its File type, or else the ELF
/// magic. `file(1)` keeps the `ELF` description when the section headers are
/// corrupt, where debmagic's File type (a full parse) is absent; patchelf's
/// `tests/invalid-elf` files are such. It also says `ELF` for the magic with an
/// invalid class or byte order (`ELF invalid class`, `ELF 32-bit invalid byte
/// order`) and for the magic alone (`ELF`). lintian matches `ELF` anywhere in
/// the description, which for a unified diff also quotes its first three lines
/// (see [`describes_elf_as_diff`]), and for a magic fragment its first five
/// lines (see [`describes_elf_as_magic_fragment`]).
pub(super) fn is_elf(files: &FileTree, entry: &Entry) -> bool {
    matches!(entry.file_type(), Some(FileType::Elf { .. }))
        || is_elf_magic(&prefix(files, entry))
        || describes_elf_as_diff(files, entry)
        || describes_elf_as_magic_fragment(files, entry)
}

/// The ELF magic `\x7fELF` at the start, whatever the class and encoding bytes
/// are: `file(1)` 5.47 describes each such file with `ELF` in its description.
fn is_elf_magic(prefix: &[u8]) -> bool {
    prefix.starts_with(b"\x7fELF")
}

/// Whether lintian's `\bELF\b`, matched against `file(1)`'s description, finds
/// ELF in the quoted leading lines of a unified diff. A patch whose comment says
/// "on atleast ELF systems" is described with those lines, so it reads as ELF.
fn describes_elf_as_diff(files: &FileTree, entry: &Entry) -> bool {
    let window = files
        .read_prefix(entry, UNIFIED_DIFF_WINDOW)
        .unwrap_or_default();
    unified_diff_quoted_lines(&window)
        .is_some_and(|lines| lines.iter().any(|line| has_elf_word(line)))
}

/// Whether lintian's `\bELF\b`, matched against the description of a `file(1)`
/// magic fragment (a magic file or script), finds ELF in its quoted lines. A
/// magic file of the ELF magic rules quotes `ELF` in its comments.
fn describes_elf_as_magic_fragment(files: &FileTree, entry: &Entry) -> bool {
    let window = files.read_prefix(entry, MAGIC_WINDOW).unwrap_or_default();
    magic_fragment_description(&window)
        .is_some_and(|description| has_elf_word(description.as_bytes()))
}

/// Whether `line` holds `ELF` as a word, as the regex `\bELF\b` reads it.
fn has_elf_word(line: &[u8]) -> bool {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80;
    line.windows(3).enumerate().any(|(at, word)| {
        word == b"ELF"
            && (at == 0 || !is_word(line[at - 1]))
            && line.get(at + 3).is_none_or(|&byte| !is_word(byte))
    })
}

/// Whether `file(1)` names the prefix a pcapng capture file: a Section Header
/// Block (`0A 0D 0D 0A`) with the byte-order magic `1A 2B 3C 4D`, in either byte
/// order, at offset 8.
fn is_pcapng(prefix: &[u8]) -> bool {
    prefix.starts_with(b"\x0a\x0d\x0d\x0a")
        && matches!(
            prefix.get(8..12),
            Some(b"\x4d\x3c\x2b\x1a" | b"\x1a\x2b\x3c\x4d")
        )
}

/// lintian's `file_type =~ m{^Macromedia \s Flash}x`: a Flash movie (`FWS`,
/// compressed `CWS` and `ZWS`) or a Flash video (`FLV\x01`).
pub(super) fn is_macromedia_flash(prefix: &[u8]) -> bool {
    prefix.starts_with(b"FWS")
        || prefix.starts_with(b"CWS")
        || prefix.starts_with(b"ZWS")
        || prefix.starts_with(b"FLV\x01")
}

/// lintian's `file_type =~ m{^Composite \s Document \s File}x`: an OLE2
/// container, the format of a Flash project.
pub(super) fn is_composite_document(prefix: &[u8]) -> bool {
    prefix.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1")
}

pub(super) fn prefix(files: &FileTree, entry: &Entry) -> Vec<u8> {
    files.read_prefix(entry, MAGIC_LEN).unwrap_or_default()
}

/// A Python byte-code file: the Tag `source-contains-prebuilt-python-object`.
pub(super) fn is_prebuilt_python(files: &FileTree, entry: &Entry) -> bool {
    is_python_byte_code(&prefix(files, entry))
}

/// The text of a file when it is UTF-8, as lintian's `decoded_utf8`.
fn decoded_utf8(files: &FileTree, entry: &Entry) -> Option<String> {
    String::from_utf8(files.read(entry).ok()?).ok()
}

/// `deployJava.js` that holds the Oracle `deployJava` library.
fn is_deploy_java(files: &FileTree, entry: &Entry) -> bool {
    base_name(entry) == "deployJava.js"
        && decoded_utf8(files, entry).is_some_and(|text| DEPLOY_JAVA.is_match(&text.to_lowercase()))
}

/// Whether the longest line of the file is longer than lintian's limit.
fn has_very_long_line(files: &FileTree, entry: &Entry) -> bool {
    files.read(entry).is_ok_and(|bytes| {
        bytes
            .split(|byte| *byte == b'\n')
            .any(|line| line.len() > VERY_LONG_LINE_LENGTH)
    })
}

/// A script that is minified, by its name or by its very long lines: the Tag
/// `source-contains-prebuilt-javascript-object`. The Oracle library
/// `deployJava.js` is not (the Check returns before it looks at the name).
pub(super) fn is_prebuilt_javascript(files: &FileTree, entry: &Entry) -> bool {
    if is_deploy_java(files, entry) {
        return false;
    }
    if PREBUILT_JS_NAME.is_match(&name_bytes(entry)) {
        return true;
    }
    JS_SUFFIX.is_match(&base_name(entry)) && has_very_long_line(files, entry)
}

/// A replacement for a regular expression of lintian's `find_source` table:
/// `pattern` (empty: none) is replaced once in the file's basename.
struct Alternative {
    replacement: &'static str,
    pattern: Option<Regex>,
}

fn alternatives(table: &[(&'static str, &str)]) -> Vec<Alternative> {
    table
        .iter()
        .map(|(replacement, pattern)| Alternative {
            replacement,
            pattern: (!pattern.is_empty())
                .then(|| Regex::new(pattern).expect("valid find_source pattern")),
        })
        .collect()
}

/// The source of a Python byte-code file.
static PYTHON: LazyLock<Vec<Alternative>> =
    LazyLock::new(|| alternatives(&[(".py", r"(?i)(?:\.cpython-\d{2}|\.pypy)?\.py[co]$")]));

/// The source of an ELF object: a source file with the build suffix cut off.
static ELF: LazyLock<Vec<Alternative>> = LazyLock::new(|| {
    let pattern =
        r"(?i)(?:[\.-](?:bin|elf|e|hs|linux\d+|oo?|or|out|so(?:\.\d+)*)|static|_o\.golden)?$";
    let table: Vec<(&'static str, &str)> = [
        ".asm", ".c", ".cc", ".cpp", ".cxx", ".f", ".F", ".i", ".ml", ".rc", ".S",
    ]
    .into_iter()
    .map(|replacement| (replacement, pattern))
    .collect();
    alternatives(&table)
});

static FLASH_OBJECT: LazyLock<Vec<Alternative>> =
    LazyLock::new(|| alternatives(&[(".as", r"(?i)\.swf$")]));

static FLASH_PROJECT: LazyLock<Vec<Alternative>> =
    LazyLock::new(|| alternatives(&[(".as", r"(?i)\.fla$")]));

static DEPLOY_JAVA_SOURCE: LazyLock<Vec<Alternative>> =
    LazyLock::new(|| alternatives(&[(".txt", r"(?i)\.js$"), ("", "")]));

static PREBUILT_JS_SOURCE: LazyLock<Vec<Alternative>> = LazyLock::new(|| {
    let pattern = r"(?i)(?:[-._](?:compiled|compressed|lite|min|pack(?:ed)?|prod|umd|yc))?\.js$";
    let table: Vec<(&'static str, &str)> = [
        ".js",
        "_orig.js",
        ".js.orig",
        ".src.js",
        "-src.js",
        ".debug.js",
        "-debug.js",
        "-nc.js",
    ]
    .into_iter()
    .map(|replacement| (replacement, pattern))
    .collect();
    alternatives(&table)
});

static LONG_LINE_JS_SOURCE: LazyLock<Vec<Alternative>> = LazyLock::new(|| {
    alternatives(&[
        (".debug.js", r"(?i)\.js$"),
        ("-debug.js", r"(?i)\.js$"),
        ("", ""),
    ])
});

static HTML_SOURCE: LazyLock<Vec<Alternative>> =
    LazyLock::new(|| alternatives(&[(".fragment.js", "$")]));

/// The path `request` names when resolved from `base` (a directory, relative
/// to the root), following `.` and `..` and a final symlink, as lintian's
/// `resolve_path`. `None` when it does not exist or leaves the tree. Symlinks
/// in the middle of the path are not followed.
fn resolve<'t>(tree: &'t FileTree, base: &Path, request: &str) -> Option<&'t Entry> {
    let mut parts: Vec<&std::ffi::OsStr> = base.iter().collect();
    for segment in request.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(std::ffi::OsStr::new(name)),
        }
    }
    let path: PathBuf = parts.into_iter().collect();
    let entry = tree.get(&path)?;
    if entry.kind() == EntryKind::Symlink {
        return follow_symlinks(tree, entry);
    }
    Some(entry)
}

/// lintian's `find_source`: whether a source for `item` is somewhere lintian
/// looks. Like lintian, it says "not found" for a hardlink, and for every file
/// of a non-free package (`find_source` returns `undef` in both cases, which
/// the Check treats as a missing source).
fn find_source(files: &FileTree, item: &Entry, non_free: bool, table: &[Alternative]) -> bool {
    if item.kind() != EntryKind::RegularFile || non_free {
        return false;
    }
    let base = base_name(item);
    let names: Vec<String> = table
        .iter()
        .filter_map(|alternative| {
            let name = match &alternative.pattern {
                Some(pattern) => pattern
                    .replace(&base, regex::NoExpand(alternative.replacement))
                    .into_owned(),
                None => base.clone(),
            };
            (!name.is_empty()).then_some(name)
        })
        .collect();

    let item_path = item.path();
    let dir = item_path.parent().unwrap_or(Path::new(""));
    let parent_name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir_text = dir.to_string_lossy();

    let root = Path::new("");
    let found = |entry: Option<&Entry>| entry.is_some_and(|entry| entry.path() != item_path);

    // Standard locations.
    let missing_sources = Path::new("debian/missing-sources");
    if found(tree_get(files, &missing_sources.join(item_path)))
        || found(tree_get(files, &missing_sources.join(&base)))
    {
        return true;
    }
    for name in &names {
        for absolute in [
            ".libs".to_string(),
            format!(".libs/{dir_text}"),
            "unpacked".to_string(),
            "debian".to_string(),
            "debian/missing-sources".to_string(),
            format!("debian/missing-sources/{dir_text}"),
        ] {
            if found(resolve(files, root, &format!("{absolute}/{name}"))) {
                return true;
            }
        }
    }
    for name in &names {
        for relative in [
            ".".to_string(),
            "..".to_string(),
            "./src".to_string(),
            "../src".to_string(),
            format!("../../src/{parent_name}"),
            "./flash-src/src/net/gimite/websocket".to_string(),
        ] {
            if found(resolve(files, dir, &format!("{relative}/{name}"))) {
                return true;
            }
        }
    }
    false
}

fn tree_get<'t>(files: &'t FileTree, path: &Path) -> Option<&'t Entry> {
    let entry = files.get(path)?;
    if entry.kind() == EntryKind::Symlink {
        return follow_symlinks(files, entry);
    }
    Some(entry)
}

/// The Tag `source-is-missing`: a file that is built from some source, with no
/// source in the tree, in `debian/missing-sources/` or in the places lintian
/// looks.
pub(super) fn source_is_missing(non_free: bool, files: &FileTree, entry: &Entry) -> bool {
    let magic = prefix(files, entry);

    if is_python_byte_code(&magic) && !find_source(files, entry, non_free, &PYTHON) {
        return true;
    }
    if is_elf(files, entry) && !find_source(files, entry, non_free, &ELF) {
        return true;
    }
    if is_macromedia_flash(&magic) && !find_source(files, entry, non_free, &FLASH_OBJECT) {
        return true;
    }
    if is_composite_document(&magic)
        && base_name(entry).to_lowercase().ends_with(".fla")
        && !find_source(files, entry, non_free, &FLASH_PROJECT)
    {
        return true;
    }
    if is_deploy_java(files, entry) {
        return !find_source(files, entry, non_free, &DEPLOY_JAVA_SOURCE);
    }
    if PREBUILT_JS_NAME.is_match(&name_bytes(entry)) {
        return !find_source(files, entry, non_free, &PREBUILT_JS_SOURCE);
    }
    let base = base_name(entry);
    let is_js = JS_SUFFIX.is_match(&base);
    let is_html = HTML_SUFFIX.is_match(&base);
    if !(is_js || is_html) || !has_very_long_line(files, entry) {
        return false;
    }
    if is_js {
        return !find_source(files, entry, non_free, &LONG_LINE_JS_SOURCE);
    }
    !find_source(files, entry, non_free, &HTML_SOURCE)
}
