use std::path::Path;

use anyhow::Context;
use deb822_lossless::Deb822;
use deb822_lossless::Paragraph;
use debian_control::lossless::changes::Changes;
use debmagic_common::debian::deb822;

pub use debmagic_common::checksums::{
    CHECKSUM_FIELDS, Digests, Hash, child_filename, fixup_checksums, verify_checksums,
};

/// Read the single deb822 paragraph of a `.changes`/`.dsc`/`.buildinfo`
/// control file, losslessly, so checksum rewrites preserve the original
/// formatting of untouched fields byte-for-byte. PGP-clearsigned files
/// (like archive `.dsc` files) have their armor stripped first.
pub(crate) fn read_control(path: &Path) -> anyhow::Result<Paragraph> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    parse_control(&content).with_context(|| format!("failed to parse {}", path.display()))
}

/// Parse the single paragraph of control file content, with the PGP
/// clearsign armor removed when present.
///
/// An indented `#` line (a changelog line in `Changes`, say) is continuation
/// text to dpkg, but `deb822-lossless` before 0.5.21 lexes it as a comment and
/// fails on the lines after it. When the plain parse fails, the text is parsed
/// with those lines marked (see [`deb822::parse_tree`]), and [`write_control`]
/// turns the marks back into `#`. The Debian package builds against the
/// packaged crate, which is 0.5.20 in testing.
pub(crate) fn parse_control(content: &str) -> anyhow::Result<Paragraph> {
    let content = deb822::strip_signature(content).context("failed to strip the signature")?;
    let deb822 = deb822::parse_tree(&content).context("invalid deb822")?;
    deb822.paragraphs().next().context("no paragraph")
}

/// Read a `.changes` file, losslessly, with PGP armor stripped first —
/// signed `.changes` files are the norm, not the exception. The paragraph is
/// read the way [`parse_control`] reads it, so an indented `#` line in the
/// changelog does not fail under `deb822-lossless` before 0.5.21.
///
/// A `Changes` read through the retry keeps the markers of
/// [`deb822::parse_tree`] in its text. Nothing writes a `Changes` back; the
/// files that are rewritten go through [`write_control`].
pub(crate) fn read_changes(path: &Path) -> anyhow::Result<Changes> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let content = deb822::strip_signature(&content)
        .context("failed to strip the signature")
        .with_context(|| format!("failed to parse {}", path.display()))?;
    changes_from_text(&content, Deb822::parse)
        .with_context(|| format!("failed to parse {}", path.display()))
}

/// The `.changes` paragraph of stripped `content`, read through
/// [`deb822::parse_tree_with`] with `first` as its plain parse.
fn changes_from_text(
    content: &str,
    first: impl FnOnce(&str) -> deb822_lossless::Parse<Deb822>,
) -> anyhow::Result<Changes> {
    let tree = match deb822::parse_tree_with(content, first) {
        Ok(tree) => tree,
        // The strict reader's own error, so the message is the one it gave
        // before the retry.
        Err(error) => {
            return Err(match Changes::read(content.as_bytes()) {
                Err(strict) => strict.into(),
                Ok(_) => error.into(),
            });
        }
    };
    // The text of the tree has no `#` line that the lexer rejects, so it reads
    // as a `Changes`; the tree's paragraphs are the ones `Changes::read` checks
    // for a single paragraph.
    Ok(Changes::read(tree.to_string().as_bytes())?)
}

pub(crate) fn write_control(paragraph: &Paragraph, path: &Path) -> anyhow::Result<()> {
    std::fs::write(
        path,
        deb822::restore_indented_hashes(&paragraph.to_string()),
    )
    .with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indented_hash_line_parses_and_round_trips() {
        let text = "Source: example\nChanges:\n example (1.0-1) unstable; urgency=medium\n .\n   # not a comment\nFiles:\n 0123 1 misc optional example_1.0.dsc\n";
        let paragraph = parse_control(text).expect("parses");
        assert_eq!(paragraph.get("Source").as_deref(), Some("example"));
        assert!(
            paragraph
                .get("Files")
                .is_some_and(|files| files.contains("example_1.0.dsc"))
        );
        assert_eq!(
            deb822::restore_indented_hashes(&paragraph.to_string()),
            text
        );
    }

    /// A plain parse that fails whatever the text, so the retry runs on any
    /// `deb822-lossless` version.
    fn failing_first(_: &str) -> deb822_lossless::Parse<Deb822> {
        Deb822::parse("Source: x\n  # ok\nnot a field\n")
    }

    #[test]
    fn forced_first_failure_reads_changes_through_the_retry() {
        let text = "Source: example\nChanges:\n example (1.0-1) unstable; urgency=medium\n .\n   # not a comment\nFiles:\n 0123 1 misc optional example_1.0.dsc\n";
        let changes = changes_from_text(text, failing_first).expect("retried read");
        assert_eq!(changes.source().as_deref(), Some("example"));
        assert_eq!(changes.files().map(|files| files.len()), Some(1));
        let plain = changes_from_text(text, Deb822::parse).expect("plain read");
        assert_eq!(changes.files(), plain.files());
        assert!(changes_from_text("Source: x\n  # ok\nnot a field\n", failing_first).is_err());
    }

    #[test]
    fn other_errors_still_fail() {
        assert!(parse_control("Source: x\n  # ok\nnot a field\n").is_err());
    }

    const SIGNED: &str = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSource: example\nVersion: 1.0-1\n\n-----BEGIN PGP SIGNATURE-----\n\nfakesig\n-----END PGP SIGNATURE-----\n";

    /// The inputs whose armour handling is pinned, as `(name, text)`.
    fn armour_cases() -> Vec<(&'static str, String)> {
        vec![
            ("signed", SIGNED.to_string()),
            (
                "unsigned",
                "Source: example\nVersion: 1.0-1\n".to_string(),
            ),
            ("leading newline", format!("\n{SIGNED}")),
            ("leading blank lines", format!("\n\n{SIGNED}")),
            ("leading spaces", format!("   {SIGNED}")),
            ("crlf signed", SIGNED.replace('\n', "\r\n")),
            (
                "begin line with trailing text",
                SIGNED.replacen("MESSAGE-----\n", "MESSAGE----- x\n", 1),
            ),
            (
                "missing payload",
                "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n".to_string(),
            ),
            (
                "missing signature",
                "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSource: example\n"
                    .to_string(),
            ),
            (
                "truncated signature",
                "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSource: example\n-----BEGIN PGP SIGNATURE-----\nfake\n"
                    .to_string(),
            ),
            ("junk after signature", format!("{SIGNED}junk\n")),
            (
                "signed with empty payload",
                "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n\n-----BEGIN PGP SIGNATURE-----\nx\n-----END PGP SIGNATURE-----\n"
                    .to_string(),
            ),
            ("empty", String::new()),
        ]
    }

    /// The first line of an error chain: the failure and the caller's
    /// wrapping. The Deb822 parser's further lines are its own detail.
    fn first_line(error: &str) -> &str {
        error.lines().next().unwrap_or_default()
    }

    fn parse_outcome(text: &str) -> String {
        match parse_control(text) {
            Ok(paragraph) => format!(
                "ok Source={:?} Version={:?}",
                paragraph.get("Source"),
                paragraph.get("Version")
            ),
            Err(error) => format!("err {}", first_line(&format!("{error:#}"))),
        }
    }

    fn changes_outcome(text: &str) -> String {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("example.changes");
        std::fs::write(&path, text).expect("write changes");
        match read_changes(&path) {
            Ok(changes) => format!(
                "ok source={:?} version={:?}",
                changes.source(),
                changes.version().map(|version| version.to_string())
            ),
            Err(error) => format!(
                "err {}",
                first_line(&format!("{error:#}")).replace(&path.display().to_string(), "<path>")
            ),
        }
    }

    /// `parse_control` and `read_changes` on every armour case, pinned to
    /// what they do today (the signed text is stripped only when its first
    /// line is the BEGIN line).
    #[test]
    fn armour_pinned_parse_control() {
        let expected = [
            (
                "signed",
                r#"ok Source=Some("example") Version=Some("1.0-1")"#,
            ),
            (
                "unsigned",
                r#"ok Source=Some("example") Version=Some("1.0-1")"#,
            ),
            (
                "leading newline",
                "err invalid deb822: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "leading blank lines",
                "err invalid deb822: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "leading spaces",
                "err invalid deb822: unexpected indentation without field",
            ),
            (
                "crlf signed",
                r#"ok Source=Some("example") Version=Some("1.0-1")"#,
            ),
            (
                "begin line with trailing text",
                "err invalid deb822: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "missing payload",
                "err failed to strip the signature: missing payload",
            ),
            (
                "missing signature",
                "err failed to strip the signature: missing PGP signature",
            ),
            (
                "truncated signature",
                "err failed to strip the signature: truncated PGP signature",
            ),
            (
                "junk after signature",
                "err failed to strip the signature: junk after PGP signature",
            ),
            ("signed with empty payload", "err no paragraph"),
            ("empty", "err no paragraph"),
        ];
        let actual: Vec<(&str, String)> = armour_cases()
            .into_iter()
            .map(|(name, text)| (name, parse_outcome(&text)))
            .collect();
        let expected: Vec<(&str, String)> = expected
            .into_iter()
            .map(|(name, outcome)| (name, outcome.to_string()))
            .collect();
        assert_eq!(actual, expected);
    }

    /// The indented-`#` cases of both callers, as `(name, text)`.
    fn hash_cases() -> Vec<(&'static str, String)> {
        let valid = "Source: example\nChanges:\n example (1.0-1) unstable; urgency=medium\n .\n   # not a comment\nFiles:\n 0123 1 misc optional example_1.0.dsc\n";
        vec![
            ("valid", valid.to_string()),
            (
                "error beyond the hash",
                "Source: x\n  # ok\nnot a field\n".to_string(),
            ),
            (
                "continuation line after the hash",
                "Source: example\nChanges:\n example (1.0-1) unstable; urgency=medium\n  ref $foo\n  # is now:\n  is_arrayref($foo)\nFiles:\n 0123 1 misc optional example_1.0.dsc\n".to_string(),
            ),
            (
                "marker character already present",
                "Source: x\n  # ok\nnot a field\n\u{E000}\n".to_string(),
            ),
            (
                "signed valid",
                format!(
                    "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n{valid}\n-----BEGIN PGP SIGNATURE-----\n\nfakesig\n-----END PGP SIGNATURE-----\n"
                ),
            ),
            (
                "plain valid with indented hash",
                "Source: example\nChanges:\n  # not a comment\nVersion: 1.0-1\n".to_string(),
            ),
        ]
    }

    /// `read_changes` on the text, as the files of the changes (or the error).
    fn changes_files_outcome(text: &str) -> String {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("example.changes");
        std::fs::write(&path, text).expect("write changes");
        match read_changes(&path) {
            Ok(changes) => format!("files={:?}", changes.files().map(|files| files.len())),
            Err(error) => format!(
                "err {}",
                first_line(&format!("{error:#}")).replace(&path.display().to_string(), "<path>")
            ),
        }
    }

    /// `parse_control` and `read_changes` on the indented-`#` cases, pinned to
    /// what they do today with the locked deb822-lossless 0.5.21. There the
    /// plain parse accepts every case but the ones that fail for another
    /// reason, so the marked retry is not reached. With 0.5.20 (the Debian
    /// build) the plain parse fails the valid cases too, and only
    /// `parse_control` retries; `read_changes` never does.
    #[test]
    fn indented_hash_pinned_outcomes() {
        let actual: Vec<(&str, String, String)> = hash_cases()
            .into_iter()
            .map(|(name, text)| (name, parse_outcome(&text), changes_files_outcome(&text)))
            .collect();
        let expected: Vec<(&str, &str, &str)> = vec![
            (
                "valid",
                "ok Source=Some(\"example\") Version=None",
                "files=Some(1)",
            ),
            (
                "error beyond the hash",
                "err invalid deb822: missing colon ':' after field name",
                "err failed to parse <path>: missing colon ':' after field name",
            ),
            (
                "continuation line after the hash",
                "ok Source=Some(\"example\") Version=None",
                "files=Some(1)",
            ),
            (
                "marker character already present",
                "err invalid deb822: missing colon ':' after field name",
                "err failed to parse <path>: missing colon ':' after field name",
            ),
            (
                "signed valid",
                "ok Source=Some(\"example\") Version=None",
                "files=Some(1)",
            ),
            (
                "plain valid with indented hash",
                "ok Source=Some(\"example\") Version=Some(\"1.0-1\")",
                "files=None",
            ),
        ];
        let expected: Vec<(&str, String, String)> = expected
            .into_iter()
            .map(|(name, parse, changes)| (name, parse.to_string(), changes.to_string()))
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn armour_pinned_read_changes() {
        let expected = [
            (
                "signed",
                r#"ok source=Some("example") version=Some("1.0-1")"#,
            ),
            (
                "unsigned",
                r#"ok source=Some("example") version=Some("1.0-1")"#,
            ),
            (
                "leading newline",
                "err failed to parse <path>: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "leading blank lines",
                "err failed to parse <path>: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "leading spaces",
                "err failed to parse <path>: unexpected indentation without field",
            ),
            (
                "crlf signed",
                r#"ok source=Some("example") version=Some("1.0-1")"#,
            ),
            (
                "begin line with trailing text",
                "err failed to parse <path>: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "missing payload",
                "err failed to parse <path>: failed to strip the signature: missing payload",
            ),
            (
                "missing signature",
                "err failed to parse <path>: failed to strip the signature: missing PGP signature",
            ),
            (
                "truncated signature",
                "err failed to parse <path>: failed to strip the signature: truncated PGP signature",
            ),
            (
                "junk after signature",
                "err failed to parse <path>: failed to strip the signature: junk after PGP signature",
            ),
            (
                "signed with empty payload",
                "err failed to parse <path>: no paragraphs found",
            ),
            ("empty", "err failed to parse <path>: no paragraphs found"),
        ];
        let actual: Vec<(&str, String)> = armour_cases()
            .into_iter()
            .map(|(name, text)| (name, changes_outcome(&text)))
            .collect();
        let expected: Vec<(&str, String)> = expected
            .into_iter()
            .map(|(name, outcome)| (name, outcome.to_string()))
            .collect();
        assert_eq!(actual, expected);
    }
}
