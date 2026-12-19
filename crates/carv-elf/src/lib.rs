//! Validation and mapping primitives for CarvOS program images (ELF64, x86-64).
//!
//! Pure logic with no kernel or runtime dependencies, shared by the kernel (which loads the root
//! task from a Limine module, P2.9) and `carv-rt`'s `spawn` (which loads programs into a child
//! address space from user space, P3.3). [`validate`] checks an image against the root-task ELF
//! contract in `docs/abi.md` without allocating; [`Image::map_into`] materializes it through a
//! caller-supplied [`SegmentMapper`], so the parser itself never gains any authority.
//! [`section`] finds a named section, such as the command schema every program embeds in
//! [`SCHEMA_SECTION`] (P6.2), which the shell and `cargo xtask describe` read.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(test)]
extern crate std;

use core::ops::Range;

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT: u8 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PAGE_SIZE: u64 = 4096;
const SHT_NOBITS: u32 = 8;
const SHN_XINDEX: u16 = 0xffff;
const SHENTSIZE: u64 = 64;

/// The section in which a program embeds its command schema (P6.2): the CBOR encoding of a
/// `carv_value::schema::Schema`, placed there by `carv_rt::embed_schema!`.
pub const SCHEMA_SECTION: &str = ".carv_schema";

/// A program image viewed as a bounded byte slice (a Limine module, or a file from the initrd).
///
/// No address arithmetic is performed on the slice by this parser; offsets are bounds-checked.
pub struct Module<'a> {
    /// The image's bytes.
    pub bytes: &'a [u8],
}

/// A validated ELF load segment.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LoadSegment {
    /// Virtual address at which the segment starts.
    pub virtual_address: u64,
    /// Number of bytes present in the module.
    pub file_size: u64,
    /// Number of bytes mapped, including zero-filled BSS.
    pub memory_size: u64,
    /// File offset of the segment.
    pub file_offset: u64,
    /// ELF segment flags (PF_R, PF_W, PF_X).
    pub flags: u32,
    /// Required segment alignment.
    pub alignment: u64,
}

impl LoadSegment {
    /// Whether this segment may be executed.
    pub const fn executable(self) -> bool {
        self.flags & PF_X != 0
    }

    /// Whether this segment may be written.
    pub const fn writable(self) -> bool {
        self.flags & PF_W != 0
    }
}

/// A validated program image and its load segments.
pub struct Image<'a, 's> {
    bytes: &'a [u8],
    /// Entry point for the initial user thread.
    pub entry: u64,
    /// Validated load segments in program-header order.
    pub segments: &'s [LoadSegment],
}

/// Errors returned while validating or mapping an ELF image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The module is too short for the ELF header.
    TruncatedHeader,
    /// The ELF identification bytes or class/data encoding is unsupported.
    BadIdentification,
    /// The ELF version, machine, or file type is unsupported.
    UnsupportedFormat,
    /// The program-header table is missing or outside the module.
    InvalidProgramHeaders,
    /// A program header is malformed or outside the module.
    InvalidSegment,
    /// A segment's arithmetic overflows or its file data exceeds the module.
    SegmentOutOfBounds,
    /// A segment requests writable and executable pages simultaneously.
    WritableExecutable,
    /// No PT_LOAD segment contains the entry point.
    EntryNotMapped,
    /// The image has more load segments than the fixed scratch array.
    TooManySegments,
    /// The mapper rejected a segment.
    MappingFailed,
    /// The section-header table, its string table or a section is malformed or outside the
    /// image, uses extended section numbering, or names the wanted section twice.
    InvalidSectionHeaders,
}

/// Scratch capacity used by [`validate`]. A normal root image should need only a handful.
pub const MAX_SEGMENTS: usize = 32;

/// Validates an image and returns its entry point and load segments.
///
/// The returned image borrows the module and a caller-provided fixed-size segment array, so this
/// function performs no allocation. `ET_EXEC` and `ET_DYN` are accepted; PIE relocation is not
/// performed, so an `ET_DYN` image must already use its final virtual addresses.
pub fn validate<'a, 's>(
    module: Module<'a>,
    output: &'s mut [LoadSegment; MAX_SEGMENTS],
) -> Result<Image<'a, 's>, Error> {
    let bytes = module.bytes;
    if bytes.len() < 64 {
        return Err(Error::TruncatedHeader);
    }
    if &bytes[0..4] != ELF_MAGIC
        || bytes[4] != ELFCLASS64
        || bytes[5] != ELFDATA2LSB
        || bytes[6] != EV_CURRENT
    {
        return Err(Error::BadIdentification);
    }
    if u16le(bytes, 16)? != ET_EXEC && u16le(bytes, 16)? != ET_DYN
        || u16le(bytes, 18)? != EM_X86_64
        || u32le(bytes, 20)? != 1
    {
        return Err(Error::UnsupportedFormat);
    }
    let entry = u64le(bytes, 24)?;
    let phoff = u64le(bytes, 32)?;
    let phentsize = u16le(bytes, 54)? as u64;
    let phnum = u16le(bytes, 56)? as u64;
    if phentsize != 56 || phnum == 0 {
        return Err(Error::InvalidProgramHeaders);
    }
    let table_len = phentsize
        .checked_mul(phnum)
        .ok_or(Error::InvalidProgramHeaders)?;
    let table_end = phoff
        .checked_add(table_len)
        .ok_or(Error::InvalidProgramHeaders)?;
    if table_end > bytes.len() as u64 {
        return Err(Error::InvalidProgramHeaders);
    }

    let mut count = 0usize;
    for index in 0..phnum {
        let at = phoff + index * phentsize;
        if u32le(bytes, at)? != PT_LOAD {
            continue;
        }
        if count == MAX_SEGMENTS {
            return Err(Error::TooManySegments);
        }
        let file_offset = u64le(bytes, at + 8)?;
        let virtual_address = u64le(bytes, at + 16)?;
        let file_size = u64le(bytes, at + 32)?;
        let memory_size = u64le(bytes, at + 40)?;
        let flags = u32le(bytes, at + 4)?;
        let alignment = u64le(bytes, at + 48)?;
        if memory_size < file_size || file_offset % PAGE_SIZE != virtual_address % PAGE_SIZE {
            return Err(Error::InvalidSegment);
        }
        if alignment != 0 && (!alignment.is_power_of_two() || alignment < PAGE_SIZE) {
            return Err(Error::InvalidSegment);
        }
        if flags & PF_W != 0 && flags & PF_X != 0 {
            return Err(Error::WritableExecutable);
        }
        let file_end = file_offset
            .checked_add(file_size)
            .ok_or(Error::SegmentOutOfBounds)?;
        let virtual_end = virtual_address
            .checked_add(memory_size)
            .ok_or(Error::SegmentOutOfBounds)?;
        if file_end > bytes.len() as u64 || virtual_end <= virtual_address {
            return Err(Error::SegmentOutOfBounds);
        }
        if output[..count].iter().any(|previous| {
            let previous_end = previous.virtual_address + previous.memory_size;
            virtual_address < previous_end && previous.virtual_address < virtual_end
        }) {
            return Err(Error::InvalidSegment);
        }
        output[count] = LoadSegment {
            virtual_address,
            file_size,
            memory_size,
            file_offset,
            flags,
            alignment,
        };
        count += 1;
    }
    if count == 0
        || !output[..count].iter().any(|segment| {
            segment.executable()
                && segment.virtual_address <= entry
                && entry < segment.virtual_address + segment.memory_size
        })
    {
        return Err(Error::EntryNotMapped);
    }
    Ok(Image {
        bytes,
        entry,
        segments: &output[..count],
    })
}

/// Returns the contents of the section called `name`, or `None` if the image has no such
/// section (or no section headers at all).
///
/// Only the ELF identification and the section headers are read; the program headers are not
/// checked, so a caller that will run the image still uses [`validate`]. The wanted section must
/// appear once and hold bytes in the file (not `SHT_NOBITS`). Nothing is allocated.
pub fn section<'a>(bytes: &'a [u8], name: &str) -> Result<Option<&'a [u8]>, Error> {
    if bytes.len() < 64 {
        return Err(Error::TruncatedHeader);
    }
    if &bytes[0..4] != ELF_MAGIC || bytes[4] != ELFCLASS64 || bytes[5] != ELFDATA2LSB {
        return Err(Error::BadIdentification);
    }
    let shoff = u64le(bytes, 40)?;
    let shentsize = u16le(bytes, 58)? as u64;
    let shnum = u16le(bytes, 60)? as u64;
    let shstrndx = u16le(bytes, 62)?;
    if shnum == 0 {
        // Either no section headers, or extended numbering (count in section 0), which no
        // CarvOS program needs.
        return if shoff == 0 {
            Ok(None)
        } else {
            Err(Error::InvalidSectionHeaders)
        };
    }
    if shentsize != SHENTSIZE || shstrndx == SHN_XINDEX || u64::from(shstrndx) >= shnum {
        return Err(Error::InvalidSectionHeaders);
    }
    let table_end = shnum
        .checked_mul(SHENTSIZE)
        .and_then(|len| shoff.checked_add(len))
        .ok_or(Error::InvalidSectionHeaders)?;
    if table_end > bytes.len() as u64 {
        return Err(Error::InvalidSectionHeaders);
    }
    let header = |index: u64| shoff + index * SHENTSIZE;
    let strings = contents(bytes, header(u64::from(shstrndx)))?;
    let mut found = None;
    for index in 0..shnum {
        let at = header(index);
        let offset = u32le(bytes, at)? as usize;
        let rest = strings.get(offset..).ok_or(Error::InvalidSectionHeaders)?;
        let len = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::InvalidSectionHeaders)?;
        if &rest[..len] != name.as_bytes() {
            continue;
        }
        if found.is_some() {
            return Err(Error::InvalidSectionHeaders);
        }
        found = Some(contents(bytes, at)?);
    }
    Ok(found)
}

/// The file bytes of the section whose header starts at `at`.
fn contents(bytes: &[u8], at: u64) -> Result<&[u8], Error> {
    if u32le(bytes, at + 4)? == SHT_NOBITS {
        return Err(Error::InvalidSectionHeaders);
    }
    let offset = u64le(bytes, at + 24)?;
    let size = u64le(bytes, at + 32)?;
    let end = offset
        .checked_add(size)
        .ok_or(Error::InvalidSectionHeaders)?;
    usize::try_from(offset)
        .ok()
        .zip(usize::try_from(end).ok())
        .and_then(|(start, end)| bytes.get(start..end))
        .ok_or(Error::InvalidSectionHeaders)
}

/// Operations supplied by the address-space implementation to materialize ELF segments.
pub trait SegmentMapper {
    /// Map zeroed, non-overlapping user pages covering `virtual_range` with ELF `flags`.
    fn map_zeroed(&mut self, virtual_range: Range<u64>, flags: u32) -> Result<(), Error>;
    /// Copy initialized bytes into a previously mapped user range.
    fn copy(&mut self, virtual_address: u64, bytes: &[u8]) -> Result<(), Error>;
}

impl<'a, 's> Image<'a, 's> {
    /// Maps every validated segment and copies its initialized data.
    ///
    /// Mapping is page-rounded while copying uses the exact ELF file range; bytes between
    /// `file_size` and `memory_size` remain zeroed by [`SegmentMapper::map_zeroed`].
    pub fn map_into<M: SegmentMapper>(&self, mapper: &mut M) -> Result<u64, Error> {
        for segment in self.segments {
            let start = segment.virtual_address & !(PAGE_SIZE - 1);
            let end = segment
                .virtual_address
                .checked_add(segment.memory_size)
                .and_then(|v| v.checked_add(PAGE_SIZE - 1))
                .map(|v| v & !(PAGE_SIZE - 1))
                .ok_or(Error::SegmentOutOfBounds)?;
            mapper
                .map_zeroed(start..end, segment.flags)
                .map_err(|_| Error::MappingFailed)?;
            let begin = segment.file_offset as usize;
            let end_file = begin
                .checked_add(segment.file_size as usize)
                .ok_or(Error::SegmentOutOfBounds)?;
            mapper
                .copy(segment.virtual_address, &self.bytes[begin..end_file])
                .map_err(|_| Error::MappingFailed)?;
        }
        Ok(self.entry)
    }
}

fn u16le(bytes: &[u8], offset: u64) -> Result<u16, Error> {
    let at = offset as usize;
    let end = at.checked_add(2).ok_or(Error::TruncatedHeader)?;
    let value = bytes.get(at..end).ok_or(Error::TruncatedHeader)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn u32le(bytes: &[u8], offset: u64) -> Result<u32, Error> {
    let at = offset as usize;
    let end = at.checked_add(4).ok_or(Error::TruncatedHeader)?;
    let value = bytes.get(at..end).ok_or(Error::TruncatedHeader)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn u64le(bytes: &[u8], offset: u64) -> Result<u64, Error> {
    let at = offset as usize;
    let end = at.checked_add(8).ok_or(Error::TruncatedHeader)?;
    let value = bytes.get(at..end).ok_or(Error::TruncatedHeader)?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}

#[cfg(test)]
mod test {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    const PF_R: u32 = 4;
    const PHOFF: usize = 64;
    const PHENTSIZE: usize = 56;

    /// One program header: (type, flags, offset, vaddr, filesz, memsz, align).
    type Header = (u32, u32, u64, u64, u64, u64, u64);

    fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
        bytes[at..at + value.len()].copy_from_slice(value);
    }

    /// Builds an x86-64 `ET_EXEC` image with `headers` and `size` bytes in total.
    fn image(entry: u64, headers: &[Header], size: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; size];
        put(&mut bytes, 0, ELF_MAGIC);
        bytes[4] = ELFCLASS64;
        bytes[5] = ELFDATA2LSB;
        bytes[6] = EV_CURRENT;
        put(&mut bytes, 16, &ET_EXEC.to_le_bytes());
        put(&mut bytes, 18, &EM_X86_64.to_le_bytes());
        put(&mut bytes, 20, &1u32.to_le_bytes());
        put(&mut bytes, 24, &entry.to_le_bytes());
        put(&mut bytes, 32, &(PHOFF as u64).to_le_bytes());
        put(&mut bytes, 54, &(PHENTSIZE as u16).to_le_bytes());
        put(&mut bytes, 56, &(headers.len() as u16).to_le_bytes());
        for (i, &(kind, flags, offset, vaddr, filesz, memsz, align)) in headers.iter().enumerate() {
            let at = PHOFF + i * PHENTSIZE;
            put(&mut bytes, at, &kind.to_le_bytes());
            put(&mut bytes, at + 4, &flags.to_le_bytes());
            put(&mut bytes, at + 8, &offset.to_le_bytes());
            put(&mut bytes, at + 16, &vaddr.to_le_bytes());
            put(&mut bytes, at + 32, &filesz.to_le_bytes());
            put(&mut bytes, at + 40, &memsz.to_le_bytes());
            put(&mut bytes, at + 48, &align.to_le_bytes());
        }
        bytes
    }

    const TEXT: Header = (PT_LOAD, PF_R | PF_X, 0x1000, 0x40_1000, 0x10, 0x10, 0x1000);
    const DATA: Header = (PT_LOAD, PF_R | PF_W, 0x2000, 0x40_2000, 0x8, 0x1800, 0x1000);

    fn check(bytes: &[u8]) -> Result<(u64, Vec<LoadSegment>), Error> {
        let mut scratch = [LoadSegment {
            virtual_address: 0,
            file_size: 0,
            memory_size: 0,
            file_offset: 0,
            flags: 0,
            alignment: 0,
        }; MAX_SEGMENTS];
        validate(Module { bytes }, &mut scratch).map(|i| (i.entry, i.segments.to_vec()))
    }

    #[test]
    fn elf_accepts_a_valid_image_and_skips_non_load_headers() {
        let note = (4, PF_R, 0, 0, 0, 0, 0);
        let bytes = image(0x40_1004, &[TEXT, note, DATA], 0x2008);
        let (entry, segments) = check(&bytes).expect("valid image");
        assert_eq!(entry, 0x40_1004);
        assert_eq!(segments.len(), 2);
        assert!(segments[0].executable() && !segments[0].writable());
        assert!(segments[1].writable() && !segments[1].executable());
        assert_eq!(segments[1].memory_size, 0x1800);
    }

    #[test]
    fn elf_rejects_malformed_headers() {
        let good = image(0x40_1004, &[TEXT], 0x1010);
        assert_eq!(check(&good[..63]), Err(Error::TruncatedHeader));

        let mut bad = good.clone();
        bad[0] = 0;
        assert_eq!(check(&bad), Err(Error::BadIdentification));
        let mut bad = good.clone();
        bad[4] = 1; // ELFCLASS32
        assert_eq!(check(&bad), Err(Error::BadIdentification));
        let mut bad = good.clone();
        put(&mut bad, 18, &3u16.to_le_bytes()); // EM_386
        assert_eq!(check(&bad), Err(Error::UnsupportedFormat));
        let mut bad = good.clone();
        put(&mut bad, 56, &0u16.to_le_bytes());
        assert_eq!(check(&bad), Err(Error::InvalidProgramHeaders));
        let mut bad = good.clone();
        put(&mut bad, 32, &0x1000u64.to_le_bytes()); // table runs past the end
        assert_eq!(check(&bad), Err(Error::InvalidProgramHeaders));
    }

    #[test]
    fn elf_rejects_unsafe_or_inconsistent_segments() {
        let wx = (
            PT_LOAD,
            PF_R | PF_W | PF_X,
            0x1000,
            0x40_1000,
            0x10,
            0x10,
            0x1000,
        );
        assert_eq!(
            check(&image(0x40_1004, &[wx], 0x1010)),
            Err(Error::WritableExecutable)
        );

        let past_end = (
            PT_LOAD,
            PF_R | PF_X,
            0x1000,
            0x40_1000,
            0x100,
            0x100,
            0x1000,
        );
        assert_eq!(
            check(&image(0x40_1004, &[past_end], 0x1010)),
            Err(Error::SegmentOutOfBounds)
        );

        let wraps = (
            PT_LOAD,
            PF_R | PF_X,
            0x1000,
            u64::MAX - 0xFFF,
            0x10,
            0x2000,
            0x1000,
        );
        assert_eq!(
            check(&image(u64::MAX - 0xFFF, &[wraps], 0x1010)),
            Err(Error::SegmentOutOfBounds)
        );

        let short_mem = (PT_LOAD, PF_R | PF_X, 0x1000, 0x40_1000, 0x10, 0x8, 0x1000);
        assert_eq!(
            check(&image(0x40_1004, &[short_mem], 0x1010)),
            Err(Error::InvalidSegment)
        );

        let misaligned = (PT_LOAD, PF_R | PF_X, 0x1000, 0x40_1008, 0x10, 0x10, 0x1000);
        assert_eq!(
            check(&image(0x40_1008, &[misaligned], 0x1010)),
            Err(Error::InvalidSegment)
        );

        let overlap = (PT_LOAD, PF_R, 0x1000, 0x40_1000, 0x8, 0x8, 0x1000);
        assert_eq!(
            check(&image(0x40_1004, &[TEXT, overlap], 0x1010)),
            Err(Error::InvalidSegment)
        );
    }

    #[test]
    fn elf_requires_an_executable_segment_at_the_entry_point() {
        // Entry inside the writable data segment, not the text segment.
        let bytes = image(0x40_2000, &[TEXT, DATA], 0x2008);
        assert_eq!(check(&bytes), Err(Error::EntryNotMapped));
        let bytes = image(0x50_0000, &[TEXT], 0x1010);
        assert_eq!(check(&bytes), Err(Error::EntryNotMapped));
    }

    #[test]
    fn elf_rejects_more_load_segments_than_scratch_space() {
        let headers: Vec<Header> = (0..=MAX_SEGMENTS as u64)
            .map(|i| {
                (
                    PT_LOAD,
                    PF_R | PF_X,
                    0,
                    0x40_0000 + i * 0x1000,
                    0,
                    0x10,
                    0x1000,
                )
            })
            .collect();
        let size = PHOFF + headers.len() * PHENTSIZE;
        assert_eq!(
            check(&image(0x40_0000, &headers, size)),
            Err(Error::TooManySegments)
        );
    }

    #[derive(Default)]
    struct Recorder {
        mapped: Vec<(Range<u64>, u32)>,
        copied: Vec<(u64, Vec<u8>)>,
        fail: bool,
    }

    impl SegmentMapper for Recorder {
        fn map_zeroed(&mut self, virtual_range: Range<u64>, flags: u32) -> Result<(), Error> {
            if self.fail {
                return Err(Error::InvalidSegment);
            }
            self.mapped.push((virtual_range, flags));
            Ok(())
        }

        fn copy(&mut self, virtual_address: u64, bytes: &[u8]) -> Result<(), Error> {
            self.copied.push((virtual_address, bytes.to_vec()));
            Ok(())
        }
    }

    #[test]
    fn elf_maps_page_rounded_ranges_and_copies_exact_file_bytes() {
        let mut bytes = image(0x40_1004, &[TEXT, DATA], 0x2008);
        put(&mut bytes, 0x1000, &[0xAA; 0x10]);
        put(&mut bytes, 0x2000, &[0xBB; 0x8]);
        let mut scratch = [LoadSegment {
            virtual_address: 0,
            file_size: 0,
            memory_size: 0,
            file_offset: 0,
            flags: 0,
            alignment: 0,
        }; MAX_SEGMENTS];
        let image = validate(Module { bytes: &bytes }, &mut scratch).unwrap();

        let mut recorder = Recorder::default();
        assert_eq!(image.map_into(&mut recorder), Ok(0x40_1004));
        assert_eq!(
            recorder.mapped,
            vec![
                (0x40_1000..0x40_2000, PF_R | PF_X),
                (0x40_2000..0x40_4000, PF_R | PF_W),
            ]
        );
        assert_eq!(recorder.copied[0], (0x40_1000, vec![0xAA; 0x10]));
        assert_eq!(recorder.copied[1], (0x40_2000, vec![0xBB; 0x8]));

        let mut failing = Recorder {
            fail: true,
            ..Recorder::default()
        };
        assert_eq!(image.map_into(&mut failing), Err(Error::MappingFailed));
    }

    /// One section: (name, type, contents).
    type Section<'a> = (&'a str, u32, &'a [u8]);

    /// Appends `sections` (after a null section and a `.shstrtab`) to a valid image.
    fn with_sections(sections: &[Section<'_>]) -> Vec<u8> {
        let mut bytes = image(0x40_1004, &[TEXT], 0x1010);
        let mut names = vec![0u8];
        let mut name_at = Vec::new();
        for (name, _, _) in sections.iter().chain([&(".shstrtab", 3, &[][..])]) {
            name_at.push(names.len() as u32);
            names.extend_from_slice(name.as_bytes());
            names.push(0);
        }
        // (name offset, type, file offset, size) for every section after the null one.
        let mut headers = Vec::new();
        for (i, &(_, kind, data)) in sections.iter().enumerate() {
            headers.push((name_at[i], kind, bytes.len() as u64, data.len() as u64));
            bytes.extend_from_slice(data);
        }
        headers.push((
            name_at[sections.len()],
            3,
            bytes.len() as u64,
            names.len() as u64,
        ));
        bytes.extend_from_slice(&names);
        let shoff = bytes.len();
        bytes.extend_from_slice(&[0u8; 64]);
        for (name, kind, offset, size) in headers {
            let mut h = [0u8; 64];
            put(&mut h, 0, &name.to_le_bytes());
            put(&mut h, 4, &kind.to_le_bytes());
            put(&mut h, 24, &offset.to_le_bytes());
            put(&mut h, 32, &size.to_le_bytes());
            bytes.extend_from_slice(&h);
        }
        let shnum = sections.len() as u16 + 2;
        put(&mut bytes, 40, &(shoff as u64).to_le_bytes());
        put(&mut bytes, 58, &64u16.to_le_bytes());
        put(&mut bytes, 60, &shnum.to_le_bytes());
        put(&mut bytes, 62, &(shnum - 1).to_le_bytes());
        bytes
    }

    #[test]
    fn section_finds_a_named_section() {
        let bytes = with_sections(&[
            (".text", 1, b"code"),
            (SCHEMA_SECTION, 1, b"schema bytes"),
            (".bss", SHT_NOBITS, b""),
        ]);
        assert_eq!(
            section(&bytes, SCHEMA_SECTION),
            Ok(Some(&b"schema bytes"[..]))
        );
        assert_eq!(section(&bytes, ".text"), Ok(Some(&b"code"[..])));
        assert_eq!(section(&bytes, ".carv"), Ok(None));
        assert_eq!(section(&bytes, ".carv_schema2"), Ok(None));
        // The image is still a valid program: sections do not affect validation.
        assert!(check(&bytes).is_ok());
    }

    #[test]
    fn section_is_none_without_section_headers() {
        let bytes = image(0x40_1004, &[TEXT], 0x1010);
        assert_eq!(section(&bytes, SCHEMA_SECTION), Ok(None));
    }

    #[test]
    fn section_rejects_malformed_tables() {
        let good = with_sections(&[(SCHEMA_SECTION, 1, b"x")]);
        let shoff = u64le(&good, 40).unwrap() as usize;
        let edit = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = good.clone();
            f(&mut bytes);
            section(&bytes, SCHEMA_SECTION).map(|found| found.map(<[u8]>::to_vec))
        };
        assert_eq!(
            section(&good[..40], SCHEMA_SECTION),
            Err(Error::TruncatedHeader)
        );
        assert_eq!(edit(&|b| b[0] = 0), Err(Error::BadIdentification));
        assert_eq!(edit(&|_| ()), Ok(Some(b"x".to_vec())));
        let bad = Err(Error::InvalidSectionHeaders);
        // Wrong entry size, string table index out of range or extended, table past the end.
        assert_eq!(edit(&|b| put(b, 58, &40u16.to_le_bytes())), bad);
        assert_eq!(edit(&|b| put(b, 62, &3u16.to_le_bytes())), bad);
        assert_eq!(edit(&|b| put(b, 62, &SHN_XINDEX.to_le_bytes())), bad);
        assert_eq!(edit(&|b| put(b, 60, &200u16.to_le_bytes())), bad);
        // Extended numbering: no count, but a table.
        assert_eq!(edit(&|b| put(b, 60, &0u16.to_le_bytes())), bad);
        // The wanted section's data runs past the end, or overflows.
        let schema = shoff + 64;
        assert_eq!(
            edit(&|b| put(b, schema + 32, &0x10_0000u64.to_le_bytes())),
            bad
        );
        assert_eq!(edit(&|b| put(b, schema + 24, &u64::MAX.to_le_bytes())), bad);
        // It holds no file bytes.
        assert_eq!(
            edit(&|b| put(b, schema + 4, &SHT_NOBITS.to_le_bytes())),
            bad
        );
        // A name offset outside the string table, or a name without its terminator.
        assert_eq!(edit(&|b| put(b, schema, &0x1000u32.to_le_bytes())), bad);
        let strtab = shoff + 128;
        assert_eq!(
            edit(&|b| {
                let size = u64le(b, (strtab + 32) as u64).unwrap() - 1;
                put(b, strtab + 32, &size.to_le_bytes());
            }),
            bad
        );
    }

    #[test]
    fn section_rejects_a_name_given_twice() {
        let bytes = with_sections(&[(SCHEMA_SECTION, 1, b"a"), (SCHEMA_SECTION, 1, b"b")]);
        assert_eq!(
            section(&bytes, SCHEMA_SECTION),
            Err(Error::InvalidSectionHeaders)
        );
        // Other sections can still be found.
        assert_eq!(section(&bytes, ".shstrtab").map(|s| s.is_some()), Ok(true));
    }
}
