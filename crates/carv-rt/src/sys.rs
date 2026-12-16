//! Syscall wrappers: one function per syscall and per `invoke` method (ABI v1, ADR-0003 to
//! ADR-0006).
//!
//! `syscall` takes the number in `rax` and arguments in `rdi, rsi, rdx, r10, r8, r9`; it returns
//! the status in `rax` and up to two results in `rdx` and `rsi`. All other registers survive.

use core::arch::asm;

use carv_abi::{Message, ObjectType, Rights, Syscall, method};

use crate::error::{Result, check};

/// Raw syscall results: the status and the two result registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Raw {
    /// `rax`: 0 or an error code.
    pub status: u64,
    /// `rdx`: first result.
    pub r0: u64,
    /// `rsi`: second result.
    pub r1: u64,
}

/// Issues `number` with `args` = `rdi, rsi, rdx, r10, r8, r9`.
pub fn syscall(number: Syscall, args: [u64; 6]) -> Raw {
    let [a0, a1, a2, a3, a4, a5] = args;
    let mut status = number as u64;
    let mut r0 = a2;
    let mut r1 = a1;
    // SAFETY: this is the CarvOS userspace syscall ABI: rax holds the syscall number; arguments
    // are in rdi, rsi, rdx, r10, r8 and r9; `syscall` clobbers rcx and r11 and returns the status
    // and results in rax, rdx and rsi. The assembly declares exactly those registers. Pointer
    // arguments are only passed by the typed wrappers below, which borrow the pointee for the
    // whole call.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") status,
            in("rdi") a0,
            inlateout("rsi") r1,
            inlateout("rdx") r0,
            in("r10") a3,
            in("r8") a4,
            in("r9") a5,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack, preserves_flags),
        );
    }
    Raw { status, r0, r1 }
}

pub use crate::ipc::Received;

fn received(raw: Raw) -> Result<Received> {
    check(raw.status)?;
    Ok(Received {
        badge: raw.r0,
        label: raw.r1,
    })
}

/// `debug_putc`: writes one byte to the kernel's serial console. Errors are ignored.
pub fn debug_putc(byte: u8) {
    let _ = syscall(Syscall::DebugPutc, [u64::from(byte), 0, 0, 0, 0, 0]);
}

/// `send`: sends `message` to the endpoint in slot `endpoint` (needs `WRITE`); blocks until a
/// receiver takes it.
pub fn send(endpoint: u64, message: &Message) -> Result<()> {
    let ptr = core::ptr::from_ref(message) as u64;
    check(syscall(Syscall::Send, [endpoint, ptr, 0, 0, 0, 0]).status)
}

/// `recv`: blocks for a message on the endpoint in slot `endpoint` (needs `READ`) and stores it
/// in `message`.
pub fn recv(endpoint: u64, message: &mut Message) -> Result<Received> {
    let ptr = core::ptr::from_mut(message) as u64;
    received(syscall(Syscall::Recv, [endpoint, ptr, 0, 0, 0, 0]))
}

/// `call`: sends `message` and blocks for the reply, which replaces `message`. Returns the reply's
/// label.
pub fn call(endpoint: u64, message: &mut Message) -> Result<u64> {
    let ptr = core::ptr::from_mut(message) as u64;
    let raw = syscall(Syscall::Call, [endpoint, ptr, 0, 0, 0, 0]);
    check(raw.status)?;
    Ok(raw.r1)
}

/// `reply_recv`: replies with `message` to the thread whose `call` was last received, then blocks
/// for the next message on `endpoint`, which replaces `message`.
pub fn reply_recv(endpoint: u64, message: &mut Message) -> Result<Received> {
    let ptr = core::ptr::from_mut(message) as u64;
    received(syscall(Syscall::ReplyRecv, [endpoint, ptr, 0, 0, 0, 0]))
}

/// `signal`: counts one signal on the notification in slot `notification` (needs `WRITE`).
pub fn signal(notification: u64) -> Result<()> {
    check(syscall(Syscall::Signal, [notification, 0, 0, 0, 0, 0]).status)
}

/// `wait`: blocks until the notification in slot `notification` (needs `READ`) has been signalled,
/// returns the signal count and resets it.
pub fn wait(notification: u64) -> Result<u64> {
    let raw = syscall(Syscall::Wait, [notification, 0, 0, 0, 0, 0]);
    check(raw.status)?;
    Ok(raw.r0)
}

/// `yield`: gives up the rest of this thread's time slice.
pub fn yield_now() {
    let _ = syscall(Syscall::Yield, [0; 6]);
}

/// `invoke`: calls `method` on the object behind `cap` with up to four arguments and returns the
/// two result registers.
pub fn invoke(cap: u64, method: u64, args: [u64; 4]) -> Result<(u64, u64)> {
    let [a0, a1, a2, a3] = args;
    let raw = syscall(Syscall::Invoke, [cap, method, a0, a1, a2, a3]);
    check(raw.status)?;
    Ok((raw.r0, raw.r1))
}

/// What `DESCRIBE` reports about a capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Description {
    /// The object's type, or `None` for a type this runtime does not know.
    pub object_type: Option<ObjectType>,
    /// The capability's rights.
    pub rights: Rights,
}

/// `DESCRIBE`: the type and rights of the capability in slot `cap`.
pub fn describe(cap: u64) -> Result<Description> {
    let (ty, rights) = invoke(cap, method::DESCRIBE, [0; 4])?;
    Ok(Description {
        object_type: ObjectType::from_raw(ty),
        rights: u8::try_from(rights)
            .ok()
            .and_then(Rights::from_bits)
            .unwrap_or_default(),
    })
}

/// `DESTROY`: destroys the object behind `cap` and credits its budget. Destroying one's own
/// thread ends it and does not return.
pub fn destroy(cap: u64) -> Result<()> {
    invoke(cap, method::DESTROY, [0; 4]).map(|_| ())
}

/// Memory accounting of a budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetUsage {
    /// Bytes charged so far.
    pub memory_used: u64,
    /// Bytes the budget may charge in all.
    pub memory_limit: u64,
}

/// `BUDGET_READ`: memory use of the budget in slot `budget`.
pub fn budget_read(budget: u64) -> Result<BudgetUsage> {
    let (used, limit) = invoke(budget, method::BUDGET_READ, [0; 4])?;
    Ok(BudgetUsage {
        memory_used: used,
        memory_limit: limit,
    })
}

/// `BUDGET_CREATE`: creates an object of type `ty` charged to `budget`, with a full-rights
/// capability in the empty slot `dest`. For a child budget `cpu_ns` and `memory_bytes` are carved
/// out of `budget`; they are ignored for other types. Returns the slot.
pub fn budget_create(
    budget: u64,
    ty: ObjectType,
    dest: u64,
    cpu_ns: u64,
    memory_bytes: u64,
) -> Result<u64> {
    invoke(
        budget,
        method::BUDGET_CREATE,
        [ty as u64, dest, cpu_ns, memory_bytes],
    )
    .map(|(slot, _)| slot)
}

/// `ADDRESS_SPACE_MAP`: maps a fresh zeroed page at the page-aligned address `va` in the address
/// space in slot `space`, with [`carv_abi::map`] `flags`, charged to the address space's budget.
pub fn map_page(space: u64, va: u64, flags: u64) -> Result<()> {
    invoke(space, method::ADDRESS_SPACE_MAP, [va, flags, 0, 0]).map(|_| ())
}

/// `THREAD_START`: starts the not-yet-started thread in slot `thread` at `rip` with stack pointer
/// `rsp` and `arg` in `rdi`, in the address space in slot `space` (`None` = the caller's own).
/// The thread shares the caller's CSpace.
pub fn thread_start(thread: u64, rip: u64, rsp: u64, arg: u64, space: Option<u64>) -> Result<()> {
    invoke(
        thread,
        method::THREAD_START,
        [rip, rsp, arg, space.unwrap_or(u64::MAX)],
    )
    .map(|_| ())
}

/// `IRQ_CONTROL_GET`: creates an `Irq` capability for global system interrupt `gsi` in the empty
/// slot `dest`. Returns the slot.
pub fn irq_control_get(control: u64, gsi: u64, dest: u64) -> Result<u64> {
    invoke(control, method::IRQ_CONTROL_GET, [gsi, dest, 0, 0]).map(|(slot, _)| slot)
}

/// `IRQ_BIND`: delivers the interrupt to the notification in slot `notification` and unmasks it.
pub fn irq_bind(irq: u64, notification: u64) -> Result<()> {
    invoke(irq, method::IRQ_BIND, [notification, 0, 0, 0]).map(|_| ())
}

/// `IRQ_UNBIND`: masks the interrupt and drops its notification.
pub fn irq_unbind(irq: u64) -> Result<()> {
    invoke(irq, method::IRQ_UNBIND, [0; 4]).map(|_| ())
}

/// `ADDRESS_SPACE_WRITE`: copies `bytes` (at most [`carv_abi::WRITE_MAX_BYTES`]) to `va` in the
/// address space in slot `space`, whose pages there must be mapped and which no live thread may
/// be running in (ADR-0004).
pub fn address_space_write(space: u64, va: u64, bytes: &[u8]) -> Result<()> {
    let ptr = bytes.as_ptr() as u64;
    invoke(
        space,
        method::ADDRESS_SPACE_WRITE,
        [va, ptr, bytes.len() as u64, 0],
    )
    .map(|_| ())
}

/// `CSPACE_COPY`: copies the capability in the caller's slot `from` into the empty slot `to` of
/// the CSpace in slot `cspace`, with `rights` (a subset of the source's; the source needs
/// `GRANT`) and `badge` (0 keeps the source's; ADR-0005). The copy is a child of the source, so
/// revoking the source removes it (ADR-0004).
pub fn cspace_copy(cspace: u64, from: u64, to: u64, rights: Rights, badge: u64) -> Result<()> {
    invoke(
        cspace,
        method::CSPACE_COPY,
        [from, to, u64::from(rights.bits()), badge],
    )
    .map(|_| ())
}

/// `THREAD_BIND_CSPACE`: the not-yet-started thread in slot `thread` will run in the CSpace in
/// slot `cspace` (ADR-0004).
pub fn thread_bind_cspace(thread: u64, cspace: u64) -> Result<()> {
    invoke(thread, method::THREAD_BIND_CSPACE, [cspace, 0, 0, 0]).map(|_| ())
}

/// `THREAD_BIND_EXIT`: the notification in slot `notification` is signalled once when the
/// thread in slot `thread` ends (ADR-0004).
pub fn thread_bind_exit(thread: u64, notification: u64) -> Result<()> {
    invoke(thread, method::THREAD_BIND_EXIT, [notification, 0, 0, 0]).map(|_| ())
}

/// What `THREAD_READ` reports about a thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadStatus {
    /// A [`carv_abi::thread_state`] value.
    pub state: u64,
    /// A [`carv_abi::thread_exit`] value.
    pub exit: u64,
}

/// `THREAD_READ`: the state of the thread in slot `thread` (ADR-0004).
pub fn thread_read(thread: u64) -> Result<ThreadStatus> {
    let (state, exit) = invoke(thread, method::THREAD_READ, [0; 4])?;
    Ok(ThreadStatus { state, exit })
}

/// `BUDGET_RECLAIM`: destroys everything the budget in slot `budget` pays for, then the budget
/// (ADR-0004).
pub fn budget_reclaim(budget: u64) -> Result<()> {
    invoke(budget, method::BUDGET_RECLAIM, [0; 4]).map(|_| ())
}

/// `IO_PORT_GET`: creates an IoPort capability for `count` ports from `base` in the empty slot
/// `dest`, through the IRQ-control capability `control` (ADR-0005). Returns the slot.
pub fn io_port_get(control: u64, base: u64, count: u64, dest: u64) -> Result<u64> {
    invoke(control, method::IO_PORT_GET, [base, count, dest, 0]).map(|(slot, _)| slot)
}

/// `IO_PORT_IN`: reads `width` (1, 2 or 4) bytes from the port at `offset` of the range in slot
/// `port` (ADR-0005).
pub fn io_port_in(port: u64, offset: u64, width: u64) -> Result<u64> {
    invoke(port, method::IO_PORT_IN, [offset, width, 0, 0]).map(|(value, _)| value)
}

/// `IO_PORT_OUT`: writes `width` (1, 2 or 4) bytes of `value` to the port at `offset` of the
/// range in slot `port` (ADR-0005).
pub fn io_port_out(port: u64, offset: u64, width: u64, value: u64) -> Result<()> {
    invoke(port, method::IO_PORT_OUT, [offset, width, value, 0]).map(|_| ())
}

/// Where the mapping methods of ADR-0006 put pages: the address space in a slot, or the
/// caller's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    /// The calling thread's address space.
    Own,
    /// The address space in this slot (needs `WRITE`).
    Slot(u64),
}

impl Space {
    const fn raw(self) -> u64 {
        match self {
            Self::Own => u64::MAX,
            Self::Slot(slot) => slot,
        }
    }
}

/// What `PCI_DEVICE_GET` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciFunction {
    /// The slot of the new PciDevice capability.
    pub slot: u64,
    /// The function's [`carv_abi::pci::location`].
    pub location: u64,
}

/// `PCI_DEVICE_GET`: creates a PciDevice capability for the `index`-th function with id `id`
/// ([`carv_abi::pci::id`]) in the empty slot `dest`, through the IRQ-control capability
/// `control` (ADR-0006).
pub fn pci_device_get(control: u64, id: u64, index: u64, dest: u64) -> Result<PciFunction> {
    let (slot, location) = invoke(control, method::PCI_DEVICE_GET, [id, index, dest, 0])?;
    Ok(PciFunction { slot, location })
}

/// `PCI_CONFIG_READ`: the 32-bit configuration register at `offset` of the PciDevice in slot
/// `device` (ADR-0006).
pub fn pci_config_read(device: u64, offset: u64) -> Result<u32> {
    invoke(device, method::PCI_CONFIG_READ, [offset, 0, 0, 0]).map(|(v, _)| v as u32)
}

/// `PCI_CONFIG_WRITE`: writes the 32-bit configuration register at `offset` (ADR-0006).
pub fn pci_config_write(device: u64, offset: u64, value: u32) -> Result<()> {
    invoke(
        device,
        method::PCI_CONFIG_WRITE,
        [offset, u64::from(value), 0, 0],
    )
    .map(|_| ())
}

/// `PCI_BAR_INFO`: the address word (address with [`carv_abi::pci::bar`] flags) and size of
/// BAR `bar` (ADR-0006).
pub fn pci_bar_info(device: u64, bar: u64) -> Result<(u64, u64)> {
    invoke(device, method::PCI_BAR_INFO, [bar, 0, 0, 0])
}

/// `PCI_BAR_MAP`: maps memory BAR `bar` at page `va` of `space`, uncached (ADR-0006).
pub fn pci_bar_map(device: u64, bar: u64, va: u64, space: Space) -> Result<()> {
    invoke(device, method::PCI_BAR_MAP, [bar, va, space.raw(), 0]).map(|_| ())
}

/// `PCI_DMA_MAP`: maps `pages` physically contiguous zeroed frames at page `va` of `space` and
/// returns the first frame's physical address (ADR-0006).
pub fn pci_dma_map(device: u64, va: u64, pages: u64, space: Space) -> Result<u64> {
    invoke(device, method::PCI_DMA_MAP, [va, pages, space.raw(), 0]).map(|(phys, _)| phys)
}

/// `FRAME_MAP`: maps the Frame in slot `frame` at page `va` of `space` with
/// [`carv_abi::map`] `flags` (only `WRITE`) (ADR-0006).
pub fn frame_map(frame: u64, va: u64, flags: u64, space: Space) -> Result<()> {
    invoke(frame, method::FRAME_MAP, [va, flags, space.raw(), 0]).map(|_| ())
}

/// `ADDRESS_SPACE_UNMAP`: unmaps the page at `va` of the address space in slot `space` and
/// credits its charge (ADR-0006).
pub fn unmap_page(space: u64, va: u64) -> Result<()> {
    invoke(space, method::ADDRESS_SPACE_UNMAP, [va, 0, 0, 0]).map(|_| ())
}
