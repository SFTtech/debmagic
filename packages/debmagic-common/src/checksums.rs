//! The `Files:`/`Checksums-*:` fields of `.dsc`, `.changes` and
//! `.buildinfo` files: child-file lookup, verification and rewriting.

use std::path::Path;

use anyhow::Context;
use deb822_lossless::Paragraph;
use sha2::Digest;

use crate::debian::deb822;

/// Filenames ending in `.<ext>` listed under `Files:` or any
/// `Checksums-*:` field.
pub fn child_filename(paragraph: &Paragraph, ext: &str) -> Option<String> {
    let suffix = format!(".{ext}");
    for key in paragraph.keys() {
        if key != "Files" && !key.starts_with("Checksums-") {
            continue;
        }
        for line in paragraph
            .get(&key)
            .into_iter()
            .flat_map(|v| v.lines().map(str::to_string).collect::<Vec<_>>())
        {
            if let Some(name) = line.split_whitespace().next_back()
                && name.ends_with(&suffix)
            {
                return Some(name.to_string());
            }
        }
    }
    None
}

/// The hash algorithms used by the checksum fields of a control file: the
/// `Files` field is MD5, `Checksums-Sha1` and `Checksums-Sha256` are SHA-1 and
/// SHA-256. Lintian's names for them (`md5`, `sha1`, `sha256`) are accepted in
/// any letter case, as lintian's `Check` tables do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hash {
    Md5,
    Sha1,
    Sha256,
}

impl Hash {
    /// The algorithm named `name` (`md5`, `sha1`, `sha256`), in any letter case.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "md5" => Some(Self::Md5),
            "sha1" => Some(Self::Sha1),
            "sha256" => Some(Self::Sha256),
            _ => None,
        }
    }

    /// The name as lintian's tables spell it: `md5`, `sha1`, `sha256`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Md5 => "md5",
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    /// The name as lintian's hints spell it, such as `Checksum-Md5`: `Md5`,
    /// `Sha1`, `Sha256`.
    pub fn lintian_name(self) -> &'static str {
        match self {
            Self::Md5 => "Md5",
            Self::Sha1 => "Sha1",
            Self::Sha256 => "Sha256",
        }
    }

    /// Lowercase hex digest of `data`.
    pub fn hex(self, data: &[u8]) -> String {
        match self {
            Hash::Md5 => hex_of(md5::Md5::default(), data),
            Hash::Sha1 => hex_of(sha1::Sha1::default(), data),
            Hash::Sha256 => hex_of(sha2::Sha256::default(), data),
        }
    }

    /// Lowercase hex digest of the file at `path`, read in chunks. `Err` when
    /// the file cannot be opened or read.
    pub fn hex_file(self, path: &Path) -> anyhow::Result<String> {
        let mut file = open(path)?;
        match self {
            Hash::Md5 => stream(&mut file, md5::Md5::default(), path),
            Hash::Sha1 => stream(&mut file, sha1::Sha1::default(), path),
            Hash::Sha256 => stream(&mut file, sha2::Sha256::default(), path),
        }
    }
}

fn hex_of<D: sha2::Digest>(mut hasher: D, data: &[u8]) -> String {
    hasher.update(data);
    to_hex(&hasher.finalize())
}

fn stream<D: sha2::Digest>(
    reader: &mut impl std::io::Read,
    mut hasher: D,
    path: &Path,
) -> anyhow::Result<String> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(to_hex(&hasher.finalize()))
}

fn open(path: &Path) -> anyhow::Result<std::fs::File> {
    std::fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))
}

fn to_hex(sum: &[u8]) -> String {
    sum.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The checksum fields debmagic understands, mapped to their hash.
pub const CHECKSUM_FIELDS: &[(&str, Hash)] = &[
    ("Files", Hash::Md5),
    ("Checksums-Sha1", Hash::Sha1),
    ("Checksums-Sha256", Hash::Sha256),
];

/// Every file the checksum fields list, as `dpkg-source` needs them all
/// present: the last word of each line with checksum, size and name, from
/// [`CHECKSUM_FIELDS`] in that order, each name once.
pub fn filenames(paragraph: &crate::debian::deb822::Paragraph) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (field, _) in CHECKSUM_FIELDS {
        for line in paragraph.get(field).unwrap_or_default().lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            if let [_, _, .., name] = words.as_slice()
                && words.len() >= 3
                && !names.iter().any(|known| known == name)
            {
                names.push((*name).to_string());
            }
        }
    }
    names
}

/// One checksum line: the sum and the file size that line states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checksum {
    algorithm: Hash,
    sum: String,
    size: Option<u64>,
}

impl Checksum {
    pub fn sum(&self) -> &str {
        &self.sum
    }

    /// The size this checksum line states; `None` when it is not a number.
    pub fn size(&self) -> Option<u64> {
        self.size
    }
}

/// One file as the fields describe it. `size`, `section` and `priority` come
/// from the `Files` line, so a file only named in a `Checksums-*` field has
/// none of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFile {
    name: String,
    size: Option<u64>,
    section: Option<String>,
    priority: Option<String>,
    checksums: Vec<Checksum>,
}

impl ListedFile {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            size: None,
            section: None,
            priority: None,
            checksums: Vec::new(),
        }
    }

    /// The base name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Size from the `Files` line.
    pub fn size(&self) -> Option<u64> {
        self.size
    }

    /// Archive section from the `Files` line of a `.changes` or `.buildinfo`.
    pub fn section(&self) -> Option<&str> {
        self.section.as_deref()
    }

    /// Priority from the `Files` line of a `.changes` or `.buildinfo`.
    pub fn priority(&self) -> Option<&str> {
        self.priority.as_deref()
    }

    pub fn checksums(&self) -> &[Checksum] {
        &self.checksums
    }

    pub fn checksum(&self, algorithm: Hash) -> Option<&Checksum> {
        self.checksums
            .iter()
            .find(|checksum| checksum.algorithm == algorithm)
    }
}

/// The files a control paragraph names, in the order they first appear
/// (`Files`, then `Checksums-Sha1`, then `Checksums-Sha256`). A name with a
/// `/` is dropped, as lintian ignores traversal attempts. A line that does not
/// have the expected number of fields stays readable and is recorded in
/// [`FileList::errors`]. This is the structured reading that lintian's
/// `Lintian::Processable::Fields::Files` hash is built from; the sorted names
/// lintian keeps are [`lintian_files`], and the names dpkg-source needs are
/// [`filenames`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileList {
    files: Vec<ListedFile>,
    errors: Vec<String>,
}

impl FileList {
    /// `with_section_and_priority` is for the `Files` lines of a `.changes` or
    /// `.buildinfo` (`md5 size section priority name`); a `.dsc` has
    /// `md5 size name`.
    pub fn parse(fields: &deb822::Paragraph, with_section_and_priority: bool) -> Self {
        let mut list = Self::default();
        let expected = if with_section_and_priority { 5 } else { 3 };
        for line in lines(fields.get("Files")) {
            let words: Vec<&str> = line.split_whitespace().collect();
            let Some(name) = words.last().copied() else {
                continue;
            };
            if name.contains('/') {
                continue;
            }
            if words.len() != expected {
                list.errors
                    .push(format!("Files line has {} fields: {line}", words.len()));
            }
            let size = words.get(1).and_then(|size| list.number(size, &line));
            let file = list.file_mut(name);
            file.size = size;
            if with_section_and_priority {
                file.section = words.get(2).map(|section| (*section).to_string());
                file.priority = words.get(3).map(|priority| (*priority).to_string());
            }
            if let Some(sum) = words.first() {
                list.add_checksum(name, Hash::Md5, sum, size);
            }
        }
        for (field, algorithm) in [
            ("Checksums-Sha1", Hash::Sha1),
            ("Checksums-Sha256", Hash::Sha256),
        ] {
            for line in lines(fields.get(field)) {
                let words: Vec<&str> = line.split_whitespace().collect();
                if words.len() != 3 {
                    list.errors
                        .push(format!("{field} line has {} fields: {line}", words.len()));
                    if words.len() < 3 {
                        continue;
                    }
                }
                let (sum, size, name) = (words[0], words[1], words[2]);
                if name.contains('/') {
                    continue;
                }
                let size = list.number(size, &line);
                list.add_checksum(name, algorithm, sum, size);
            }
        }
        list
    }

    fn number(&mut self, text: &str, line: &str) -> Option<u64> {
        let number = text.parse().ok();
        if number.is_none() {
            self.errors
                .push(format!("size '{text}' is not a number: {line}"));
        }
        number
    }

    fn file_mut(&mut self, name: &str) -> &mut ListedFile {
        let index = match self.files.iter().position(|file| file.name == name) {
            Some(index) => index,
            None => {
                self.files.push(ListedFile::new(name));
                self.files.len() - 1
            }
        };
        &mut self.files[index]
    }

    fn add_checksum(&mut self, name: &str, algorithm: Hash, sum: &str, size: Option<u64>) {
        self.file_mut(name).checksums.push(Checksum {
            algorithm,
            sum: sum.to_string(),
            size,
        });
    }

    pub fn files(&self) -> &[ListedFile] {
        &self.files
    }

    pub fn get(&self, name: &str) -> Option<&ListedFile> {
        self.files.iter().find(|file| file.name == name)
    }

    /// Lines that did not have the expected shape.
    pub fn errors(&self) -> &[String] {
        &self.errors
    }
}

/// The non-empty, trimmed lines of a multi-line field value.
fn lines(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// lintian's `files` keys (`Lintian::Processable::Fields::Files`), sorted: the
/// last word of each `Files` line and the third word of each `Checksums-Sha1`
/// and `Checksums-Sha256` line, blank lines skipped, any name with a `/` left
/// out. Not every file `dpkg-source` needs; see [`filenames`].
pub fn lintian_files(paragraph: &deb822::Paragraph) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for line in paragraph.get("Files").unwrap_or_default().lines() {
        if let Some(name) = line.split_whitespace().last() {
            names.insert(name);
        }
    }
    for field in ["Checksums-Sha1", "Checksums-Sha256"] {
        for line in paragraph.get(field).unwrap_or_default().lines() {
            if let Some(name) = line.split_whitespace().nth(2) {
                names.insert(name);
            }
        }
    }
    names
        .into_iter()
        .filter(|name| !name.contains('/'))
        .map(str::to_string)
        .collect()
}

/// Rewrite one `Files:`/`Checksums-*:` line: the first token is the
/// checksum, the second the size, the last the filename; entries for
/// other files pass through unchanged.
fn rewrite_checksum_line(line: &str, filename: &str, checksum: &str, size: usize) -> String {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    match tokens.as_slice() {
        [old_checksum, old_size, middle @ .., name] if *name == filename => {
            let middle = if middle.is_empty() {
                String::new()
            } else {
                format!(" {}", middle.join(" "))
            };
            format!("{checksum} {size}{middle} {name}")
        }
        _ => line.to_string(),
    }
}

/// Rewrite the size and checksum entries for the file listings in a control file
pub fn fixup_checksums(
    paragraph: &mut Paragraph,
    filename: &str,
    data: &[u8],
) -> anyhow::Result<()> {
    let size = data.len();

    for key in paragraph.keys() {
        if key.starts_with("Checksums-") && !CHECKSUM_FIELDS.iter().any(|(field, ..)| *field == key)
        {
            // An unknown checksum format would keep a stale checksum for a
            // re-signed file, producing an upload that fails verification
            // far away from here.
            anyhow::bail!("unknown checksum field '{key}:' in control file");
        }
    }

    for (key, hash) in CHECKSUM_FIELDS {
        let Some(value) = paragraph.get(key) else {
            continue;
        };
        let checksum = hash.hex(data);
        let updated = value
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| rewrite_checksum_line(line, filename, &checksum, size))
            .collect::<Vec<_>>()
            .join("\n");
        paragraph.set(key, &updated);
    }
    Ok(())
}

/// The digests of one file, for every algorithm a control file's
/// checksum fields may use.
#[derive(Debug, Clone, Default)]
pub struct Digests {
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
}

impl Digests {
    /// Digest `data` with every checksum-field algorithm at once.
    pub fn of(data: &[u8]) -> Self {
        Self {
            md5: Hash::Md5.hex(data),
            sha1: Hash::Sha1.hex(data),
            sha256: Hash::Sha256.hex(data),
        }
    }

    /// Digest the file at `path` with every checksum-field algorithm in one
    /// streaming pass, so a large tarball is read once. `Err` when the file
    /// cannot be opened or read.
    pub fn of_file(path: &Path) -> anyhow::Result<Self> {
        let mut sha256 = sha2::Sha256::default();
        let mut sha1 = sha1::Sha1::default();
        let mut md5 = md5::Md5::default();
        let mut file = open(path)?;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = std::io::Read::read(&mut file, &mut buffer)
                .with_context(|| format!("failed to read {}", path.display()))?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            sha256.update(chunk);
            sha1.update(chunk);
            md5.update(chunk);
        }
        Ok(Self {
            md5: to_hex(&md5.finalize()),
            sha1: to_hex(&sha1.finalize()),
            sha256: to_hex(&sha256.finalize()),
        })
    }

    fn for_hash(&self, hash: Hash) -> &str {
        match hash {
            Hash::Md5 => &self.md5,
            Hash::Sha1 => &self.sha1,
            Hash::Sha256 => &self.sha256,
        }
    }
}

/// Verify that the checksum entries a paragraph records for `filename`
/// match `digests`. Returns whether any entry was checked; a paragraph
/// listing no entry for the file is not an error.
pub fn verify_checksums(
    paragraph: &Paragraph,
    filename: &str,
    digests: &Digests,
) -> anyhow::Result<bool> {
    let mut checked = false;
    for (field, hash) in CHECKSUM_FIELDS {
        let Some(value) = paragraph.get(field) else {
            continue;
        };
        let actual = digests.for_hash(*hash);
        for line in value.lines().filter(|l| !l.is_empty()) {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            if tokens.last() != Some(&filename) {
                continue;
            }
            let Some(&expected) = tokens.first() else {
                continue;
            };
            checked = true;
            if actual != expected {
                anyhow::bail!("{filename} does not match the checksum {field} recorded for it");
            }
        }
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY_MD5: &str = "d41d8cd98f00b204e9800998ecf8427e";
    const EMPTY_SHA1: &str = "da39a3ee5e6b4b0d3255bfef95601890afd80709";
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn names_resolve_in_any_case() {
        assert_eq!(Hash::from_name("MD5"), Some(Hash::Md5));
        assert_eq!(Hash::from_name("sha1"), Some(Hash::Sha1));
        assert_eq!(Hash::from_name("Sha256"), Some(Hash::Sha256));
        assert_eq!(Hash::from_name("sha512"), None);
        assert_eq!(Hash::Sha256.name(), "sha256");
    }

    #[test]
    fn hex_digests_of_empty_input() {
        assert_eq!(Hash::Md5.hex(b""), EMPTY_MD5);
        assert_eq!(Hash::Sha1.hex(b""), EMPTY_SHA1);
        assert_eq!(Hash::Sha256.hex(b""), EMPTY_SHA256);
    }

    #[test]
    fn file_digests_by_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("empty.bin");
        std::fs::write(&path, b"").expect("write");

        let by_name = |name: &str| {
            Hash::from_name(name)
                .expect("known name")
                .hex_file(&path)
                .expect("digest")
        };
        assert_eq!(by_name("md5"), EMPTY_MD5);
        assert_eq!(by_name("SHA1"), EMPTY_SHA1);
        assert_eq!(by_name("sha256"), EMPTY_SHA256);
        assert!(Hash::from_name("sha512").is_none());
        assert!(Hash::Md5.hex_file(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn chunked_file_digests_match_in_memory_digests() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.bin");
        let content: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
        std::fs::write(&path, &content).expect("write");

        assert_eq!(
            Hash::Sha256.hex_file(&path).expect("digest"),
            Hash::Sha256.hex(&content)
        );
        let digests = Digests::of_file(&path).expect("digests");
        let in_memory = Digests::of(&content);
        assert_eq!(digests.md5, in_memory.md5);
        assert_eq!(digests.sha1, in_memory.sha1);
        assert_eq!(digests.sha256, in_memory.sha256);
        assert!(Digests::of_file(&dir.path().join("missing")).is_err());
    }

    fn listed_paragraph(fields: &[(&str, &str)]) -> deb822::Paragraph {
        deb822::Paragraph::from_values(fields.iter().map(|(name, value)| (*name, *value)))
    }

    #[test]
    fn file_list_changes_files_carry_section_priority_and_checksums() {
        let fields = listed_paragraph(&[
            (
                "Files",
                "\n d41d8cd98f00b204e9800998ecf8427e 12 non-free optional a.deb\n",
            ),
            ("Checksums-Sha1", "\n aaaa 12 a.deb\n bbbb 3 b.deb"),
        ]);
        let list = FileList::parse(&fields, true);
        assert!(list.errors().is_empty(), "{:?}", list.errors());
        assert_eq!(list.files().len(), 2);
        let a = list.get("a.deb").expect("a.deb");
        assert_eq!(a.size(), Some(12));
        assert_eq!(a.section(), Some("non-free"));
        assert_eq!(a.priority(), Some("optional"));
        assert_eq!(
            a.checksum(Hash::Md5).map(Checksum::sum),
            Some("d41d8cd98f00b204e9800998ecf8427e")
        );
        assert_eq!(a.checksum(Hash::Sha1).map(Checksum::sum), Some("aaaa"));
        assert!(a.checksum(Hash::Sha256).is_none());
        // Only in a Checksums field: no size, section or priority.
        let b = list.get("b.deb").expect("b.deb");
        assert_eq!(b.size(), None);
        assert_eq!(b.section(), None);
        assert_eq!(b.checksum(Hash::Sha1).and_then(Checksum::size), Some(3));
    }

    #[test]
    fn file_list_dsc_files_have_no_section() {
        let fields = listed_paragraph(&[("Files", "\n abc 5 foo_1.0.tar.xz")]);
        let list = FileList::parse(&fields, false);
        assert!(list.errors().is_empty());
        let file = list.get("foo_1.0.tar.xz").expect("tarball");
        assert_eq!(file.size(), Some(5));
        assert_eq!(file.section(), None);
    }

    #[test]
    fn file_list_traversal_names_are_dropped_and_bad_lines_recorded() {
        let fields = listed_paragraph(&[(
            "Files",
            "\n abc 5 a b ../evil.deb\n abc x s p ok.deb\n short",
        )]);
        let list = FileList::parse(&fields, true);
        let names: Vec<&str> = list.files().iter().map(ListedFile::name).collect();
        assert_eq!(names, ["ok.deb", "short"]);
        assert_eq!(list.get("ok.deb").and_then(ListedFile::size), None);
        assert_eq!(list.errors().len(), 2, "{:?}", list.errors());
    }

    /// One `.dsc` paragraph read three ways. The readings differ on purpose
    /// (order, which word is the name, and `/` names); each assertion pins one
    /// of them, so moving the code cannot merge them by accident.
    #[test]
    fn one_paragraph_three_readings() {
        let paragraph = deb822::parse(
            r#"Format: 3.0 (quilt)
Source: example
Files:
 aaaa 1 first.tar.xz
 bbbb 2 sub/ignored.tar.xz
 cccc 3 zzz.dsc
Checksums-Sha1:
 dddd 1 first.tar.xz
 eeee 2 ../escape.tar.xz
 ffff 3 aaa.asc extra
Checksums-Sha256:
 1111 1 zzz.dsc
 2222 2 mid/path.asc
 3333 3 bbb.buildinfo
"#,
        )
        .into_result()
        .expect("dsc")
        .into_iter()
        .next()
        .expect("one paragraph");

        // FileList: first-seen order; a `/` name is dropped; the Checksums
        // line with four words keeps its third word as the name and records
        // an error.
        let list = FileList::parse(&paragraph, false);
        let names: Vec<&str> = list.files().iter().map(ListedFile::name).collect();
        assert_eq!(
            names,
            ["first.tar.xz", "zzz.dsc", "aaa.asc", "bbb.buildinfo"]
        );
        assert_eq!(
            list.errors(),
            ["Checksums-Sha1 line has 4 fields: ffff 3 aaa.asc extra"]
        );

        // lintian's `files` keys: sorted; the third word of Checksums lines;
        // a `/` name is dropped.
        assert_eq!(
            lintian_files(&paragraph),
            ["aaa.asc", "bbb.buildinfo", "first.tar.xz", "zzz.dsc"]
        );

        // dpkg-source's `filenames`: first-seen order; the last word of every
        // line; `/` names are kept.
        assert_eq!(
            filenames(&paragraph),
            [
                "first.tar.xz",
                "sub/ignored.tar.xz",
                "zzz.dsc",
                "../escape.tar.xz",
                "extra",
                "mid/path.asc",
                "bbb.buildinfo",
            ]
        );
    }

    #[test]
    fn verify_checksums_matches_and_mismatches() {
        let data = b"tarball content";
        let digests = Digests::of(data);
        let control: Paragraph = format!(
            "Format: 3.0 (quilt)\nFiles:\n {} 15 debiandev optional pkg_1.0.orig.tar.xz\nChecksums-Sha256:\n {} 15 pkg_1.0.orig.tar.xz\n",
            digests.md5, digests.sha256
        )
        .parse()
        .unwrap();

        assert!(verify_checksums(&control, "pkg_1.0.orig.tar.xz", &digests).unwrap());

        // a stale tarball fails
        let stale = Digests::of(b"different content");
        assert!(verify_checksums(&control, "pkg_1.0.orig.tar.xz", &stale).is_err());

        // a file the paragraph does not list is not checked
        assert!(!verify_checksums(&control, "other.tar.xz", &digests).unwrap());
    }

    fn parse_control(content: &str) -> Paragraph {
        content.parse().unwrap()
    }

    #[test]
    fn filenames_lists_every_checksum_field_once() {
        let paragraph = crate::debian::deb822::Paragraph::from_values([
            ("Files", "\n abc 1 a.tar.xz\n short\n def 2 b.dsc"),
            ("Checksums-Sha256", "\n 123 1 a.tar.xz\n 456 3 c.asc"),
        ]);
        assert_eq!(filenames(&paragraph), ["a.tar.xz", "b.dsc", "c.asc"]);
    }

    #[test]
    fn child_filename_finds_dsc_and_buildinfo() {
        let control = parse_control(
            "Format: 1.8\nSource: pkg\nFiles:\n abc 123 pkg_1.0.dsc\n def 456 pkg_1.0.buildinfo\n ghi 789 other.txt\nChecksums-Sha256:\n xyz 123 pkg_1.0.dsc\n",
        );
        assert_eq!(
            child_filename(&control, "dsc").as_deref(),
            Some("pkg_1.0.dsc")
        );
        assert_eq!(
            child_filename(&control, "buildinfo").as_deref(),
            Some("pkg_1.0.buildinfo")
        );
        assert_eq!(child_filename(&control, "deb"), None);
    }

    #[test]
    fn fixup_rewrites_all_checksum_sections() {
        let mut control = parse_control(
            "Format: 1.8\nFiles:\n oldmd5 3 hash optional pkg_1.0.dsc\nChecksums-Sha1:\n oldsha1 3 pkg_1.0.dsc\nChecksums-Sha256:\n oldsha256 3 pkg_1.0.dsc\n",
        );
        let data = b"abc";
        fixup_checksums(&mut control, "pkg_1.0.dsc", data).unwrap();

        let md5 = Hash::Md5.hex(data);
        let joined = control.to_string();
        assert!(joined.contains(&format!("{md5} 3 hash optional pkg_1.0.dsc")));
        assert!(joined.contains(&format!(" {} 3 pkg_1.0.dsc", Hash::Sha1.hex(data))));
        assert!(joined.contains(&format!(" {} 3 pkg_1.0.dsc", Hash::Sha256.hex(data))));
    }
}
