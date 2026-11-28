use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::LazyLock;

use debmagic_common::debian::deb822;
use regex::Regex;

use crate::declare_rule;
use crate::lint::context::SourceContext;
use crate::lint::debian_control::{ControlParagraph, DebianControl};
use crate::lint::diagnostic::{Diagnostic, Location};
use crate::lint::file_tree::FileTree;
use crate::lint::rule::SourceRule;

use super::overlap::{build_depends_all, comma_separated, dependency_implies};

pub struct BuildConflictsWithBuildDependency;

declare_rule! {
    /// A build-conflict is also a build-dependency.
    ///
    /// `Build-Depends`, `Build-Depends-Indep`, and `Build-Depends-Arch` are
    /// taken together. Each item of `Build-Conflicts`, `Build-Conflicts-Indep`,
    /// and `Build-Conflicts-Arch` is reported when that union implies it: the
    /// same package name, and the dependency's architecture restriction and
    /// `:arch` qualifier are at least as general. An unversioned conflict is
    /// implied whatever version the dependency names. A versioned conflict is
    /// not reported. Extra is the conflict field and the item as written.
    /// Location is `debian/control` at the line the field has in the `.dsc`
    /// that dpkg-source builds from the tree, which is the line lintian
    /// reports. Applies to the Source tree and the Source package.
    BuildConflictsWithBuildDependency,
    code = "LN0262",
    tag = "build-conflicts-with-build-dependency",
    default_selected = true,
    experimental = false,
}

const CONFLICT_FIELDS: &[&str] = &[
    "Build-Conflicts",
    "Build-Conflicts-Indep",
    "Build-Conflicts-Arch",
];

/// Source fields in the order dpkg-source writes them to the `.dsc`, after
/// `Format`, `Source`, `Binary`, `Architecture` and `Version`. Fields it does
/// not carry over (`Section`, `Priority`, `Bugs`, `Rules-Requires-Root`, ...)
/// are left out.
const DSC_HEADER_ORDER: &[&str] = &[
    "Origin",
    "Maintainer",
    "Uploaders",
    "Homepage",
    "Description",
    "Standards-Version",
    "Vcs-Browser",
    "Vcs-Arch",
    "Vcs-Bzr",
    "Vcs-Cvs",
    "Vcs-Darcs",
    "Vcs-Git",
    "Vcs-Hg",
    "Vcs-Mtn",
    "Vcs-Svn",
    "Testsuite",
    "Testsuite-Triggers",
    "Build-Depends",
    "Build-Depends-Arch",
    "Build-Depends-Indep",
    "Build-Conflicts",
    "Build-Conflicts-Arch",
    "Build-Conflicts-Indep",
];

/// One `Depends` item of `debian/tests/control` as dpkg accepts it: a name
/// (`@` allowed), an optional `:arch`, a version, an architecture list and
/// restrictions. A `${...}` substvar in the name makes dpkg reject the item.
static TEST_DEPENDS_ITEM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*([@a-zA-Z0-9][@a-zA-Z0-9+.-]*)(?::[a-zA-Z0-9][a-zA-Z0-9-]*)?(?:\s*\(\s*(?:<<|<=|=|>=|>>|[<>])\s*[^)\s]+\s*\))?(?:\s*\[[^\]]+\])?(?:(?:\s*<[^>]+>)+)?\s*$",
    )
    .expect("valid regex")
});

struct Hit {
    field: &'static str,
    item: String,
}

/// What the `.dsc` header takes from `debian/tests/control`.
#[derive(Default)]
struct Tests {
    /// The file exists, so dpkg-source writes `Testsuite: autopkgtest`.
    present: bool,
    /// The unfolded `Depends` of each stanza that has one.
    depends: Vec<String>,
}

impl SourceRule for BuildConflictsWithBuildDependency {
    fn run(&self, ctx: &mut SourceContext<'_>) {
        let hits = ctx
            .debian_control()
            .map(|control| hits(control.source()))
            .unwrap_or_default();
        if hits.is_empty() {
            return;
        }
        let tests = ctx.files().map(tests_control).unwrap_or_default();
        let lines: Vec<Option<u32>> = match ctx.debian_control() {
            Some(control) => hits
                .iter()
                .map(|hit| dsc_field_line(control, &tests, hit.field))
                .collect(),
            None => vec![None; hits.len()],
        };
        for (hit, line) in hits.into_iter().zip(lines) {
            ctx.diagnostic(
                Diagnostic::error(format!("{} {}", hit.field, hit.item)).with_location(Location {
                    path: PathBuf::from("debian/control"),
                    line,
                    column: None,
                }),
            );
        }
    }
}

fn hits(fields: &ControlParagraph) -> Vec<Hit> {
    let depend = build_depends_all(fields);
    let mut hits = Vec::new();
    for field in CONFLICT_FIELDS {
        let Some(value) = fields.unfolded_value(field) else {
            continue;
        };
        for item in comma_separated(&value) {
            if dependency_implies(&depend, item) {
                hits.push(Hit {
                    field,
                    item: item.to_string(),
                });
            }
        }
    }
    hits
}

fn tests_control(files: &FileTree) -> Tests {
    let Some(entry) = files.get("debian/tests/control") else {
        return Tests::default();
    };
    let text = files
        .read(entry)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    let depends = deb822::parse(&text)
        .into_result()
        .map(|paragraphs| {
            paragraphs
                .iter()
                .filter_map(|paragraph| paragraph.unfolded_value("Depends"))
                .collect()
        })
        .unwrap_or_default();
    Tests {
        present: true,
        depends,
    }
}

/// Line of `field` in the `.dsc` that dpkg-source writes for this tree.
///
/// Lintian reads the source paragraph from that `.dsc` and points at it in
/// `debian/control`, so the line is the `.dsc` line, not the one in
/// `debian/control`. The header starts with five fixed lines, then the fields
/// of [`DSC_HEADER_ORDER`] that have a value.
fn dsc_field_line(control: &DebianControl, tests: &Tests, field: &str) -> Option<u32> {
    let mut line = 6;
    for name in DSC_HEADER_ORDER {
        if *name == field {
            return Some(line);
        }
        line += header_lines(name, control, tests);
    }
    None
}

/// Lines dpkg-source writes for the source field `name`; zero when it writes none.
fn header_lines(name: &str, control: &DebianControl, tests: &Tests) -> u32 {
    let source = control.source();
    let declared = source
        .unfolded_value(name)
        .is_some_and(|value| !value.trim().is_empty());
    let written = match name {
        // A tests control file adds `autopkgtest`; otherwise only a manual
        // value other than `autopkgtest` survives.
        "Testsuite" => {
            tests.present
                || source.unfolded_value(name).is_some_and(|value| {
                    comma_separated(&value)
                        .iter()
                        .any(|item| *item != "autopkgtest")
                })
        }
        // A manual value is kept; otherwise it is computed from the tests.
        "Testsuite-Triggers" => {
            declared || (tests.present && !trigger_names(control, tests).is_empty())
        }
        _ => declared,
    };
    if !written {
        return 0;
    }
    match name {
        // Uploaders and the build relations are rewritten onto one line, and
        // so is the maintainer.
        "Uploaders" | "Maintainer" | "Testsuite" | "Testsuite-Triggers" => 1,
        _ if name.starts_with("Build-") => 1,
        // Any other field keeps its continuation lines.
        _ => source.untrimmed_value(name).map_or(1, |value| {
            u32::try_from(value.lines().count().max(1)).unwrap_or(1)
        }),
    }
}

/// Packages dpkg-source writes to `Testsuite-Triggers`: the names in the
/// `Depends` of each stanza it can parse, without `@` and this source's
/// binary packages.
fn trigger_names(control: &DebianControl, tests: &Tests) -> BTreeSet<String> {
    let binaries: Vec<&str> = control
        .installables()
        .iter()
        .map(|installable| installable.name())
        .collect();
    tests
        .depends
        .iter()
        .filter_map(|value| test_depends_names(value))
        .flatten()
        .filter(|name| name.as_str() != "@" && !binaries.contains(&name.as_str()))
        .collect()
}

/// The package names in one `Depends` value, or `None` when dpkg cannot parse
/// the value, which drops the whole stanza.
fn test_depends_names(value: &str) -> Option<Vec<String>> {
    comma_separated(value)
        .into_iter()
        .flat_map(|item| item.split('|'))
        .map(|alternative| {
            TEST_DEPENDS_ITEM
                .captures(alternative)
                .map(|caps| caps[1].to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::lint::tester::{SourceTreeTester, TestFile};

    use super::*;

    fn control(fields: &[(&str, &str)]) -> Vec<(&'static str, TestFile)> {
        let mut body = String::from("Source: example\n");
        for (name, value) in fields {
            body.push_str(name);
            body.push_str(": ");
            body.push_str(value);
            body.push('\n');
        }
        body.push_str("\nPackage: example\nArchitecture: all\nDescription: example\n extra\n");
        vec![("debian/control", TestFile::new(body))]
    }

    #[test]
    fn test() {
        let pass = vec![
            Vec::<(&str, TestFile)>::new(),
            control(&[("Build-Conflicts", "foo")]),
            control(&[
                ("Build-Depends", "foo (= 3) [!amd64 !i386], bar"),
                ("Build-Conflicts", "foo [amd64 i386], xlibs-dev"),
            ]),
            control(&[("Build-Depends", "foo"), ("Build-Conflicts", "foo (>= 1)")]),
            control(&[("Build-Depends", "bar | foo"), ("Build-Conflicts", "foo")]),
            control(&[
                ("Build-Depends", "foo <nocheck>"),
                ("Build-Conflicts", "foo"),
            ]),
        ];
        let fail = vec![
            control(&[
                (
                    "Build-Depends",
                    "foo (= 3) [!amd64 !i386], bar, arch-test1 [i386], arch-test2 [!i386]",
                ),
                ("Build-Depends-Indep", "debmake"),
                (
                    "Build-Conflicts",
                    "foo [amd64 i386], bar [alpha test], xlibs-dev, arch-test1 [powerpc], arch-test2 [!sparc]",
                ),
                ("Build-Conflicts-Indep", "debmake [!powerpc]"),
            ]),
            control(&[
                ("Build-Depends", "bd-conflict"),
                ("Build-Conflicts", "bd-conflict"),
            ]),
            control(&[
                ("Build-Depends-Arch", "make"),
                ("Build-Conflicts-Arch", "make"),
            ]),
            control(&[("Build-Depends", "foo (>= 2)"), ("Build-Conflicts", "foo")]),
        ];
        SourceTreeTester::new(BuildConflictsWithBuildDependency, pass, fail).test_and_snapshot();
    }

    fn dsc_line(text: &str, tests: Tests, field: &str) -> Option<u32> {
        let control = DebianControl::parse(text).expect("control parses");
        dsc_field_line(&control, &tests, field)
    }

    #[test]
    fn dsc_line_counts_header_fields_in_dpkg_order() {
        // Section, Priority, Bugs and Rules-Requires-Root are not in the .dsc.
        // Uploaders folds onto one line; Build-Depends goes before the conflicts.
        let text = "Source: pkg\nSection: misc\nPriority: optional\n\
            Maintainer: A <a@example.com>\nUploaders: B <b@example.com>,\n C <c@example.com>\n\
            Homepage: https://example.com\nOrigin: Debian\nBugs: debbugs://bugs.debian.org/\n\
            Standards-Version: 4.7.0\nVcs-Git: https://example.com/pkg.git\n\
            Rules-Requires-Root: no\nBuild-Conflicts-Indep: y [amd64], z\n\
            Build-Depends: x (>= 1),\n w | v\nBuild-Depends-Indep: u\nBuild-Conflicts: y\n\n\
            Package: bin1\nArchitecture: all\nDescription: x\n extra\n";
        assert_eq!(
            dsc_line(text, Tests::default(), "Build-Conflicts"),
            Some(14)
        );
        assert_eq!(
            dsc_line(text, Tests::default(), "Build-Conflicts-Indep"),
            Some(15)
        );
    }

    #[test]
    fn dsc_line_skips_empty_fields_and_keeps_folded_lines() {
        let text = "Source: pkg\nMaintainer: A <a@example.com>\nHomepage:\n\
            Standards-Version: 4.7.0\nVcs-Browser: https://a.example.com\n /pkg\n\
            Build-Depends-Arch:\nBuild-Depends: x\nBuild-Conflicts: y\n\n\
            Package: bin1\nArchitecture: all\nDescription: x\n extra\n";
        assert_eq!(
            dsc_line(text, Tests::default(), "Build-Conflicts"),
            Some(11)
        );
    }

    #[test]
    fn dsc_line_counts_computed_testsuite_triggers() {
        let text = "Source: pkg\nMaintainer: A <a@example.com>\nStandards-Version: 4.7.0\n\
            Build-Depends: x\nBuild-Conflicts: y\n\n\
            Package: bin1\nArchitecture: all\nDescription: x\n extra\n";
        // The first stanza has a substvar, so dpkg drops it. Only `quux`
        // survives, and `bin1` is this source's own binary.
        let tests = Tests {
            present: true,
            depends: vec![
                "@, foo, ${misc:Depends}, bin1 (= ${binary:Version}), baz | qux (>= 1)".to_string(),
                "bin1, quux [amd64]".to_string(),
            ],
        };
        assert_eq!(dsc_line(text, tests, "Build-Conflicts"), Some(11));
        let without_tests = Tests {
            present: false,
            depends: Vec::new(),
        };
        assert_eq!(dsc_line(text, without_tests, "Build-Conflicts"), Some(9));
    }
}
