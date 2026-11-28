use std::path::PathBuf;

use crate::declare_rule;
use crate::lint::context::BinaryPackageContext;
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::rule::BinaryPackageRule;

use super::declared::declared;

pub struct NonEtcFileMarkedAsConffile;

declare_rule! {
    /// A `conffiles` line names a path outside `etc/`.
    ///
    /// The path (leading `/` removed) must start with `etc/`. Each other line
    /// is reported, duplicates included. The file does not have to be
    /// installed. Extra is the path; Location is `conffiles` at that line.
    /// Udebs are checked too.
    NonEtcFileMarkedAsConffile,
    code = "LN0354",
    tag = "non-etc-file-marked-as-conffile",
    default_selected = true,
    experimental = false,
}

impl BinaryPackageRule for NonEtcFileMarkedAsConffile {
    fn run(&self, ctx: &mut BinaryPackageContext<'_>) {
        for entry in declared(ctx) {
            if entry.path.starts_with("etc/") {
                continue;
            }
            ctx.diagnostic(Diagnostic::error(entry.path).with_location(Location {
                path: PathBuf::from("conffiles"),
                line: Some(entry.line),
                column: None,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::lint::tester::{BinaryPackageCase, BinaryPackageTester, TestFile};

    use super::*;

    fn conffiles(body: &str) -> BinaryPackageCase {
        BinaryPackageCase::from(Vec::<(&str, TestFile)>::new())
            .control_file("conffiles", TestFile::new(body))
    }

    #[test]
    fn test() {
        let pass = vec![
            BinaryPackageCase::from(Vec::<(&str, TestFile)>::new()),
            conffiles(""),
            conffiles("/etc/foo\n/etc/rc2.d/file\netc/foo\n\n"),
            conffiles("  \n"),
        ];
        let fail = vec![
            conffiles("/usr/share/foo\n/var/cache/foo\n/etc/foo\n/usr/gone\n/var/bye\n"),
            conffiles("/var/lib/foo\n"),
            conffiles("remove-on-upgrade /usr/bin/foo\n"),
            conffiles("/usr/bin/foo\n/usr/bin/foo\n"),
            conffiles("//etc/foo\n"),
            conffiles("\n/usr/lib/foo\n").udeb(),
        ];
        BinaryPackageTester::new(NonEtcFileMarkedAsConffile, pass, fail).test_and_snapshot();
    }
}
