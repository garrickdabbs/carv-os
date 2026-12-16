//! The shared syscall and IPC ABI for CarvOS.
//!
//! This crate contains representation-stable values only.  The wire format is described in
//! [`docs/abi.md`](https://github.com/garrickdabbs/carv-os/blob/main/docs/abi.md).

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use core::ops::{BitOr, BitOrAssign};

/// The syscall numbers understood by the kernel.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syscall {
    /// Write one debugging byte (available in all builds until the P3.4 console service).
    DebugPutc = 0,
    /// Send a message to an endpoint.
    Send = 1,
    /// Receive a message from an endpoint.
    Recv = 2,
    /// Send a message and wait for a reply.
    Call = 3,
    /// Receive a message while sending a reply.
    ReplyRecv = 4,
    /// Signal a notification.
    Signal = 5,
    /// Wait for a notification.
    Wait = 6,
    /// Yield the current thread.
    Yield = 7,
    /// Invoke a method on a kernel object.
    Invoke = 8,
}

impl Syscall {
    /// Converts a raw syscall number, rejecting numbers not defined by this ABI.
    pub const fn from_raw(number: u64) -> Option<Self> {
        match number {
            0 => Some(Self::DebugPutc),
            1 => Some(Self::Send),
            2 => Some(Self::Recv),
            3 => Some(Self::Call),
            4 => Some(Self::ReplyRecv),
            5 => Some(Self::Signal),
            6 => Some(Self::Wait),
            7 => Some(Self::Yield),
            8 => Some(Self::Invoke),
            _ => None,
        }
    }
}

/// Errors returned by a syscall.
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The syscall number or object method is not defined.
    InvalidOperation = 1,
    /// A capability handle is invalid or absent.
    InvalidCapability = 2,
    /// The capability does not grant the requested right.
    PermissionDenied = 3,
    /// An argument or message is malformed.
    InvalidArgument = 4,
    /// The operation cannot complete without waiting.
    WouldBlock = 5,
    /// The endpoint or notification has no peer.
    Closed = 6,
    /// The caller's budget cannot pay for this operation.
    BudgetExhausted = 7,
    /// A kernel allocation could not be satisfied.
    OutOfMemory = 8,
    /// The message is larger than the ABI permits.
    MessageTooLarge = 9,
}

/// Alias retaining the descriptive name used in ABI documentation.
pub type AbiError = Error;

impl Error {
    /// Converts a raw error code, returning `None` for an unassigned code.
    pub const fn from_raw(code: u64) -> Option<Self> {
        match code {
            1 => Some(Self::InvalidOperation),
            2 => Some(Self::InvalidCapability),
            3 => Some(Self::PermissionDenied),
            4 => Some(Self::InvalidArgument),
            5 => Some(Self::WouldBlock),
            6 => Some(Self::Closed),
            7 => Some(Self::BudgetExhausted),
            8 => Some(Self::OutOfMemory),
            9 => Some(Self::MessageTooLarge),
            _ => None,
        }
    }

    /// Returns this error's wire representation.
    pub const fn raw(self) -> u64 {
        self as u64
    }
}

/// Number of general-purpose words carried by a message.
pub const MESSAGE_WORDS: usize = 6;
/// Number of capability handles carried by a message.
pub const MESSAGE_CAPS: usize = 4;

/// The fixed-size message transferred by an IPC operation.
///
/// The `info` field contains the number of valid words and capabilities; unused array entries
/// must be zero.  The `repr(C)` layout is 96 bytes: `label`, `info`, six words, then four caps.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Message {
    /// Operation-specific label.
    pub label: u64,
    /// Encoded word and capability counts (see [`MessageInfo`]).
    pub info: MessageInfo,
    /// Message payload words.
    pub words: [u64; MESSAGE_WORDS],
    /// Capability slots to transfer.
    pub caps: [u64; MESSAGE_CAPS],
}

/// Counts encoded in a [`Message`]'s info word.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MessageInfo(u64);

impl MessageInfo {
    /// Creates counts after checking the ABI limits.
    pub const fn new(words: usize, caps: usize) -> Option<Self> {
        if words <= MESSAGE_WORDS && caps <= MESSAGE_CAPS {
            Some(Self(words as u64 | ((caps as u64) << 8)))
        } else {
            None
        }
    }

    /// Number of valid payload words.
    pub const fn words(self) -> usize {
        (self.0 & 0xff) as usize
    }

    /// Number of transferred capabilities.
    pub const fn caps(self) -> usize {
        ((self.0 >> 8) & 0xff) as usize
    }
}

/// Kernel object types, as reported by [`method::DESCRIBE`] and requested by
/// [`method::BUDGET_CREATE`] (ADR-0003).
#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectType {
    /// An execution context.
    Thread = 1,
    /// A user page-table root.
    AddressSpace = 2,
    /// One physical 4 KiB frame.
    Frame = 3,
    /// A synchronous IPC endpoint.
    Endpoint = 4,
    /// An asynchronous signal word.
    Notification = 5,
    /// A CPU and memory account.
    Budget = 6,
    /// A one-shot IPC reply object.
    Reply = 7,
    /// One hardware interrupt line (global system interrupt).
    Irq = 8,
    /// The authority to create [`ObjectType::Irq`] capabilities.
    IrqControl = 9,
    /// A capability table a new thread can run in (ADR-0004).
    CSpace = 10,
    /// A range of x86 I/O ports (ADR-0005).
    IoPort = 11,
}

impl ObjectType {
    /// Converts a raw object type, rejecting values not defined by this ABI.
    pub const fn from_raw(raw: u64) -> Option<Self> {
        match raw {
            1 => Some(Self::Thread),
            2 => Some(Self::AddressSpace),
            3 => Some(Self::Frame),
            4 => Some(Self::Endpoint),
            5 => Some(Self::Notification),
            6 => Some(Self::Budget),
            7 => Some(Self::Reply),
            8 => Some(Self::Irq),
            9 => Some(Self::IrqControl),
            10 => Some(Self::CSpace),
            11 => Some(Self::IoPort),
            _ => None,
        }
    }
}

/// `invoke` method numbers (ADR-0003). `invoke(cap, method, a0, a1, a2, a3)` takes the capability
/// slot in `rdi`, the method in `rsi` and arguments in `rdx, r10, r8, r9`; it returns the status in
/// `rax` and results in `rdx` and `rsi`.
pub mod method {
    /// Any object: returns the [`super::ObjectType`] in `rdx`. Needs no right.
    pub const DESCRIBE: u64 = 0;
    /// Any object except the root budget: destroys it and credits its budget. Needs `WRITE`.
    /// Destroying one's own thread ends it.
    pub const DESTROY: u64 = 1;
    /// Budget: returns memory bytes used in `rdx` and the memory limit in `rsi`. Needs `READ`.
    pub const BUDGET_READ: u64 = 2;
    /// Budget: creates an object of type `a0` charged to this budget and installs a capability
    /// with all rights in the caller's empty slot `a1`. For a child budget, `a2` is its CPU
    /// allowance per period (ns) and `a3` its memory limit (bytes), both carved out of this
    /// budget. For a CSpace, `a2` is its slot count (1 to [`super::cspace::MAX_SLOTS`]; 0 means
    /// [`super::cspace::DEFAULT_SLOTS`]). Needs `WRITE`.
    pub const BUDGET_CREATE: u64 = 3;
    /// Thread (not yet started): starts it at `rip = a0`, `rsp = a1` with `rdi = a2`, sharing the
    /// caller's CSpace, in the address space named by slot `a3` (or the caller's own when
    /// `a3 == u64::MAX`). Needs `WRITE`.
    pub const THREAD_START: u64 = 4;
    /// Address space: maps a fresh zeroed frame at page `a0` with [`super::map`] flags `a1`, charged to
    /// the address space's budget. Needs `WRITE`.
    pub const ADDRESS_SPACE_MAP: u64 = 5;
    /// IRQ control: creates an [`super::ObjectType::Irq`] capability for global system interrupt
    /// `a0` in the caller's empty slot `a1`, charged to the calling thread's budget. Needs
    /// `WRITE`.
    pub const IRQ_CONTROL_GET: u64 = 6;
    /// Irq: delivers the interrupt to the notification in slot `a0` (which needs `WRITE`) and
    /// unmasks the line. Needs `WRITE`.
    pub const IRQ_BIND: u64 = 7;
    /// Irq: masks the line and drops its notification. Needs `WRITE`.
    pub const IRQ_UNBIND: u64 = 8;
    /// Address space (ADR-0004): copies `a2` bytes (at most [`super::WRITE_MAX_BYTES`]) from the
    /// caller's memory at `a1` to `a0` in this address space, whose pages there must already be
    /// mapped (any permissions). Refused while a live thread runs in the address space. Needs
    /// `WRITE`.
    pub const ADDRESS_SPACE_WRITE: u64 = 9;
    /// CSpace (ADR-0004): copies the capability in the caller's slot `a0` into this CSpace's
    /// empty slot `a1` with rights `a2` (a subset of the source's), as a child of the source so
    /// revoking the source removes the copy. Needs `WRITE` on the CSpace and `GRANT` on the
    /// source. `a3` is the copy's badge (ADR-0005): 0 keeps the source's; a nonzero badge needs
    /// an unbadged source.
    pub const CSPACE_COPY: u64 = 10;
    /// Thread, not yet started (ADR-0004): it will run in the CSpace in slot `a0` instead of the
    /// caller's when [`THREAD_START`] starts it. Needs `WRITE` on both.
    pub const THREAD_BIND_CSPACE: u64 = 11;
    /// Thread (ADR-0004): signals the notification in slot `a0` once when the thread ends, for
    /// any reason (exit, destruction, fault). Needs `WRITE` on both.
    pub const THREAD_BIND_EXIT: u64 = 12;
    /// Thread (ADR-0004): returns its [`super::thread_state`] in `rdx` and, once it has ended,
    /// the [`super::thread_exit`] reason in `rsi`. Needs `READ`.
    pub const THREAD_READ: u64 = 13;
    /// Budget, not the root (ADR-0004): stops every thread it or any budget under it pays for,
    /// then destroys every object the subtree pays for (deepest budgets first) and the budget
    /// itself. Needs `WRITE`.
    pub const BUDGET_RECLAIM: u64 = 14;
    /// IRQ control (ADR-0005): creates an [`super::ObjectType::IoPort`] capability for the `a1`
    /// ports from port `a0` (at most [`super::io_port::MAX_PORTS`]) in the caller's empty slot
    /// `a2`, charged to the calling thread's budget. Ports the kernel drives itself are refused,
    /// and a port belongs to one IoPort object at a time. Needs `WRITE`.
    pub const IO_PORT_GET: u64 = 15;
    /// IoPort (ADR-0005): reads the port at offset `a0` of the range with width `a1` (1, 2 or 4
    /// bytes) and returns the value in `rdx`. Needs `READ`.
    pub const IO_PORT_IN: u64 = 16;
    /// IoPort (ADR-0005): writes `a2` to the port at offset `a0` of the range with width `a1`
    /// (1, 2 or 4 bytes). Needs `WRITE`.
    pub const IO_PORT_OUT: u64 = 17;
}

/// Limits of [`ObjectType::IoPort`] objects (ADR-0005).
pub mod io_port {
    /// Most ports one IoPort object covers.
    pub const MAX_PORTS: u64 = 64;
}

/// Most bytes one [`method::ADDRESS_SPACE_WRITE`] copies (one page).
pub const WRITE_MAX_BYTES: u64 = 4096;

/// Sizes of CSpaces created with [`method::BUDGET_CREATE`] (ADR-0004).
pub mod cspace {
    /// Slots of a CSpace created with `a2 == 0`.
    pub const DEFAULT_SLOTS: u64 = 64;
    /// Most slots a CSpace may have.
    pub const MAX_SLOTS: u64 = 1024;
}

/// Thread states reported by [`method::THREAD_READ`] (ADR-0004).
pub mod thread_state {
    /// Created, not started yet.
    pub const INACTIVE: u64 = 0;
    /// Started and not ended (ready, running or blocked).
    pub const ALIVE: u64 = 1;
    /// Ended; the exit reason is in `rsi`.
    pub const DEAD: u64 = 2;
}

/// Why a thread ended, as reported by [`method::THREAD_READ`] (ADR-0004).
pub mod thread_exit {
    /// Still running (or never started).
    pub const NONE: u64 = 0;
    /// Its thread object was destroyed.
    pub const DESTROYED: u64 = 1;
    /// It raised a CPU exception in ring 3.
    pub const FAULTED: u64 = 2;
}

/// Flags for [`method::ADDRESS_SPACE_MAP`]. Writable and executable together are rejected (W^X).
pub mod map {
    /// The page is writable.
    pub const WRITE: u64 = 1 << 0;
    /// The page is executable.
    pub const EXEC: u64 = 1 << 1;
}

/// Layout of the root task's initial CSpace and stack (ADR-0003).
pub mod init {
    /// Number of slots in the root task's CSpace.
    pub const CSPACE_SLOTS: usize = 64;
    /// Slot holding the root budget (the system's untyped authority).
    pub const ROOT_BUDGET: u64 = 0;
    /// Slot holding the root task's own thread.
    pub const THREAD: u64 = 1;
    /// Slot holding the root task's own address space.
    pub const ADDRESS_SPACE: u64 = 2;
    /// Slot holding the IRQ control capability.
    pub const IRQ_CONTROL: u64 = 3;
    /// First empty slot.
    pub const FIRST_FREE: u64 = 4;
    /// Top of the root task's initial stack (exclusive); `STACK_PAGES` pages are mapped below it.
    pub const STACK_TOP: u64 = 0x0000_7fff_0000_0000;
    /// Pages of initial stack.
    pub const STACK_PAGES: u64 = 4;
    /// Where the kernel maps a read-only copy of the `initrd` boot module, if there is one
    /// (ADR-0004); its length in bytes is the root task's first argument (`rdi`, 0 without one).
    pub const INITRD_BASE: u64 = 0x0000_0000_2000_0000;
    /// Largest initrd the kernel maps (512 MiB, up to the user heap at 1 GiB).
    pub const INITRD_MAX_BYTES: u64 = 0x2000_0000;
}

/// First address past the user half of every address space; user pages lie below it.
pub const USER_TOP: u64 = 0x0000_7fff_ffff_f000;

/// Permissions attached to a capability.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rights(u8);

impl Rights {
    /// Permission to read an object.
    pub const READ: Self = Self(1 << 0);
    /// Permission to write an object.
    pub const WRITE: Self = Self(1 << 1);
    /// Permission to grant a capability to another party.
    pub const GRANT: Self = Self(1 << 2);
    /// Permission to execute an object.
    pub const EXEC: Self = Self(1 << 3);
    /// Permission to derive a capability by copying it.
    pub const DERIVE: Self = Self(1 << 4);
    /// Permission to revoke derived capabilities.
    pub const REVOKE: Self = Self(1 << 5);
    /// All rights defined by this ABI.
    pub const ALL: Self = Self(0x3f);

    /// Constructs rights from raw bits, rejecting undefined bits.
    pub const fn from_bits(bits: u8) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    /// Returns the wire representation.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Tests whether all rights in `other` are present.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Rights {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Rights {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, size_of};

    #[test]
    fn syscall_numbers_are_stable() {
        assert_eq!(Syscall::Invoke as u64, 8);
        assert_eq!(Syscall::from_raw(5), Some(Syscall::Signal));
        assert_eq!(Syscall::from_raw(9), None);
    }

    #[test]
    fn errors_round_trip() {
        assert_eq!(
            Error::from_raw(Error::BudgetExhausted.raw()),
            Some(Error::BudgetExhausted)
        );
        assert_eq!(Error::from_raw(0), None);
    }

    #[test]
    fn message_and_rights_layout_is_bounded() {
        assert_eq!(size_of::<Message>(), 96);
        assert_eq!(align_of::<Message>(), 8);
        assert_eq!(MessageInfo::new(6, 4).unwrap().caps(), 4);
        assert!(MessageInfo::new(7, 0).is_none());
        assert_eq!((Rights::READ | Rights::WRITE).bits(), 3);
        assert!(Rights::ALL.contains(Rights::REVOKE));
        assert!(Rights::from_bits(0x40).is_none());
    }

    #[test]
    fn object_types_and_methods_are_stable() {
        assert_eq!(ObjectType::from_raw(1), Some(ObjectType::Thread));
        assert_eq!(ObjectType::from_raw(9), Some(ObjectType::IrqControl));
        assert_eq!(ObjectType::from_raw(10), Some(ObjectType::CSpace));
        assert_eq!(ObjectType::from_raw(11), Some(ObjectType::IoPort));
        assert_eq!(ObjectType::from_raw(0), None);
        assert_eq!(ObjectType::from_raw(12), None);
        assert_eq!(method::IO_PORT_OUT, 17);
        assert_eq!(method::IRQ_UNBIND, 8);
        assert_eq!(method::BUDGET_RECLAIM, 14);
        assert_eq!(thread_state::DEAD, 2);
        assert_eq!(thread_exit::FAULTED, 2);
        const { assert!(init::INITRD_BASE + init::INITRD_MAX_BYTES <= 0x4000_0000) };
        assert_eq!(init::FIRST_FREE, 4);
        const { assert!(init::STACK_TOP <= USER_TOP) };
    }
}
