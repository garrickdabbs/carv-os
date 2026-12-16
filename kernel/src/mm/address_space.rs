//! User address spaces (P2.5, P2.9).
//!
//! Each address space has its own level-4 table. The upper half (entries 256–511: the HHDM, the
//! kernel dynamic region and the kernel image) is copied from the kernel's table, so kernel code
//! keeps running across a CR3 switch; those entries are supervisor-only. The lower half belongs to
//! the user: pages are only ever mapped below [`carv_abi::USER_TOP`], each backed by a fresh
//! zeroed frame the address space owns and frees (together with its page tables) when dropped.
//!
//! Besides those owned pages an address space can map device registers, frames shared through
//! Frame objects, and DMA frames (ADR-0006); software bits in each page-table entry
//! ([`PageKind`]) say which, so dropping the address space frees exactly what it owns.
//!
//! The kernel never dereferences user virtual addresses. [`AddressSpace::read`] and
//! [`AddressSpace::write`] walk the page tables in software and copy through the HHDM, so a bad
//! user pointer is an error instead of a kernel page fault, and SMAP stays on.

use x86_64::registers::control::Cr3;
use x86_64::structures::paging::{
    Mapper, OffsetPageTable, Page, PageTable, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use super::frame::{self, Frame};
use super::paging::{self, FrameSource};
use super::shared;

const PAGE: u64 = 4096;

/// Access a user copy needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// The kernel loading an image: any present user page, writable or not.
    Kernel,
    /// On behalf of user code reading: the page must be user-accessible.
    UserRead,
    /// On behalf of user code writing: the page must be user-accessible and writable.
    UserWrite,
}

/// Who owns the frame behind a user page; kept in the page-table entry's software bits so the
/// address space knows what to do with the frame when the page goes (ADR-0006).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageKind {
    /// A frame the address space allocated and frees.
    Owned,
    /// Device registers (a PCI BAR): never RAM, never freed.
    Device,
    /// A Frame object's frame, reference counted in `mm::shared`.
    Shared,
    /// A DMA frame the address space owns; a device may be writing to it, so it cannot be
    /// unmapped while the address space lives.
    Dma,
}

const DEVICE_BIT: PageTableFlags = PageTableFlags::BIT_9;
const SHARED_BIT: PageTableFlags = PageTableFlags::BIT_10;
const DMA_BIT: PageTableFlags = PageTableFlags::BIT_11;

impl PageKind {
    fn of(flags: PageTableFlags) -> Self {
        if flags.contains(DEVICE_BIT) {
            Self::Device
        } else if flags.contains(SHARED_BIT) {
            Self::Shared
        } else if flags.contains(DMA_BIT) {
            Self::Dma
        } else {
            Self::Owned
        }
    }

    fn bits(self) -> PageTableFlags {
        match self {
            Self::Owned => PageTableFlags::empty(),
            Self::Device => DEVICE_BIT | PageTableFlags::NO_CACHE | PageTableFlags::WRITE_THROUGH,
            Self::Shared => SHARED_BIT,
            Self::Dma => DMA_BIT,
        }
    }
}

/// Lets go of the frame behind a user page of `kind` that is no longer mapped.
fn drop_frame(phys: PhysAddr, kind: PageKind) {
    let f = Frame::new(phys).expect("page-table entries are aligned");
    match kind {
        PageKind::Owned | PageKind::Dma => frame::free(f),
        PageKind::Shared => shared::release(f),
        PageKind::Device => {}
    }
}

/// Why an unmap was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmapUserError {
    /// Not page aligned, not below [`carv_abi::USER_TOP`], or not mapped.
    NotMapped,
    /// A DMA page: a device may still be writing to it.
    Dma,
}

/// Why a mapping was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapUserError {
    /// The address is not page aligned or not below [`carv_abi::USER_TOP`].
    BadAddress,
    /// Writable and executable at once (W^X).
    WritableExecutable,
    /// The page is already mapped.
    AlreadyMapped,
    /// No frame for the page or a page table.
    OutOfMemory,
}

/// A user address space: its own level-4 table plus the frames mapped under it.
pub struct AddressSpace {
    root: PhysFrame,
    pages: usize,
}

fn hhdm<T>(phys: PhysAddr) -> *mut T {
    (paging::hhdm_offset() + phys.as_u64()) as *mut T
}

fn zero_frame(f: Frame) {
    // SAFETY: the frame was just allocated, so nothing else references it, and the HHDM maps all
    // usable RAM writable.
    unsafe { core::ptr::write_bytes(hhdm::<u8>(f.start()), 0, PAGE as usize) };
}

impl AddressSpace {
    /// Creates an empty address space sharing the kernel's upper half. `None` if out of frames.
    pub fn new() -> Option<Self> {
        let f = frame::allocate()?;
        zero_frame(f);
        let kernel: *const PageTable = hhdm(paging::kernel_root().start_address());
        let table: *mut PageTable = hhdm(f.start());
        // SAFETY: both tables are live level-4 tables reached through the HHDM; the new one is
        // ours alone. Copying the upper-half entries shares the kernel's lower-level tables.
        let (table, kernel) = unsafe { (&mut *table, &*kernel) };
        for i in 256..512 {
            table[i] = kernel[i].clone();
        }
        Some(Self {
            root: PhysFrame::containing_address(f.start()),
            pages: 0,
        })
    }

    /// The level-4 table to load into CR3.
    pub fn root(&self) -> PhysFrame {
        self.root
    }

    /// Number of user pages mapped.
    pub fn mapped_pages(&self) -> usize {
        self.pages
    }

    /// Maps a fresh zeroed frame at `va` (page aligned, below `USER_TOP`), user-accessible,
    /// writable and/or executable as asked (never both).
    pub fn map_zeroed(&mut self, va: u64, write: bool, exec: bool) -> Result<(), MapUserError> {
        self.check_free(va, write, exec)?;
        let f = frame::allocate().ok_or(MapUserError::OutOfMemory)?;
        zero_frame(f);
        self.map_frame(va, f.start(), PageKind::Owned, write, exec)
            .inspect_err(|_| frame::free(f))
    }

    /// Maps device registers at physical `phys` to `va`: uncached, never executable, never freed
    /// by this address space (ADR-0006). The caller vouches that `phys` is not RAM.
    pub fn map_device(&mut self, va: u64, phys: PhysAddr, write: bool) -> Result<(), MapUserError> {
        self.check_free(va, write, false)?;
        self.map_frame(va, phys, PageKind::Device, write, false)
    }

    /// Maps `count` physically contiguous frames from `first` (which this address space now
    /// owns, zeroed by the caller) at `va` onwards, writable and never executable, as DMA pages
    /// that cannot be unmapped (ADR-0006). On failure nothing stays mapped and the caller still
    /// owns every frame.
    pub fn map_dma(&mut self, va: u64, first: PhysAddr, count: u64) -> Result<(), MapUserError> {
        for i in 0..count {
            let at = va.checked_add(i * PAGE).ok_or(MapUserError::BadAddress)?;
            self.check_free(at, true, false)?;
        }
        for i in 0..count {
            if let Err(e) =
                self.map_frame(va + i * PAGE, first + i * PAGE, PageKind::Dma, true, false)
            {
                for j in 0..i {
                    let _ = self.remove(va + j * PAGE);
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// Maps the shared frame at `phys` (one whose reference this mapping now holds) at `va`
    /// (ADR-0006). On failure the caller still holds the reference.
    pub fn map_shared(&mut self, va: u64, phys: PhysAddr, write: bool) -> Result<(), MapUserError> {
        self.check_free(va, write, false)?;
        self.map_frame(va, phys, PageKind::Shared, write, false)
    }

    /// Unmaps the page at `va` and lets go of its frame as its [`PageKind`] says. DMA pages are
    /// refused.
    pub fn unmap(&mut self, va: u64) -> Result<PageKind, UnmapUserError> {
        if !va.is_multiple_of(PAGE) {
            return Err(UnmapUserError::NotMapped);
        }
        let kind = self.kind_of(va).ok_or(UnmapUserError::NotMapped)?;
        if kind == PageKind::Dma {
            return Err(UnmapUserError::Dma);
        }
        let phys = self.remove(va).ok_or(UnmapUserError::NotMapped)?;
        drop_frame(phys, kind);
        Ok(kind)
    }

    /// Unmaps `va` only if it maps device registers at `phys` (a PCI BAR page being revoked);
    /// whatever else is mapped there now stays.
    pub fn unmap_device(&mut self, va: u64, phys: PhysAddr) -> bool {
        let is_it = self.kind_of(va) == Some(PageKind::Device)
            && self.translate(va).map(|t| t.0) == Some(phys);
        is_it && self.remove(va).is_some()
    }

    /// The kind of page mapped at `va`, if any.
    pub fn kind_of(&self, va: u64) -> Option<PageKind> {
        let entry = self.leaf(va)?;
        Some(PageKind::of(entry.flags()))
    }

    fn check_free(&self, va: u64, write: bool, exec: bool) -> Result<(), MapUserError> {
        if !va.is_multiple_of(PAGE) || va >= carv_abi::USER_TOP {
            return Err(MapUserError::BadAddress);
        }
        if write && exec {
            return Err(MapUserError::WritableExecutable);
        }
        if self.translate(va).is_some() {
            return Err(MapUserError::AlreadyMapped);
        }
        Ok(())
    }

    fn mapper(&mut self) -> OffsetPageTable<'_> {
        let table: *mut PageTable = hhdm(self.root.start_address());
        // SAFETY: `table` is this address space's level-4 table, only reached through `&mut self`;
        // the HHDM offset lets the mapper reach every lower-level table.
        unsafe { OffsetPageTable::new(&mut *table, VirtAddr::new(paging::hhdm_offset())) }
    }

    /// Maps `phys` at `va` (checked free by the caller) as a `kind` page.
    fn map_frame(
        &mut self,
        va: u64,
        phys: PhysAddr,
        kind: PageKind,
        write: bool,
        exec: bool,
    ) -> Result<(), MapUserError> {
        let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | kind.bits();
        if write {
            flags |= PageTableFlags::WRITABLE;
        }
        if !exec {
            flags |= PageTableFlags::NO_EXECUTE;
        }
        let parents =
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;
        let page: Page<Size4KiB> = Page::containing_address(VirtAddr::new(va));
        let mut mapper = self.mapper();
        // SAFETY: the frame is one this address space may map as `kind` (owned, shared with a
        // reference held, a DMA frame it owns, or device registers the caller vouched for); the
        // page is in the user half, which no kernel code relies on.
        let result = unsafe {
            mapper.map_to_with_table_flags(
                page,
                PhysFrame::containing_address(phys),
                flags,
                parents,
                &mut FrameSource,
            )
        };
        match result {
            Ok(flush) => {
                // Harmless if this address space is not active; required if it is.
                flush.flush();
                self.pages += 1;
                Ok(())
            }
            Err(_) => Err(MapUserError::OutOfMemory),
        }
    }

    /// Removes the mapping at `va` without touching its frame; returns the frame's address.
    /// Page tables left empty are freed, so that the tables a page needed go when it goes: each
    /// mapping's [`crate::objects::PAGE_BYTES`] charge covers its frame and up to three tables,
    /// and is credited back on unmap.
    fn remove(&mut self, va: u64) -> Option<PhysAddr> {
        let page: Page<Size4KiB> = Page::containing_address(VirtAddr::new(va));
        let mut mapper = self.mapper();
        let (frame, flush) = mapper.unmap(page).ok()?;
        self.free_empty_tables(va);
        // INVLPG also drops the paging-structure cache entries the freed tables may have left.
        flush.flush();
        self.pages -= 1;
        Some(frame.start_address())
    }

    /// Frees the level-1, then level-2, then level-3 table on the path to `va` while each is
    /// empty, clearing the entry that pointed at it. The level-4 table stays.
    fn free_empty_tables(&mut self, va: u64) {
        let indices = [
            ((va >> 39) & 0x1ff) as usize,
            ((va >> 30) & 0x1ff) as usize,
            ((va >> 21) & 0x1ff) as usize,
        ];
        // The tables on the path: path[0] is the root, path[i] the table entry indices[i-1] of
        // path[i-1] points at.
        let mut path = [self.root.start_address(); 4];
        for level in 0..3 {
            // SAFETY: `path[level]` is a page table of this address space reached through
            // present entries from the root, mapped through the HHDM; `&mut self` excludes
            // any other access to it.
            let entry = unsafe { &(&*hhdm::<PageTable>(path[level]))[indices[level]] };
            if !entry.flags().contains(PageTableFlags::PRESENT)
                || entry.flags().contains(PageTableFlags::HUGE_PAGE)
            {
                return;
            }
            path[level + 1] = entry.addr();
        }
        for level in (0..3).rev() {
            let child = path[level + 1];
            // SAFETY: as above; `child` is the table the entry at `indices[level]` of
            // `path[level]` points at.
            let empty = unsafe { (*hhdm::<PageTable>(child)).iter().all(|e| e.is_unused()) };
            if !empty {
                return;
            }
            // SAFETY: as above; nothing else points at `child`, so after clearing this entry
            // the table is unreachable and its frame can be freed.
            unsafe { (&mut *hhdm::<PageTable>(path[level]))[indices[level]].set_unused() };
            frame::free(Frame::new(child).expect("tables are aligned"));
        }
    }

    /// The level-1 entry mapping `va`, if present.
    fn leaf(&self, va: u64) -> Option<x86_64::structures::paging::page_table::PageTableEntry> {
        if va >= carv_abi::USER_TOP {
            return None;
        }
        let indices = [
            (va >> 39) & 0x1ff,
            (va >> 30) & 0x1ff,
            (va >> 21) & 0x1ff,
            (va >> 12) & 0x1ff,
        ];
        let mut table = self.root.start_address();
        for (level, index) in indices.iter().enumerate() {
            // SAFETY: `table` is a page table of this address space (the root or one reached
            // through a present entry), mapped through the HHDM.
            let entry = unsafe { &(&*hhdm::<PageTable>(table))[*index as usize] };
            let flags = entry.flags();
            if !flags.contains(PageTableFlags::PRESENT)
                || (level < 3 && flags.contains(PageTableFlags::HUGE_PAGE))
            {
                return None;
            }
            if level == 3 {
                return Some(entry.clone());
            }
            table = entry.addr();
        }
        None
    }

    /// Walks the tables for `va` in the user half: the physical address and the effective
    /// (user, writable) permission, or `None` when unmapped.
    pub fn translate(&self, va: u64) -> Option<(PhysAddr, bool, bool)> {
        if va >= carv_abi::USER_TOP {
            return None;
        }
        let indices = [
            (va >> 39) & 0x1ff,
            (va >> 30) & 0x1ff,
            (va >> 21) & 0x1ff,
            (va >> 12) & 0x1ff,
        ];
        let mut table = self.root.start_address();
        let mut user = true;
        let mut writable = true;
        for (level, index) in indices.iter().enumerate() {
            // SAFETY: `table` is a page table of this address space (the root or one reached
            // through a present entry), mapped through the HHDM.
            let entry = unsafe { &(&*hhdm::<PageTable>(table))[*index as usize] };
            let flags = entry.flags();
            if !flags.contains(PageTableFlags::PRESENT)
                || (level < 3 && flags.contains(PageTableFlags::HUGE_PAGE))
            {
                return None;
            }
            user &= flags.contains(PageTableFlags::USER_ACCESSIBLE);
            writable &= flags.contains(PageTableFlags::WRITABLE);
            table = entry.addr();
        }
        Some((table + (va & (PAGE - 1)), user, writable))
    }

    fn check(&self, va: u64, access: Access) -> Option<PhysAddr> {
        // The kernel copies through the HHDM, which only covers RAM: device registers are never
        // a valid source or destination of a copy (an IPC buffer pointed at a BAR is refused).
        if self.kind_of(va) == Some(PageKind::Device) {
            return None;
        }
        let (phys, user, writable) = self.translate(va)?;
        let ok = match access {
            Access::Kernel => true,
            Access::UserRead => user,
            Access::UserWrite => user && writable,
        };
        ok.then_some(phys)
    }

    fn validate(&self, va: u64, len: usize, access: Access) -> bool {
        let Some(end) = va.checked_add(len as u64) else {
            return false;
        };
        if end > carv_abi::USER_TOP {
            return false;
        }
        let mut page = va & !(PAGE - 1);
        while page < end {
            if self.check(page, access).is_none() {
                return false;
            }
            page += PAGE;
        }
        true
    }

    /// Whether `[va, va + len)` is fully mapped with `access`.
    pub fn accessible(&self, va: u64, len: usize, access: Access) -> bool {
        self.validate(va, len, access)
    }

    /// Copies `bytes` to user address `va`. Nothing is written unless the whole range passes the
    /// `access` check.
    pub fn write(&mut self, va: u64, bytes: &[u8], access: Access) -> bool {
        if !self.validate(va, bytes.len(), access) {
            return false;
        }
        let mut done = 0;
        while done < bytes.len() {
            let at = va + done as u64;
            let chunk = ((PAGE - (at & (PAGE - 1))) as usize).min(bytes.len() - done);
            let phys = self.check(at, access).expect("validated above");
            // SAFETY: `phys..phys+chunk` lies in one frame owned by this address space, reached
            // through the HHDM; `bytes` is a separate kernel buffer.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes[done..].as_ptr(), hhdm::<u8>(phys), chunk);
            }
            done += chunk;
        }
        true
    }

    /// Copies `buf.len()` bytes from user address `va`. Fails without a partial copy unless the
    /// whole range passes the `access` check.
    pub fn read(&self, va: u64, buf: &mut [u8], access: Access) -> bool {
        if !self.validate(va, buf.len(), access) {
            return false;
        }
        let mut done = 0;
        while done < buf.len() {
            let at = va + done as u64;
            let chunk = ((PAGE - (at & (PAGE - 1))) as usize).min(buf.len() - done);
            let phys = self.check(at, access).expect("validated above");
            // SAFETY: as in `write`, with the copy direction reversed.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    hhdm::<u8>(phys) as *const u8,
                    buf[done..].as_mut_ptr(),
                    chunk,
                );
            }
            done += chunk;
        }
        true
    }

    /// Reads one little-endian `u64` from user memory (kernel access; for tests and diagnostics).
    pub fn read_u64(&self, va: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read(va, &mut b, Access::Kernel)
            .then(|| u64::from_le_bytes(b))
    }
}

impl crate::elf::SegmentMapper for AddressSpace {
    fn map_zeroed(
        &mut self,
        virtual_range: core::ops::Range<u64>,
        flags: u32,
    ) -> Result<(), crate::elf::Error> {
        let write = flags & 2 != 0;
        let exec = flags & 1 != 0;
        let mut va = virtual_range.start;
        while va < virtual_range.end {
            AddressSpace::map_zeroed(self, va, write, exec)
                .map_err(|_| crate::elf::Error::MappingFailed)?;
            va += PAGE;
        }
        Ok(())
    }

    fn copy(&mut self, virtual_address: u64, bytes: &[u8]) -> Result<(), crate::elf::Error> {
        if self.write(virtual_address, bytes, Access::Kernel) {
            Ok(())
        } else {
            Err(crate::elf::Error::MappingFailed)
        }
    }
}

fn free_table(table: PhysAddr, level: usize) {
    // SAFETY: `table` is a page table owned by the address space being dropped, reached through
    // the HHDM; nothing else references the lower half's tables.
    let entries = unsafe { &*hhdm::<PageTable>(table) };
    let limit = if level == 4 { 256 } else { 512 };
    for entry in entries.iter().take(limit) {
        if !entry.flags().contains(PageTableFlags::PRESENT) {
            continue;
        }
        if level == 1 {
            drop_frame(entry.addr(), PageKind::of(entry.flags()));
        } else {
            free_table(entry.addr(), level - 1);
        }
    }
    if level != 4 {
        frame::free(Frame::new(table).expect("tables are aligned"));
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        let (active, flags) = Cr3::read();
        if active == self.root {
            // SAFETY: the kernel's own table maps the whole kernel half, which is all the code
            // running here needs.
            unsafe { Cr3::write(paging::kernel_root(), flags) };
        }
        free_table(self.root.start_address(), 4);
        frame::free(Frame::new(self.root.start_address()).expect("root is aligned"));
    }
}
