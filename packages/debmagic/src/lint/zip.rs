//! A minimal zip reader: the central directory and the members' bytes.
//!
//! Lintian reads jar files with `Archive::Zip`; this reads what lintian reads
//! from them (member names, directories, and the content of the members it
//! looks into) and fails with `Archive::Zip`'s error texts where they do not
//! depend on the host (`$!`, the temporary path). Zip64 archives, encryption,
//! and compression methods other than stored and deflate are not supported;
//! an archive that needs them fails like any other unreadable member.

use std::io::Read;

use flate2::Crc;
use flate2::read::DeflateDecoder;

const EOCD_SIGNATURE: &[u8; 4] = b"PK\x05\x06";
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const EOCD_SIGNATURE_NUMBER: u32 = 0x0605_4b50;
/// Length of the end of central directory record without its signature.
const EOCD_LENGTH: usize = 18;
const CENTRAL_HEADER_LENGTH: usize = 42;
const LOCAL_HEADER_LENGTH: usize = 26;
/// `Archive::Zip` looks for the end of central directory in the last
/// `$Archive::Zip::ChunkSize` bytes.
const EOCD_SEARCH_WINDOW: usize = 32768;
const ZIP64_RECORD_SIGNATURE_NUMBER: u32 = 0x0606_4b50;
const ZIP64_LOCATOR_SIGNATURE_NUMBER: u32 = 0x0706_4b50;
/// Length of the zip64 locator, which ends right before the end of central
/// directory record.
const ZIP64_LOCATOR_LENGTH: usize = 20;
/// Length of the zip64 end of central directory record.
const ZIP64_RECORD_LENGTH: usize = 56;
const ZIP64_EXTRA_ID: u16 = 0x0001;

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([field[0], field[1], field[2], field[3]]))
}

fn le_u64(bytes: &[u8], at: usize) -> Option<u64> {
    let field = bytes.get(at..at.checked_add(8)?)?;
    let mut value = [0u8; 8];
    value.copy_from_slice(field);
    Some(u64::from_le_bytes(value))
}

/// The size and offset of the central directory, and where it ends, for an
/// archive whose end of central directory record has zip64 markers. The
/// zip64 locator sits right before the end record and points at the zip64
/// record, which follows the central directory.
fn zip64_directory(bytes: &[u8], eocd: usize) -> Result<(u64, u64, usize), ZipError> {
    let locator = eocd
        .checked_sub(ZIP64_LOCATOR_LENGTH)
        .filter(|&at| le_u32(bytes, at) == Some(ZIP64_LOCATOR_SIGNATURE_NUMBER))
        .ok_or_else(|| ZipError::format("unexpected zip64 marker values in EOCD"))?;
    let record = le_u64(bytes, locator + 8)
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or_else(|| ZipError::io("reading zip64 end of central directory"))?;
    let fields = bytes
        .get(record..record.saturating_add(ZIP64_RECORD_LENGTH))
        .ok_or_else(|| ZipError::io("reading zip64 end of central directory"))?;
    if le_u32(fields, 0) != Some(ZIP64_RECORD_SIGNATURE_NUMBER) {
        return Err(ZipError::format(
            "bad signature in zip64 end of central directory",
        ));
    }
    let size = le_u64(fields, 40).unwrap_or_default();
    let offset = le_u64(fields, 48).unwrap_or_default();
    Ok((size, offset, record))
}

/// The values of a zip64 extra field, when the extra field has one.
fn zip64_values(extra: &[u8]) -> Vec<u64> {
    let mut rest = extra;
    while rest.len() >= 4 {
        let id = u16::from_le_bytes([rest[0], rest[1]]);
        let size = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
        let Some(data) = rest.get(4..4 + size) else {
            break;
        };
        if id == ZIP64_EXTRA_ID {
            return data
                .as_chunks::<8>()
                .0
                .iter()
                .map(|chunk| u64::from_le_bytes(*chunk))
                .collect();
        }
        rest = &rest[4 + size..];
    }
    Vec::new()
}

/// Why a zip archive could not be read, in `Archive::Zip`'s words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipError(String);

impl ZipError {
    fn format(message: impl std::fmt::Display) -> Self {
        Self(format!("format error: {message}"))
    }

    /// `Archive::Zip`'s I/O error text, which ends in the host's `$!`; this is
    /// the part before it.
    fn io(message: impl std::fmt::Display) -> Self {
        Self(format!("IO error: {message} :"))
    }

    pub fn message(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ZipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One member as the central directory lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipMember {
    name: String,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: usize,
}

impl ZipMember {
    /// The member name, read lossily as UTF-8.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `Archive::Zip`'s `isDirectory`: the name ends in `/` and the member is
    /// empty.
    pub fn is_directory(&self) -> bool {
        self.name.ends_with('/') && self.uncompressed_size == 0
    }
}

/// A zip archive whose central directory has been read.
#[derive(Debug)]
pub struct ZipArchive<'a> {
    bytes: &'a [u8],
    members: Vec<ZipMember>,
    /// Bytes in front of the archive proper, which shift every offset.
    prefix: usize,
    /// Whether the central directory does not start at the offset its end
    /// record gives.
    shifted: bool,
}

impl<'a> ZipArchive<'a> {
    /// Reads the central directory of `bytes`. `file_name` is the path
    /// `Archive::Zip` would name in a "bad signature" message.
    pub fn parse(bytes: &'a [u8], file_name: &str) -> Result<Self, ZipError> {
        if bytes.len() < EOCD_LENGTH + 4 {
            return Err(ZipError::format("file is too short"));
        }
        let window = bytes.len().saturating_sub(EOCD_SEARCH_WINDOW);
        let eocd = bytes[window..]
            .windows(4)
            .rposition(|candidate| candidate == EOCD_SIGNATURE)
            .map(|position| window + position)
            .ok_or_else(|| ZipError::format("can't find EOCD signature"))?;
        let record = bytes
            .get(eocd + 4..eocd + 4 + EOCD_LENGTH)
            .ok_or_else(|| ZipError::io("reading end of central directory"))?;
        let word =
            |offset: usize| u32::from(u16::from_le_bytes([record[offset], record[offset + 1]]));
        let double = |offset: usize| {
            u32::from_le_bytes([
                record[offset],
                record[offset + 1],
                record[offset + 2],
                record[offset + 3],
            ])
        };
        let (disk, cd_disk, entries_on_disk, entries, directory_size, directory_offset) =
            (word(0), word(2), word(4), word(6), double(8), double(12));
        // A zip64 locator, or markers in the record, say the central directory
        // ends at the zip64 end of central directory record, which follows it.
        let locator = eocd
            .checked_sub(ZIP64_LOCATOR_LENGTH)
            .is_some_and(|at| le_u32(bytes, at) == Some(ZIP64_LOCATOR_SIGNATURE_NUMBER));
        let zip64 = locator
            || [disk, cd_disk, entries_on_disk, entries].contains(&0xffff)
            || directory_size == 0xffff_ffff
            || directory_offset == 0xffff_ffff;
        let (directory_size, directory_offset, directory_end) = if zip64 {
            zip64_directory(bytes, eocd)?
        } else {
            (u64::from(directory_size), u64::from(directory_offset), eocd)
        };
        let directory_size = usize::try_from(directory_size).unwrap_or(usize::MAX);
        let directory_offset = usize::try_from(directory_offset).unwrap_or(usize::MAX);
        let start = directory_end
            .checked_sub(directory_size)
            .ok_or_else(|| ZipError::io("Can't seek"))?;
        // Garbage in front of the archive moves every offset by this much.
        let prefix = start.saturating_sub(directory_offset);
        let shifted = start != directory_offset;

        let mut members = Vec::new();
        let mut position = start;
        loop {
            if position >= directory_end {
                break;
            }
            let signature = bytes
                .get(position..position + 4)
                .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
                .ok_or_else(|| ZipError::io("reading header signature"))?;
            if signature == EOCD_SIGNATURE_NUMBER || signature == ZIP64_RECORD_SIGNATURE_NUMBER {
                break;
            }
            if signature != CENTRAL_SIGNATURE {
                return Err(ZipError::format(format!(
                    "bad signature: 0x{signature:08x} at offset {position} in file {file_name}"
                )));
            }
            let header = bytes
                .get(position + 4..position + 4 + CENTRAL_HEADER_LENGTH)
                .ok_or_else(|| ZipError::io("reading central dir header"))?;
            let short = |offset: usize| {
                usize::from(u16::from_le_bytes([header[offset], header[offset + 1]]))
            };
            let long = |offset: usize| {
                u32::from_le_bytes([
                    header[offset],
                    header[offset + 1],
                    header[offset + 2],
                    header[offset + 3],
                ])
            };
            let (name_length, extra_length, comment_length) = (short(24), short(26), short(28));
            let method = short(6) as u16;
            let mut compressed_size = u64::from(long(16));
            let mut uncompressed_size = u64::from(long(20));
            let mut local_header_offset = u64::from(long(38));
            let name_start = position + 4 + CENTRAL_HEADER_LENGTH;
            let name = bytes
                .get(name_start..name_start + name_length)
                .ok_or_else(|| ZipError::io("reading central dir filename"))?;
            let after = name_start + name_length;
            if after + extra_length > bytes.len() {
                return Err(ZipError::io("reading central dir extra field"));
            }
            if after + extra_length + comment_length > bytes.len() {
                return Err(ZipError::io("reading central dir file comment"));
            }
            // A value the header marks with 0xffffffff is in the zip64 extra
            // field, in this order.
            let mut wide = zip64_values(&bytes[after..after + extra_length]).into_iter();
            let mut zip64_value = |value: &mut u64| -> Result<(), ZipError> {
                if *value == 0xffff_ffff {
                    *value = wide
                        .next()
                        .ok_or_else(|| ZipError::format("zip64 extra field too short"))?;
                }
                Ok(())
            };
            zip64_value(&mut uncompressed_size)?;
            zip64_value(&mut compressed_size)?;
            zip64_value(&mut local_header_offset)?;
            // `Archive::Zip` trusts the compressed size of a stored member.
            if method == 0 && uncompressed_size != compressed_size {
                uncompressed_size = compressed_size;
            }
            members.push(ZipMember {
                name: String::from_utf8_lossy(name).into_owned(),
                method,
                crc32: long(12),
                compressed_size,
                uncompressed_size,
                local_header_offset: usize::try_from(local_header_offset).unwrap_or(usize::MAX),
            });
            position = after + extra_length + comment_length;
        }
        Ok(Self {
            bytes,
            members,
            prefix,
            shifted,
        })
    }

    /// Whether the central directory is not where the end of central
    /// directory says it starts: `unzip` warns about the extra bytes, so it
    /// exits non-zero on the archive.
    pub fn is_shifted(&self) -> bool {
        self.shifted
    }

    /// The members in central directory order.
    pub fn members(&self) -> &[ZipMember] {
        &self.members
    }

    /// The uncompressed content of `member`. Fails on a bad local header,
    /// an unsupported compression method, a damaged stream, or a CRC that
    /// does not match the central directory.
    pub fn contents(&self, member: &ZipMember) -> Result<Vec<u8>, ZipError> {
        let offset = member.local_header_offset + self.prefix;
        let signature = self
            .bytes
            .get(offset..offset + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .ok_or_else(|| ZipError::io("reading header signature"))?;
        if signature != LOCAL_SIGNATURE {
            return Err(ZipError::format(format!(
                "bad signature: 0x{signature:08x} at offset {offset}"
            )));
        }
        let header = self
            .bytes
            .get(offset + 4..offset + 4 + LOCAL_HEADER_LENGTH)
            .ok_or_else(|| ZipError::io("reading local header"))?;
        let name_length = usize::from(u16::from_le_bytes([header[22], header[23]]));
        let extra_length = usize::from(u16::from_le_bytes([header[24], header[25]]));
        let data_start = offset + 4 + LOCAL_HEADER_LENGTH + name_length + extra_length;
        let data = usize::try_from(member.compressed_size)
            .ok()
            .and_then(|size| self.bytes.get(data_start..data_start.checked_add(size)?))
            .ok_or_else(|| ZipError::io("reading file data"))?;
        let contents = match member.method {
            0 => data.to_vec(),
            8 => {
                let mut contents = Vec::new();
                DeflateDecoder::new(data)
                    .read_to_end(&mut contents)
                    .map_err(|_| ZipError::format("error inflating"))?;
                contents
            }
            method => {
                return Err(ZipError::format(format!(
                    "unsupported compression method {method}"
                )));
            }
        };
        let mut crc = Crc::new();
        crc.update(&contents);
        if crc.sum() != member.crc32 {
            return Err(ZipError::format("CRC mismatch"));
        }
        Ok(contents)
    }
}

/// Builds small zip archives for tests.
#[cfg(test)]
pub(crate) struct TestZip {
    members: Vec<(String, Vec<u8>, bool)>,
}

#[cfg(test)]
impl TestZip {
    pub fn new() -> Self {
        Self {
            members: Vec::new(),
        }
    }

    /// A deflated member.
    pub fn member(mut self, name: &str, contents: &[u8]) -> Self {
        self.members
            .push((name.to_string(), contents.to_vec(), true));
        self
    }

    /// A stored member.
    pub fn stored(mut self, name: &str, contents: &[u8]) -> Self {
        self.members
            .push((name.to_string(), contents.to_vec(), false));
        self
    }

    pub fn build(&self) -> Vec<u8> {
        use std::io::Write;

        let mut out = Vec::new();
        let mut directory = Vec::new();
        for (name, contents, deflate) in &self.members {
            let mut crc = Crc::new();
            crc.update(contents);
            let data = if *deflate {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(contents).expect("in-memory write");
                encoder.finish().expect("in-memory finish")
            } else {
                contents.clone()
            };
            let method: u16 = if *deflate { 8 } else { 0 };
            let offset = out.len() as u32;
            out.extend_from_slice(&LOCAL_SIGNATURE.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&crc.sum().to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(contents.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&data);

            directory.extend_from_slice(&CENTRAL_SIGNATURE.to_le_bytes());
            directory.extend_from_slice(&20u16.to_le_bytes());
            directory.extend_from_slice(&20u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&method.to_le_bytes());
            directory.extend_from_slice(&0u32.to_le_bytes());
            directory.extend_from_slice(&crc.sum().to_le_bytes());
            directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
            directory.extend_from_slice(&(contents.len() as u32).to_le_bytes());
            directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            directory.extend_from_slice(&0u32.to_le_bytes());
            directory.extend_from_slice(&offset.to_le_bytes());
            directory.extend_from_slice(name.as_bytes());
        }
        let directory_offset = out.len() as u32;
        out.extend_from_slice(&directory);
        out.extend_from_slice(EOCD_SIGNATURE);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(self.members.len() as u16).to_le_bytes());
        out.extend_from_slice(&(self.members.len() as u16).to_le_bytes());
        out.extend_from_slice(&(directory.len() as u32).to_le_bytes());
        out.extend_from_slice(&directory_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    /// The stored members in a zip64 archive: every size and offset is in a
    /// zip64 extra field, and the end record has markers.
    pub fn build_zip64(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for (name, contents, _) in &self.members {
            let mut crc = Crc::new();
            crc.update(contents);
            let offset = out.len() as u64;
            let size = contents.len() as u32;
            out.extend_from_slice(&LOCAL_SIGNATURE.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&[0u8; 2]);
            out.extend_from_slice(&[0u8; 2]);
            out.extend_from_slice(&[0u8; 4]);
            out.extend_from_slice(&crc.sum().to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0u8; 2]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(contents);

            directory.extend_from_slice(&CENTRAL_SIGNATURE.to_le_bytes());
            directory.extend_from_slice(&45u16.to_le_bytes());
            directory.extend_from_slice(&45u16.to_le_bytes());
            directory.extend_from_slice(&[0u8; 8]);
            directory.extend_from_slice(&crc.sum().to_le_bytes());
            directory.extend_from_slice(&u32::MAX.to_le_bytes());
            directory.extend_from_slice(&u32::MAX.to_le_bytes());
            directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
            directory.extend_from_slice(&(4u16 + 24).to_le_bytes());
            // Comment length, disk start, internal and external attributes.
            directory.extend_from_slice(&[0u8; 10]);
            directory.extend_from_slice(&u32::MAX.to_le_bytes());
            directory.extend_from_slice(name.as_bytes());
            directory.extend_from_slice(&ZIP64_EXTRA_ID.to_le_bytes());
            directory.extend_from_slice(&24u16.to_le_bytes());
            for value in [size as u64, size as u64, offset] {
                directory.extend_from_slice(&value.to_le_bytes());
            }
        }
        let directory_offset = out.len() as u64;
        out.extend_from_slice(&directory);
        let record = out.len() as u64;
        out.extend_from_slice(&ZIP64_RECORD_SIGNATURE_NUMBER.to_le_bytes());
        out.extend_from_slice(&44u64.to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&[0u8; 8]);
        let count = self.members.len() as u64;
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&(directory.len() as u64).to_le_bytes());
        out.extend_from_slice(&directory_offset.to_le_bytes());
        out.extend_from_slice(&ZIP64_LOCATOR_SIGNATURE_NUMBER.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&record.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(EOCD_SIGNATURE);
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&0xffffu16.to_le_bytes());
        out.extend_from_slice(&0xffffu16.to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_member_names_directories_and_contents() {
        let bytes = TestZip::new()
            .stored("META-INF/", b"")
            .member("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n")
            .stored("a/B.class", b"\xca\xfe\xba\xbe\0\0\0\x34")
            .build();
        let zip = ZipArchive::parse(&bytes, "x.jar").expect("zip");
        let names: Vec<_> = zip.members().iter().map(ZipMember::name).collect();
        assert_eq!(names, ["META-INF/", "META-INF/MANIFEST.MF", "a/B.class"]);
        assert!(zip.members()[0].is_directory());
        assert!(!zip.members()[1].is_directory());
        assert_eq!(
            zip.contents(&zip.members()[1]).expect("deflated"),
            b"Manifest-Version: 1.0\n"
        );
        assert_eq!(
            zip.contents(&zip.members()[2]).expect("stored"),
            b"\xca\xfe\xba\xbe\0\0\0\x34"
        );
    }

    #[test]
    fn an_empty_archive_has_no_members() {
        let bytes = TestZip::new().build();
        assert!(
            ZipArchive::parse(&bytes, "x.jar")
                .expect("zip")
                .members()
                .is_empty()
        );
    }

    #[test]
    fn a_truncated_archive_has_no_eocd() {
        let bytes = TestZip::new().member("a", b"hello hello hello").build();
        let error = ZipArchive::parse(&bytes[..bytes.len() - 30], "x.jar").unwrap_err();
        assert_eq!(error.message(), "format error: can't find EOCD signature");
        let error = ZipArchive::parse(b"PK\x03\x04short", "x.jar").unwrap_err();
        assert_eq!(error.message(), "format error: file is too short");
    }

    #[test]
    fn a_bad_central_directory_signature_names_the_offset_and_file() {
        let mut bytes = TestZip::new().stored("a", b"x").build();
        let central = bytes
            .windows(4)
            .position(|w| w == CENTRAL_SIGNATURE.to_le_bytes())
            .expect("central directory");
        bytes[central] = b'X';
        let error = ZipArchive::parse(&bytes, "usr/share/java/x.jar").unwrap_err();
        assert_eq!(
            error.message(),
            format!(
                "format error: bad signature: 0x{:08x} at offset {central} in file usr/share/java/x.jar",
                u32::from_le_bytes([b'X', 0x4b, 0x01, 0x02])
            )
        );
    }

    #[test]
    fn a_damaged_member_fails_to_read_but_the_archive_parses() {
        let mut bytes = TestZip::new().stored("a", b"hello").build();
        let data = bytes.windows(5).position(|w| w == b"hello").expect("data");
        bytes[data] = b'j';
        let zip = ZipArchive::parse(&bytes, "x.jar").expect("zip");
        assert_eq!(
            zip.contents(&zip.members()[0]).unwrap_err().message(),
            "format error: CRC mismatch"
        );
    }

    #[test]
    fn zip64_records_and_extra_fields_give_the_central_directory() {
        let bytes = TestZip::new()
            .stored("a.txt", b"hello")
            .stored("b/", b"")
            .build_zip64();
        let zip = ZipArchive::parse(&bytes, "x.jar").expect("zip64");
        let names: Vec<_> = zip.members().iter().map(ZipMember::name).collect();
        assert_eq!(names, ["a.txt", "b/"]);
        assert_eq!(zip.members()[0].uncompressed_size, 5);
        assert_eq!(zip.members()[0].local_header_offset, 0);
        assert!(!zip.is_shifted());
        assert_eq!(zip.contents(&zip.members()[0]).expect("stored"), b"hello");
    }

    #[test]
    fn a_zip64_locator_ends_the_directory_before_its_record() {
        // Classic end fields, with the zip64 record and locator between the
        // central directory and the end record.
        let classic = TestZip::new().stored("a.txt", b"hello").build();
        let eocd = classic.len() - 22;
        let size = u64::from(le_u32(&classic, eocd + 12).expect("size"));
        let offset = u64::from(le_u32(&classic, eocd + 16).expect("offset"));
        let mut bytes = classic[..eocd].to_vec();
        bytes.extend(ZIP64_RECORD_SIGNATURE_NUMBER.to_le_bytes());
        bytes.extend(44u64.to_le_bytes());
        bytes.extend([45u8, 0, 45, 0]);
        bytes.extend([0u8; 8]);
        bytes.extend(1u64.to_le_bytes());
        bytes.extend(1u64.to_le_bytes());
        bytes.extend(size.to_le_bytes());
        bytes.extend(offset.to_le_bytes());
        bytes.extend(ZIP64_LOCATOR_SIGNATURE_NUMBER.to_le_bytes());
        bytes.extend([0u8; 4]);
        bytes.extend((eocd as u64).to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(&classic[eocd..]);
        let zip = ZipArchive::parse(&bytes, "x.zip").expect("zip");
        assert!(!zip.is_shifted());
        assert_eq!(zip.members()[0].name(), "a.txt");
    }

    #[test]
    fn a_directory_that_does_not_start_where_its_record_says_is_shifted() {
        let mut bytes = b"junk".to_vec();
        bytes.extend(TestZip::new().member("a", b"hello").build());
        let zip = ZipArchive::parse(&bytes, "x.jar").expect("zip");
        assert!(zip.is_shifted());
        let plain = TestZip::new().member("a", b"hello").build();
        assert!(
            !ZipArchive::parse(&plain, "x.jar")
                .expect("zip")
                .is_shifted()
        );
    }

    #[test]
    fn garbage_in_front_of_the_archive_shifts_the_offsets() {
        let mut bytes = b"#!/bin/sh\nexit\n".to_vec();
        bytes.extend(TestZip::new().member("a", b"hello").build());
        let zip = ZipArchive::parse(&bytes, "x.jar").expect("zip");
        assert_eq!(zip.contents(&zip.members()[0]).expect("contents"), b"hello");
    }
}
