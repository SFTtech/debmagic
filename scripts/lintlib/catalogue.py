"""The Rust Rule catalogue: every `declare_rule!` under `src/lint/rules/` and the Rule traits it implements."""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path

from lintlib.paths import LN_RULES, repo_relative


@dataclass(frozen=True)
class RuleKind:
    """One Rule trait and everything the scaffolder needs to write and register a Rule of it."""

    name: str
    trait: str
    context: str
    context_module: str  # `crate::lint::<module>` that defines `context`
    registry_list: str  # the `registry.rs` function listing the Rules of this kind
    tester: str
    case: str


KINDS: dict[str, RuleKind] = {
    kind.name: kind
    for kind in (
        RuleKind("source", "SourceRule", "SourceContext", "context", "source_rules", "SourceTreeTester", "TestCase"),
        RuleKind(
            "binary",
            "BinaryPackageRule",
            "BinaryPackageContext",
            "context",
            "binary_package_rules",
            "BinaryPackageTester",
            "BinaryPackageCase",
        ),
        RuleKind(
            "changes", "ChangesRule", "ChangesContext", "group_context", "changes_rules", "ChangesTester", "ChangesCase"
        ),
        RuleKind(
            "buildinfo",
            "BuildinfoRule",
            "BuildinfoContext",
            "group_context",
            "buildinfo_rules",
            "BuildinfoTester",
            "BuildinfoCase",
        ),
        RuleKind("group", "GroupRule", "GroupContext", "group_context", "group_rules", "GroupTester", "GroupCase"),
        RuleKind(
            "override",
            "OverrideRule",
            "OverrideContext",
            "override_pass",
            "override_rules",
            "OverrideTester",
            "OverrideCase",
        ),
    )
}
KIND_OF_TRAIT = {kind.trait: kind.name for kind in KINDS.values()}

# Tags the override pass reports: not a Rule of a Subject kind of their own.
OVERRIDE_PASS_TAGS = frozenset({"unused-override", "mismatched-override"})

# Processable type on a lintian hint line -> the Rule kind that would have to produce it.
PTYPE_TO_KIND = {
    "source": "source",
    "binary": "binary",
    "udeb": "binary",
    "changes": "changes",
    "buildinfo": "buildinfo",
}

DECLARE_RULE = re.compile(
    r"declare_rule!\s*\{.*?"
    r"(?P<name>\w+),\s*"
    r'code\s*=\s*"(?P<code>[A-Z]{2}\d{4})",\s*'
    r'tag\s*=\s*"(?P<tag>[^"]+)",\s*'
    r"default_selected\s*=\s*(?P<default_selected>true|false),\s*"
    r"experimental\s*=\s*(?P<experimental>true|false),",
    re.DOTALL,
)
IMPL_TRAIT = re.compile(rf"impl\s+({'|'.join(KIND_OF_TRAIT)})\s+for\s+(\w+)")
SEVERITY_CONSTRUCTOR = re.compile(r"Diagnostic::(error|warn)\(|Severity::(Error|Warning|Info|Pedantic)")
SEVERITY_NAMES = {"error": "error", "warn": "warning", "Error": "error", "Warning": "warning"}


@dataclass
class RustRule:
    code: str
    tag: str
    struct: str
    path: str  # repository-relative
    default_selected: bool
    experimental: bool
    impls: set[str] = field(default_factory=set)  # the kinds whose trait the struct implements
    runs_without_dsc: bool = False  # a Group Rule that also runs on a lone `.deb`
    severities: set[str] = field(default_factory=set)  # from the Diagnostic constructors

    @property
    def kinds(self) -> set[str]:
        """Applicability: the Subject kinds whose Diagnostics the Rule can produce."""
        kinds = set(self.impls)
        if "group" in kinds and self.runs_without_dsc:
            kinds.add("binary")
        # The override pass runs on the Source tree, the Source package and the Binary package.
        if "override" in kinds:
            kinds.update({"source", "binary"})
        return kinds

    def kind_for(self, ptype: str) -> str | None:
        """The Applicability that produces a hint of this processable type, if the Rule has it.

        A Group Rule's Diagnostics attach to the Source package (`source` hints) or to an
        installable (`binary`, `udeb`) or to the `.changes` (`changes`, when it needs the `.dsc` to judge it).
        """
        kinds = self.kinds
        kind = PTYPE_TO_KIND.get(ptype)
        if kind in kinds:
            return kind
        if ptype in ("source", "binary", "udeb", "changes") and "group" in kinds:
            return "group"
        return None


def parse_rule_file(path: Path) -> RustRule | None:
    text = path.read_text(encoding="utf-8")
    declared = DECLARE_RULE.search(text)
    if declared is None:
        return None
    rule = RustRule(
        code=declared["code"],
        tag=declared["tag"],
        struct=declared["name"],
        path=repo_relative(path),
        default_selected=declared["default_selected"] == "true",
        experimental=declared["experimental"] == "true",
        runs_without_dsc="fn runs_without_dsc" in text,
    )
    rule.impls = {KIND_OF_TRAIT[trait] for trait, struct in IMPL_TRAIT.findall(text) if struct == rule.struct}
    # Severity lives on the Diagnostic constructor, not in `declare_rule!`; scan non-test code.
    production = text.split("#[cfg(test)]", maxsplit=1)[0]
    for constructor, severity in SEVERITY_CONSTRUCTOR.findall(production):
        name = constructor or severity
        rule.severities.add(SEVERITY_NAMES.get(name, name.lower()))
    return rule


def load_rules(directory: Path = LN_RULES) -> list[RustRule]:
    """The Rules declared under `directory` (default: the LN Rules), in path order."""
    rules = (parse_rule_file(path) for path in sorted(directory.rglob("*.rs")))
    return [rule for rule in rules if rule is not None]


def next_free_code(rules: list[RustRule]) -> str:
    used = [int(rule.code[2:]) for rule in rules]
    return f"LN{max(used, default=0) + 1:04d}"


def rule_struct_name(tag: str) -> str:
    """`init.d-script-missing-start` -> `InitDScriptMissingStart`."""
    return "".join(word[:1].upper() + word[1:] for word in re.split(r"[^A-Za-z0-9]+", tag) if word)


def rule_file_stem(code: str, tag: str) -> str:
    """`LN0123`, `init.d-script` -> `ln0123_init_d_script`."""
    return f"{code.lower()}_{re.sub(r'[^a-z0-9]', '_', tag.lower())}"
