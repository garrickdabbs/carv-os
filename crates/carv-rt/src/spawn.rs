//! `spawn(elf, caps, budget)`: starting a program as a new process from user space (P3.3).
//!
//! A child process gets, all paid for by a fresh child budget carved out of the parent's:
//!
//! - its own address space, holding the ELF image's segments, the standard stack
//!   ([`carv_abi::init::STACK_PAGES`] pages below [`carv_abi::init::STACK_TOP`]) and any extra
//!   [`Region`]s (e.g. the initrd that `init` hands to `svcmgr`);
//! - its own CSpace, laid out like the root task's: slot [`carv_abi::init::ROOT_BUDGET`] its
//!   budget, [`carv_abi::init::THREAD`] its thread, [`carv_abi::init::ADDRESS_SPACE`] its address
//!   space, slot 3 empty, and from [`carv_abi::init::FIRST_FREE`] on the capabilities the parent
//!   [`Grant`]s, each in the slot the grant names — and nothing else (no ambient authority);
//! - one thread, started at the image's entry point with the parent's `arg` in `rdi`, which
//!   `carv-rt` programs read with `runtime::start_arg`.
//!
//! The parent keeps capabilities to the child's budget, thread, address space and CSpace in
//! slots of its own ([`Child`]). [`Child::reclaim`] destroys the whole process — everything its
//! budget pays for, including objects the child created itself — and returns the budget's
//! reservation to the parent.
//!
//! The sequence is written against the [`Kernel`] trait so it is unit-tested on the host with a
//! recording fake; on the kernel target `SysKernel` issues the real `invoke` calls
//! (`BUDGET_CREATE`, `ADDRESS_SPACE_MAP`, `ADDRESS_SPACE_WRITE`, `CSPACE_COPY`,
//! `THREAD_BIND_CSPACE`, `THREAD_BIND_EXIT`, `THREAD_START`, `BUDGET_RECLAIM`; ADR-0004).

use carv_abi::{ObjectType, Rights, WRITE_MAX_BYTES, init, map};
use carv_elf::{LoadSegment, MAX_SEGMENTS, Module, SegmentMapper};

use crate::error::{Result, SysError};
use crate::slots::SlotAllocator;

const PAGE: u64 = 4096;

/// The kernel operations [`spawn`] needs, one per `invoke` method.
pub trait Kernel {
    /// `BUDGET_CREATE` on `budget`: an object of `ty` in the caller's empty slot `dest`, with
    /// type-specific `a2`/`a3`.
    fn create(&mut self, budget: u64, ty: ObjectType, dest: u64, a2: u64, a3: u64) -> Result<()>;
    /// `ADDRESS_SPACE_MAP`: a zeroed page at `va` with [`carv_abi::map`] `flags`.
    fn map(&mut self, space: u64, va: u64, flags: u64) -> Result<()>;
    /// `ADDRESS_SPACE_WRITE`: at most [`WRITE_MAX_BYTES`] bytes to mapped pages at `va`.
    fn write(&mut self, space: u64, va: u64, bytes: &[u8]) -> Result<()>;
    /// `CSPACE_COPY`: the caller's slot `from` into slot `to` of the CSpace in slot `cspace`,
    /// with `badge` (0 keeps the source's).
    fn copy_cap(
        &mut self,
        cspace: u64,
        from: u64,
        to: u64,
        rights: Rights,
        badge: u64,
    ) -> Result<()>;
    /// `THREAD_BIND_CSPACE`.
    fn bind_cspace(&mut self, thread: u64, cspace: u64) -> Result<()>;
    /// `THREAD_BIND_EXIT`.
    fn bind_exit(&mut self, thread: u64, notification: u64) -> Result<()>;
    /// `THREAD_START` in the address space in slot `space`.
    fn start(&mut self, thread: u64, rip: u64, rsp: u64, arg: u64, space: u64) -> Result<()>;
    /// `BUDGET_RECLAIM`.
    fn reclaim(&mut self, budget: u64) -> Result<()>;
    /// `yield`: lets time pass while waiting for the parent budget's next CPU refill.
    fn yield_now(&mut self);
}

/// How many times [`spawn`] yields and retries a child budget refused with `BudgetExhausted`.
///
/// CPU time is carved out of what the parent has left in the *current* period, and CPU a
/// reclaimed child gave back only returns at the next refill (`carv-budget`), so a parent that has
/// been busy (copying an initrd) or has just reclaimed a child (a restart) is refused until the
/// period ends — at most 10 ms. A refusal for lack of memory never clears; it costs this many
/// yields before it is reported.
pub const BUDGET_RETRIES: u32 = 100_000;

/// A capability the parent passes to the child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    /// The parent's slot (its capability needs `GRANT`).
    pub slot: u64,
    /// The child's slot, at least [`init::FIRST_FREE`].
    pub to: u64,
    /// Rights the child's copy gets, a subset of the parent's.
    pub rights: Rights,
    /// Badge stamped on the child's copy (0 keeps the parent's; nonzero needs an unbadged
    /// source), so a server can tell its clients apart.
    pub badge: u64,
}

/// Extra memory to place in the child: `bytes` copied to page-aligned `va`, read-only unless
/// `writable`.
#[derive(Clone, Copy, Debug)]
pub struct Region<'a> {
    /// Page-aligned start address in the child.
    pub va: u64,
    /// Contents; the last page is zero-padded.
    pub bytes: &'a [u8],
    /// Whether the child may write the pages.
    pub writable: bool,
}

/// What to start.
#[derive(Clone, Copy, Debug)]
pub struct Spec<'a> {
    /// The program's ELF image.
    pub image: &'a [u8],
    /// CPU time per period (ns) carved out of the parent's budget.
    pub cpu_ns: u64,
    /// Memory (bytes) carved out of the parent's budget; pays for every page, table and object
    /// of the child, its heap included.
    pub memory_bytes: u64,
    /// Slots in the child's CSpace (0: [`carv_abi::cspace::DEFAULT_SLOTS`]).
    pub cspace_slots: u64,
    /// Capabilities installed in the child's CSpace.
    pub grants: &'a [Grant],
    /// Extra memory regions.
    pub regions: &'a [Region<'a>],
    /// The child's start argument (`rdi`).
    pub arg: u64,
    /// A notification (parent's slot) signalled when the child's thread ends.
    pub exit_notification: Option<u64>,
    /// A slot of the child's CSpace (at least [`init::FIRST_FREE`]) that gets a capability to
    /// that CSpace itself, with `WRITE` only: a server that mints badged copies of its own
    /// endpoint for its clients (`CSPACE_COPY` into its own CSpace) needs one. `None` for
    /// everything else.
    pub own_cspace: Option<u64>,
}

impl<'a> Spec<'a> {
    /// A spec with no grants, regions or exit notification, a default-size CSpace and arg 0.
    pub const fn new(image: &'a [u8], cpu_ns: u64, memory_bytes: u64) -> Self {
        Self {
            image,
            cpu_ns,
            memory_bytes,
            cspace_slots: 0,
            grants: &[],
            regions: &[],
            arg: 0,
            exit_notification: None,
            own_cspace: None,
        }
    }
}

/// Why [`spawn`] failed. Nothing is left behind: the child's budget was reclaimed and the
/// parent's slots given back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnError {
    /// The image is not a loadable ELF file.
    Elf(carv_elf::Error),
    /// A region is not page aligned or lies outside user memory.
    BadRegion,
    /// A grant (or [`Spec::own_cspace`]) names a slot outside `FIRST_FREE..` the child's CSpace
    /// size, or `own_cspace` names a slot a grant also fills.
    BadGrant,
    /// The parent has no free slots for the child's objects.
    NoSlots,
    /// A kernel call failed.
    Sys(SysError),
}

impl From<SysError> for SpawnError {
    fn from(e: SysError) -> Self {
        Self::Sys(e)
    }
}

/// A started child: the parent's slots holding its objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Child {
    /// The child's budget.
    pub budget: u64,
    /// The child's thread.
    pub thread: u64,
    /// The child's address space.
    pub space: u64,
    /// The child's CSpace.
    pub cspace: u64,
    /// The entry point it was started at.
    pub entry: u64,
}

impl Child {
    /// Destroys the child (whatever state it is in) and everything its budget pays for, and
    /// gives the four slots back to `slots`.
    pub fn reclaim<K: Kernel>(&self, k: &mut K, slots: &mut SlotAllocator) -> Result<()> {
        let result = k.reclaim(self.budget);
        if result.is_ok() {
            for slot in [self.budget, self.thread, self.space, self.cspace] {
                slots.free(slot);
            }
        }
        result
    }
}

/// Starts `spec.image` as a new process paid for by a child of `parent_budget` (a slot of the
/// caller's that needs `WRITE`), using four of `slots` for the parent's capabilities to it.
pub fn spawn<K: Kernel>(
    k: &mut K,
    parent_budget: u64,
    slots: &mut SlotAllocator,
    spec: &Spec<'_>,
) -> core::result::Result<Child, SpawnError> {
    let cspace_slots = match spec.cspace_slots {
        0 => carv_abi::cspace::DEFAULT_SLOTS,
        n => n,
    };
    let bad = |to: u64| to < init::FIRST_FREE || to >= cspace_slots;
    if spec.grants.iter().any(|g| bad(g.to))
        || spec
            .own_cspace
            .is_some_and(|to| bad(to) || spec.grants.iter().any(|g| g.to == to))
    {
        return Err(SpawnError::BadGrant);
    }
    for r in spec.regions {
        let end = r.va.checked_add(r.bytes.len() as u64);
        if !r.va.is_multiple_of(PAGE) || end.is_none_or(|e| e > carv_abi::USER_TOP) {
            return Err(SpawnError::BadRegion);
        }
    }
    let mut segments = [LoadSegment::default(); MAX_SEGMENTS];
    let image =
        carv_elf::validate(Module { bytes: spec.image }, &mut segments).map_err(SpawnError::Elf)?;

    let mut taken = [0u64; 4];
    for i in 0..taken.len() {
        let Some(slot) = slots.allocate() else {
            for s in &taken[..i] {
                slots.free(*s);
            }
            return Err(SpawnError::NoSlots);
        };
        taken[i] = slot;
    }
    let [budget, thread, space, cspace] = taken;
    let child = Child {
        budget,
        thread,
        space,
        cspace,
        entry: image.entry,
    };
    let mut retries = 0;
    let created = loop {
        match k.create(
            parent_budget,
            ObjectType::Budget,
            budget,
            spec.cpu_ns,
            spec.memory_bytes,
        ) {
            Err(e)
                if e.kind() == Some(carv_abi::Error::BudgetExhausted)
                    && retries < BUDGET_RETRIES =>
            {
                retries += 1;
                k.yield_now();
            }
            other => break other,
        }
    };
    if let Err(e) = created {
        for s in taken {
            slots.free(s);
        }
        return Err(e.into());
    }
    let built = build(k, &child, &image, spec, cspace_slots);
    if let Err(e) = built {
        // Best effort: the budget pays for everything made so far.
        let _ = child.reclaim(k, slots);
        return Err(e);
    }
    Ok(child)
}

fn build<K: Kernel>(
    k: &mut K,
    child: &Child,
    image: &carv_elf::Image<'_, '_>,
    spec: &Spec<'_>,
    cspace_slots: u64,
) -> core::result::Result<(), SpawnError> {
    k.create(child.budget, ObjectType::AddressSpace, child.space, 0, 0)?;
    k.create(
        child.budget,
        ObjectType::CSpace,
        child.cspace,
        cspace_slots,
        0,
    )?;
    k.create(child.budget, ObjectType::Thread, child.thread, 0, 0)?;

    let mut loader = Loader {
        k: &mut *k,
        space: child.space,
        error: None,
    };
    if let Err(e) = image.map_into(&mut loader) {
        return Err(loader.error.map_or(SpawnError::Elf(e), SpawnError::Sys));
    }
    for i in 1..=init::STACK_PAGES {
        k.map(child.space, init::STACK_TOP - i * PAGE, map::WRITE)?;
    }
    for r in spec.regions {
        let flags = if r.writable { map::WRITE } else { 0 };
        let pages = (r.bytes.len() as u64).div_ceil(PAGE);
        for p in 0..pages {
            k.map(child.space, r.va + p * PAGE, flags)?;
        }
        write_all(k, child.space, r.va, r.bytes)?;
    }

    let own = [
        (child.budget, init::ROOT_BUDGET),
        (child.thread, init::THREAD),
        (child.space, init::ADDRESS_SPACE),
    ];
    for (from, to) in own {
        k.copy_cap(child.cspace, from, to, Rights::ALL, 0)?;
    }
    for g in spec.grants {
        k.copy_cap(child.cspace, g.slot, g.to, g.rights, g.badge)?;
    }
    if let Some(to) = spec.own_cspace {
        k.copy_cap(child.cspace, child.cspace, to, Rights::WRITE, 0)?;
    }
    k.bind_cspace(child.thread, child.cspace)?;
    if let Some(n) = spec.exit_notification {
        k.bind_exit(child.thread, n)?;
    }
    // The same SysV-aligned initial stack pointer the kernel gives the root task.
    k.start(
        child.thread,
        image.entry,
        init::STACK_TOP - 8,
        spec.arg,
        child.space,
    )?;
    Ok(())
}

fn write_all<K: Kernel>(k: &mut K, space: u64, va: u64, bytes: &[u8]) -> Result<()> {
    for (i, chunk) in bytes.chunks(WRITE_MAX_BYTES as usize).enumerate() {
        k.write(space, va + i as u64 * WRITE_MAX_BYTES, chunk)?;
    }
    Ok(())
}

/// Maps ELF segments into the child through a [`Kernel`], remembering the first kernel error.
struct Loader<'k, K> {
    k: &'k mut K,
    space: u64,
    error: Option<SysError>,
}

impl<K: Kernel> SegmentMapper for Loader<'_, K> {
    fn map_zeroed(
        &mut self,
        range: core::ops::Range<u64>,
        flags: u32,
    ) -> core::result::Result<(), carv_elf::Error> {
        // ELF p_flags: PF_X = 1, PF_W = 2 (validated W^X already).
        let mut map_flags = 0;
        if flags & 2 != 0 {
            map_flags |= map::WRITE;
        }
        if flags & 1 != 0 {
            map_flags |= map::EXEC;
        }
        let mut va = range.start;
        while va < range.end {
            if let Err(e) = self.k.map(self.space, va, map_flags) {
                self.error = Some(e);
                return Err(carv_elf::Error::MappingFailed);
            }
            va += PAGE;
        }
        Ok(())
    }

    fn copy(&mut self, va: u64, bytes: &[u8]) -> core::result::Result<(), carv_elf::Error> {
        write_all(self.k, self.space, va, bytes).map_err(|e| {
            self.error = Some(e);
            carv_elf::Error::MappingFailed
        })
    }
}

/// The real kernel, through [`crate::sys`].
#[cfg(target_os = "none")]
#[derive(Clone, Copy, Debug, Default)]
pub struct SysKernel;

#[cfg(target_os = "none")]
impl Kernel for SysKernel {
    fn create(&mut self, budget: u64, ty: ObjectType, dest: u64, a2: u64, a3: u64) -> Result<()> {
        crate::sys::budget_create(budget, ty, dest, a2, a3).map(|_| ())
    }
    fn map(&mut self, space: u64, va: u64, flags: u64) -> Result<()> {
        crate::sys::map_page(space, va, flags)
    }
    fn write(&mut self, space: u64, va: u64, bytes: &[u8]) -> Result<()> {
        crate::sys::address_space_write(space, va, bytes)
    }
    fn copy_cap(
        &mut self,
        cspace: u64,
        from: u64,
        to: u64,
        rights: Rights,
        badge: u64,
    ) -> Result<()> {
        crate::sys::cspace_copy(cspace, from, to, rights, badge)
    }
    fn bind_cspace(&mut self, thread: u64, cspace: u64) -> Result<()> {
        crate::sys::thread_bind_cspace(thread, cspace)
    }
    fn bind_exit(&mut self, thread: u64, notification: u64) -> Result<()> {
        crate::sys::thread_bind_exit(thread, notification)
    }
    fn start(&mut self, thread: u64, rip: u64, rsp: u64, arg: u64, space: u64) -> Result<()> {
        crate::sys::thread_start(thread, rip, rsp, arg, Some(space))
    }
    fn reclaim(&mut self, budget: u64) -> Result<()> {
        crate::sys::budget_reclaim(budget)
    }
    fn yield_now(&mut self) {
        crate::sys::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Create(u64, ObjectType, u64, u64, u64),
        Map(u64, u64, u64),
        Write(u64, u64, usize),
        Copy(u64, u64, u64, u8, u64),
        BindCSpace(u64, u64),
        BindExit(u64, u64),
        Start(u64, u64, u64, u64, u64),
        Reclaim(u64),
    }

    #[derive(Default)]
    struct Fake {
        calls: Vec<Call>,
        /// Fail the n-th call (0-based) with this error code.
        fail_at: Option<(usize, u64)>,
        /// Refuse the first this many budget creations with `BudgetExhausted`.
        busy: u32,
        yields: u32,
    }

    impl Fake {
        fn record(&mut self, c: Call) -> Result<()> {
            let n = self.calls.len();
            self.calls.push(c);
            match self.fail_at {
                Some((at, code)) if at == n => crate::error::check(code),
                _ => Ok(()),
            }
        }
    }

    impl Kernel for Fake {
        fn create(&mut self, b: u64, ty: ObjectType, d: u64, a2: u64, a3: u64) -> Result<()> {
            if ty == ObjectType::Budget && self.busy > 0 {
                self.busy -= 1;
                return crate::error::check(carv_abi::Error::BudgetExhausted.raw());
            }
            self.record(Call::Create(b, ty, d, a2, a3))
        }
        fn yield_now(&mut self) {
            self.yields += 1;
        }
        fn map(&mut self, s: u64, va: u64, f: u64) -> Result<()> {
            self.record(Call::Map(s, va, f))
        }
        fn write(&mut self, s: u64, va: u64, bytes: &[u8]) -> Result<()> {
            assert!(bytes.len() as u64 <= WRITE_MAX_BYTES);
            self.record(Call::Write(s, va, bytes.len()))
        }
        fn copy_cap(&mut self, c: u64, from: u64, to: u64, r: Rights, b: u64) -> Result<()> {
            self.record(Call::Copy(c, from, to, r.bits(), b))
        }
        fn bind_cspace(&mut self, t: u64, c: u64) -> Result<()> {
            self.record(Call::BindCSpace(t, c))
        }
        fn bind_exit(&mut self, t: u64, n: u64) -> Result<()> {
            self.record(Call::BindExit(t, n))
        }
        fn start(&mut self, t: u64, rip: u64, rsp: u64, arg: u64, s: u64) -> Result<()> {
            self.record(Call::Start(t, rip, rsp, arg, s))
        }
        fn reclaim(&mut self, b: u64) -> Result<()> {
            self.record(Call::Reclaim(b))
        }
    }

    /// A one-segment executable: 0x1800 bytes of text at 0x40_0000 (two pages), entry 0x40_0010.
    fn elf() -> Vec<u8> {
        let mut b = vec![0u8; 0x1000 + 0x1800];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        b[16..18].copy_from_slice(&2u16.to_le_bytes());
        b[18..20].copy_from_slice(&62u16.to_le_bytes());
        b[20..24].copy_from_slice(&1u32.to_le_bytes());
        b[24..32].copy_from_slice(&0x40_0010u64.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&1u16.to_le_bytes());
        let ph = 64;
        b[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
        b[ph + 4..ph + 8].copy_from_slice(&5u32.to_le_bytes());
        b[ph + 8..ph + 16].copy_from_slice(&0x1000u64.to_le_bytes());
        b[ph + 16..ph + 24].copy_from_slice(&0x40_0000u64.to_le_bytes());
        b[ph + 32..ph + 40].copy_from_slice(&0x1800u64.to_le_bytes());
        b[ph + 40..ph + 48].copy_from_slice(&0x1800u64.to_le_bytes());
        b[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());
        b
    }

    #[test]
    fn spawn_builds_a_process_holding_only_granted_capabilities() {
        let image = elf();
        let data = [7u8; 5000];
        let regions = [Region {
            va: 0x2000_0000,
            bytes: &data,
            writable: false,
        }];
        let grants = [Grant {
            slot: 9,
            to: 6,
            rights: Rights::WRITE,
            badge: 77,
        }];
        let spec = Spec {
            grants: &grants,
            regions: &regions,
            arg: 42,
            exit_notification: Some(8),
            ..Spec::new(&image, 1_000_000, 1 << 20)
        };
        let mut k = Fake::default();
        let mut slots = SlotAllocator::new(10, 8);
        let child = spawn(&mut k, 0, &mut slots, &spec).unwrap();
        assert_eq!(
            child,
            Child {
                budget: 10,
                thread: 11,
                space: 12,
                cspace: 13,
                entry: 0x40_0010
            }
        );
        let top = init::STACK_TOP;
        let expected = vec![
            Call::Create(0, ObjectType::Budget, 10, 1_000_000, 1 << 20),
            Call::Create(10, ObjectType::AddressSpace, 12, 0, 0),
            Call::Create(10, ObjectType::CSpace, 13, 64, 0),
            Call::Create(10, ObjectType::Thread, 11, 0, 0),
            Call::Map(12, 0x40_0000, map::EXEC),
            Call::Map(12, 0x40_1000, map::EXEC),
            Call::Write(12, 0x40_0000, 4096),
            Call::Write(12, 0x40_1000, 0x800),
            Call::Map(12, top - 0x1000, map::WRITE),
            Call::Map(12, top - 0x2000, map::WRITE),
            Call::Map(12, top - 0x3000, map::WRITE),
            Call::Map(12, top - 0x4000, map::WRITE),
            Call::Map(12, 0x2000_0000, 0),
            Call::Map(12, 0x2000_1000, 0),
            Call::Write(12, 0x2000_0000, 4096),
            Call::Write(12, 0x2000_1000, 5000 - 4096),
            Call::Copy(13, 10, init::ROOT_BUDGET, Rights::ALL.bits(), 0),
            Call::Copy(13, 11, init::THREAD, Rights::ALL.bits(), 0),
            Call::Copy(13, 12, init::ADDRESS_SPACE, Rights::ALL.bits(), 0),
            Call::Copy(13, 9, 6, Rights::WRITE.bits(), 77),
            Call::BindCSpace(11, 13),
            Call::BindExit(11, 8),
            Call::Start(11, 0x40_0010, top - 8, 42, 12),
        ];
        assert_eq!(k.calls, expected);
        assert_eq!(slots.available(), 4);

        child.reclaim(&mut k, &mut slots).unwrap();
        assert_eq!(k.calls.last(), Some(&Call::Reclaim(10)));
        assert_eq!(slots.available(), 8, "slots given back");
    }

    #[test]
    fn a_minting_server_gets_its_own_cspace_write_only() {
        let image = elf();
        let grants = [Grant {
            slot: 9,
            to: 6,
            rights: Rights::READ | Rights::WRITE | Rights::GRANT,
            badge: 0,
        }];
        let spec = Spec {
            grants: &grants,
            own_cspace: Some(7),
            ..Spec::new(&image, 0, 4096)
        };
        let mut k = Fake::default();
        let mut slots = SlotAllocator::new(10, 4);
        let child = spawn(&mut k, 0, &mut slots, &spec).unwrap();
        let copies: Vec<&Call> = k
            .calls
            .iter()
            .filter(|c| matches!(c, Call::Copy(..)))
            .collect();
        assert_eq!(
            copies.last(),
            Some(&&Call::Copy(
                child.cspace,
                child.cspace,
                7,
                Rights::WRITE.bits(),
                0
            )),
            "after the grants, before the thread starts"
        );
        // It may not land outside the CSpace, below FIRST_FREE, or on a granted slot.
        for to in [init::IRQ_CONTROL, 6, 64] {
            let bad = Spec {
                grants: &grants,
                own_cspace: Some(to),
                ..Spec::new(&image, 0, 4096)
            };
            assert_eq!(
                spawn(&mut k, 0, &mut slots, &bad),
                Err(SpawnError::BadGrant),
                "slot {to}"
            );
        }
    }

    #[test]
    fn a_failed_step_reclaims_the_child_budget() {
        let image = elf();
        let mut k = Fake {
            fail_at: Some((5, carv_abi::Error::BudgetExhausted.raw())),
            ..Fake::default()
        };
        let mut slots = SlotAllocator::new(4, 4);
        let err = spawn(&mut k, 0, &mut slots, &Spec::new(&image, 0, 4096)).unwrap_err();
        assert_eq!(
            err,
            SpawnError::Sys(crate::error::check(7).unwrap_err()),
            "the kernel's error is reported, not a generic ELF one"
        );
        assert_eq!(k.calls.last(), Some(&Call::Reclaim(4)));
        assert_eq!(slots.available(), 4);
    }

    #[test]
    fn a_budget_refused_for_now_is_retried_after_yielding() {
        let image = elf();
        let mut k = Fake {
            busy: 3,
            ..Fake::default()
        };
        let mut slots = SlotAllocator::new(4, 4);
        assert!(spawn(&mut k, 0, &mut slots, &Spec::new(&image, 0, 4096)).is_ok());
        assert_eq!(k.yields, 3);
        let mut k = Fake {
            busy: BUDGET_RETRIES + 1,
            ..Fake::default()
        };
        let mut slots = SlotAllocator::new(4, 4);
        assert!(spawn(&mut k, 0, &mut slots, &Spec::new(&image, 0, 4096)).is_err());
        assert_eq!(k.yields, BUDGET_RETRIES, "gives up in the end");
        assert_eq!(slots.available(), 4);
    }

    #[test]
    fn a_refused_budget_leaves_nothing_behind() {
        let image = elf();
        let mut k = Fake {
            fail_at: Some((0, carv_abi::Error::OutOfMemory.raw())),
            ..Fake::default()
        };
        let mut slots = SlotAllocator::new(4, 4);
        assert!(spawn(&mut k, 0, &mut slots, &Spec::new(&image, 0, 4096)).is_err());
        assert_eq!(
            k.calls.len(),
            1,
            "no reclaim of a budget that was never made"
        );
        assert_eq!(slots.available(), 4);
    }

    #[test]
    fn bad_input_is_refused_before_any_kernel_call() {
        let image = elf();
        let mut k = Fake::default();
        let mut slots = SlotAllocator::new(4, 4);
        let bad_elf = spawn(&mut k, 0, &mut slots, &Spec::new(b"nope", 0, 0));
        assert!(matches!(bad_elf, Err(SpawnError::Elf(_))));
        let regions = [Region {
            va: 0x2000_0001,
            bytes: b"x",
            writable: false,
        }];
        let unaligned = Spec {
            regions: &regions,
            ..Spec::new(&image, 0, 0)
        };
        assert_eq!(
            spawn(&mut k, 0, &mut slots, &unaligned),
            Err(SpawnError::BadRegion)
        );
        for to in [init::THREAD, 5] {
            let grants = [Grant {
                slot: 1,
                to,
                rights: Rights::READ,
                badge: 0,
            }];
            let bad = Spec {
                grants: &grants,
                cspace_slots: 5,
                ..Spec::new(&image, 0, 0)
            };
            assert_eq!(
                spawn(&mut k, 0, &mut slots, &bad),
                Err(SpawnError::BadGrant),
                "slot {to}"
            );
        }
        let mut few = SlotAllocator::new(4, 3);
        assert_eq!(
            spawn(&mut k, 0, &mut few, &Spec::new(&image, 0, 0)),
            Err(SpawnError::NoSlots)
        );
        assert_eq!(few.available(), 3);
        assert!(k.calls.is_empty());
    }
}
