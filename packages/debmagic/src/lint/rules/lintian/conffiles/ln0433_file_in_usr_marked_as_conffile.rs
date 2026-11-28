use std::path::PathBuf;

use crate::declare_rule;
use crate::lint::context::BinaryPackageContext;
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::rule::BinaryPackageRule;

use super::declared::declared;

pub struct FileInUsrMarkedAsConffile;

declare_rule! {
    /// A `conffiles` line names a path under `usr/`.
    ///
    /// The path (leading `/` removed) must start with `usr/`. Each such line is
    /// reported, duplicates included. The file does not have to be installed.
    /// Extra is the path; Location is `conffiles` at that line. This is the
    /// `.deb` check, so udebs are not checked.
    FileInUsrMarkedAsConffile,
    code = "LN0433",
    tag = "file-in-usr-marked-as-conffile",
    default_selected = true,
    experimental = false,
}

impl BinaryPackageRule for FileInUsrMarkedAsConffile {
    fn run(&self, ctx: &mut BinaryPackageContext<'_>) {
        if ctx.is_udeb() {
            return;
        }
        for entry in declared(ctx) {
            if !entry.path.starts_with("usr/") {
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
            conffiles("/etc/foo\n/var/lib/foo\n"),
            conffiles("//usr/bin/foo\n"),
            conffiles("/usr/bin/foo\n").udeb(),
        ];
        let fail = vec![
            conffiles("/usr/share/foo\n/etc/foo\n/usr/gone\n"),
            conffiles("remove-on-upgrade /usr/bin/foo\n"),
            conffiles("/usr/bin/foo\n\n/usr/bin/foo\n"),
            conffiles("usr/lib/foo\n"),
        ];
        BinaryPackageTester::new(FileInUsrMarkedAsConffile, pass, fail).test_and_snapshot();
    }
}
