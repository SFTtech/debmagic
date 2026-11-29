//! Content type of a file from its leading bytes, for the formats lint Rules
//! tell apart: the image formats of lintian's `images/filenames` Check, Matlab
//! v4 to v7.3 files, PDF and PostScript. No `file(1)` is run; a
//! file whose bytes are none of these has no content type. The text verdicts
//! `ASCII text` and generic INI configuration are separate functions, since
//! they are not content types of their own.

use std::sync::LazyLock;

/// A content type this module recognises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentType {
    Png,
    Jpeg,
    Gif,
    Tiff,
    /// Windows or OS/2 bitmap (`BM` header), `file(1)`: `PC bitmap`.
    Bmp,
    /// `/* XPM */` text with a `static` declaration (see [`is_xpm`]).
    Xpm,
    /// Netpbm `P1` to `P7` followed by white space.
    Netpbm,
    Svg,
    /// `%PDF-`.
    Pdf,
    /// `%!PS` or `%!FontType1`: PostScript, EPS, and Type 1 font programs.
    PostScript,
    /// `MATLAB <major>.<minor> MAT-file` header; `major` is the version's major
    /// number (`5` for `MATLAB 5.0 MAT-file`).
    Matlab {
        major: u32,
    },
}

impl ContentType {
    /// The content type of `bytes`, or `None` when none of the formats match.
    pub(crate) fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some(Self::Png);
        }
        if bytes.starts_with(b"\xff\xd8\xff") {
            return Some(Self::Jpeg);
        }
        if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            return Some(Self::Gif);
        }
        if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
            return Some(Self::Tiff);
        }
        if is_xpm(bytes) {
            return Some(Self::Xpm);
        }
        if bytes.len() > 2
            && bytes[0] == b'P'
            && (b'1'..=b'7').contains(&bytes[1])
            && bytes[2].is_ascii_whitespace()
        {
            return Some(Self::Netpbm);
        }
        if is_svg(bytes) {
            return Some(Self::Svg);
        }
        if is_bmp(bytes) {
            return Some(Self::Bmp);
        }
        if bytes.starts_with(b"%PDF-") {
            return Some(Self::Pdf);
        }
        if bytes.starts_with(b"%!PS") || bytes.starts_with(b"%!FontType1") {
            return Some(Self::PostScript);
        }
        if let Some(major) = matlab_major(bytes) {
            return Some(Self::Matlab { major });
        }
        None
    }

    /// Whether the content is a raster or vector image, as `file(1)` would say
    /// `image` or `bitmap` (the formats the `images/filenames` Check names).
    pub(crate) fn is_image(self) -> bool {
        !matches!(self, Self::Pdf | Self::PostScript | Self::Matlab { .. })
    }
}

/// Whether `bytes` start like a Type 1 font program: a PFA with a
/// `%!PS-AdobeFont` or `%!FontType1` header, or a PFB whose first segment is
/// ASCII text starting `%!`. [`ContentType::sniff`] reports these as
/// [`ContentType::PostScript`]; the Type 1 font seam is the only reader that
/// needs the font form.
pub(crate) fn is_type1_font(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"%!PS-AdobeFont") || bytes.starts_with(b"%!FontType1") {
        return true;
    }
    bytes.len() > 6 && bytes[0] == 0x80 && bytes[1] == 1 && bytes[6..].starts_with(b"%!")
}

/// The text `file(1)` 5.47 describes its input as, when it describes it as
/// text. lintian's Checks match these descriptions by regex: `(ASCII|Unicode)
/// text` and `\bASCII text\b`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextKind {
    /// `ASCII text`.
    Ascii,
    /// `Non-ISO extended-ASCII text`: bytes that are not UTF-8 and hold C1
    /// controls (0x80 to 0x9f). The substring `ASCII text` matches both regexes.
    ExtendedAscii,
    /// `Unicode text`: UTF-8, with or without a byte order mark, UTF-16 with
    /// either byte order mark, or any file with a UTF-32 byte order mark.
    Unicode,
}

/// The text `file(1)` 5.47 gives `bytes`, or `None` when it names them by
/// another magic (see [`is_other_magic`]) or does not call them text. Only the
/// first 64 KiB are examined for text. The bytes of ASCII text are printable
/// ASCII, BEL, backspace, the whitespace controls, SUB, ESC and NEL (0x85).
/// A single byte is `very short file (no magic)` and an empty file is
/// `empty`, so neither is text.
pub(crate) fn text_kind(bytes: &[u8]) -> Option<TextKind> {
    // A magic fragment is named before the text test, and its quoted lines can
    // hold the words the text Tags look for.
    if let Some(description) = magic_fragment_description(bytes) {
        return description_text_kind(&description);
    }
    // Before the trailing NUL bytes go: the MIFF search is for binary content,
    // and a MIFF header followed only by its NUL padding is binary.
    if is_miff(bytes) {
        return None;
    }
    // `file(1)` drops trailing NUL bytes before it looks at the text
    // (`trim_nuls` in ascmagic.c), but when that leaves an odd count from an
    // even length it keeps one NUL back, so the text holds a NUL and is `data`:
    // `abc\0` is `data`, while `abcd\0` is `ASCII text`.
    let mut end = bytes
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |last| last + 1);
    if !end.is_multiple_of(2) && bytes.len().is_multiple_of(2) {
        end += 1;
    }
    let bytes = &bytes[..end];
    if bytes.len() < 2 || is_other_magic(bytes) {
        return None;
    }
    let window = &bytes[..bytes.len().min(TEXT_WINDOW)];
    // A UTF-32 byte order mark is `Unicode text, UTF-32` to file(1) whatever
    // follows it: its NUL code units, surrogates and out-of-range code points
    // do not make it data. It is checked before the UTF-16 mark, which it starts.
    if window.starts_with(b"\xff\xfe\x00\x00") || window.starts_with(b"\x00\x00\xfe\xff") {
        return Some(TextKind::Unicode);
    }
    if let Some(body) = window.strip_prefix(b"\xff\xfe") {
        return utf16_is_text(body, u16::from_le_bytes).then_some(TextKind::Unicode);
    }
    if let Some(body) = window.strip_prefix(b"\xfe\xff") {
        return utf16_is_text(body, u16::from_be_bytes).then_some(TextKind::Unicode);
    }
    if window.iter().all(|&byte| is_ascii_text_byte(byte)) {
        return Some(TextKind::Ascii);
    }
    if window
        .iter()
        .all(|&byte| byte >= 0x80 || is_ascii_text_byte(byte))
        && std::str::from_utf8(window).is_ok()
    {
        return Some(TextKind::Unicode);
    }
    // ISO-8859 text is Latin-1 without C1 controls, which lintian does not match.
    if window
        .iter()
        .all(|&byte| byte >= 0x80 || is_ascii_text_byte(byte))
        && window.iter().any(|&byte| (0x80..=0x9f).contains(&byte))
    {
        return Some(TextKind::ExtendedAscii);
    }
    None
}

/// Whether `file(1)` 5.47 describes `bytes` as `(ASCII|Unicode) text`, lintian's
/// test for the `Contents::LineLength` Check. The non-ASCII descriptions match
/// it too, since `Non-ISO extended-ASCII text` contains `ASCII text`.
pub(crate) fn is_text(bytes: &[u8]) -> bool {
    text_kind(bytes).is_some()
}

/// Whether `file(1)` 5.47 describes `bytes` as `ASCII text` in lintian's
/// `\bASCII text\b` sense, which also matches `Non-ISO extended-ASCII text`.
/// Valid UTF-8 with non-ASCII bytes is `UTF-8 Unicode text`, so it is not.
pub(crate) fn is_ascii_text(bytes: &[u8]) -> bool {
    matches!(
        text_kind(bytes),
        Some(TextKind::Ascii | TextKind::ExtendedAscii)
    )
}

/// The first 64 KiB of a file: the window `file(1)` runs its text test on.
pub(crate) const TEXT_WINDOW: usize = 64 * 1024;

/// The leading bytes in which `file(1)` 5.47 finds a unified diff's `+++` line
/// and its `@@` hunk header. A header that ends past about 11 KiB is missed
/// (measured: found when it ends at byte 11060, missed at 11080).
pub(crate) const UNIFIED_DIFF_WINDOW: usize = 11_070;

/// The first three lines `file(1)` 5.47 quotes in its description of text that
/// is a unified diff but does not begin with `--- `: `unified diff output text,
/// 1st line "...", 2nd line "...", 3rd line "...", ASCII text`. lintian's
/// `\bELF\b` reads the whole description, so an ELF word in one of these lines
/// matches it. Within [`UNIFIED_DIFF_WINDOW`], the text holds a `--- ` line
/// anywhere (leading spaces allowed), and a line that starts `+++ ` directly
/// followed by a line whose text after leading spaces starts `@@ `. A carriage
/// return or line feed ends a line, and a CRLF pair leaves an empty line, as
/// `file(1)` reports it. `None` for other bytes.
pub(crate) fn unified_diff_quoted_lines(bytes: &[u8]) -> Option<Vec<&[u8]>> {
    if bytes.starts_with(b"--- ") {
        return None;
    }
    let window = &bytes[..bytes.len().min(UNIFIED_DIFF_WINDOW)];
    text_kind(window)?;

    // The hunk check reads lines ended by line feeds, without a trailing CR.
    let lines: Vec<&[u8]> = window
        .split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .collect();
    let has_minus_header = lines
        .iter()
        .any(|line| after_spaces(line).starts_with(b"--- "));
    let has_hunk = lines
        .windows(2)
        .any(|pair| pair[0].starts_with(b"+++ ") && after_spaces(pair[1]).starts_with(b"@@ "));
    if !(has_minus_header && has_hunk) {
        return None;
    }

    // The quoted lines use the carriage return and line feed both as line ends.
    Some(
        window
            .split(|&byte| byte == b'\r' || byte == b'\n')
            .take(3)
            .collect(),
    )
}

/// The bytes of `line` after its leading spaces.
fn after_spaces(line: &[u8]) -> &[u8] {
    let start = line
        .iter()
        .position(|&byte| byte != b' ')
        .unwrap_or(line.len());
    &line[start..]
}

/// The bytes of ASCII text in `file(1)`: printable ASCII, BEL, backspace, tab,
/// line feed, vertical tab, form feed, carriage return, SUB, ESC and NEL.
pub(crate) fn is_ascii_text_byte(byte: u8) -> bool {
    matches!(byte, 0x07..=0x0d | 0x1a | 0x1b | 0x20..=0x7e | 0x85)
}

/// Whether `file(1)` 5.47 describes `bytes` as an image that still ends in
/// `ASCII text`, such as `Netpbm image data, ... ASCII text` or `xbm image
/// (16x16), ASCII text`. lintian's `image|bitmap|JSON` test skips these, so
/// they are text for [`is_text`] and `is_ascii_text`, but not for a Check
/// that skips images.
pub(crate) fn is_ascii_image(bytes: &[u8]) -> bool {
    ContentType::sniff(bytes) == Some(ContentType::Netpbm) || is_xbm(bytes)
}

/// Whether `file(1)` names `bytes` by a magic that is not text, so that it
/// does not describe them as `ASCII text` or `Unicode text`: a sniffed format
/// other than the image formats of [`is_ascii_image`], RTF, a FontForge file,
/// a generic INI file, an OpenSSH key or PEM armour, a Perl script, a FIG
/// (`#FIG`: an image, and lintian skips it whichever way it is read) or TeX
/// file, a LyX file, a mailbox (`From ` at the start), a sendmail m4 file, a
/// Rust source file (`#![` at the start, which `file(1)` 5.47 names `Rust
/// Source file` with no text in it), or JSON.
fn is_other_magic(bytes: &[u8]) -> bool {
    matches!(ContentType::sniff(bytes), Some(kind) if kind != ContentType::Netpbm)
        || bytes.starts_with(b"{\\rtf")
        || bytes.starts_with(b"#![")
        || bytes.starts_with(b"SplineFontDB:")
        || bytes.starts_with(b"#FIG")
        || bytes.starts_with(b"%!TEX root")
        || bytes.starts_with(b"#LyX")
        || bytes.starts_with(b"From ")
        || bytes.starts_with(b"divert(-1)\n")
        || is_perl_script(bytes)
        || is_hpgl(bytes)
        || is_git_commit_log(bytes)
        || bytes.starts_with(b"``")
        || bytes.starts_with(b"PMEMPOOLSET")
        || bytes.starts_with(b"[Flatpak Ref]")
        || bytes.starts_with(b"#\n# Automatically generated make config")
        || is_fits(bytes)
        || is_svg_by_magic(bytes)
        || is_key_or_armor(bytes)
        || is_ini_config(bytes)
        || is_spell_aff(bytes)
        || is_json(bytes)
}

/// Whether `file(1)` 5.47 names `bytes` `FITS image`: `SIMPLE  =` at offset 0
/// and two spaces at offset 89, where the second card's value indicator is
/// (`0 string SIMPLE\ \ =`, then `>89 ubeshort =0x2020`).
fn is_fits(bytes: &[u8]) -> bool {
    bytes.starts_with(b"SIMPLE  =") && bytes.get(89..91) == Some(b"  ")
}

/// Whether `file(1)` 5.47 names `bytes` `MIFF image data`: `id=imagemagick`
/// (case-insensitive) within the first 256 bytes, followed by a byte whose
/// `& 0xD5` is zero (white space). Its search has the `/b` flag, so it applies
/// to binary content only: a text MIFF header is `ASCII text`.
fn is_miff(bytes: &[u8]) -> bool {
    const MAGIC: &[u8] = b"id=imagemagick";
    if !is_binary_content(bytes) {
        return false;
    }
    (0..bytes.len().min(256)).any(|start| {
        bytes
            .get(start..start + MAGIC.len())
            .is_some_and(|word| word.eq_ignore_ascii_case(MAGIC))
            && bytes
                .get(start + MAGIC.len())
                .is_some_and(|&byte| byte & 0xD5 == 0)
    })
}

/// Whether the content is not text to `file(1)`: an ASCII control that is not
/// text (NUL included), or bytes that are not UTF-8.
fn is_binary_content(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&byte| byte < 0x80 && !is_ascii_text_byte(byte))
        || std::str::from_utf8(bytes).is_err()
}

/// Whether `file(1)` 5.47 names `bytes` an SVG by its magic: `<svg` at the
/// start; an XML declaration `<?xml version=` with a version number at offset
/// 14, and `<svg` searched from offset 19 within 4096 bytes; or `<!doctype svg`
/// (case-insensitive, any white space) within the first 4096 bytes.
fn is_svg_by_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"<svg") {
        return true;
    }
    if bytes.starts_with(b"<?xml version=") && has_version_number_at_14(bytes) {
        let end = bytes.len().min(19 + 4096);
        if bytes
            .get(19..end)
            .is_some_and(|rest| rest.windows(4).any(|w| w == b"<svg"))
        {
            return true;
        }
    }
    let window = &bytes[..bytes.len().min(4096)];
    doctype_svg(window)
}

/// Whether `file(1)`'s regex `['"\ \t]*[0-9.]+['"\ \t]*` matches at offset 14.
fn has_version_number_at_14(bytes: &[u8]) -> bool {
    let rest = &bytes[14..];
    let after_quotes = rest
        .iter()
        .position(|&byte| !matches!(byte, b'\'' | b'"' | b' ' | b'\t'))
        .unwrap_or(rest.len());
    rest.get(after_quotes)
        .is_some_and(|&byte| byte.is_ascii_digit() || byte == b'.')
}

/// Whether `<!doctype` (case-insensitive), at least one white space, and `svg`
/// (case-insensitive) occur in `window`.
fn doctype_svg(window: &[u8]) -> bool {
    const DOCTYPE: &[u8] = b"<!doctype";
    (0..window.len()).any(|start| {
        window
            .get(start..start + DOCTYPE.len())
            .is_some_and(|word| word.eq_ignore_ascii_case(DOCTYPE))
            && {
                let after = &window[start + DOCTYPE.len()..];
                let spaces = after
                    .iter()
                    .take_while(|byte| byte.is_ascii_whitespace())
                    .count();
                spaces > 0
                    && after
                        .get(spaces..spaces + 3)
                        .is_some_and(|word| word.eq_ignore_ascii_case(b"svg"))
            }
    })
}

/// Whether `file(1)` 5.47 names `bytes` `Git commit <hex>`: a `commit ` at the
/// start, with a lower-case hex digit among the next 40 bytes. Probed: `commit
/// a`, `commit abcdefg` (`Git commit abcdef`), and `commit foo` (`Git commit f`)
/// are all named so. Git log output (a `ChangeLog` from `git log`) is of this kind.
fn is_git_commit_log(bytes: &[u8]) -> bool {
    bytes.strip_prefix(b"commit ").is_some_and(|rest| {
        rest.iter()
            .take(40)
            .any(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Whether `file(1)` 5.47 names `bytes` Hewlett-Packard Graphics Language: a
/// file that starts `IN;` (probed: `IN;` then anything), or `SPECT` at offset 0
/// with a `BEGIN_DATA` line whose number starts with a digit, with a byte after
/// that digit, where `file(1)` searches (the first 8 KiB). Probed: `SPECT`
/// alone, or with `DESCRIPTOR`, is `ASCII text`. The Argyll colour profiles
/// (`*.sp`) are of the second kind.
fn is_hpgl(bytes: &[u8]) -> bool {
    const SEARCH_START: usize = 8192;
    const MARKER: &[u8] = b"BEGIN_DATA\n";
    if bytes.starts_with(b"IN;") {
        return true;
    }
    if !bytes.starts_with(b"SPECT") {
        return false;
    }
    (0..bytes.len().min(SEARCH_START)).any(|start| {
        bytes[start..].starts_with(MARKER)
            && bytes
                .get(start + MARKER.len())
                .is_some_and(u8::is_ascii_digit)
            && bytes.len() > start + MARKER.len() + 1
    })
}

/// Whether `file(1)` 5.47 names `bytes` `Perl script text executable` by its
/// `perl` magic, which is not text for lintian's `ASCII text` test.
///
/// Its `#!/usr/bin/env perl` and `#! /usr/bin/env perl` tests are prefixes at
/// offset 0. Its regex `^#!.*/bin/perl([[:space:]].*)*$` is searched over the
/// first [`REGEX_WINDOW`] bytes from offset 0 (with newline-anchored lines), so
/// a `#!` line anywhere in the window counts, after a `#!` at offset 0. A
/// `/bin/perl` must be followed by a newline, or by white space and a later
/// newline in the window: `#!/usr/bin/perl` at the end of a file without a
/// newline is `ASCII text`. Paths other than `/bin/perl` (`/opt/perl`,
/// `/usr/bin/perl5`, `/bin/env perl`) are `a ... script, ASCII text`, which is
/// text. `#!./perl` is `Perl5 module source`, which is text too.
fn is_perl_script(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"#!/usr/bin/env perl") || bytes.starts_with(b"#! /usr/bin/env perl") {
        return true;
    }
    bytes.starts_with(b"#!") && perl_interpreter_line(&bytes[..bytes.len().min(REGEX_WINDOW)])
}

/// The regex search window of `file(1)` 5.47 (`FILE_REGEX_MAX`).
const REGEX_WINDOW: usize = 8192;

/// Whether a line of `window` begins `#!`, has `/bin/perl` in it, and the text
/// after that is what `([[:space:]].*)*$` accepts: a newline, or a space
/// character and a newline later in the window. A carriage return is not a line
/// end for this search, so `#!/bin/sh\r#!/usr/bin/perl` is one line.
fn perl_interpreter_line(window: &[u8]) -> bool {
    const PERL: &[u8] = b"/bin/perl";
    let mut start = 0;
    while start < window.len() {
        let end = window[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(window.len(), |offset| start + offset);
        let line = &window[start..end];
        if line.starts_with(b"#!") {
            for index in (0..line.len()).filter(|&index| line[index..].starts_with(PERL)) {
                let after = start + index + PERL.len();
                let accepted = match window.get(after) {
                    Some(b'\n') => true,
                    Some(b' ' | b'\t' | b'\r' | 0x0b | 0x0c) => end < window.len(),
                    _ => false,
                };
                if accepted {
                    return true;
                }
            }
        }
        start = end + 1;
    }
    false
}

/// Whether a line within the first 8 KiB is `#define <name>_width <n>`, which
/// `file(1)` 5.47 names `xbm image` (an X bitmap). Probed: the line may follow
/// other `#define` lines, or a comment, as in the `doom.xpm` test fixtures; a
/// `#define` without `_width` is `C source`.
fn is_xbm(bytes: &[u8]) -> bool {
    let window = &bytes[..bytes.len().min(8192)];
    window.split(|&byte| byte == b'\n').any(|line| {
        line.strip_prefix(b"#define ").is_some_and(|rest| {
            let name_end = rest
                .iter()
                .position(u8::is_ascii_whitespace)
                .unwrap_or(rest.len());
            rest[..name_end].ends_with(b"_width") && rest.get(name_end) == Some(&b' ')
        })
    })
}

/// The PEM and PGP armour headers `file(1)` 5.47 names by magic (probed). The
/// other PEM labels, such as `X509 CERTIFICATE`, `TRUSTED CERTIFICATE` and
/// `PKCS7`, are `ASCII text`.
const ARMOR_HEADERS: [&[u8]; 11] = [
    b"-----BEGIN CERTIFICATE-----",
    b"-----BEGIN CERTIFICATE REQUEST-----",
    b"-----BEGIN PUBLIC KEY-----",
    b"-----BEGIN RSA PUBLIC KEY-----",
    b"-----BEGIN PRIVATE KEY-----",
    b"-----BEGIN RSA PRIVATE KEY-----",
    b"-----BEGIN DSA PRIVATE KEY-----",
    b"-----BEGIN EC PRIVATE KEY-----",
    b"-----BEGIN ENCRYPTED PRIVATE KEY-----",
    b"-----BEGIN OPENSSH PRIVATE KEY-----",
    b"-----BEGIN PGP ",
];

/// Whether `bytes` starts like an OpenSSH key or a PEM or PGP armour: the key
/// magics `file(1)` 5.47 names at offset 0 (`ssh-rsa` and `ssh-dss` followed by
/// a space, the ED25519 and ECDSA key types as a prefix, also of their
/// certificates, and the U2F keys), or one of [`ARMOR_HEADERS`].
fn is_key_or_armor(bytes: &[u8]) -> bool {
    const KEY_PREFIXES: [&[u8]; 6] = [
        b"ssh-ed25519",
        b"ecdsa-sha2-nistp256",
        b"ecdsa-sha2-nistp384",
        b"ecdsa-sha2-nistp521",
        b"sk-ssh-ed25519@openssh.com",
        b"sk-ecdsa-sha2-nistp256@openssh.com",
    ];
    bytes.starts_with(b"ssh-rsa ")
        || bytes.starts_with(b"ssh-dss ")
        || KEY_PREFIXES.iter().any(|prefix| bytes.starts_with(prefix))
        || ARMOR_HEADERS.iter().any(|header| bytes.starts_with(header))
}

/// Whether `body`, the bytes after a UTF-16 byte order mark, is text to
/// `file(1)` (`Unicode text, UTF-16, little-endian text` or big-endian): every
/// code point is non-ASCII or an ASCII text byte, and there are no unpaired
/// surrogates. Without the mark, UTF-16 is `data`.
fn utf16_is_text(body: &[u8], decode: fn([u8; 2]) -> u16) -> bool {
    let (pairs, _odd_byte) = body.as_chunks::<2>();
    let units = pairs.iter().map(|&pair| decode(pair));
    char::decode_utf16(units).all(|unit| {
        unit.is_ok_and(|character| !character.is_ascii() || is_ascii_text_byte(character as u8))
    })
}

/// Whether `bytes` is a JSON document to `file(1)` 5.47: a sequence of
/// top-level objects or arrays separated by white space (a single one is
/// `JSON text data`, several are `New Line Delimited JSON text data`). The
/// grammar is lenient as `file(1)` is: a trailing comma, a leading zero and a
/// control byte in a string are accepted. A scalar, a bare comma, or an
/// unquoted key is not JSON. File reads at most 7 MiB, so a longer file
/// is judged by its first 7 MiB, which is then incomplete.
fn is_json(bytes: &[u8]) -> bool {
    let mut scan = JsonScan {
        bytes: &bytes[..bytes.len().min(JSON_LIMIT)],
        pos: 0,
    };
    let mut kinds = Vec::new();
    loop {
        scan.skip_whitespace();
        let Some(first) = scan.peek() else { break };
        if !matches!(first, b'{' | b'[') || scan.value(1).is_none() {
            return false;
        }
        kinds.push(first);
    }
    match kinds.as_slice() {
        [] => false,
        [_] => true,
        // `file(1)` tells a line-delimited sequence apart by its first two
        // values, which must be of the same kind.
        [first, second, ..] => first == second,
    }
}

/// The largest JSON input `file(1)` 5.47 reads: 7 MiB.
const JSON_LIMIT: usize = 7 * 1024 * 1024;

/// The deepest nested array (251) and object (250) `file(1)` 5.47 accepts,
/// probed: one level more makes the document ASCII text.
const JSON_ARRAY_MAX_DEPTH: usize = 251;
const JSON_OBJECT_MAX_DEPTH: usize = 250;

/// A lenient JSON scanner over the bytes of a file (see [`is_json`]).
struct JsonScan<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl JsonScan<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        (self.peek()? == byte).then(|| self.pos += 1)
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    /// A value at `depth`, the number of containers around it plus one.
    fn value(&mut self, depth: usize) -> Option<()> {
        match self.peek()? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => self.string(),
            b'-' | b'0'..=b'9' => self.number(),
            b't' => self.literal(b"true"),
            b'f' => self.literal(b"false"),
            b'n' => self.literal(b"null"),
            _ => None,
        }
    }

    fn literal(&mut self, word: &[u8]) -> Option<()> {
        self.bytes[self.pos..]
            .starts_with(word)
            .then(|| self.pos += word.len())
    }

    fn array(&mut self, depth: usize) -> Option<()> {
        if depth > JSON_ARRAY_MAX_DEPTH {
            return None;
        }
        self.eat(b'[')?;
        self.skip_whitespace();
        if self.eat(b']').is_some() {
            return Some(());
        }
        loop {
            self.value(depth + 1)?;
            self.skip_whitespace();
            if self.eat(b',').is_some() {
                self.skip_whitespace();
                if self.eat(b']').is_some() {
                    return Some(());
                }
            } else {
                return self.eat(b']');
            }
        }
    }

    fn object(&mut self, depth: usize) -> Option<()> {
        if depth > JSON_OBJECT_MAX_DEPTH {
            return None;
        }
        self.eat(b'{')?;
        self.skip_whitespace();
        if self.eat(b'}').is_some() {
            return Some(());
        }
        loop {
            self.string()?;
            self.skip_whitespace();
            self.eat(b':')?;
            self.skip_whitespace();
            self.value(depth + 1)?;
            self.skip_whitespace();
            if self.eat(b',').is_some() {
                self.skip_whitespace();
                if self.eat(b'}').is_some() {
                    return Some(());
                }
            } else {
                return self.eat(b'}');
            }
        }
    }

    fn string(&mut self) -> Option<()> {
        self.eat(b'"')?;
        loop {
            match self.peek()? {
                b'"' => {
                    self.pos += 1;
                    return Some(());
                }
                b'\\' => {
                    self.pos += 1;
                    match self.peek()? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.pos += 1,
                        b'u' => {
                            self.pos += 1;
                            for _ in 0..4 {
                                if !self.peek()?.is_ascii_hexdigit() {
                                    return None;
                                }
                                self.pos += 1;
                            }
                        }
                        _ => return None,
                    }
                }
                _ => self.pos += 1,
            }
        }
    }

    fn number(&mut self) -> Option<()> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        self.digits()?;
        if self.peek() == Some(b'.') {
            self.pos += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            self.digits()?;
        }
        Some(())
    }

    fn digits(&mut self) -> Option<()> {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        (self.pos > start).then_some(())
    }
}

/// The window `file(1)` 5.47 reads for a `search` or `regex` test: its regex
/// searches stop at 8192 bytes (`regex_max`), and the magic fragments of
/// [`magic_fragment_description`] look no further than 2 KiB into a file.
pub(crate) const MAGIC_WINDOW: usize = 8192;

/// The bytes a `regex` test searches from `base`: `range` of them (to the end
/// when `range` is 0), at most 8192. `file(1)` drops the last of them and stops
/// at a NUL, since it copies the region into a C string with a terminator.
fn regex_haystack(bytes: &[u8], base: usize, range: usize) -> &[u8] {
    let Some(rest) = bytes.get(base..) else {
        return &[];
    };
    let count = if range == 0 {
        rest.len()
    } else {
        range.min(rest.len())
    };
    let body = &rest[..count.min(MAGIC_WINDOW).saturating_sub(1)];
    let end = body
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(body.len());
    &body[..end]
}

/// A `regex` test from `base` over [`regex_haystack`]: the end of its leftmost
/// match, when the pattern matches.
fn magic_regex(
    bytes: &[u8],
    base: usize,
    range: usize,
    pattern: &regex::bytes::Regex,
) -> Option<usize> {
    let haystack = regex_haystack(bytes, base, range);
    pattern.find(haystack).map(|found| base + found.end())
}

/// A `search/N` test for `needle` from `base`, as `file(1)` 5.47 runs a
/// case-sensitive one: the first occurrence that starts at most `range` bytes
/// past `base`. Returns the absolute offset of the occurrence.
fn magic_search(bytes: &[u8], base: usize, range: usize, needle: &[u8]) -> Option<usize> {
    let rest = bytes.get(base..)?;
    (0..=range.min(rest.len()))
        .find(|&at| rest[at..].starts_with(needle))
        .map(|at| base + at)
}

/// A `string` test at `base` with the value `value`, its `/c` flag folding ASCII
/// case. `not` is the `!` operator, which matches when the value differs. A value
/// past the end of the file differs from it.
fn magic_string_is(bytes: &[u8], base: usize, value: &[u8], fold: bool, not: bool) -> bool {
    let equal = bytes.get(base..base + value.len()).is_some_and(|word| {
        if fold {
            word.eq_ignore_ascii_case(value)
        } else {
            word == value
        }
    });
    equal != not
}

// The `regex` tests of the `ini-file` rules of Magdir/windows. `file(1)` compiles
// them with `REG_NEWLINE`, so `^` is the start of the search region or of a line
// (the magic writes it as `\^`), and they are case-sensitive.
macro_rules! magic_regex_static {
    ($name:ident = $pattern:literal) => {
        static $name: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
            regex::bytes::Regex::new(concat!("(?m)", $pattern)).expect("valid magic regex")
        });
    };
}

magic_regex_static!(INI_AUTORUN = r"^autorun");
magic_regex_static!(INI_VERSION_STRINGS = r"^(version|strings)]");
magic_regex_static!(INI_WINSOCK_OEMCPL = r"^(WinsockCRCList|OEMCPL)]");
magic_regex_static!(INI_SHELL_CLASS_INFO = r"^(\.ShellClassInfo|DeleteOnCopy|LocalizedFileNames)]");
magic_regex_static!(INI_CONTROL = r"^don't load]");
magic_regex_static!(INI_PROTOCOL = r"^(ndishlp\$|protman\$|NETBEUI\$)]");
magic_regex_static!(INI_WIN_INI = r"^(windows|Compatibility|embedding)]");
magic_regex_static!(INI_SYSTEM_INI = r"^(boot|386enh|drivers)]");
magic_regex_static!(INI_IOS_INI = r"^SafeList]");
magic_regex_static!(INI_BOOT_INI = r"^boot loader]");
magic_regex_static!(INI_CONFIG_SYS = r"^menu]");
magic_regex_static!(INI_MSDOS_SYS = r"^Paths]\r\n");
magic_regex_static!(INI_HHP = r"^options]\r\n");
magic_regex_static!(INI_CODEPAGE = r"^Windows (Latin|Cyrillic)");
magic_regex_static!(INI_SHELL_COMMAND = r"^Shell]\r\n");
magic_regex_static!(INI_VIA_SCF = r"^SCF]\r\n");
magic_regex_static!(INI_LANGUAGES = r"^Languages]");
magic_regex_static!(INI_TAGINFO = r"^TagInfo]");
magic_regex_static!(INI_GENERIC_HEADER = r"^([A-Za-z0-9_() ]+)][\r\n]");

/// The descriptions of `file(1)` 5.47's `ini-file` rules (Magdir/windows, the
/// `name ini-file` entry), from the first `[` in the file: whether one of them
/// names `bytes`. `Generic INItialization configuration`, `Windows setup
/// INFormation` and the other Windows `.INI`, `.INF` and `.CFG` names all come
/// from here, and each of them is not text to lintian.
///
/// The rules run in order. A `[` at offset 0 is the first bracket, and each
/// `regex` or `string` below is tested from just after it. Siblings are all
/// tried; a `default` runs only when no sibling before it matched.
fn ini_file_described(bytes: &[u8]) -> bool {
    let Some(first) = magic_search(bytes, 0, MAGIC_WINDOW, b"[") else {
        return false;
    };
    let at = first + 1;
    let mut described = false;
    let mut matched = false;

    // `^autorun` has two children, `=]\r\n[` and `!]\r\n[`, and one of them
    // always matches: `Total commander directory treeinfo.wc` or `Microsoft
    // Windows Autorun file`.
    if magic_regex(bytes, at, 0, &INI_AUTORUN).is_some() {
        matched = true;
        described = true;
    }

    let named_sections: [(&regex::bytes::Regex, usize); 17] = [
        (&INI_VERSION_STRINGS, 0),
        (&INI_WINSOCK_OEMCPL, 0),
        (&INI_SHELL_CLASS_INFO, 1024),
        (&INI_CONTROL, 0),
        (&INI_PROTOCOL, 0),
        (&INI_WIN_INI, 0),
        (&INI_SYSTEM_INI, 0),
        (&INI_IOS_INI, 0),
        (&INI_BOOT_INI, 0),
        (&INI_CONFIG_SYS, 0),
        (&INI_MSDOS_SYS, 0),
        (&INI_HHP, 0),
        (&INI_CODEPAGE, 0),
        (&INI_SHELL_COMMAND, 0),
        (&INI_VIA_SCF, 0),
        (&INI_LANGUAGES, 0),
        (&INI_TAGINFO, 0),
    ];
    for (pattern, range) in named_sections {
        if magic_regex(bytes, at, range, pattern).is_some() {
            matched = true;
            described = true;
        }
    }
    for literal in [&b"Flatpak Ref]"[..], &b"CloneCD]"[..]] {
        if magic_string_is(bytes, at, literal, false, false) {
            matched = true;
            described = true;
        }
    }

    // `default x`, which holds only when no sibling matched: the next `[` starts
    // a section header, and its first word decides.
    let second = if matched {
        None
    } else {
        magic_search(bytes, at, MAGIC_WINDOW, b"[")
    };
    if let Some(second) = second {
        let inside = second + 1;
        let mut section_matched = false;
        if magic_string_is(bytes, inside, b"version", true, false) {
            section_matched = true;
            described = true;
        }
        if magic_string_is(bytes, inside, b"FileExplorer]", false, false) {
            section_matched = true;
            described = true;
        }
        // Another `default`, then a byte, then the header line that the byte
        // starts: `Generic INItialization configuration`.
        if !section_matched
            && inside < bytes.len()
            && magic_regex(bytes, inside, 0, &INI_GENERIC_HEADER).is_some()
        {
            described = true;
        }
    }
    described
}

/// Whether `file(1)` 5.47 names `bytes` by its `ini-file` rules, which are not
/// `ASCII text` (see [`ini_file_described`]). The rules are reached from a
/// first byte of `[`, a `;` comment (unless the text has an `END CATEGORY`
/// policy template within 3548 bytes of it), or a CRLF line end.
pub(crate) fn is_ini_config(bytes: &[u8]) -> bool {
    match bytes {
        [b'[', ..] => ini_file_described(bytes),
        [b';', ..] => {
            magic_search(bytes, 1, 3548, b"END CATEGORY").is_none() && ini_file_described(bytes)
        }
        [b'\r', b'\n', ..] => ini_file_described(bytes),
        _ => false,
    }
}

/// Whether `file(1)` 5.47 names `bytes` by its `spell-aff` rules (Magdir/ispell):
/// an Ispell, MySpell or Hunspell affix file, described as `affix definition`.
/// Each entry point below is one of the `use spell-aff` calls there, with its
/// condition. A file of three bytes or more is described (`>1 ubeshort`).
pub(crate) fn is_spell_aff(bytes: &[u8]) -> bool {
    if bytes.len() < 3 {
        return false;
    }
    match bytes {
        [b'#', ..] => match magic_search(bytes, 0, 60459, b"SET ") {
            // A `SET` with a character set after it. Without one, the
            // `default` branch below does not run.
            Some(at) => [&b"UTF-8"[..], b"ISO8859-", b"ISCII-"]
                .iter()
                .any(|charset| magic_string_is(bytes, at + 4, charset, false, false)),
            // `SFX `, or else the Ispell `defstringtype`, or else `suffixes` and a
            // newline.
            None => {
                magic_search(bytes, 0, 164, b"SFX ").is_some()
                    || magic_search(bytes, 0, 8251, b"defstringtype").is_some()
                    || magic_search(bytes, 0, 3233, b"suffixes\n").is_some()
            }
        },
        // A comment after a line feed, with `defstringtype` within 3118 bytes.
        [0x0a, b'#', ..] => magic_search(bytes, 2, 3118, b"defstringtype").is_some(),
        // A byte order mark, then `SET ` within 9883 bytes.
        [0xef, 0xbb, 0xbf, ..] => magic_search(bytes, 3, 9883, b"SET ").is_some(),
        // `FLAG` followed by a space or a tab.
        [b'F', b'L', b'A', b'G', b' ' | b'\t', ..] => true,
        [b'S', b'E', b'T', b' ', ..] => true,
        [b'L', b'A', b'N', b'G', b' ', ..] => true,
        // `AF ` and a flag vector alias count, a digit anywhere after it.
        [b'A', b'F', b' ', ..] => regex_haystack(bytes, 3, 0).iter().any(u8::is_ascii_digit),
        _ => false,
    }
}

/// The bytes of a `string` test with no value (`x`) at `base`, as `file(1)`
/// copies them: up to 127 bytes, cut at a carriage return, a line feed or a
/// NUL. `None` when `base` is past the end of the file.
fn magic_string_line(bytes: &[u8], base: usize) -> Option<&[u8]> {
    let rest = bytes.get(base..)?;
    let window = &rest[..rest.len().min(127)];
    let end = window
        .iter()
        .position(|&byte| matches!(byte, b'\r' | b'\n' | 0))
        .unwrap_or(window.len());
    Some(&window[..end])
}

/// `file(1)`'s printable form of a string: printable ASCII as it is, and every
/// other byte, a tab included, as an octal escape (`a\011b`).
fn file_printable(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&byte| match byte {
            0x20..=0x7e => char::from(byte).to_string(),
            _ => format!("\\{byte:03o}"),
        })
        .collect()
}

/// The description `file(1)` 5.47 gives `bytes` by its magic fragment rules
/// (Magdir/magic, `name magic-fragment`), or `None` when none of its entry points
/// match. The fragment is a magic file, a script or a comment that starts with
/// `#`, or with a line feed and then `#`, and it quotes its first five lines,
/// which lintian's Tags then match as part of the description.
///
/// The entry points are `use magic-fragment` calls behind `--------` at offset 4
/// (or a `$File`, `file(1)` or `!:mime` search near the start) and behind a
/// `regex\t`, `string\t` or `short\t` search when there is no dashed line.
pub(crate) fn magic_fragment_description(bytes: &[u8]) -> Option<String> {
    let dashed = bytes.get(4..12) == Some(b"--------");
    let used = match bytes.first()? {
        b'#' if dashed => magic_search(bytes, 12, 180, b"(1)").is_some(),
        b'#' => {
            magic_search(bytes, 1, 112, b"regex\t").is_some()
                || magic_search(bytes, 1, 471, b"string\t").is_some()
                || magic_search(bytes, 1, 1716, b"short\t").is_some()
        }
        b'\n' if dashed => {
            magic_search(bytes, 1, 128, b"$File").is_some()
                || magic_search(bytes, 1, 180, b"file(1)").is_some()
                || magic_search(bytes, 1, 1024, b"!:mime").is_some()
        }
        b'\n' => magic_search(bytes, 1, 581, b"!:mime").is_some(),
        _ => false,
    };
    if !used {
        return None;
    }

    // Five lines from the start, or four after a line feed, each one byte
    // past the end of the last (the `&1` offsets skip the line end).
    let (mut at, ordinals): (usize, &[&str]) = if bytes[0] == b'\n' {
        (1, &["2nd", "3rd", "4th", "5th"])
    } else {
        (0, &["1st", "2nd", "3rd", "4th", "5th"])
    };
    let mut description = String::from("magic text fragment for file(1) cmd");
    for ordinal in ordinals {
        let Some(line) = magic_string_line(bytes, at) else {
            break;
        };
        description.push_str(&format!(", {ordinal} line \"{}\"", file_printable(line)));
        at += line.len() + 1;
    }
    Some(description)
}

/// The text lintian's `(ASCII|Unicode) text` finds in a `file(1)` description,
/// with the kind it reads as: `ASCII text` or `Unicode text`, which magic
/// fragments quote in their lines.
fn description_text_kind(description: &str) -> Option<TextKind> {
    if description.contains("ASCII text") {
        Some(TextKind::Ascii)
    } else if description.contains("Unicode text") {
        Some(TextKind::Unicode)
    } else {
        None
    }
}

/// `/* XPM */` text with a `static` declaration in its first 8 KiB. The header
/// alone is `ASCII text` to `file(1)` 5.47; the declaration makes it `X pixmap
/// image text` (probed).
fn is_xpm(bytes: &[u8]) -> bool {
    bytes.starts_with(b"/* XPM */")
        && bytes[..bytes.len().min(8192)]
            .windows(7)
            .any(|window| window == b"static ")
}

/// An XML or SVG document with `<svg` within its first 8 KiB, after an optional
/// UTF-8 byte order mark. Looser than `file(1)`; see LN1395.
fn is_svg(bytes: &[u8]) -> bool {
    let body = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let trimmed = body.trim_ascii_start();
    let xml_or_svg = trimmed.starts_with(b"<?xml")
        || trimmed.starts_with(b"<svg")
        || trimmed.starts_with(b"<!DOCTYPE svg");
    let head = &body[..body.len().min(8192)];
    xml_or_svg && head.windows(4).any(|window| window == b"<svg")
}

/// `BM` and a little-endian DIB header size that a Windows or OS/2 bitmap has
/// at offset 14.
fn is_bmp(bytes: &[u8]) -> bool {
    const DIB_HEADER_SIZES: [u32; 8] = [12, 16, 40, 52, 56, 64, 108, 124];
    if !bytes.starts_with(b"BM") || bytes.len() < 18 {
        return false;
    }
    let size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    DIB_HEADER_SIZES.contains(&size)
}

/// The major version of a `MATLAB x.y MAT-file` header within its first 128
/// bytes.
fn matlab_major(bytes: &[u8]) -> Option<u32> {
    let rest = bytes.strip_prefix(b"MATLAB ")?;
    let header = &rest[..rest.len().min(128)];
    if !header.windows(8).any(|window| window == b"MAT-file") {
        return None;
    }
    let digits: Vec<u8> = header
        .iter()
        .copied()
        .take_while(u8::is_ascii_digit)
        .collect();
    std::str::from_utf8(&digits).ok()?.parse().ok()
}

/// The size of a tar header block, `RECORDSIZE` in `file(1)`'s `is_tar.c`.
pub(crate) const TAR_BLOCK: usize = 512;

/// Whether `file(1)` 5.47 names `bytes` a tar archive, by either test that
/// precedes the MS-DOS `MZ` test: the header checksum of `is_tar.c`, which
/// `file(1)` runs before its magic database, and the V7 header test of
/// `magic/Magdir/archive` (see [`is_v7_tar_header`]), whose root has strength
/// 55 against the MS-DOS `MZ` root's 50. An ELF file is not named a tar
/// archive by the V7 test: its magic has strength 70.
pub(crate) fn is_tar_archive(bytes: &[u8]) -> bool {
    is_tar_checksum(bytes) || (!bytes.starts_with(b"\x7fELF") && is_v7_tar_header(bytes))
}

/// `is_tar` of `is_tar.c`: the first 512 bytes are a tar header whose checksum
/// field holds the sum of the header's bytes with the field counted as blanks.
/// A header whose name ends in `/gpkg-1` (a Gentoo GLEP 78 binary package) is
/// left to the magic rules.
fn is_tar_checksum(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(..TAR_BLOCK) else {
        return false;
    };
    let name = &header[..100];
    if let Some(nul) = name.iter().position(|&byte| byte == 0)
        && nul >= 8
        && &name[nul - 7..nul] == b"/gpkg-1"
    {
        return false;
    }
    let Some(recorded) = tar_octal(&header[148..156]) else {
        return false;
    };
    let mut sum: i64 = header.iter().map(|&byte| i64::from(byte)).sum();
    // `char` is signed in `is_tar.c`, so the subtracted bytes are too.
    for &byte in &header[148..156] {
        sum -= i64::from(byte as i8);
    }
    sum += i64::from(b' ') * 8;
    sum == recorded
}

/// `from_oct` of `is_tar.c`: the octal value of a header field after its
/// leading blanks, which ends at a NUL or a blank. `None` where the C code
/// returns -1 (an all-blank field, or a digit run followed by another byte).
fn tar_octal(field: &[u8]) -> Option<i64> {
    fn is_c_space(byte: u8) -> bool {
        matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
    }
    let mut pos = 0;
    while pos < field.len() && is_c_space(field[pos]) {
        pos += 1;
    }
    if pos == field.len() && !field.is_empty() {
        return None;
    }
    let mut value = 0i64;
    while pos < field.len() && (b'0'..=b'7').contains(&field[pos]) {
        value = value * 8 + i64::from(field[pos] - b'0');
        pos += 1;
    }
    match field.get(pos) {
        Some(&byte) if byte != 0 && !is_c_space(byte) => None,
        _ => Some(value),
    }
}

/// The V7 header test of `magic/Magdir/archive`: a 512-byte block whose root
/// is an `MZ`-like pair (`beshort` within `0x1F00..0xFCFD`) with a NUL quad at
/// offset 500, a NUL-masked word at 508, and the mode, checksum and
/// checksum-end bytes of a tar header (`ubyte&0xC8 = 0` at 100 and 101,
/// `ubyte&0xDF = 0` at 155, `ubyte&0xEF = 0x20` at 148). Its children all end
/// in a tar description, so the test names the block a tar archive; the
/// specific sub-formats (`tar-cbt`, `tar-ova`, `tar-avm`, `tar-webmin`,
/// `tar-nvram`) are not told apart here.
fn is_v7_tar_header(bytes: &[u8]) -> bool {
    let Some(block) = bytes.get(..TAR_BLOCK) else {
        return false;
    };
    let head = u16::from_be_bytes([block[0], block[1]]);
    if head <= 0x1F00 || head >= 0xFCFD || block[500..508] != [0; 8] {
        return false;
    }
    let word = u32::from_be_bytes([block[508], block[509], block[510], block[511]]);
    word & 0x8B9E_8DFF == 0
        && block[100] & 0xC8 == 0
        && block[101] & 0xC8 == 0
        && block[155] & 0xDF == 0
        && block[148] & 0xEF == 0x20
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_the_raster_formats() {
        assert_eq!(
            ContentType::sniff(b"\x89PNG\r\n\x1a\nrest"),
            Some(ContentType::Png)
        );
        assert_eq!(
            ContentType::sniff(b"\xff\xd8\xffrest"),
            Some(ContentType::Jpeg)
        );
        assert_eq!(ContentType::sniff(b"GIF89a rest"), Some(ContentType::Gif));
        assert_eq!(ContentType::sniff(b"II*\0rest"), Some(ContentType::Tiff));
        assert_eq!(
            ContentType::sniff(b"/* XPM */\nstatic char *x[] = {\n"),
            Some(ContentType::Xpm)
        );
        // The header alone is ASCII text to file(1).
        assert_eq!(ContentType::sniff(b"/* XPM */\nx\n"), None);
        assert_eq!(
            ContentType::sniff(b"P4\n# c\n8 1\n\x00"),
            Some(ContentType::Netpbm)
        );
        assert_eq!(
            ContentType::sniff(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
            Some(ContentType::Svg)
        );
    }

    #[test]
    fn sniffs_bmp_by_its_dib_header() {
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&[0; 12]);
        bmp.extend_from_slice(&40u32.to_le_bytes());
        assert_eq!(ContentType::sniff(&bmp), Some(ContentType::Bmp));

        // Text that starts with `BM` is not a bitmap.
        assert_eq!(
            ContentType::sniff(b"BMW is a car maker, not a bitmap"),
            None
        );
        assert_eq!(ContentType::sniff(b"BM"), None);
    }

    #[test]
    fn sniffs_pdf_and_postscript() {
        assert_eq!(ContentType::sniff(b"%PDF-1.3\n"), Some(ContentType::Pdf));
        assert_eq!(
            ContentType::sniff(b"%!PS-Adobe-3.0 EPSF-3.0\n"),
            Some(ContentType::PostScript)
        );
        assert_eq!(
            ContentType::sniff(b"%!FontType1-1.0\n"),
            Some(ContentType::PostScript)
        );
    }

    #[test]
    fn sniffs_matlab_mat_files_with_their_major_version() {
        let mut v5 = b"MATLAB 5.0 MAT-file, Platform: GLNX86".to_vec();
        v5.resize(128, b' ');
        assert_eq!(
            ContentType::sniff(&v5),
            Some(ContentType::Matlab { major: 5 })
        );
        assert_eq!(
            ContentType::sniff(b"MATLAB 7.3 MAT-file, HDF5"),
            Some(ContentType::Matlab { major: 7 })
        );
        assert_eq!(ContentType::sniff(b"MATLAB script text"), None);
    }

    #[test]
    fn type_1_font_headers_and_pfb_segments() {
        assert!(is_type1_font(b"%!PS-AdobeFont-1.0: X\n"));
        assert!(is_type1_font(b"%!FontType1-1.0\n"));
        assert!(!is_type1_font(b"%!PS-Adobe-3.0 EPSF-3.0\n"));
        assert!(is_type1_font(&[
            0x80, 0x01, 2, 0, 0, 0, b'%', b'!', b'P', b'S'
        ]));
        assert!(!is_type1_font(&[0x80, 0x01, 2, 0, 0, 0, b'h', b'i']));
        assert!(!is_type1_font(&[0x80, 0x01]));
    }

    #[test]
    fn plain_text_and_empty_input_have_no_type() {
        assert_eq!(ContentType::sniff(b"plain text"), None);
        assert_eq!(ContentType::sniff(b""), None);
    }

    #[test]
    fn section_files_are_generic_ini_not_ascii_text() {
        // A unit file: a second section header after the first makes file(1)
        // say generic INI configuration.
        assert!(is_ini_config(
            b"[Unit]\nDescription=x\n\n[Service]\nExecStart=/bin/true\n"
        ));
        // Only one section header: file(1) says ASCII text.
        assert!(!is_ini_config(b"[Service]\nExecStart=/bin/true\n"));
        assert!(!is_ini_config(b"# comment\n[A]\nk=v\n[B]\nk=v\n"));
        assert!(!is_ascii_text(
            b"[Unit]\nDescription=x\n\n[Service]\nExecStart=/bin/true\n"
        ));
        assert!(is_ascii_text(b"[Service]\nExecStart=/bin/true\n"));
        assert!(is_ascii_text(b"plain text\n"));
        assert!(!is_ascii_text(b""));
        assert!(!is_ascii_text(b"caf\xc3\xa9\n"));
        assert!(!is_ascii_text(b"\x7fELF"));
    }

    /// Generated ASCII texts whose `file(1)` description is checked against
    /// [`is_ini_config`] and [`is_ascii_text`]. They avoid the starts that
    /// other magic claims first (`[]`, `[1,` JSON, `#!`, `<`).
    fn ini_fixtures() -> Vec<Vec<u8>> {
        let mut fixtures: Vec<Vec<u8>> = family_fixtures();
        fixtures.extend(
            [
                // Section files: the second header decides.
                "[Unit]\nDescription=x\n\n[Service]\nExecStart=/bin/true\n",
                "[Unit]\nDescription=x\n[Service]\nExecStart=a\n",
                "[Unit]\n\n[Service]\nExecStart=/bin/true\n",
                "[A]\nk=v\n[B]\nk=v\n",
                "[A]\n[B]\nk=v\n",
                "[A]\n\n[B]\n\n",
                "[A]\n\n[B]\nxyz\n",
                "[A]\n\n[B]\n[C]\n",
                "[A]\nk=v\n[B]\nk=v",
                "[A]\nk=v\n[B]\r\nk=v\r\n",
                "[A]\nk=v\n[B]\r\n",
                "[A]\nk=v\n[B]\n",
                "[A]\r\nk=v\r\n[B]\r\nk=v\r\n",
                "[A]\nk=v\n[B]\rk=v\n",
                "[A]\nk=v\n[B]\tx\n",
                "[A]\nk=v\n[B] x\nk=v\n",
                "[A]\nk=v\n[B]  \nk=v\n",
                "[A]\nk=v\n[B]x\nk=v\n",
                "[A]\nk=v\nx[B]\nk=v\n",
                "[A]\nk=v\n  [B]\nk=v\n",
                "[A]\nk=v\n\t[B]\nk=v\n",
                "[A B]\nk=v\n[B C]\nk=v\n",
                "[A]\nk=v\n[B_C]\nk=v\n",
                "[A]\nk=v\n[B(C)]\nk=v\n",
                "[A]\nk=v\n[0]\nk=v\n",
                "[A]\nk=v\n[]\nk=v\n",
                "[A]\nk=v\n[B.C]\nk=v\n",
                "[A]\nk=v\n[B-C]\nk=v\n",
                "[A]\nk=v\n[B:C]\nk=v\n",
                "[A]\nk=v\n[B/C]\nk=v\n",
                "[A]\nk=v\n[B[C]]\nk=v\n",
                "[A]\nk=v\n[B\nk=v\n",
                "[A.B]\nk=v\n[B]\nk=v\n",
                "[A-B]\nk=v\n[B]\nk=v\n",
                "[]\nk=v\n[B]\nk=v\n",
                "[Service]\nExecStart=/bin/true\n",
                "[Service]\n",
                "[Service]",
                "[Section]\nkey=value\n\n",
                "[Service]\n\nk=v\n",
                "[A] x\nk=v\n[B]\nk=v\n",
                "[A]=v\nk=v\n[B]\nk=v\n",
                "[A]\t\nk=v\n[B]\nk=v\n",
                "[\nk=v\n[B]\nk=v\n",
                "[[A]\nk=v\n[B]\nk=v\n",
                "[A]\nk=v\n[B]\nk=v\n[\n",
                "[A]\nk=v\n[B]\nk=v\n[Z]x\n",
                "[x\n[y]z\n[Service]\nk=v\n",
                "[x\n#[\n[Service]\nk=v\n",
                "[A][\nk=v\n[B]\nk=v\n",
                "[x\nx[y]\n[Service]\nk=v\n",
                "[x\n[]\n[Service]\nk=v\n",
                "[x\n\n[B]\nk=v\n",
                // Other first bytes: no generic INI.
                "x=1\n[A]\nk=v\n[B]\nk=v\n",
                "#[A]\nk=v\n[B]\nk=v\n",
                "# x\n[A]\nk=v\n[B]\nk=v\n",
                "hello\n[A]\nk=v\n[B]\nk=v\n",
                "\n[A]\nk=v\n[B]\nk=v\n",
                "  ;[A]\nk=v\n[B]\nk=v\n",
                "]\n[A]\nk=v\n[B]\nk=v\n",
                "=[A]\nk=v\n[B]\nk=v\n",
                "[A]\nk=v\n\n[B]",
                // A `;` text: the second `[` anywhere decides, even in a comment.
                ";c\n[x] junk\n[A]\nk=v\n[B]\nk=v\n",
                ";c\n; [note]\n[A]\nk=v\n[B]\nk=v\n",
                ";c\n[see here\n[A]\nk=v\n[B]\nk=v\n",
                ";c\n; - the [Top] section\n[A]\nk=v\n[B]\nk=v\n",
                ";c\n[A]\n; - the [Top] section\nk=v\n[B]\nk=v\n",
                ";c\n[A] x\n[B]\nk=v\n",
                ";c\n[A]\n; x\n[B]\nk=v\n",
                ";c\n[A]\nk=v\n",
                ";c\n[A]\n[B]\n",
                ";c\n[A]\n[B]\nk=v",
                "[A]\n; [note]\n[B]\nk=v\n",
                // Plain text, and the usual text controls.
                "plain text\n",
                "a=1\nb=2\n",
                "ab\n",
                "a",
                "[A]",
                "[A]\nk=v\x1b\n",
                "[A]\nk=v\x08\n",
                "[A]\nk=v\x0b\n",
                "[A]\nk=v\x0c\n",
                "[A]\nk=\x01\n[B]\nk=v\n",
                "[A]\nk=v\x00\n[B]\nk=v\n",
                "[A]\nk=\x7f\n[B]\nk=v\n",
                "[A]\nk=v\n[B]\nk=v\x7f\n",
                "[A]\nk=v\n[B]\nk=v\n\x7f",
            ]
            .into_iter()
            .map(|text| text.as_bytes().to_vec())
            .collect::<Vec<Vec<u8>>>(),
        );
        // The search window: the header's `[` must start at or before byte 8193.
        for start in [8190, 8192, 8193, 8194, 8200] {
            let mut bytes = b"[A]\n".to_vec();
            while bytes.len() + 4 <= start {
                bytes.extend_from_slice(b"k=v\n");
            }
            bytes.resize(start, b'x');
            bytes.extend_from_slice(b"[B]\nk=v\n");
            fixtures.push(bytes);
        }
        fixtures
    }

    /// Whether the host `file(1)` is 5.47 or newer. Older releases describe
    /// some fixtures differently (no INI detection before 5.44, and `\x1a`
    /// reads as `data`), so the differential tests need at least the version
    /// lintian ran with. CI's ubuntu-latest ships 5.45.
    fn host_file_is_recent_enough() -> bool {
        let Ok(output) = std::process::Command::new("file").arg("--version").output() else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let version: Vec<u32> = stdout
            .lines()
            .next()
            .and_then(|line| line.trim().strip_prefix("file-"))
            .map(|version| {
                version
                    .split('.')
                    .map_while(|part| part.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        version >= vec![5, 47]
    }

    /// `file -b` over the fixtures, one description per fixture, or `None` when
    /// `file(1)` is not installed or older than 5.47.
    fn file_descriptions(fixtures: &[Vec<u8>]) -> Option<Vec<String>> {
        if !host_file_is_recent_enough() {
            return None;
        }
        let dir = tempfile::tempdir().ok()?;
        let paths: Vec<_> = fixtures
            .iter()
            .enumerate()
            .map(|(index, bytes)| {
                let path = dir.path().join(format!("fixture-{index}"));
                std::fs::write(&path, bytes).expect("write fixture");
                path
            })
            .collect();
        let output = std::process::Command::new("file")
            .arg("-b")
            .arg("--")
            .args(&paths)
            .output()
            .ok()?;
        assert!(output.status.success(), "file -b failed");
        let lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(lines.len(), fixtures.len(), "one description per fixture");
        Some(lines)
    }

    /// A tar header block of 512 bytes, `MZ`-prefixed when `name` says so, with
    /// the mode and checksum fields of a V7 header and no checksum value.
    fn v7_block(name: &[u8]) -> Vec<u8> {
        let mut block = vec![0u8; TAR_BLOCK];
        block[..name.len()].copy_from_slice(name);
        block[100..108].copy_from_slice(b"0000644\0");
        block[108..116].copy_from_slice(b"0000000\0");
        block[116..124].copy_from_slice(b"0000000\0");
        block[124..136].copy_from_slice(b"00000000000\0");
        block[136..148].copy_from_slice(b"00000000000\0");
        block[148..156].copy_from_slice(b"0000000\0");
        block
    }

    /// The same block with its checksum field written as `is_tar.c` reads it:
    /// the sum of the bytes with the field counted as blanks, octal, NUL, blank.
    fn with_checksum(mut block: Vec<u8>) -> Vec<u8> {
        block[148..156].copy_from_slice(b"        ");
        let sum: u32 = block.iter().map(|&byte| u32::from(byte)).sum();
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        block
    }

    #[test]
    fn tar_archives_agree_with_file_on_generated_fixtures() {
        let mut fixtures = vec![
            v7_block(b"MZ"),
            v7_block(b"hello.txt"),
            with_checksum(v7_block(b"MZ")),
            with_checksum(v7_block(b"hello.txt")),
            v7_block(b"MZ")[..511].to_vec(),
        ];
        let mut not_tar = v7_block(b"MZ");
        not_tar[500] = 1;
        fixtures.push(not_tar);
        let mut elf = v7_block(b"\x7fELF");
        elf[4] = 2;
        fixtures.push(elf);
        let Some(descriptions) = file_descriptions(&fixtures) else {
            eprintln!("file(1) 5.47 or newer is not installed; skipping the differential test");
            return;
        };
        for (bytes, description) in fixtures.iter().zip(&descriptions) {
            assert_eq!(
                is_tar_archive(bytes),
                description.contains("tar archive"),
                "tar for {:?}: file says {description:?}",
                String::from_utf8_lossy(&bytes[..bytes.len().min(8)])
            );
        }
    }

    #[test]
    fn ini_and_ascii_text_agree_with_file_on_generated_fixtures() {
        let fixtures = ini_fixtures();
        let Some(descriptions) = file_descriptions(&fixtures) else {
            eprintln!("file(1) 5.47 or newer is not installed; skipping the differential test");
            return;
        };
        for (bytes, description) in fixtures.iter().zip(&descriptions) {
            // The descriptions of the `ini-file` rules (Magdir/windows).
            const INI_NAMES: [&str; 22] = [
                "Generic INItialization configuration",
                "Windows setup INFormation",
                "Windows desktop.ini",
                "Windows CONTROL.INI",
                "Windows PROTOCOL.INI",
                "Windows WIN.INI",
                "Windows SYSTEM.INI",
                "Windows IOS.INI",
                "Windows boot.ini",
                "MS-DOS CONFIG.SYS",
                "MS-DOS MSDOS.SYS",
                "Microsoft HTML Help Project",
                "Windows codepage translator",
                "Windows Explorer Shell Command File",
                "VIA setup configuration",
                "InstallShield Language Identifier",
                "TagInfo",
                "Flatpak repository reference",
                "CloneCD CD-image Description",
                "Total commander directory treeinfo.wc",
                "Microsoft Windows Autorun file",
                "cdrtfe Project",
            ];
            let ini = INI_NAMES.iter().any(|name| description.starts_with(name));
            assert_eq!(
                is_ini_config(bytes),
                ini,
                "INI for {:?}: file says {description:?}",
                String::from_utf8_lossy(bytes)
            );
            let ascii = description.contains("ASCII text");
            assert_eq!(
                is_ascii_text(bytes),
                ascii,
                "ASCII text for {:?}: file says {description:?}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    /// Generated files for [`text_kind`]: every byte value in two contexts,
    /// the 64 KiB window edge, UTF-8 and UTF-16 forms, and the magics that name
    /// a text file otherwise (PostScript, OpenSSH keys, JSON, SVG, XPM, Netpbm).
    fn text_fixtures() -> Vec<Vec<u8>> {
        let mut fixtures: Vec<Vec<u8>> = family_fixtures();
        for byte in 0..=255u8 {
            fixtures.push([b"ab".as_slice(), &[byte], b"cd\n"].concat());
            fixtures.push([b"x=".as_slice(), &[byte], b" au lait\n"].concat());
        }
        for byte in [0x01, 0x07, 0x1a, 0x1f, 0x85, 0x93, 0xe9] {
            let mut inside = vec![b'x'; 65535];
            inside.extend([byte, b'\n', b'a']);
            fixtures.push(inside);
            let mut outside = vec![b'x'; 65536];
            outside.extend([byte, b'\n']);
            fixtures.push(outside);
        }
        fixtures.push([vec![b'x'; 65535], vec![0xc3, 0xa9, b'\n']].concat());
        fixtures.push([vec![b'x'; 65535], vec![0xc3, b'\n']].concat());
        fixtures.push([vec![b'x'; 65535], vec![0xc3, 0xa9, b'\n', 0x93]].concat());
        fixtures.push(vec![b'x'; 70_000]);
        // `file(1)` names a Rust source by its inner attribute, with no text.
        fixtures.push(b"#![no_std]\nfn main() {}\n".to_vec());
        fixtures.push(b"#![cfg(feature = \"x\")]\n".to_vec());
        fixtures.push(b"// comment\n#![no_std]\n".to_vec());
        for text in [
            "a",
            "",
            "\u{80}",
            "caf\u{e9}\n",
            "\u{200b}x\n",
            "\u{fffd}x\n",
            "\u{10ffff}\n",
            "\u{feff}x\n",
            "\"str\"\n",
            "123\n",
            "true\n",
            "null\n",
            "[1, 2, 3]\n",
            "[1,\n",
            "{\"a\":1} x\n",
            "{a: 1}\n",
            "{}\n",
            "[]\n",
            "{\n  \"a\": 1\n}\n",
            "{\"a\": 1,}\n",
            "[1,2,]\n",
            "[01]\n",
            "[NaN]\n",
            "[,]\n",
            "[1,,2]\n",
            "{1:2}\n",
            "{\"a\\q\": 1}\n",
            "{\"a\": \"\\n\\u00e9\"}\n",
            "{\"a\": \"x\u{1}y\"}\n",
            "{\"a\": 1}\n{\"a\": 2}\n",
            "{\"a\": 1}\n[2]\n",
            "{}\n{}\n[]\n",
            "[1]\n{}\n",
            "{}\n\"x\"\n",
            "{}{}\n",
            "{\"a\": 1}\n\n{\"a\": 2}\n",
            "   \n",
            "# c\n{\"a\":1}\n",
            "\u{feff}{\"a\": 1}\n",
            "-5e+3\n",
            "%!PS-Adobe-3.0\nx\n",
            "%!FontType1-1.0: X\nx\n",
            "ssh-rsa AAAA user\n",
            "ssh-rsa \n",
            "ssh-rsa\tAAAA\n",
            "ssh-rsaAAAA\n",
            "ssh-dss AAAA\n",
            "ssh-dss-cert-v01@openssh.com AAAA\n",
            "ssh-ed25519\n",
            "ssh-ed25519-cert-v01@openssh.com AAAA\n",
            "ecdsa-sha2-nistp256 AAAA\n",
            "ecdsa-sha2-nistp255 AAAA\n",
            "sk-ssh-ed25519@openssh.com AAAA\n",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nx\n",
            "/* XPM */\nx\n",
            "P1\n1 1\n0\n",
            "P3\n1 1\n255\n0 0 0\n",
            "<svg xmlns=\"http://www.w3.org/2000/svg\"/>\n",
            "<?xml version=\"1.0\"?>\n<doc><svg/></doc>\n",
            "<?xml version=\"1.0\"?>\n<doc/>\n",
            "{\\rtf1 hi}\n",
            "SplineFontDB: 3.0\nx\n",
            "[A]\nk=v\n[B]\nk=v\n",
            "\u{feff}hello\n",
            "#!/usr/bin/perl\n",
            "#!/bin/sh\n#!/usr/bin/perl\nprint 1;\n",
            "#!/bin/sh\n#!/usr/bin/perl",
            "#!/bin/sh\n#!/usr/bin/perl x\n",
            "#!/bin/sh\r#!/usr/bin/perl\nx\n",
            "#!/opt/perl\nprint 1;\n",
            "#!/bin/env perl\nprint 1;\n",
            "#!/usr/bin/perl -w\n",
            "#! /usr/bin/perl\n",
            "#!/usr/bin/env perl\n",
            "#!/usr/bin/env python3\n",
            "#!/usr/bin/perl",
            "#!/usr/bin/perl5.36\n",
            "#!perl\n",
            "#!/opt/perl/bin/perl\n",
            "#define a_width 16\n#define a_height 16\n",
            "#define foo 1\n",
            "%!TEX root = x.tex\n",
            "From the man page:\n",
            "From x\n",
            "From  x\n",
            "From - Fri\n",
            "From x",
            "From\n",
            "From: me\n",
            "x\nFrom the\n",
            "from x\n",
            "#LyX 2.5 created this file\n",
            "#LyX\n",
            "abc\n\u{0}\u{0}",
            "caf\u{e9}\n\u{0}\u{0}",
            "caf\u{e9}\n\u{0}x\u{0}",
            "a\u{0}b\u{0}\u{0}",
            "\u{0}\u{0}",
            "abc\u{0}",
            "abcd\u{0}",
            "abc\u{0}\u{0}",
            "%!TEX program = pdflatex\n",
            "%!TEX  root\n",
            "#!./perl -w\n",
            "% c\n",
            "divert(-1)\n",
            "divert(-1) \n",
            "divert(0)\n",
            "-----BEGIN CERTIFICATE-----\nx\n",
            "-----BEGIN X509 CERTIFICATE-----\nx\n",
            "-----BEGIN CERTIFICATE REQUEST-----\nx\n",
            "-----BEGIN NEW CERTIFICATE REQUEST-----\nx\n",
            "-----BEGIN PUBLIC KEY-----\nx\n",
            "-----BEGIN PRIVATE KEY-----\nx\n",
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nx\n",
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\nx\n",
            "-----BEGIN TRUSTED CERTIFICATE-----\nx\n",
            "-----BEGIN PKCS7-----\nx\n",
            "-----BEGIN FOO-----\nx\n",
            ";c\n[A]\n[B]\n",
            ";c\n[A]\nk=v\n[B]\nk=v\n",
            "; c\r\n[A]\r\nk=v\r\n[B]\r\nk=v\r\n",
            "#c\n[A]\nk=v\n[B]\nk=v\n",
        ] {
            fixtures.push(text.as_bytes().to_vec());
        }
        fixtures.push(
            "hello\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect(),
        );
        fixtures.push(
            [
                &[0xff, 0xfe][..],
                &"hello\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<u8>>(),
            ]
            .concat(),
        );
        fixtures.push(
            [
                &[0xff, 0xfe][..],
                &"h\u{e9}llo\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<u8>>(),
            ]
            .concat(),
        );
        fixtures.push([&[0xff, 0xfe][..], &[0x00, 0xd8, b'a', 0x00]].concat());
        fixtures.push(
            [
                &[0xfe, 0xff][..],
                &"hello\n"
                    .encode_utf16()
                    .flat_map(u16::to_be_bytes)
                    .collect::<Vec<u8>>(),
            ]
            .concat(),
        );
        // UTF-32 with a byte order mark: text whatever follows, NULs included.
        fixtures.push([&[0xff, 0xfe, 0x00, 0x00][..], b"hello\n\0\0\0"].concat());
        fixtures.push([&[0xff, 0xfe, 0x00, 0x00][..], &[0x00, 0x00, 0x00, 0x07]].concat());
        fixtures.push([&[0x00, 0x00, 0xfe, 0xff][..], b"\0\0\0h\0\0\0i\0\0\0\n"].concat());
        fixtures.push(
            [
                &[0xff, 0xfe, 0x00, 0x00][..],
                &[0xff, 0xff, 0xff, 0xff, 0x00],
            ]
            .concat(),
        );
        // Without the mark, NULs are `data`, and a UTF-32 mark is not a UTF-16 one.
        fixtures.push([&[0x00, 0x00, 0x00, 0x00][..], b"hello\n"].concat());
        fixtures.push([&[0xff, 0xfe, 0x00][..], b"hello\n"].concat());
        fixtures
    }

    /// Fixtures for the `ini-file`, `spell-aff` and magic fragment rules, whose
    /// descriptions are not `ASCII text`: the Windows names of the INI rules and
    /// the Hunspell and magic file starts. Each one is shaped by its rule's offsets.
    fn family_fixtures() -> Vec<Vec<u8>> {
        [
            // `ini-file`: the second bracket and the header line after it.
            "[ [a\n    ]\n",
            "[ Header\n    1\n    ( \"\" , [] , [] )\n    ]\n",
            "[![Version ](https://img.shields.io/x)](y)\n\n# Bundler\n",
            "[![Badge](x)](y)\n[boot]\n",
            "[autorun]\r\n[boot]\r\n",
            "[autorun]\r\nopen=x.exe\r\n",
            "[AUTORUN]\r\n[boot]\r\n",
            "[Shell]\r\nIconFile=x\r\n",
            "[Languages]\ncount=1\n",
            "[TagInfo]\nx=1\n",
            "[Paths]\r\nx\r\n",
            "[menu]\nx\n",
            "[options]\r\nx\r\n",
            "[Flatpak Ref]\nx\n",
            "[CloneCD]\n[x]\n",
            "[SafeList]\n[x]\n",
            "[boot loader]\n[x]\n",
            "[x]\nSCF]\r\n[y]\n",
            "[x]\nversion]\n[y]\n",
            "[x]\n[Version]\n[y]\n",
            "[x]\n[FileExplorer]\n[y]\n",
            "[x]\n[ab\n]\n",
            "\r\n[A]\nk=v\n[B]\nk=v\n",
            ";c\nEND CATEGORY\n[A]\nk=v\n[B]\nk=v\n",
            ";c\n[A]\n]\n",
            // `spell-aff`: a `#` start with a character set, or a Hunspell keyword.
            "\u{feff}#----\n@SET [[:Hebrew:]]\n",
            "\u{feff}SET x\n",
            "\u{feff}#x\nSET UTF-8\n",
            "SET UTF-8\n",
            "SET x\n",
            "# SET x\n",
            "# SET UTF-8\n",
            "# SET ISO8859-1\n",
            "# SET ISCII-DEVANAGARI\n",
            "# SET KOI8-R\n",
            "# SFX A\n",
            "# x defstringtype\n",
            "# suffixes\n",
            "#\n# x\n",
            "\n#defstringtype\n",
            "\n# SET x\n",
            "FLAG long\n",
            "FLAG\tx\n",
            "FLAG x\n",
            "LANG en_US\n",
            "AF 4\nx\n",
            "AF x\n1\n",
            "AF x\n",
            // magic fragments: the quoted lines of `file(1)`'s magic files.
            "#objdump: x\n#name: ARM Mapping (ELF version)\n#source: m.s\n",
            "\n#-----\n# elf: file(1) magic for ELF executables\n# x\n#\n",
            "\n#-----\n# x\n# y\n# z\n# w\n# v\n",
            "#--------\n# (1) x\n",
            "#--------\n(1)\n",
            "#\n# a regex\tvalue\n",
            "# comment\nstring\tx\n",
            "# comment\nshort\tx\n",
            "#x\n#y\n# ASCII text here\n",
            "\n$File: x\n# y\n",
            "\n----\n$File: x\n",
            "\n#-----\n# file(1) x\n",
            "\n# x\n!:mime text/x-y\n",
            "#!/bin/sh\necho x\n",
            "#!/usr/bin/perl -w\nprint 1;\n",
            "# x\r\n# y\r\n",
            "# \u{e9}t\u{e9}\n# ELF\n",
            "#abc--------\n# (1) x\n",
            "#abc--------\n# x\n",
            "\nabc--------\n$File: x\n",
            "\nabc--------\n# file(1) x\n",
            "\nabc--------\n# x !:mime\n",
            "\nabc--------\n# x\n",
            "\n#!/bin/sh\n# x\n",
        ]
        .into_iter()
        .map(|text| text.as_bytes().to_vec())
        .collect()
    }

    /// `text_kind` against `file -b` (file 5.47, the version lintian ran with)
    /// on [`text_fixtures`]. lintian's `(ASCII|Unicode) text` and
    /// `\bASCII text\b` are substring tests, so `Non-ISO extended-ASCII text`
    /// counts for both. Skipped when `file(1)` is not installed or older than 5.47.
    #[test]
    fn text_kind_agrees_with_file_on_generated_fixtures() {
        let fixtures = text_fixtures();
        let Some(descriptions) = file_descriptions(&fixtures) else {
            eprintln!("file(1) 5.47 or newer is not installed; skipping the differential test");
            return;
        };
        for (bytes, description) in fixtures.iter().zip(&descriptions) {
            let shown = String::from_utf8_lossy(&bytes[..bytes.len().min(40)]).into_owned();
            let text = description.contains("ASCII text") || description.contains("Unicode text");
            assert_eq!(
                is_text(bytes),
                text,
                "text for {shown:?}: file says {description:?}"
            );
            assert_eq!(
                is_ascii_text(bytes),
                description.contains("ASCII text"),
                "ASCII text for {shown:?}: file says {description:?}"
            );
        }
    }

    /// `ini-file` (Magdir/windows): a `[` at the start, a second bracket and the
    /// header line it begins. Each expectation is `file(1)` 5.47's description.
    #[test]
    fn ini_file_rules_name_generic_ini_and_windows_inf() {
        // `Generic INItialization configuration`: a header line `    ]` after a second bracket.
        assert!(is_ini_config(b"[ [a\n    ]\n    x\n"));
        // The regex region drops its last byte, so a header whose line end is the
        // last byte of the file is not seen: ASCII text.
        assert!(!is_ini_config(b"[ [a\n    ]\n"));
        // `Windows setup INFormation`: `version]` after the second bracket, as in a badge line.
        assert!(is_ini_config(
            b"[![Version ](https://img.shields.io/x)](y)\n\n# Bundler\n"
        ));
        // `Windows setup INFormation`: a line that starts `version]`.
        assert!(is_ini_config(b"[x]\nversion]\n[y]\n"));
        // `Microsoft Windows Autorun file`: `autorun` at the first bracket.
        assert!(is_ini_config(b"[autorun]\r\nopen=x.exe\r\n"));
        // `Generic INItialization configuration`: a CRLF line end starts it too.
        assert!(is_ini_config(b"\r\n[A]\nk=v\n[B]\nk=v\n"));
        // ASCII text: no header line after the second bracket, or a single section.
        assert!(!is_ini_config(
            b"[ Header\n    1\n    ( \"\" , [] , [] )\n    [ Str \"x\" ]\n"
        ));
        assert!(!is_ini_config(b"[Service]\nExecStart=/bin/true\n"));
        // A `;` comment that holds the policy template terms is not the INI rules.
        assert!(!is_ini_config(b";c\nEND CATEGORY\n[A]\nk=v\n[B]\nk=v\n"));
        assert!(!is_text(
            b"[![Version ](https://img.shields.io/x)](y)\n\n# Bundler\n"
        ));
    }

    /// `spell-aff` (Magdir/ispell): Ispell, MySpell and Hunspell affix files,
    /// described `affix definition`, by the callers' starts and keywords.
    #[test]
    fn spell_aff_rules_name_hunspell_affix_files() {
        // A byte order mark, then `SET ` (the icu4j transliteration tests).
        assert!(is_spell_aff(b"\xef\xbb\xbf#----\n@SET [[:Hebrew:]]\n"));
        // A `SET ` at the start, and the `FLAG ` and `AF ` keywords.
        assert!(is_spell_aff(b"SET UTF-8\n"));
        assert!(is_spell_aff(b"SET x\n"));
        assert!(is_spell_aff(b"FLAG long\n"));
        assert!(is_spell_aff(b"AF 4\nx\n"));
        // A comment with a character set after `SET `.
        assert!(is_spell_aff(b"# SET UTF-8\n"));
        // A comment with a `SET ` that names no character set is ASCII text.
        assert!(!is_spell_aff(b"# SET x\n"));
        assert!(!is_spell_aff(b"SET"));
    }

    /// `magic-fragment` (Magdir/magic): the description `file(1)` gives a magic
    /// file, with the first lines quoted, which lintian's `\bELF\b` reads.
    #[test]
    fn magic_fragments_quote_their_first_lines() {
        let fragment = b"# x\n#name: y (ELF version)\n#short\tz\n";
        assert_eq!(
            magic_fragment_description(fragment).as_deref(),
            Some(
                "magic text fragment for file(1) cmd, 1st line \"# x\", 2nd line \
                 \"#name: y (ELF version)\", 3rd line \"#short\\011z\", 4th line \"\""
            )
        );
        // Not text to lintian: no quoted line says `ASCII text`.
        assert_eq!(text_kind(fragment), None);
        // A quoted `ASCII text` is text to lintian's `(ASCII|Unicode) text`.
        assert_eq!(
            text_kind(b"# x\n#name: ASCII text\n#short\tz\n"),
            Some(TextKind::Ascii)
        );
        // A `#!` script is not a magic fragment: its own rules name it.
        assert_eq!(magic_fragment_description(b"#!/bin/sh\n# ELF\n"), None);
        assert!(is_ascii_text(b"#!/bin/sh\n# ELF\n"));
    }

    #[test]
    fn only_raster_and_vector_formats_are_images() {
        assert!(ContentType::Png.is_image());
        assert!(ContentType::Bmp.is_image());
        assert!(!ContentType::Pdf.is_image());
        assert!(!ContentType::PostScript.is_image());
        assert!(!ContentType::Matlab { major: 5 }.is_image());
    }
}
