use crate::declare_rule;
use crate::lint::context::BinaryPackageContext;
use crate::lint::context::SourceContext;
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::lintian_overrides::LintianOverrides;
use crate::lint::rule::SourceRule;
use crate::lint::rule::{BinaryPackageRule, Severity};
use crate::lint::spelling::check_spelling_picky;

pub struct CapitalizationInOverrideComment;

declare_rule! {
    /// The `#` comment above an override in the installed override file
    /// spells a term with the wrong capitalization, such as `postgresql` for
    /// `PostgreSQL`.
    ///
    /// Reads `usr/share/lintian/overrides/<package>` (else `.gz`). Each
    /// override with a non-empty justification is checked against lintian's
    /// capitalization list, as its `check_spelling_picky` does; no spelling
    /// exceptions apply. The Location is the line above the override (the last
    /// comment line); extra is the override's Tag, then the wrong spelling and
    /// its correction. Pedantic and not selected by default, as in lintian.
    /// Udebs are checked too.
    CapitalizationInOverrideComment,
    code = "LN1762",
    tag = "capitalization-in-override-comment",
    default_selected = false,
    experimental = false,
}

impl BinaryPackageRule for CapitalizationInOverrideComment {
    fn run(&self, ctx: &mut BinaryPackageContext<'_>) {
        let Some(overrides) = ctx.lintian_overrides() else {
            return;
        };
        for diagnostic in capitalization(&overrides) {
            ctx.diagnostic(diagnostic);
        }
    }
}

impl SourceRule for CapitalizationInOverrideComment {
    fn run(&self, ctx: &mut SourceContext<'_>) {
        let Some(overrides) = ctx.lintian_overrides() else {
            return;
        };
        for diagnostic in capitalization(&overrides) {
            ctx.diagnostic(diagnostic);
        }
    }
}

/// The capitalization slips in the justification comments of the processable's
/// own override file, one Diagnostic each.
fn capitalization(overrides: &LintianOverrides) -> Vec<Diagnostic> {
    let path = overrides.path().to_path_buf();
    let mut diagnostics = Vec::new();
    for item in overrides.overrides() {
        let justification = item.justification();
        if justification.is_empty() {
            continue;
        }
        // Comments appear just above the override: point at the line before it.
        let line = item.line().saturating_sub(1);
        for (found, correction) in check_spelling_picky(justification) {
            diagnostics.push(
                Diagnostic::warn(format!("{} {found} {correction}", item.tag()))
                    .with_location(Location {
                        path: path.clone(),
                        line: Some(line),
                        column: None,
                    })
                    .with_severity(Severity::Pedantic),
            );
        }
    }
    diagnostics
}

#[cfg(test)]
mod tests {
    use crate::lint::tester::{BinaryPackageCase, BinaryPackageTester, TestFile};

    use super::*;

    fn overrides(text: &str) -> BinaryPackageCase {
        BinaryPackageCase::from(vec![(
            "usr/share/lintian/overrides/example".to_string(),
            TestFile::new(text),
        )])
    }

    #[test]
    fn binary() {
        let pass = vec![
            BinaryPackageCase::from(Vec::<(&str, TestFile)>::new()),
            overrides("example: cute-field\n"),
            // Without a justification nothing is checked.
            overrides("example: cute-field\n# postgresql\n"),
            overrides("# For PostgreSQL.\nexample: cute-field\n"),
            // Text in square brackets is not checked.
            overrides("# See [postgresql] here.\nexample: cute-field\n"),
        ];
        let fail = vec![
            overrides("# for postgresql\nexample: cute-field\n"),
            overrides("# for postgresql\nexample: cute-field\n").udeb(),
            overrides("# a meta package here\nexample: cute-field\n"),
        ];
        BinaryPackageTester::new(CapitalizationInOverrideComment, pass, fail).test_and_snapshot();
    }
}

#[cfg(test)]
mod source_side_tests {
    use crate::lint::tester::{SourceTreeTester, TestFile};

    use super::*;

    const CONTROL: &str = "Source: example\n\
         Maintainer: Example <ex@example.com>\n\
         Standards-Version: 4.7.2\n\
         \n\
         Package: example\n\
         Architecture: all\n\
         Description: example\n extra\n";

    fn tree(files: &[(&str, &str)]) -> Vec<(String, TestFile)> {
        let mut all = vec![("debian/control".to_string(), TestFile::from(CONTROL))];
        all.extend(
            files
                .iter()
                .map(|(path, text)| (path.to_string(), TestFile::from(*text))),
        );
        all
    }

    fn overrides(text: &str) -> Vec<(String, TestFile)> {
        tree(&[("debian/source/lintian-overrides", text)])
    }

    #[test]
    fn source_tree_overrides() {
        let pass = vec![overrides("# For PostgreSQL.\nexample: cute-field\n")];
        let fail = vec![overrides("# for postgresql\nexample: cute-field\n")];
        SourceTreeTester::new(CapitalizationInOverrideComment, pass, fail).test();
    }
}
