use anyhow::Context;

/// The source paragraph's build relationship fields, `Build-Depends` first:
/// a [`BuildScope::Clean`] needs only that one.
const BUILD_DEPENDS_FIELDS: [&str; 3] =
    ["Build-Depends", "Build-Depends-Arch", "Build-Depends-Indep"];
const BUILD_CONFLICTS_FIELDS: [&str; 3] = [
    "Build-Conflicts",
    "Build-Conflicts-Arch",
    "Build-Conflicts-Indep",
];

/// Which build relationship fields a build has to satisfy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildScope {
    /// `debian/rules clean` (and so a source build): `Build-Depends` and
    /// `Build-Conflicts` only.
    Clean,
    /// A full binary build: also the `-Arch` and `-Indep` fields.
    Full,
}

/// The relations a build has to satisfy, one comma-separated list per field,
/// with arch qualifiers and build profiles still in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildRelations {
    pub depends: Vec<String>,
    pub conflicts: Vec<String>,
}

/// The model of a package's `debian/control`.
#[derive(Debug, Clone, Default)]
pub struct Control {
    /// The source paragraph's `Rules-Requires-Root` keywords, `None` if absent.
    pub rules_requires_root: Option<Vec<String>>,
    /// The source paragraph's build relationship fields in the order of
    /// [`BUILD_DEPENDS_FIELDS`] and [`BUILD_CONFLICTS_FIELDS`], normalized
    /// to one line without empty entries; `None` if absent or empty.
    pub build_depends: [Option<String>; 3],
    pub build_conflicts: [Option<String>; 3],
    /// The binary packages it builds.
    pub binaries: Vec<String>,
}

impl Control {
    pub fn parse(content: &str) -> anyhow::Result<Self> {
        let mut paragraphs = super::deb822::parse(content)
            .into_result()
            .context("invalid deb822")?
            .into_iter();
        let source = paragraphs.next().context("no source paragraph")?;
        let relations =
            |fields: [&str; 3]| fields.map(|field| source.get(field).and_then(normalize_relations));
        Ok(Self {
            rules_requires_root: source
                .get("Rules-Requires-Root")
                .map(|value| value.split_whitespace().map(str::to_string).collect()),
            build_depends: relations(BUILD_DEPENDS_FIELDS),
            build_conflicts: relations(BUILD_CONFLICTS_FIELDS),
            binaries: paragraphs
                .filter_map(|binary| binary.get("Package").map(|name| name.trim().to_string()))
                .collect(),
        })
    }

    /// The build relations `scope` has to satisfy.
    pub fn build_relations(&self, scope: BuildScope) -> BuildRelations {
        let fields = match scope {
            BuildScope::Clean => 1,
            BuildScope::Full => 3,
        };
        let collect = |relations: &[Option<String>; 3]| {
            relations[..fields].iter().flatten().cloned().collect()
        };
        BuildRelations {
            depends: collect(&self.build_depends),
            conflicts: collect(&self.build_conflicts),
        }
    }

    /// Whether `dpkg-buildpackage` demands a gain-root command (`fakeroot`)
    /// at startup, whatever targets it runs: unless `Rules-Requires-Root`
    /// contains `no`. An absent field counts as needing one, since dpkg
    /// before 1.22.13 defaults it to `binary-targets`.
    pub fn needs_gain_root(&self) -> bool {
        self.rules_requires_root
            .as_ref()
            .is_none_or(|keywords| !keywords.iter().any(|keyword| keyword == "no"))
    }
}

/// A relations field on one line, without the empty entries a trailing
/// comma leaves (old apt rejects them); `None` if nothing remains.
fn normalize_relations(value: &str) -> Option<String> {
    let relations: Vec<String> = value
        .split(',')
        .map(|relation| relation.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|relation| !relation.is_empty())
        .collect();
    (!relations.is_empty()).then(|| relations.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test_case("Source: foo\nRules-Requires-Root: no\n", false ; "no")]
    #[test_case("Source: foo\nRules-Requires-Root: binary-targets\n", true ; "binary targets")]
    #[test_case("Source: foo\nRules-Requires-Root: dpkg/target-subcommand\n", true ; "implementation keyword")]
    #[test_case("Source: foo\n\nPackage: foo\nRules-Requires-Root: no\n", true ; "absent from source paragraph")]
    #[test_case("Source: foo\nBuild-Depends: a,\n# comment\n b\nRules-Requires-Root: no\n", false ; "comment in continuation")]
    fn test_needs_gain_root(control: &str, expected: bool) {
        assert_eq!(Control::parse(control).unwrap().needs_gain_root(), expected);
    }

    const BUILD_RELATIONS: &str = "Source: foo\n\
        Build-Depends: debhelper-compat (= 13),\n\
        # comment\n\
        \x20libfoo-dev [amd64] <!nocheck>,\n\
        Build-Depends-Indep: python3-sphinx\n\
        Build-Conflicts: libbar-dev\n\
        Build-Conflicts-Arch:\n\
        \n\
        Package: foo\n\
        Build-Depends: ignored\n";

    #[test_case(BuildScope::Clean, &["debhelper-compat (= 13), libfoo-dev [amd64] <!nocheck>"] ; "clean")]
    #[test_case(BuildScope::Full, &["debhelper-compat (= 13), libfoo-dev [amd64] <!nocheck>", "python3-sphinx"] ; "full")]
    fn test_build_relations(scope: BuildScope, depends: &[&str]) {
        let relations = Control::parse(BUILD_RELATIONS)
            .unwrap()
            .build_relations(scope);
        assert_eq!(
            relations,
            BuildRelations {
                depends: depends
                    .iter()
                    .map(|relation| relation.to_string())
                    .collect(),
                conflicts: vec!["libbar-dev".to_string()],
            }
        );
    }

    #[test]
    fn test_binaries() {
        let control = Control::parse(&format!("{BUILD_RELATIONS}\nPackage: libfoo1\n")).unwrap();
        assert_eq!(control.binaries, ["foo", "libfoo1"]);
    }
}

/// Pins of the build path's reading of `debian/control` ([`Control`]): the
/// errors it returns, and what it reads from the source paragraph and the
/// later paragraphs. Written before `Control` became a view of
/// `DebianControl`, so the switch cannot change them unnoticed.
#[cfg(test)]
mod build_pins {
    use super::*;
    use test_case::test_case;

    fn error_of(text: &str) -> String {
        format!("{:#}", Control::parse(text).expect_err("parse should fail"))
    }

    #[test]
    fn empty_text_has_no_source_paragraph() {
        assert_eq!(error_of(""), "no source paragraph");
        assert_eq!(error_of("\n\n"), "no source paragraph");
    }

    #[test]
    fn syntax_error_is_invalid_deb822_with_the_parser_error() {
        let error = error_of("not a deb822 file\n: \n");
        assert!(error.starts_with("invalid deb822: "), "{error}");
        assert!(error.len() > "invalid deb822: ".len(), "{error}");
    }

    #[test]
    fn whitespace_only_line_before_next_stanza_is_an_error() {
        // lintian reads this as a stanza end, and lint's DebianControl parses
        // it that way too (see its retry). The build path stays strict: it
        // reads `debian/control` as an error, as it always has.
        let text = "Source: libcddb\n\
Build-Depends: debhelper (>= 9)\n\
\n\
Package: libcddb2-dev\n\
Architecture: any\n\
Description: development files\n headers.\n\x20\n\
Package: libcddb2\n\
Architecture: any\n\
Description: runtime\n runtime.\n";
        assert!(error_of(text).starts_with("invalid deb822: "));
    }

    #[test]
    fn indented_hash_continuation_line_parses() {
        // deb822-lossless lexes an indented `#` as a comment; the shared
        // deb822 parse marks such lines and retries, as the build path always
        // did through `deb822::parse`.
        let text = "Source: libref-util-perl\n\
Build-Depends: debhelper-compat (= 13)\n\
\n\
Package: libref-util-perl\n\
Architecture: all\n\
Description: set of utility functions\n Ref::Util introduces.\n  # is now:\n  is_arrayref($foo)\n";
        let control = Control::parse(text).expect("indented # is continuation text");
        assert_eq!(control.binaries, ["libref-util-perl"]);
        assert_eq!(
            control.build_depends[0].as_deref(),
            Some("debhelper-compat (= 13)")
        );
    }

    #[test]
    fn first_paragraph_is_source_without_source_field() {
        // Both readings take the first paragraph as the source paragraph.
        let control = Control::parse("Package: foo\nRules-Requires-Root: no\n").unwrap();
        assert_eq!(control.rules_requires_root, Some(vec!["no".to_string()]));
        assert!(!control.needs_gain_root());
        assert!(control.binaries.is_empty());
    }

    #[test_case("Source: foo\n", None, true ; "absent counts as needing root")]
    #[test_case("Source: foo\nRules-Requires-Root:\n", Some(vec![]), true ; "empty keyword list needs root")]
    #[test_case("Source: foo\nRules-Requires-Root: no\n", Some(vec!["no"]), false ; "no")]
    #[test_case("Source: foo\nRules-Requires-Root: no  binary-targets\n", Some(vec!["no", "binary-targets"]), false ; "no among keywords")]
    #[test_case("Source: foo\nRules-Requires-Root: binary-targets\n", Some(vec!["binary-targets"]), true ; "binary targets")]
    #[test_case("Source: foo\nRules-Requires-Root: dpkg/target-subcommand\n", Some(vec!["dpkg/target-subcommand"]), true ; "implementation keyword")]
    #[test_case("Source: foo\nRules-Requires-Root: No\n", Some(vec!["No"]), true ; "keywords are case sensitive")]
    fn rules_requires_root_and_gain_root(
        text: &str,
        keywords: Option<Vec<&str>>,
        needs_root: bool,
    ) {
        let control = Control::parse(text).unwrap();
        let keywords = keywords.map(|list| list.into_iter().map(str::to_string).collect());
        assert_eq!(control.rules_requires_root, keywords);
        assert_eq!(control.needs_gain_root(), needs_root);
    }

    #[test]
    fn build_relations_are_normalized_per_field() {
        let text = "Source: foo\n\
Build-Depends:  debhelper-compat  (= 13) ,\n\
\x20libbar-dev [amd64] ,\n\
Build-Depends-Arch: arch-only\n\
Build-Depends-Indep: ,\n\
Build-Conflicts: conflict-a ,  conflict-b,\n\
Build-Conflicts-Indep: indep-conflict\n\
Build-Conflicts-Arch: arch-conflict\n";
        let control = Control::parse(text).unwrap();
        assert_eq!(
            control.build_depends,
            [
                Some("debhelper-compat (= 13), libbar-dev [amd64]".to_string()),
                Some("arch-only".to_string()),
                None,
            ]
        );
        assert_eq!(
            control.build_conflicts,
            [
                Some("conflict-a, conflict-b".to_string()),
                Some("arch-conflict".to_string()),
                Some("indep-conflict".to_string()),
            ]
        );
    }

    #[test]
    fn clean_scope_reads_build_depends_and_conflicts_only() {
        let text = "Source: foo\n\
Build-Depends: a\n\
Build-Depends-Arch: b\n\
Build-Depends-Indep: c\n\
Build-Conflicts: x\n\
Build-Conflicts-Arch: y\n\
Build-Conflicts-Indep: z\n";
        let control = Control::parse(text).unwrap();
        let clean = control.build_relations(BuildScope::Clean);
        assert_eq!(clean.depends, ["a"]);
        assert_eq!(clean.conflicts, ["x"]);
        let full = control.build_relations(BuildScope::Full);
        assert_eq!(full.depends, ["a", "b", "c"]);
        assert_eq!(full.conflicts, ["x", "y", "z"]);
    }

    #[test]
    fn binaries_are_every_later_package_name_as_written() {
        // The build path does not check names or Package-Type: an invalid
        // name, a udeb and an empty Package are all binaries, and a
        // paragraph without Package is not. `binaries` feeds the archive
        // build's apt configuration (run.rs), so this reading is load-bearing.
        let text = "Source: foo\n\
\n\
Package: foo\n\
Architecture: any\n\
\n\
Package: X\n\
Architecture: all\n\
\n\
Architecture: all\n\
Description: no package field\n\
\n\
Package: foo-udeb\n\
Package-Type: udeb\n\
\n\
Package:\n\
Architecture: all\n\
\n\
Package: foo-ddeb\n";
        let control = Control::parse(text).unwrap();
        assert_eq!(control.binaries, ["foo", "X", "foo-udeb", "", "foo-ddeb"]);
    }

    #[test]
    fn source_paragraph_is_not_a_binary() {
        let control = Control::parse("Source: foo\nPackage: foo\n").unwrap();
        assert!(control.binaries.is_empty());
    }
}
