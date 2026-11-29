use crate::declare_rule;
use crate::lint::context::BinaryPackageContext;
use crate::lint::context::SourceContext;
use crate::lint::debian_control::ControlParagraph;
use crate::lint::diagnostic::Diagnostic;
use crate::lint::rule::BinaryPackageRule;
use crate::lint::rule::SourceRule;

pub struct FieldTooLong;

declare_rule! {
    /// A binary control field is longer than 5000 characters.
    ///
    /// Reads every Installation control field except `Build-Ids`,
    /// `Description`, `Package-List`, `Installed-Build-Depends`,
    /// `Checksums-Sha256`, and `Static-Built-Using`. The gate is the untrimmed
    /// length; the reported length is that value trimmed. Extra is the field
    /// name and `(N chars > 5000)`. Udebs are checked too.
    FieldTooLong,
    code = "LN0228",
    tag = "field-too-long",
    default_selected = true,
    experimental = false,
}

const MAXIMUM_LENGTH: usize = 5000;

const ALLOWED_FIELDS: &[&str] = &[
    "Build-Ids",
    "Description",
    "Package-List",
    "Installed-Build-Depends",
    "Checksums-Sha256",
    "Static-Built-Using",
];

impl BinaryPackageRule for FieldTooLong {
    fn run(&self, ctx: &mut BinaryPackageContext<'_>) {
        for message in too_long(ctx.installation_control().fields()) {
            ctx.diagnostic(Diagnostic::warn(message));
        }
    }
}

impl SourceRule for FieldTooLong {
    fn run(&self, ctx: &mut SourceContext<'_>) {
        // lintian's `processable->fields` of a Source package: its `.dsc`, of a
        // Source tree the source paragraph of `debian/control`.
        let Some(fields) = ctx.relation_fields() else {
            return;
        };
        for message in too_long(fields) {
            ctx.diagnostic(Diagnostic::warn(message));
        }
    }
}

/// One message per field longer than the maximum that is not an allowed one.
fn too_long(fields: &ControlParagraph) -> Vec<String> {
    fields
        .names()
        .filter(|name| !ALLOWED_FIELDS.contains(name))
        .filter_map(|name| {
            let untrimmed = fields.untrimmed_value(name)?;
            if untrimmed.chars().count() <= MAXIMUM_LENGTH {
                return None;
            }
            let length = untrimmed.trim().chars().count();
            Some(format!("{name} ({length} chars > {MAXIMUM_LENGTH})"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::lint::tester::{BinaryPackageCase, BinaryPackageTester, TestFile};

    use super::*;

    fn fields(items: &[(&str, &str)]) -> BinaryPackageCase {
        items.iter().fold(
            BinaryPackageCase::from(Vec::<(&str, TestFile)>::new()),
            |case, (name, value)| case.field(*name, *value),
        )
    }

    #[test]
    fn test() {
        let at_limit = "a".repeat(MAXIMUM_LENGTH);
        let over = "a".repeat(MAXIMUM_LENGTH + 1);
        let padded = format!(" {} ", "a".repeat(MAXIMUM_LENGTH - 1));
        let pass = vec![
            BinaryPackageCase::from(Vec::<(&str, TestFile)>::new()),
            fields(&[("Depends", &at_limit)]),
            fields(&[("Description", &over)]),
            fields(&[("Static-Built-Using", &over)]),
            fields(&[("Build-Ids", &over)]),
            fields(&[("Package-List", &over)]),
            fields(&[("Installed-Build-Depends", &over)]),
            fields(&[("Checksums-Sha256", &over)]),
            fields(&[("Depends", &"é".repeat(MAXIMUM_LENGTH))]),
        ];
        let fail = vec![
            fields(&[("Depends", &over)]),
            fields(&[("Depends", &"é".repeat(MAXIMUM_LENGTH + 1))]),
            fields(&[("Provides", &"b".repeat(6000))]),
            fields(&[("Depends", &padded)]),
            fields(&[
                ("Depends", &"a".repeat(MAXIMUM_LENGTH + 1)),
                ("Suggests", &"b".repeat(MAXIMUM_LENGTH + 2)),
            ]),
            fields(&[("Homepage", &over)]).udeb(),
        ];
        BinaryPackageTester::new(FieldTooLong, pass, fail).test_and_snapshot();
    }
}

#[cfg(test)]
mod source_side_tests {
    use crate::lint::tester::{SourceTreeTester, TestFile};

    use super::*;

    fn tree(source_paragraph: &str) -> Vec<(String, TestFile)> {
        vec![(
            "debian/control".to_string(),
            TestFile::from(format!(
                "{source_paragraph}\n\nPackage: example\nArchitecture: all\nDescription: example\n extra\n"
            )),
        )]
    }

    #[test]
    fn source_tree_fields() {
        let long = "x".repeat(MAXIMUM_LENGTH + 1);
        let pass = vec![
            tree("Source: example\nMaintainer: Example <ex@example.com>"),
            // An allowed field may be long.
            tree(&format!("Source: example\nDescription: {long}")),
        ];
        let fail = vec![tree(&format!("Source: example\nX-Long: {long}"))];
        SourceTreeTester::new(FieldTooLong, pass, fail).test();
    }
}
