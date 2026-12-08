pub mod apt;
pub mod ar;
pub mod artifact;
pub mod changes;
pub mod checksums;
pub mod compression;
pub mod debian;
pub mod distro;
pub mod package;
pub mod text;

/// Parse common human-friendly boolean spellings (matching clap's
/// `BoolishValueParser`): `y`/`yes`/`t`/`true`/`on`/`1` and
/// `n`/`no`/`f`/`false`/`off`/`0` (case-insensitive).
pub fn parse_boolish(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "y" | "yes" | "t" | "true" | "on" | "1" => Some(true),
        "n" | "no" | "f" | "false" | "off" | "0" => Some(false),
        _ => None,
    }
}
