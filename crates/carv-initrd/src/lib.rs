//! The CarvOS initrd: the programs and configuration `svcmgr` starts services from (P3.3).
//!
//! `cargo xtask image` packs the service binaries and `svcmgr.conf` into one archive, shipped as
//! the Limine module `boot():/boot/initrd`. The kernel maps a read-only copy into the root task
//! at [`carv_abi`]-defined `init::INITRD_BASE` (ADR-0004); `init` hands a copy to `svcmgr`. Every
//! file carries the BLAKE3 hash of its bytes, computed on the build host, so `svcmgr` can check
//! a binary before running it and record which program a service is (provenance, PLAN §3.3).
//!
//! # Format (all integers little-endian)
//!
//! | Offset | Size | Field |
//! |---:|---:|---|
//! | 0 | 8 | magic `CARVINRD` |
//! | 8 | 4 | format version, [`VERSION`] |
//! | 12 | 4 | file count `n` |
//! | 16 | 80 × `n` | file table: name (32 bytes, UTF-8, NUL-padded), data offset (8), data length (8), BLAKE3 of the data (32) |
//! | … | … | file data, each file starting on a 16-byte boundary |
//!
//! [`Initrd::parse`] checks the header and every table entry (bounds, overlap with the header,
//! UTF-8 names, unique names) before handing out any file, so a corrupt archive is rejected as a
//! whole. It never allocates; [`build`] (for the host) does.
//!
//! [`carv_abi`]: https://github.com/garrickdabbs/carv-os/blob/main/crates/carv-abi/src/lib.rs

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::vec::Vec;
use core::fmt;

/// The archive's first eight bytes.
pub const MAGIC: [u8; 8] = *b"CARVINRD";
/// The format version this crate reads and writes.
pub const VERSION: u32 = 1;
/// Bytes before the file table.
pub const HEADER_BYTES: usize = 16;
/// Bytes per file-table entry.
pub const ENTRY_BYTES: usize = 80;
/// Longest file name, in bytes.
pub const NAME_BYTES: usize = 32;
/// File data alignment within the archive.
pub const DATA_ALIGN: usize = 16;

/// A BLAKE3 digest.
pub type Hash = [u8; 32];

/// Why an archive was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than its header or file table.
    Truncated,
    /// Wrong magic.
    BadMagic,
    /// A format version this crate does not read.
    UnsupportedVersion,
    /// A name is empty, not UTF-8, or has bytes after its NUL padding starts.
    BadName,
    /// Two files share a name.
    DuplicateName,
    /// A file's data lies outside the archive or overlaps the header and table.
    BadExtent,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "archive truncated",
            Self::BadMagic => "not an initrd (bad magic)",
            Self::UnsupportedVersion => "unsupported initrd version",
            Self::BadName => "bad file name",
            Self::DuplicateName => "duplicate file name",
            Self::BadExtent => "file data out of bounds",
        })
    }
}

/// One file in the archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File<'a> {
    /// The file's name.
    pub name: &'a str,
    /// The file's bytes.
    pub data: &'a [u8],
    /// BLAKE3 of `data`, as recorded when the archive was built.
    pub hash: Hash,
}

impl File<'_> {
    /// Whether `data` still hashes to the recorded [`File::hash`].
    pub fn verify(&self) -> bool {
        hash(self.data) == self.hash
    }
}

/// A validated archive.
#[derive(Clone, Copy, Debug)]
pub struct Initrd<'a> {
    bytes: &'a [u8],
    count: usize,
}

impl<'a> Initrd<'a> {
    /// Validates `bytes` as an archive.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() < HEADER_BYTES {
            return Err(Error::Truncated);
        }
        if bytes[..8] != MAGIC {
            return Err(Error::BadMagic);
        }
        if u32_at(bytes, 8) != VERSION {
            return Err(Error::UnsupportedVersion);
        }
        let count = u32_at(bytes, 12) as usize;
        let table_end = count
            .checked_mul(ENTRY_BYTES)
            .and_then(|t| t.checked_add(HEADER_BYTES))
            .ok_or(Error::Truncated)?;
        if table_end > bytes.len() {
            return Err(Error::Truncated);
        }
        let archive = Self { bytes, count };
        for i in 0..count {
            let file = archive.entry(i)?;
            let offset = file.data.as_ptr() as usize - bytes.as_ptr() as usize;
            if offset < table_end && !file.data.is_empty() {
                return Err(Error::BadExtent);
            }
            if (0..i).any(|j| archive.entry(j).is_ok_and(|other| other.name == file.name)) {
                return Err(Error::DuplicateName);
            }
        }
        Ok(archive)
    }

    /// Number of files.
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Whether the archive holds no files.
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The files, in table order.
    pub fn files(&self) -> impl Iterator<Item = File<'a>> + '_ {
        (0..self.count).filter_map(|i| self.entry(i).ok())
    }

    /// The file called `name`.
    pub fn find(&self, name: &str) -> Option<File<'a>> {
        self.files().find(|f| f.name == name)
    }

    fn entry(&self, index: usize) -> Result<File<'a>, Error> {
        let at = HEADER_BYTES + index * ENTRY_BYTES;
        let raw = &self.bytes[at..at + ENTRY_BYTES];
        let name_bytes = &raw[..NAME_BYTES];
        let len = name_bytes
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(NAME_BYTES);
        if len == 0 || name_bytes[len..].iter().any(|b| *b != 0) {
            return Err(Error::BadName);
        }
        let name = core::str::from_utf8(&name_bytes[..len]).map_err(|_| Error::BadName)?;
        let offset = usize::try_from(u64_at(raw, 32)).map_err(|_| Error::BadExtent)?;
        let size = usize::try_from(u64_at(raw, 40)).map_err(|_| Error::BadExtent)?;
        let end = offset.checked_add(size).ok_or(Error::BadExtent)?;
        let data = self.bytes.get(offset..end).ok_or(Error::BadExtent)?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&raw[48..80]);
        Ok(File { name, data, hash })
    }
}

/// BLAKE3 of `bytes`.
///
/// Fed to the hasher one 1 KiB BLAKE3 chunk at a time: a larger `update` hashes whole subtrees
/// recursively, which in an unoptimized ring-3 build needs more than the root task's 16 KiB
/// stack; chunk by chunk, the hasher's own stack of chaining values does the same work.
pub fn hash(bytes: &[u8]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    for chunk in bytes.chunks(1024) {
        hasher.update(chunk);
    }
    *hasher.finalize().as_bytes()
}

/// Formats a hash (or any bytes) as lowercase hex.
#[derive(Clone, Copy, Debug)]
pub struct Hex<'a>(pub &'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// Why [`build`] refused its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// A name is empty, longer than [`NAME_BYTES`] or contains a NUL byte.
    BadName,
    /// Two files share a name.
    DuplicateName,
    /// More files than the table can count.
    TooManyFiles,
}

/// Packs `files` (name, bytes) into an archive, hashing each one.
pub fn build(files: &[(&str, &[u8])]) -> Result<Vec<u8>, BuildError> {
    let count = u32::try_from(files.len()).map_err(|_| BuildError::TooManyFiles)?;
    for (i, (name, _)) in files.iter().enumerate() {
        if name.is_empty() || name.len() > NAME_BYTES || name.bytes().any(|b| b == 0) {
            return Err(BuildError::BadName);
        }
        if files[..i].iter().any(|(other, _)| other == name) {
            return Err(BuildError::DuplicateName);
        }
    }
    let table_end = HEADER_BYTES + files.len() * ENTRY_BYTES;
    // The whole archive at once: growing it piecemeal would leave a program loader's
    // never-shrinking heap holding every smaller copy too.
    let total = files
        .iter()
        .fold(align(table_end), |end, (_, data)| align(end) + data.len());
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    let mut offset = align(table_end);
    for (name, data) in files {
        let mut field = [0u8; NAME_BYTES];
        field[..name.len()].copy_from_slice(name.as_bytes());
        out.extend_from_slice(&field);
        out.extend_from_slice(&(offset as u64).to_le_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(&hash(data));
        offset = align(offset + data.len());
    }
    for (_, data) in files {
        out.resize(align(out.len()), 0);
        out.extend_from_slice(data);
    }
    Ok(out)
}

const fn align(n: usize) -> usize {
    n.div_ceil(DATA_ALIGN) * DATA_ALIGN
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(b)
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    fn sample() -> Vec<u8> {
        build(&[
            ("svcmgr", b"\x7fELF svcmgr".as_slice()),
            ("cons", b"\x7fELF console".as_slice()),
            ("empty", b"".as_slice()),
        ])
        .unwrap()
    }

    #[test]
    fn round_trips_files_in_order() {
        let bytes = sample();
        let rd = Initrd::parse(&bytes).unwrap();
        assert_eq!(rd.len(), 3);
        let names: Vec<&str> = rd.files().map(|f| f.name).collect();
        assert_eq!(names, ["svcmgr", "cons", "empty"]);
        let cons = rd.find("cons").unwrap();
        assert_eq!(cons.data, b"\x7fELF console");
        assert!(cons.verify());
        assert_eq!(cons.hash, hash(b"\x7fELF console"));
        assert_eq!(rd.find("empty").unwrap().data, b"");
        assert!(rd.find("missing").is_none());
        for f in rd.files() {
            let offset = f.data.as_ptr() as usize - bytes.as_ptr() as usize;
            assert_eq!(offset % DATA_ALIGN, 0, "{} aligned", f.name);
        }
    }

    #[test]
    fn blake3_matches_the_reference_vector() {
        // BLAKE3 of the empty input, from the reference implementation's test vectors.
        assert_eq!(
            format!("{}", Hex(&hash(b""))),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
    }

    #[test]
    fn chunked_hashing_matches_one_shot_hashing() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i * 7 + i / 300) as u8).collect();
        for len in [0, 1, 1023, 1024, 1025, 4096, 65_537, data.len()] {
            assert_eq!(
                hash(&data[..len]),
                *blake3::hash(&data[..len]).as_bytes(),
                "{len}"
            );
        }
    }

    #[test]
    fn detects_a_modified_file() {
        let mut bytes = sample();
        let rd = Initrd::parse(&bytes).unwrap();
        let at = rd.find("cons").unwrap().data.as_ptr() as usize - bytes.as_ptr() as usize;
        bytes[at + 5] ^= 1;
        let rd = Initrd::parse(&bytes).unwrap();
        assert!(!rd.find("cons").unwrap().verify());
        assert!(rd.find("svcmgr").unwrap().verify());
    }

    #[test]
    fn rejects_bad_headers() {
        let good = sample();
        assert_eq!(Initrd::parse(&good[..10]).err(), Some(Error::Truncated));
        let mut bad = good.clone();
        bad[0] = b'X';
        assert_eq!(Initrd::parse(&bad).err(), Some(Error::BadMagic));
        let mut bad = good.clone();
        bad[8] = 2;
        assert_eq!(Initrd::parse(&bad).err(), Some(Error::UnsupportedVersion));
        let mut bad = good.clone();
        bad[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Initrd::parse(&bad).err(), Some(Error::Truncated));
        let rd = Initrd::parse(&good[..HEADER_BYTES + 3 * ENTRY_BYTES + 16]);
        assert_eq!(rd.err(), Some(Error::BadExtent), "data cut off");
    }

    #[test]
    fn rejects_bad_entries() {
        let good = sample();
        let entry = |i: usize| HEADER_BYTES + i * ENTRY_BYTES;
        let mut bad = good.clone();
        bad[entry(0)] = 0;
        assert_eq!(
            Initrd::parse(&bad).err(),
            Some(Error::BadName),
            "empty name"
        );
        let mut bad = good.clone();
        bad[entry(0) + 20] = b'x';
        assert_eq!(
            Initrd::parse(&bad).err(),
            Some(Error::BadName),
            "junk after NUL"
        );
        let mut bad = good.clone();
        bad[entry(0)] = 0xff;
        assert_eq!(Initrd::parse(&bad).err(), Some(Error::BadName), "not UTF-8");
        let mut bad = good.clone();
        bad[entry(1)..entry(1) + 6].copy_from_slice(b"svcmgr");
        assert_eq!(Initrd::parse(&bad).err(), Some(Error::DuplicateName));
        let mut bad = good.clone();
        bad[entry(0) + 32..entry(0) + 40].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(
            Initrd::parse(&bad).err(),
            Some(Error::BadExtent),
            "overlaps header"
        );
        let mut bad = good.clone();
        bad[entry(0) + 40..entry(0) + 48].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(
            Initrd::parse(&bad).err(),
            Some(Error::BadExtent),
            "overflows"
        );
    }

    #[test]
    fn build_rejects_bad_names() {
        let long = "x".repeat(NAME_BYTES + 1);
        assert_eq!(build(&[("", b"")]), Err(BuildError::BadName));
        assert_eq!(build(&[(long.as_str(), b"")]), Err(BuildError::BadName));
        assert_eq!(build(&[("a\0b", b"")]), Err(BuildError::BadName));
        assert_eq!(
            build(&[("a", b""), ("a", b"")]),
            Err(BuildError::DuplicateName)
        );
        let exact = "y".repeat(NAME_BYTES);
        let bytes = build(&[(exact.as_str(), b"1")]).unwrap();
        assert_eq!(
            Initrd::parse(&bytes).unwrap().find(&exact).unwrap().data,
            b"1"
        );
        assert!(Initrd::parse(&build(&[]).unwrap()).unwrap().is_empty());
    }
}
