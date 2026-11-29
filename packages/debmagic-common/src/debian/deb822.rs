//! Deb822 paragraphs as read-only field lists: values, the text as written,
//! and the line each field starts on.
//!
//! Parsing never fails: [`parse`] returns the paragraphs it found together
//! with the parser's errors, and each caller decides what an error means (a
//! missing Debian control, a runtime failure, or a tolerated file). PGP
//! clearsign armor is not handled here; strip it with [`strip_signature`]
//! first.

use std::sync::LazyLock;

use deb822_lossless::{Deb822, Entry, ParseError};
use debian_control::pgp;
use regex::Regex;

static FOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*").expect("valid regex"));

/// The value on one line: surrounding space trimmed, each line break and
/// the indentation after it a single space (lintian's `unfolded_value`).
pub fn unfold(value: &str) -> String {
    FOLD.replace_all(value.trim(), " ").into_owned()
}

/// The payload of a PGP-clearsigned Deb822 file (a `.dsc`, `.changes` or
/// `.buildinfo`) with its armor and signature removed.
///
/// Copies debian-control's `pgp::strip_pgp_signature`, the reading lint and
/// the build path both already used. The armor is recognised only when the
/// `-----BEGIN PGP SIGNED MESSAGE-----` line is the first line of the text:
/// unsigned text, and text with blank or indented lines before that line,
/// comes back unchanged. A signed text that lacks its payload or signature,
/// is truncated, or has junk after its signature is an error.
pub fn strip_signature(text: &str) -> Result<String, pgp::Error> {
    pgp::strip_pgp_signature(text).map(|(payload, _signature)| payload)
}

/// Is the text PGP clearsigned? Only a first line that is the
/// `-----BEGIN PGP SIGNED MESSAGE-----` line counts, the rule
/// [`strip_signature`] applies (debian-control's `strip_pgp_signature`).
pub fn is_signed(text: &str) -> bool {
    text.lines().next() == Some("-----BEGIN PGP SIGNED MESSAGE-----")
}

/// One Deb822 paragraph. Field names match case-insensitively; a repeated
/// name answers with its first occurrence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Paragraph {
    fields: Vec<Field>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Field {
    name: String,
    /// The value as `deb822-lossless` reads it: continuation lines joined
    /// with `\n`, their indentation removed.
    value: String,
    /// The value as written; see [`Paragraph::untrimmed_value`]. `None` for
    /// paragraphs built from plain values.
    untrimmed: Option<String>,
    /// 1-based line of the field name. `None` for plain values.
    line: Option<u32>,
}

impl Paragraph {
    /// A paragraph from plain `(name, value)` pairs, without text as written
    /// or line numbers.
    pub fn from_values(
        fields: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        Self {
            fields: fields
                .into_iter()
                .map(|(name, value)| Field {
                    name: name.into(),
                    value: value.into(),
                    untrimmed: None,
                    line: None,
                })
                .collect(),
        }
    }

    /// The fields of a lossless paragraph, in file order. Entries without a
    /// field name are skipped.
    pub fn from_lossless(paragraph: &deb822_lossless::Paragraph) -> Self {
        Self {
            fields: paragraph.entries().filter_map(located_field).collect(),
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.field(name).map(|field| field.value.as_str())
    }

    pub fn declares(&self, name: &str) -> bool {
        self.field(name).is_some()
    }

    /// Field names in file order, as written.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.fields.iter().map(|field| field.name.as_str())
    }

    /// See [`unfold`].
    pub fn unfolded_value(&self, name: &str) -> Option<String> {
        self.get(name).map(unfold)
    }

    /// The value with continuation lines as written (a leading space and
    /// all), comment lines dropped: lintian's `untrimmed_value`. Falls back
    /// to [`Self::get`] for a paragraph built from plain values.
    pub fn untrimmed_value(&self, name: &str) -> Option<&str> {
        let field = self.field(name)?;
        Some(field.untrimmed.as_deref().unwrap_or(&field.value))
    }

    /// The 1-based line where the field's name is written. `None` when it is
    /// not declared or the paragraph was built from plain values.
    pub fn position(&self, name: &str) -> Option<u32> {
        self.field(name)?.line
    }

    fn field(&self, name: &str) -> Option<&Field> {
        self.fields
            .iter()
            .find(|field| field.name.eq_ignore_ascii_case(name))
    }
}

/// What [`parse`] found: the paragraphs and the parser's errors. The
/// paragraphs of a text with errors are the parser's best effort.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub paragraphs: Vec<Paragraph>,
    pub errors: Vec<String>,
}

impl Parsed {
    /// The paragraphs, or the errors when there are any.
    pub fn into_result(self) -> Result<Vec<Paragraph>, ParseError> {
        if self.errors.is_empty() {
            Ok(self.paragraphs)
        } else {
            Err(ParseError(self.errors))
        }
    }
}

/// Every paragraph of a Deb822 text, with the parser's errors.
///
/// dpkg and lintian read only a `#` in column 0 as a comment; an indented `#`
/// is continuation text (a Description line such as `  # is now:`).
/// `deb822-lossless` lexes it as a comment, so a text with one fails to
/// parse. When the plain parse has errors, this retries with those lines
/// marked (see [`parse_tree`]) and keeps that result only when it parses
/// cleanly. Otherwise the plain parse's errors are returned.
pub fn parse(text: &str) -> Parsed {
    parse_with(text, Deb822::parse)
}

/// [`parse`] with its plain parse supplied by `first`. Callers pass
/// `Deb822::parse`; the tests pass a parse with errors, which takes the retry
/// whatever `deb822-lossless` version is locked (0.5.21 accepts the indented
/// `#` lines the retry handles, so the retry is otherwise never reached).
pub fn parse_with(
    text: &str,
    first: impl FnOnce(&str) -> deb822_lossless::Parse<Deb822>,
) -> Parsed {
    let attempt = attempt(text, first);
    let paragraphs: Vec<Paragraph> = attempt
        .tree
        .paragraphs()
        .map(|paragraph| Paragraph::from_lossless(&paragraph))
        .collect();
    Parsed {
        paragraphs: if attempt.marked {
            restore_hashes(paragraphs)
        } else {
            paragraphs
        },
        errors: attempt.errors,
    }
}

/// The lossless tree of a Deb822 text, for a caller that writes it back. The
/// same retry as [`parse`]: when the plain parse has errors and the text has
/// indented `#` lines, the tree of the marked text is returned if that parses
/// cleanly. Its fields keep the markers, so text written from it goes through
/// [`restore_indented_hashes`]. Otherwise the plain parse's errors are returned.
///
/// `deb822-lossless` 0.5.21 fixed the lexer; the retry stays until Debian
/// testing ships it (testing has 0.5.20, whose lexer is that of 0.5.19), as
/// the Debian package builds against `librust-deb822-lossless-dev`. With
/// 0.5.21 no input tried so far reaches the retry's success, so only the
/// 0.5.20 build takes that path in practice.
pub fn parse_tree(text: &str) -> Result<Deb822, ParseError> {
    parse_tree_with(text, Deb822::parse)
}

/// [`parse_tree`] with its plain parse supplied by `first`, as [`parse_with`].
pub fn parse_tree_with(
    text: &str,
    first: impl FnOnce(&str) -> deb822_lossless::Parse<Deb822>,
) -> Result<Deb822, ParseError> {
    let attempt = attempt(text, first);
    if attempt.errors.is_empty() {
        Ok(attempt.tree)
    } else {
        Err(ParseError(attempt.errors))
    }
}

/// `text` with the markers of [`parse_tree`] turned back into `#`.
pub fn restore_indented_hashes(text: &str) -> String {
    text.replace(HASH_MARK, "#")
}

/// A private-use character standing in for the `#` of an indented
/// continuation line while `deb822-lossless` parses the text. Never a `#`
/// in the text itself: a text that already has it is not marked.
const HASH_MARK: char = '\u{E000}';

/// One parse of a text with the indented-`#` retry: the tree (of the marked
/// text when `marked`), and the plain parse's errors, empty when the tree is
/// clean.
struct Attempt {
    tree: Deb822,
    errors: Vec<String>,
    marked: bool,
}

fn attempt(text: &str, first: impl FnOnce(&str) -> deb822_lossless::Parse<Deb822>) -> Attempt {
    let plain = first(text);
    if plain.errors().is_empty() || text.contains(HASH_MARK) {
        return plain_attempt(plain);
    }
    if let Some(marked) = mark_indented_hashes(text) {
        let retry = Deb822::parse(&marked);
        if retry.errors().is_empty() {
            return Attempt {
                tree: retry.tree(),
                errors: Vec::new(),
                marked: true,
            };
        }
    }
    plain_attempt(plain)
}

fn plain_attempt(plain: deb822_lossless::Parse<Deb822>) -> Attempt {
    Attempt {
        tree: plain.tree(),
        errors: plain.errors().to_vec(),
        marked: false,
    }
}

/// `text` with the `#` of every indented line that starts with one replaced
/// by [`HASH_MARK`]. Line count and columns are unchanged. `None` when no line
/// is such a line.
fn mark_indented_hashes(text: &str) -> Option<String> {
    let mut marked = false;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.trim_start_matches([' ', '\t']);
        let indent = line.len() - body.len();
        if indent > 0 && body.starts_with('#') {
            out.push_str(&line[..indent]);
            out.push(HASH_MARK);
            out.push_str(&body[1..]);
            marked = true;
        } else {
            out.push_str(line);
        }
    }
    marked.then_some(out)
}

/// Turns [`HASH_MARK`] back into `#` in every field value and in the text as
/// written.
fn restore_hashes(paragraphs: Vec<Paragraph>) -> Vec<Paragraph> {
    let restore = |text: String| text.replace(HASH_MARK, "#");
    paragraphs
        .into_iter()
        .map(|mut paragraph| {
            for field in &mut paragraph.fields {
                field.value = restore(std::mem::take(&mut field.value));
                field.untrimmed = field.untrimmed.take().map(restore);
            }
            paragraph
        })
        .collect()
}

fn located_field(entry: Entry) -> Option<Field> {
    let line = u32::try_from(entry.line()).ok()?.checked_add(1);
    let name = entry.key()?;
    let untrimmed = untrimmed_from_text(&entry.to_string());
    Some(Field {
        name,
        value: entry.value(),
        untrimmed: Some(untrimmed),
        line,
    })
}

/// What follows `Name:` in a field's text: leading blanks of the first line
/// and the final line break dropped, comment lines removed. The first line
/// is the field's own line, so a value starting with `#` (a synopsis such as
/// `#[derive(Encode)] ...`) is kept; only continuation lines are comments.
fn untrimmed_from_text(text: &str) -> String {
    let after_colon = text.split_once(':').map_or(text, |(_, rest)| rest);
    let value = after_colon.trim_start_matches([' ', '\t']);
    let value = value.strip_suffix('\n').unwrap_or(value);
    let mut lines = value.split('\n');
    let first = lines.next().unwrap_or_default();
    std::iter::once(first)
        .chain(lines.filter(|line| !line.starts_with('#')))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "Source: example\n\
Maintainer: Example <ex@example.com>\n\
Build-Depends: debhelper-compat (= 13),\n  libfoo-dev,\n# a comment\n  libbar-dev\n\
\n\
# comment before the stanza\n\
Package: example\n\
Description: example\n extra\n";

    #[test]
    fn parses_paragraphs_with_values_and_lines() {
        let parsed = parse(TEXT);
        assert!(parsed.errors.is_empty());
        let [source, binary] = parsed.paragraphs.as_slice() else {
            panic!("two paragraphs expected");
        };
        assert_eq!(source.get("source"), Some("example"));
        assert_eq!(source.position("Maintainer"), Some(2));
        assert_eq!(binary.position("Package"), Some(9));
        assert_eq!(binary.position("Description"), Some(10));
        assert_eq!(
            source.names().collect::<Vec<_>>(),
            ["Source", "Maintainer", "Build-Depends"]
        );
        assert!(!source.declares("Package"));
    }

    #[test]
    fn untrimmed_keeps_indentation_and_drops_comments() {
        let source = &parse(TEXT).paragraphs[0];
        assert_eq!(
            source.untrimmed_value("Build-Depends"),
            Some("debhelper-compat (= 13),\n  libfoo-dev,\n  libbar-dev")
        );
        assert_eq!(
            source.unfolded_value("Build-Depends").as_deref(),
            Some("debhelper-compat (= 13), libfoo-dev, libbar-dev")
        );
    }

    #[test]
    fn untrimmed_keeps_a_hash_on_the_field_line() {
        let paragraph = &parse(
            "Package: example\nDescription: #[derive(Encode)] for example\n extended\n# comment\n",
        )
        .paragraphs[0];
        assert_eq!(
            paragraph.untrimmed_value("Description"),
            Some("#[derive(Encode)] for example\n extended")
        );
        assert_eq!(paragraph.untrimmed_value("Package"), Some("example"));
    }

    #[test]
    fn indented_hash_is_continuation_text_like_lintian() {
        // Description continuation lines: `  # is now:` is text, not a comment.
        let text = "Source: example\n\
Build-Depends: debhelper-compat (= 13)\n\
\n\
Package: example\n\
Description: set of functions\n Intro.\n .\n  ref $foo\n  # is now:\n  is_arrayref($foo)\n";
        let parsed = parse(text);
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let [source, binary] = parsed.paragraphs.as_slice() else {
            panic!("two paragraphs expected");
        };
        assert_eq!(source.get("Build-Depends"), Some("debhelper-compat (= 13)"));
        assert_eq!(binary.position("Description"), Some(5));
        assert_eq!(
            binary.get("Description"),
            Some("set of functions\nIntro.\n.\nref $foo\n# is now:\nis_arrayref($foo)")
        );
        assert_eq!(
            binary.untrimmed_value("Description"),
            Some("set of functions\n Intro.\n .\n  ref $foo\n  # is now:\n  is_arrayref($foo)")
        );
    }

    #[test]
    fn marking_is_offered_only_for_that_difference() {
        let text = "Package: a\nDescription: s\n  # is now:\n  more\n";
        let marked = mark_indented_hashes(text).expect("marked");
        assert_eq!(restore_indented_hashes(&marked), text);
        assert_eq!(
            mark_indented_hashes("Package: a\nDescription: s\n more\n"),
            None
        );
        // A marked text that still has errors is not used by parse_tree.
        assert_eq!(
            parse_tree("Source: x\n  # ok\nnot a field\n")
                .unwrap_err()
                .0,
            parse("Source: x\n  # ok\nnot a field\n").errors
        );
    }

    /// A plain parse that fails whatever the text, so the retry runs on any
    /// `deb822-lossless` version.
    fn failing_first(_: &str) -> deb822_lossless::Parse<Deb822> {
        Deb822::parse("Source: x\n  # ok\nnot a field\n")
    }

    #[test]
    fn forced_first_failure_takes_the_retry() {
        let text = "Source: example\nChanges:\n example (1.0-1) unstable; urgency=medium\n .\n   # not a comment\nFiles:\n 0123 1 misc optional example_1.0.dsc\n";
        let parsed = parse_with(text, failing_first);
        assert_eq!(parsed, parse(text));
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        let [source] = parsed.paragraphs.as_slice() else {
            panic!("one paragraph expected");
        };
        assert!(
            source.get("Changes").is_some_and(
                |value| value.contains("# not a comment") && !value.contains('\u{E000}')
            )
        );

        // The tree keeps the markers (so it differs from the text) and
        // restoring them gives the text back.
        let tree = parse_tree_with(text, failing_first).expect("retried tree");
        assert_ne!(tree.to_string(), text);
        assert_eq!(restore_indented_hashes(&tree.to_string()), text);
        assert!(parse_tree_with("Source: x\n  # ok\nnot a field\n", failing_first).is_err());
    }

    #[test]
    fn indented_hash_does_not_hide_other_errors() {
        // A continuation line with no field before it stays an error.
        assert!(!parse("  # orphan\nSource: x\n").errors.is_empty());
        // A text that is malformed without the hash line still errors.
        assert!(!parse("Source: x\n  # ok\nnot a field\n").errors.is_empty());
        // Column-0 hash lines were always comments and still are.
        let parsed = parse("Source: x\n# comment\nBuild-Depends: a\n");
        assert!(parsed.errors.is_empty());
    }

    /// `parse` on the indented-`#` cases the callers pin: the errors, and
    /// every paragraph's fields with their values.
    #[test]
    fn indented_hash_pinned_parse() {
        let valid = "Source: example\nChanges:\n example (1.0-1) unstable; urgency=medium\n .\n   # not a comment\nFiles:\n 0123 1 misc optional example_1.0.dsc\n";
        let cases = [
            ("valid", valid.to_string()),
            ("error beyond the hash", "Source: x\n  # ok\nnot a field\n".to_string()),
            (
                "continuation line after the hash",
                "Source: example\nChanges:\n example (1.0-1) unstable; urgency=medium\n  ref $foo\n  # is now:\n  is_arrayref($foo)\nFiles:\n 0123 1 misc optional example_1.0.dsc\n".to_string(),
            ),
            (
                "marker character already present",
                "Source: x\n  # ok\nnot a field\n\u{E000}\n".to_string(),
            ),
            (
                "plain valid with indented hash",
                "Source: example\nChanges:\n  # not a comment\nVersion: 1.0-1\n".to_string(),
            ),
        ];
        let mut dump = Vec::new();
        for (name, text) in &cases {
            let parsed = parse(text);
            let paragraphs: Vec<Vec<(&str, Option<&str>)>> = parsed
                .paragraphs
                .iter()
                .map(|paragraph| {
                    paragraph
                        .names()
                        .map(|field| (field, paragraph.get(field)))
                        .collect()
                })
                .collect();
            dump.push(format!(
                "{name}: errors={:?} paragraphs={paragraphs:?}",
                parsed.errors
            ));
        }
        assert_eq!(
            dump.join("\n"),
            r##"valid: errors=[] paragraphs=[[("Source", Some("example")), ("Changes", Some("example (1.0-1) unstable; urgency=medium\n.\n# not a comment")), ("Files", Some("0123 1 misc optional example_1.0.dsc"))]]
error beyond the hash: errors=["missing colon ':' after field name"] paragraphs=[[("Source", Some("x\n# ok")), ("not", Some("a field"))]]
continuation line after the hash: errors=[] paragraphs=[[("Source", Some("example")), ("Changes", Some("example (1.0-1) unstable; urgency=medium\nref $foo\n# is now:\nis_arrayref($foo)")), ("Files", Some("0123 1 misc optional example_1.0.dsc"))]]
marker character already present: errors=["missing colon ':' after field name"] paragraphs=[[("Source", Some("x\n# ok")), ("not", Some("a field"))]]
plain valid with indented hash: errors=[] paragraphs=[[("Source", Some("example")), ("Changes", Some("# not a comment")), ("Version", Some("1.0-1"))]]"##
        );
    }

    #[test]
    fn errors_are_data() {
        let parsed = parse("not a deb822 file\n: \n");
        assert!(!parsed.errors.is_empty());
        assert!(parsed.into_result().is_err());
        assert_eq!(parse("").into_result(), Ok(Vec::new()));
    }

    #[test]
    fn plain_values_have_no_lines_and_untrimmed_falls_back() {
        let paragraph = Paragraph::from_values([("Source", "example")]);
        assert_eq!(paragraph.position("Source"), None);
        assert_eq!(paragraph.untrimmed_value("source"), Some("example"));
    }

    const PAYLOAD: &str = "Source: example\nVersion: 1.0-1\n";
    const SIGNED: &str = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSource: example\nVersion: 1.0-1\n\n-----BEGIN PGP SIGNATURE-----\n\nfakesig\n-----END PGP SIGNATURE-----\n";

    #[test]
    fn strip_signature_removes_the_armor_of_a_signed_text() {
        // The blank line before the signature block is part of the payload.
        let signed_payload = format!("{PAYLOAD}\n");
        assert_eq!(strip_signature(SIGNED), Ok(signed_payload.clone()));
        assert_eq!(
            strip_signature(&SIGNED.replace('\n', "\r\n")),
            Ok(signed_payload)
        );
    }

    #[test]
    fn strip_signature_passes_unsigned_text_through() {
        assert_eq!(strip_signature(PAYLOAD), Ok(PAYLOAD.to_string()));
        assert_eq!(strip_signature(""), Ok(String::new()));
    }

    #[test]
    fn strip_signature_leaves_text_with_the_armor_not_on_its_first_line_alone() {
        // Both callers pinned these: the BEGIN line must be the first line.
        for text in [
            format!("\n{SIGNED}"),
            format!("\n\n{SIGNED}"),
            format!("   {SIGNED}"),
            SIGNED.replacen("MESSAGE-----\n", "MESSAGE----- x\n", 1),
        ] {
            assert_eq!(strip_signature(&text), Ok(text.clone()));
        }
    }

    #[test]
    fn strip_signature_reports_malformed_armor() {
        use pgp::Error::*;
        let begin = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n";
        assert_eq!(strip_signature(begin), Err(MissingPayload));
        assert_eq!(
            strip_signature(&format!("{begin}\nSource: example\n")),
            Err(MissingPgpSignature)
        );
        assert_eq!(
            strip_signature(&format!(
                "{begin}\nSource: example\n-----BEGIN PGP SIGNATURE-----\nfake\n"
            )),
            Err(TruncatedPgpSignature)
        );
        assert_eq!(
            strip_signature(&format!("{SIGNED}junk\n")),
            Err(JunkAfterPgpSignature)
        );
    }

    #[test]
    fn is_signed_follows_the_first_line_rule_of_strip_signature() {
        assert!(is_signed(SIGNED));
        assert!(is_signed(&SIGNED.replace('\n', "\r\n")));
        assert!(!is_signed(PAYLOAD));
        assert!(!is_signed(""));
        assert!(!is_signed(&format!("\n{SIGNED}")));
        assert!(!is_signed(&format!("   {SIGNED}")));
        assert!(!is_signed(&SIGNED.replacen(
            "MESSAGE-----\n",
            "MESSAGE----- x\n",
            1
        )));
        // A signed text that is malformed is still signed.
        assert!(is_signed(
            "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n"
        ));
    }

    #[test]
    fn strip_signature_of_an_empty_payload_is_a_newline() {
        let text = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n\n-----BEGIN PGP SIGNATURE-----\nx\n-----END PGP SIGNATURE-----\n";
        assert_eq!(strip_signature(text), Ok("\n".to_string()));
    }
}
