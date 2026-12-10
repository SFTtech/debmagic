use std::path::Path;

use anyhow::Context;

use super::deb822::{self, Paragraph};
use super::relation::PackageRelation;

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

/// `debian/control` as lintian reads it: the first Deb822 paragraph is the
/// source paragraph even without a `Source` field, and later paragraphs with
/// a valid `Package` name are its installables. Matches lintian's
/// `Lintian::Debian::Control`, not `debian_control::Control::source()`, which
/// only finds a paragraph by its `Source` field.
///
/// [`Self::package_names`] is the other reading, the build path's, which
/// keeps every later `Package` as written. Both start from the same paragraph
/// split ([`Self::from_paragraphs`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DebianControl {
    source: ControlParagraph,
    installables: Vec<Installable>,
    package_names: Vec<String>,
}

/// One Deb822 paragraph of a control file: the common [`Paragraph`] with the
/// relation fields read as lintian reads them (see [`PackageRelation`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlParagraph(Paragraph);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallablePackageType {
    Deb,
    Udeb,
}

/// A binary package in lintian's reading: a later paragraph whose `Package`
/// name passes lintian's `$PKGNAME_REGEX`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installable {
    name: String,
    package_type: InstallablePackageType,
    fields: ControlParagraph,
}

impl DebianControl {
    /// lintian's reading of the file at `path`. `None` on syntax errors
    /// (lintian leaves required-field to `syntax-error-in-control-file`).
    /// Missing files load as an empty source paragraph.
    pub fn load(path: &Path) -> Option<Self> {
        if !path.exists() {
            return Some(Self::default());
        }
        let text = std::fs::read_to_string(path).ok()?;
        Self::parse(&text)
    }

    /// lintian's reading of `text`. `None` on syntax errors. Same
    /// first-paragraph-is-source shape as [`Self::load`]. A whitespace-only
    /// line before the next stanza ends that stanza for lintian, so a text
    /// that fails only on such lines is parsed again with them blanked.
    pub fn parse(text: &str) -> Option<Self> {
        let paragraphs = deb822::parse(text)
            .into_result()
            .or_else(|_| deb822::parse(&whitespace_only_lines_as_blank(text)).into_result())
            .ok()?;
        Some(Self::from_paragraphs(paragraphs))
    }

    /// The paragraphs of a parsed control text, the first one the source
    /// paragraph (none gives an empty source paragraph). Both readings are
    /// built from this split; a caller that needs the error for a missing
    /// source paragraph checks the list itself.
    pub fn from_paragraphs(paragraphs: Vec<Paragraph>) -> Self {
        let mut paragraphs = paragraphs.into_iter();
        let source = ControlParagraph(paragraphs.next().unwrap_or_default());
        let mut package_names = Vec::new();
        let mut installables = Vec::new();
        for paragraph in paragraphs {
            let fields = ControlParagraph(paragraph);
            let Some(name) = fields.get("Package").map(str::to_owned) else {
                continue;
            };
            package_names.push(name.trim().to_owned());
            if is_installable_package_name(&name) {
                let package_type = installable_package_type(&fields);
                installables.push(Installable {
                    name,
                    package_type,
                    fields,
                });
            }
        }

        Self {
            source,
            installables,
            package_names,
        }
    }

    pub fn source(&self) -> &ControlParagraph {
        &self.source
    }

    /// lintian's installables: later paragraphs with a valid `Package` name.
    pub fn installables(&self) -> &[Installable] {
        &self.installables
    }

    /// The build path's reading of the binary packages: the `Package` of
    /// every paragraph after the source, trimmed and as written, in file
    /// order. No name check and no `Package-Type`, so an invalid name, a udeb
    /// and an empty value are all listed; a paragraph without the field is
    /// not. The archive build test runner hands these to apt
    /// (`src/test/run.rs`).
    pub fn package_names(&self) -> &[String] {
        &self.package_names
    }
}

impl ControlParagraph {
    /// A paragraph from plain `(name, value)` pairs, without text as written
    /// or line numbers.
    pub fn from_fields(
        fields: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        Self(Paragraph::from_values(fields))
    }

    /// The only paragraph of a control file, or `Err` naming `what` when
    /// the text is not valid Deb822 or not exactly one paragraph.
    pub fn parse_single(text: &str, what: &str) -> anyhow::Result<Self> {
        let mut paragraphs = deb822::parse(text)
            .into_result()
            .with_context(|| format!("{what} is not valid Deb822"))?
            .into_iter();
        let Some(first) = paragraphs.next() else {
            anyhow::bail!("{what} has no Deb822 paragraph");
        };
        if paragraphs.next().is_some() {
            anyhow::bail!("{what} is not exactly one Deb822 paragraph");
        }
        Ok(Self(first))
    }

    /// The first Deb822 paragraph of a file that may carry a PGP signature
    /// (a `.dsc`, `.changes` or `.buildinfo`). `what` names the file kind in
    /// the error. Not readable, not valid, or without a paragraph is an `Err`.
    pub fn parse_first_signed(text: &str, what: &str) -> anyhow::Result<Self> {
        let payload = deb822::strip_signature(text)
            .with_context(|| format!("{what} is not readable Deb822"))?;
        let paragraphs = deb822::parse(&payload)
            .into_result()
            .with_context(|| format!("{what} is not valid Deb822"))?;
        let Some(first) = paragraphs.into_iter().next() else {
            anyhow::bail!("{what} has no Deb822 paragraph");
        };
        Ok(Self(first))
    }

    /// The common paragraph underneath.
    pub fn paragraph(&self) -> &Paragraph {
        &self.0
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name)
    }

    pub fn declares(&self, name: &str) -> bool {
        self.0.declares(name)
    }

    /// Field names in file order, as written.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.names()
    }

    /// The value on one line (lintian's `unfolded_value`); see [`super::deb822::unfold`].
    pub fn unfolded_value(&self, name: &str) -> Option<String> {
        self.0.unfolded_value(name)
    }

    /// lintian's `untrimmed_value`; see [`Paragraph::untrimmed_value`].
    pub fn untrimmed_value(&self, name: &str) -> Option<&str> {
        self.0.untrimmed_value(name)
    }

    /// The 1-based line where the field's name is written; see
    /// [`Paragraph::position`].
    pub fn position(&self, name: &str) -> Option<u32> {
        self.0.position(name)
    }

    /// A relation field (`Depends`, `Build-Depends`, ...) read as lintian
    /// reads it (see [`PackageRelation`]). `None` when the paragraph does not
    /// declare it. Malformed text stays on the parsed alternatives.
    pub fn relation(&self, name: &str) -> Option<PackageRelation> {
        self.unfolded_value(name)
            .map(|value| PackageRelation::parse(&value))
    }

    /// The named fields AND-ed, in order. A field that is not declared is
    /// skipped. This is lintian's `Build-Depends-All` and binary `all`.
    pub fn relations_and(&self, names: &[&str]) -> PackageRelation {
        names
            .iter()
            .fold(PackageRelation::default(), |combined, name| {
                self.relation(name)
                    .map(|relation| combined.and(&relation))
                    .unwrap_or(combined)
            })
    }
}

impl Installable {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn package_type(&self) -> InstallablePackageType {
        self.package_type
    }

    pub fn fields(&self) -> &ControlParagraph {
        &self.fields
    }
}

fn installable_package_type(fields: &ControlParagraph) -> InstallablePackageType {
    let value = fields
        .get("Package-Type")
        .or_else(|| fields.get("XC-Package-Type"))
        .unwrap_or("deb");
    if value.eq_ignore_ascii_case("udeb") {
        InstallablePackageType::Udeb
    } else {
        InstallablePackageType::Deb
    }
}

/// lintian's `$PKGNAME_REGEX`: `[a-z0-9][-+\.a-z0-9]+`
fn is_installable_package_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    let mut rest_len = 0usize;
    for ch in chars {
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.')) {
            return false;
        }
        rest_len += 1;
    }
    rest_len >= 1
}

/// A whitespace-only line ends a paragraph for lintian (`Lintian::Deb822`
/// treats `/^\s*$/` as a blank line), so a file with one just before the next
/// stanza is fine for lintian. `deb822-lossless` rejects that line as an
/// "empty continuation line" and the whole file would be unavailable. Rewrites
/// such lines to empty ones, the same stanza split lintian makes. Line count
/// is unchanged, so reported lines stay correct. Used only as the retry after
/// a failed parse.
fn whitespace_only_lines_as_blank(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let ending = &line[body.len()..];
        if body.chars().all(|ch| ch == ' ' || ch == '\t') {
            out.push_str(ending);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// The model of a package's `debian/control`, as the build path reads it.
///
/// A view of [`DebianControl`]: the same paragraph split, with the build
/// fields read from the source paragraph and [`DebianControl::package_names`]
/// as the binaries. Strict where lintian is lenient: see [`Control::parse`].
#[derive(Debug, Clone, Default)]
pub struct Control {
    /// The source paragraph's `Rules-Requires-Root` keywords, `None` if absent.
    pub rules_requires_root: Option<Vec<String>>,
    /// The source paragraph's build relationship fields in the order of
    /// [`BUILD_DEPENDS_FIELDS`] and [`BUILD_CONFLICTS_FIELDS`], normalized
    /// to one line without empty entries; `None` if absent or empty.
    pub build_depends: [Option<String>; 3],
    pub build_conflicts: [Option<String>; 3],
    /// The binary packages it builds; see [`DebianControl::package_names`].
    pub binaries: Vec<String>,
}

impl Control {
    /// The build path's reading of `content`. Strict: text that is not valid
    /// Deb822 is an error, including a whitespace-only line before the next
    /// stanza, which lintian accepts and this does not retry. Text with no
    /// paragraph at all has no source paragraph and is an error too.
    pub fn parse(content: &str) -> anyhow::Result<Self> {
        let paragraphs = deb822::parse(content)
            .into_result()
            .context("invalid deb822")?;
        if paragraphs.is_empty() {
            anyhow::bail!("no source paragraph");
        }
        let control = DebianControl::from_paragraphs(paragraphs);
        let source = control.source();
        let relations =
            |fields: [&str; 3]| fields.map(|field| source.get(field).and_then(normalize_relations));
        Ok(Self {
            rules_requires_root: source
                .get("Rules-Requires-Root")
                .map(|value| value.split_whitespace().map(str::to_string).collect()),
            build_depends: relations(BUILD_DEPENDS_FIELDS),
            build_conflicts: relations(BUILD_CONFLICTS_FIELDS),
            binaries: control.package_names().to_vec(),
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

/// The DEP-8 declarations needed to provision a testbed and rerun a failed test.
#[derive(Debug, Clone, Default)]
pub struct TestsControl {
    tests: Vec<TestDeclaration>,
    depends: Vec<String>,
}

#[derive(Debug, Clone)]
struct TestDeclaration {
    name: String,
    command: String,
    needs_machine: bool,
}

impl TestsControl {
    pub fn parse(content: &str) -> anyhow::Result<Self> {
        let paragraphs = deb822::parse(content)
            .into_result()
            .context("invalid deb822 in debian/tests/control")?;
        let mut control = Self::default();
        let mut unnamed = 0;
        for paragraph in paragraphs {
            let words = |field| {
                paragraph
                    .get(field)
                    .unwrap_or_default()
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|word| !word.is_empty())
            };
            if let Some(depends) = paragraph.get("Depends") {
                control.depends.push(depends.to_string());
            }
            let needs_machine = words("Restrictions").any(|word| word == "isolation-machine");
            if paragraph.declares("Tests") {
                let dir = paragraph
                    .get("Tests-Directory")
                    .map(str::trim)
                    .filter(|dir| !dir.is_empty())
                    .unwrap_or("debian/tests");
                control
                    .tests
                    .extend(words("Tests").map(|name| TestDeclaration {
                        name: name.to_string(),
                        command: format!("{dir}/{name}"),
                        needs_machine,
                    }));
            } else if let Some(command) = paragraph.untrimmed_value("Test-Command") {
                // autopkgtest numbers only commands without a test-name feature.
                let name = words("Features")
                    .find_map(|word| word.strip_prefix("test-name="))
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        unnamed += 1;
                        format!("command{unnamed}")
                    });
                control.tests.push(TestDeclaration {
                    name,
                    command: command.trim().replace('\n', ""),
                    needs_machine,
                });
            }
        }
        Ok(control)
    }

    /// An empty selection runs all tests.
    pub fn requires_machine(&self, selected: &[String]) -> bool {
        self.tests.iter().any(|test| {
            test.needs_machine && (selected.is_empty() || selected.contains(&test.name))
        })
    }

    pub fn command(&self, name: &str) -> Option<&str> {
        self.tests
            .iter()
            .find(|test| test.name == name)
            .map(|test| test.command.as_str())
    }

    /// Relations that can be satisfied before the tested binaries are available.
    pub fn install_relations(&self, control: &Control) -> BuildRelations {
        let uses_builddeps = self.depends.iter().any(|raw| {
            raw.split([',', '|'])
                .any(|item| item.trim() == "@builddeps@")
        });
        let mut relations = if uses_builddeps {
            control.build_relations(BuildScope::Full)
        } else {
            BuildRelations::default()
        };
        if let Some(depends) = external_test_depends(&self.depends, &control.binaries) {
            relations.depends.push(depends);
        }
        relations
    }
}

fn external_test_depends(depends: &[String], own_binaries: &[String]) -> Option<String> {
    let mut deps: Vec<String> = Vec::new();
    for raw in depends {
        for item in raw.split(',') {
            let trimmed: String = item.split_whitespace().collect::<Vec<_>>().join(" ");
            if trimmed.is_empty() {
                continue;
            }
            // Split alternatives (`a | b`), dropping DEP-8 `@` tokens and
            // binaries produced by the source package itself.
            let kept_alts: Vec<&str> = trimmed
                .split('|')
                .map(str::trim)
                .filter(|alt| {
                    let pkg = alt
                        .split(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | '<' | ':'))
                        .next()
                        .unwrap_or("");
                    !pkg.is_empty()
                        && !pkg.starts_with('@')
                        && !own_binaries.iter().any(|b| b == pkg)
                })
                .collect();
            if kept_alts.is_empty() {
                continue;
            }
            let relation = kept_alts.join(" | ");
            if !deps.contains(&relation) {
                deps.push(relation);
            }
        }
    }
    (!deps.is_empty()).then(|| deps.join(", "))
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

    #[test]
    fn test_parse_autopkgtest_depends() -> anyhow::Result<()> {
        let content = "\
Tests: smoke
Depends: @, @builddeps@, python3-pytest (>= 7.0), foo, bar | baz

Tests: second
Depends: @recommends@, python3-pytest (>= 7.0), curl
";
        let control = Control::parse("Source: foo\nBuild-Depends: make\n\nPackage: foo\n")?;
        let deps = TestsControl::parse(content)?.install_relations(&control);
        assert_eq!(
            deps.depends,
            ["make", "python3-pytest (>= 7.0), bar | baz, curl"]
        );
        let own = TestsControl::parse("Tests: x\nDepends: @, foo\n")?;
        assert!(own.install_relations(&control).depends.is_empty());
        Ok(())
    }

    #[test]
    fn machine_selection_and_commands_use_autopkgtest_names() -> anyhow::Result<()> {
        let tests = TestsControl::parse(
            "Tests: fast-unit, smoke\nTests-Directory: tools\nRestrictions: isolation-container\n\n\
             Test-Command: true\nFeatures: test-name=custom-cmd\n\n\
             Test-Command: check kernel\nRestrictions: needs-root, isolation-machine\n",
        )?;
        assert!(tests.requires_machine(&[]));
        assert!(!tests.requires_machine(&["smoke".into(), "custom-cmd".into()]));
        assert!(tests.requires_machine(&["command1".into()]));
        assert_eq!(tests.command("smoke"), Some("tools/smoke"));
        assert_eq!(tests.command("custom-cmd"), Some("true"));
        assert_eq!(tests.command("command1"), Some("check kernel"));
        Ok(())
    }
}

/// Pins of the build path's reading of `debian/control` ([`Control`]): the
/// errors it returns, and what it reads from the source paragraph and the
/// later paragraphs. `Control` is a view of
/// `DebianControl`, so the build reading stays as pinned.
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

#[cfg(test)]
mod debian_control_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_control(contents: &str) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("control");
        fs::write(&path, contents).expect("write control");
        (dir, path)
    }

    #[test]
    fn missing_file_is_empty_source() {
        let path = std::env::temp_dir().join(format!("debmagic-no-control-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let control = DebianControl::load(&path).expect("missing file loads");
        assert!(!control.source().declares("Source"));
        assert!(control.installables().is_empty());
    }

    #[test]
    fn first_paragraph_is_source_without_source_field() {
        let (_dir, path) = write_control(
            "Maintainer: Example <ex@example.com>\n\
             Standards-Version: 4.7.2\n\
             \n\
             Package: example\n\
             Architecture: all\n\
             Description: example\n",
        );
        let control = DebianControl::load(&path).expect("parse");
        assert!(!control.source().declares("Source"));
        assert!(control.source().declares("Maintainer"));
        assert_eq!(control.installables().len(), 1);
        assert_eq!(control.installables()[0].name(), "example");
    }

    #[test]
    fn udeb_package_type_from_xc_field() {
        let (_dir, path) = write_control(
            "Source: example\n\
             \n\
             Package: example-udeb\n\
             XC-Package-Type: udeb\n\
             Architecture: all\n\
             Description: udeb\n",
        );
        let control = DebianControl::load(&path).expect("parse");
        assert_eq!(
            control.installables()[0].package_type(),
            InstallablePackageType::Udeb
        );
    }

    #[test]
    fn invalid_package_name_is_not_an_installable() {
        let (_dir, path) = write_control(
            "Source: example\n\
             \n\
             Package: X\n\
             Architecture: all\n\
             Description: too short and uppercase\n",
        );
        let control = DebianControl::load(&path).expect("parse");
        assert!(control.installables().is_empty());
    }

    #[test]
    fn syntax_error_is_unavailable() {
        let (_dir, path) = write_control("not a deb822 file\n: \n");
        assert!(DebianControl::load(&path).is_none());
        assert!(DebianControl::parse("not a deb822 file\n: \n").is_none());
    }

    #[test]
    fn whitespace_only_line_ends_stanza_like_lintian() {
        // libcddb's debian/control ends the libcddb2-dev stanza with a line
        // holding one space, directly followed by the next stanza. lintian
        // reads that as a paragraph end; the lossless parser alone does not.
        let text = "Source: libcddb\n\
Build-Depends: debhelper (>= 9),\n  debhelper-compat (= 13)\n\
\n\
Package: libcddb2-dev\n\
Architecture: any\n\
Description: development files\n headers.\n\x20\n\
Package: libcddb2\n\
Architecture: any\n\
Description: runtime\n runtime.\n";
        let parsed = DebianControl::parse(text).expect("blank continuation parses");
        assert_eq!(
            parsed.source().get("Build-Depends"),
            Some("debhelper (>= 9),\ndebhelper-compat (= 13)")
        );
        assert_eq!(parsed.installables().len(), 2);
        assert_eq!(parsed.installables()[0].name(), "libcddb2-dev");
        assert_eq!(parsed.installables()[1].name(), "libcddb2");
    }

    #[test]
    fn whitespace_only_line_after_blank_line_ends_stanza_like_lintian() {
        // prrte's debian/control has a blank line and then a line holding one
        // space before the next stanza. lintian treats both as blank lines.
        let text = "Source: prrte\n\
Build-Depends: debhelper-compat (= 14)\n\
\n\
Package: libprrte-dev\n\
Architecture: any\n\
Description: development files\n headers.\n\
\n\
\x20\n\
Package: libprrte5\n\
Architecture: any\n\
Description: runtime\n runtime.\n";
        let parsed = DebianControl::parse(text).expect("blank line then whitespace line parses");
        assert_eq!(
            parsed.source().get("Build-Depends"),
            Some("debhelper-compat (= 14)")
        );
        assert_eq!(parsed.installables().len(), 2);
        assert_eq!(parsed.installables()[1].name(), "libprrte5");
    }

    #[test]
    fn indented_hash_continuation_line_parses_like_lintian() {
        // libref-util-perl's Description has `  # is now:`: an indented `#`
        // is text for dpkg and lintian, not a comment. Without it the whole
        // file is unavailable and debhelper-compat is not seen.
        let text = "Source: libref-util-perl\n\
Priority: optional\n\
Build-Depends: debhelper-compat (= 13)\n\
\n\
Package: libref-util-perl\n\
Architecture: all\n\
Description: set of utility functions\n Ref::Util introduces.\n .\n  ref $foo eq 'ARRAY'\n  # is now:\n  is_arrayref($foo)\n";
        let parsed = DebianControl::parse(text).expect("indented # is continuation text");
        assert_eq!(
            parsed.source().get("Build-Depends"),
            Some("debhelper-compat (= 13)")
        );
        assert_eq!(parsed.source().position("Priority"), Some(2));
        assert_eq!(parsed.installables().len(), 1);
        assert_eq!(
            parsed.installables()[0].fields().get("Description"),
            Some(
                "set of utility functions\nRef::Util introduces.\n.\nref $foo eq 'ARRAY'\n# is now:\nis_arrayref($foo)"
            )
        );
    }

    #[test]
    fn parse_matches_load() {
        let text = "Source: example\n\
             Maintainer: Example <ex@example.com>\n\
             \n\
             Package: example\n\
             Architecture: all\n\
             Description: example\n";
        let parsed = DebianControl::parse(text).expect("parse");
        assert_eq!(parsed.source().get("Source"), Some("example"));
        assert_eq!(parsed.installables().len(), 1);
    }

    #[test]
    fn position_is_the_line_of_each_field_name() {
        let text = "Source: example\n\
             Maintainer: Example <ex@example.com>\n\
             Vcs-Git: https://example.org/repo.git\n\
             \n\
             # comment before the stanza\n\
             Package: example\n\
             Architecture: all\n\
             Description: example\n extra\n\
             Priority: optional\n";
        let parsed = DebianControl::parse(text).expect("parse");
        assert_eq!(parsed.source().position("Source"), Some(1));
        assert_eq!(parsed.source().position("vcs-git"), Some(3));
        assert_eq!(parsed.source().position("Missing"), None);
        let installable = &parsed.installables()[0];
        assert_eq!(installable.fields().position("Package"), Some(6));
        assert_eq!(installable.fields().position("Description"), Some(8));
        assert_eq!(installable.fields().position("Priority"), Some(10));
    }

    #[test]
    fn position_is_none_for_plain_values() {
        let paragraph = ControlParagraph::from_fields([("Source", "example")]);
        assert_eq!(paragraph.position("Source"), None);
        assert_eq!(paragraph.get("Source"), Some("example"));
    }
}

#[cfg(test)]
mod armour_pins {
    use super::*;

    const SIGNED: &str = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSource: example\nVersion: 1.0-1\n\n-----BEGIN PGP SIGNATURE-----\n\nfakesig\n-----END PGP SIGNATURE-----\n";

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

    /// `parse_first_signed` on every armour case, pinned to what lint does
    /// today: it always strips with debian-control's `strip_pgp_signature`,
    /// and a text whose first line is not the BEGIN line passes through
    /// unchanged and fails in the Deb822 parse.
    #[test]
    fn armour_pinned_parse_first_signed() {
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
                "err Changes is not valid Deb822: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "leading blank lines",
                "err Changes is not valid Deb822: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "leading spaces",
                "err Changes is not valid Deb822: unexpected indentation without field",
            ),
            (
                "crlf signed",
                r#"ok Source=Some("example") Version=Some("1.0-1")"#,
            ),
            (
                "begin line with trailing text",
                "err Changes is not valid Deb822: unexpected token at paragraph level: Some(ERROR)",
            ),
            (
                "missing payload",
                "err Changes is not readable Deb822: missing payload",
            ),
            (
                "missing signature",
                "err Changes is not readable Deb822: missing PGP signature",
            ),
            (
                "truncated signature",
                "err Changes is not readable Deb822: truncated PGP signature",
            ),
            (
                "junk after signature",
                "err Changes is not readable Deb822: junk after PGP signature",
            ),
            (
                "signed with empty payload",
                "err Changes has no Deb822 paragraph",
            ),
            ("empty", "err Changes has no Deb822 paragraph"),
        ];
        let actual: Vec<(&str, String)> = armour_cases()
            .into_iter()
            .map(|(name, text)| {
                let outcome = match ControlParagraph::parse_first_signed(&text, "Changes") {
                    Ok(paragraph) => format!(
                        "ok Source={:?} Version={:?}",
                        paragraph.get("Source"),
                        paragraph.get("Version")
                    ),
                    Err(error) => format!(
                        "err {}",
                        format!("{error:#}").lines().next().unwrap_or_default()
                    ),
                };
                (name, outcome)
            })
            .collect();
        let expected: Vec<(&str, String)> = expected
            .into_iter()
            .map(|(name, outcome)| (name, outcome.to_string()))
            .collect();
        assert_eq!(actual, expected);
    }
}
