//! System calls (P2.5), synchronous IPC (P2.7), notifications and IRQ delivery (P2.8), the
//! `invoke` object methods (P2.4), and the kernel-side helpers that build user processes (P2.9).
//!
//! Register convention (ADR-0003): the syscall number is in `rax`, arguments in `rdi`, `rsi`,
//! `rdx`, `r10`, `r8`, `r9`; the kernel returns a status in `rax` (0 or a [`carv_abi::Error`]
//! code) and two result words in `rdx` and `rsi`. `syscall` itself clobbers `rcx` and `r11`;
//! every other register is preserved.
//!
//! Every capability a syscall names is a slot in the calling thread's CSpace; the kernel checks
//! the capability's rights and its object's type before touching the object, and there is no
//! other way to name an object. Messages are copied in from and out to user memory through the
//! address space's own page tables (only user-accessible pages, only writable ones for output),
//! so a bad pointer is an `InvalidArgument` error, never a kernel fault.

use alloc::vec::Vec;

use carv_abi::{Error, Message, ObjectType, Syscall, init, map, method};
use carv_caps::{CSpaceError, Capability, Rights, SpaceId};

use crate::arch::x86_64::ioapic;
use crate::arch::x86_64::syscall::{SyscallFrame, UserContext};
use crate::ipc::{self, IrqLine};
use crate::kprintln;
use crate::mm::address_space::{Access, AddressSpace, MapUserError, PageKind, UnmapUserError};
use crate::objects::{
    self, BarMapping, IoPortRange, Kernel, MAX_PCI_RECORDS, Object, ObjectError, ObjectId,
    PciDeviceObject, ThreadObject, object_bytes,
};
use crate::platform::pci;
use crate::scheduler::{self, Exit, Ipc, State, TICK_NS, ThreadId, Wait};

const MESSAGE_BYTES: usize = size_of::<Message>();

/// How a syscall finished.
enum Outcome {
    /// Completed at once with two result words.
    Done(u64, u64),
    /// The caller blocked; its results arrive in its control block when it is woken.
    Blocked,
    /// The caller gives up the CPU.
    Yield,
    /// The caller destroyed its own thread.
    Exited,
}

type Step = Result<Outcome, Error>;

fn status(result: Result<(u64, u64), Error>) -> [u64; 3] {
    match result {
        Ok((a, b)) => [0, a, b],
        Err(e) => [e.raw(), 0, 0],
    }
}

/// Syscall dispatcher, called by the entry stub on the thread's kernel stack with interrupts
/// disabled.
pub extern "C" fn dispatch(frame: &mut SyscallFrame) {
    if frame.rip >= carv_abi::USER_TOP {
        // `sysret` to a non-canonical address would fault in ring 0.
        user_fault(format_args!("bad syscall return address"), frame.rip);
    }
    let result = match handle(frame) {
        Ok(Outcome::Done(a, b)) => [0, a, b],
        Ok(Outcome::Blocked) => {
            scheduler::reschedule();
            objects::with(|k| k.sched.current_tcb().result)
        }
        Ok(Outcome::Yield) => {
            scheduler::reschedule();
            [0; 3]
        }
        Ok(Outcome::Exited) => {
            scheduler::reschedule();
            unreachable!("a destroyed thread was scheduled again");
        }
        Err(e) => [e.raw(), 0, 0],
    };
    frame.rax = result[0];
    frame.rdx = result[1];
    frame.rsi = result[2];
}

fn handle(frame: &SyscallFrame) -> Step {
    let call = Syscall::from_raw(frame.rax).ok_or(Error::InvalidOperation)?;
    match call {
        Syscall::DebugPutc => {
            crate::serial::write_byte(frame.rdi as u8);
            Ok(Outcome::Done(0, 0))
        }
        Syscall::Yield => Ok(Outcome::Yield),
        Syscall::Send | Syscall::Call => {
            objects::with(|k| send(k, frame.rdi, frame.rsi, call == Syscall::Call))
        }
        Syscall::Recv => objects::with(|k| {
            let ep = endpoint_cap(k, frame.rdi, Rights::READ)?;
            check_buffer(k, frame.rsi)?;
            Ok(recv(k, ep, frame.rsi))
        }),
        Syscall::ReplyRecv => objects::with(|k| reply_recv(k, frame.rdi, frame.rsi)),
        Syscall::Signal => objects::with(|k| {
            let n = typed_cap(k, frame.rdi, Rights::WRITE, ObjectType::Notification)?.object();
            signal(k, n);
            Ok(Outcome::Done(0, 0))
        }),
        Syscall::Wait => objects::with(|k| {
            let n = typed_cap(k, frame.rdi, Rights::READ, ObjectType::Notification)?.object();
            let cur = k.sched.current();
            let Some(Object::Notification(note)) = k.objects.get_mut(n) else {
                return Err(Error::InvalidCapability);
            };
            if let Some(count) = note.poll() {
                return Ok(Outcome::Done(count, 0));
            }
            note.waiters.push_back(cur);
            k.sched.block_current(Wait::Notification(n));
            Ok(Outcome::Blocked)
        }),
        Syscall::Invoke => objects::with(|k| {
            invoke(
                k,
                frame.rdi,
                frame.rsi,
                [frame.rdx, frame.r10, frame.r8, frame.r9],
            )
        }),
    }
}

// ---------------------------------------------------------------------------------------------
// Capability lookup

fn current_space(k: &mut Kernel) -> Result<SpaceId, Error> {
    k.sched.current_tcb().cspace.ok_or(Error::InvalidCapability)
}

/// The capability in the caller's `slot`, which must carry `need`.
fn cap(k: &mut Kernel, slot: u64, need: Rights) -> Result<Capability, Error> {
    let space = current_space(k)?;
    let slot = usize::try_from(slot).map_err(|_| Error::InvalidCapability)?;
    let cap = k
        .caps
        .get(space, slot)
        .map_err(|_| Error::InvalidCapability)?;
    if !cap.rights().contains(need) {
        return Err(Error::PermissionDenied);
    }
    Ok(cap)
}

/// Like [`cap`], and the object must have type `ty`.
fn typed_cap(k: &mut Kernel, slot: u64, need: Rights, ty: ObjectType) -> Result<Capability, Error> {
    let c = cap(k, slot, need)?;
    match k.objects.get(c.object()) {
        Some(o) if o.object_type() == ty => Ok(c),
        _ => Err(Error::InvalidCapability),
    }
}

fn endpoint_cap(k: &mut Kernel, slot: u64, need: Rights) -> Result<ObjectId, Error> {
    Ok(typed_cap(k, slot, need, ObjectType::Endpoint)?.object())
}

fn endpoint(k: &mut Kernel, id: ObjectId) -> &mut ipc::Endpoint {
    match k.objects.get_mut(id) {
        Some(Object::Endpoint(e)) => e,
        _ => unreachable!("endpoint {id} checked by the caller"),
    }
}

/// An empty, in-range slot of `space`.
fn empty_slot(k: &Kernel, space: SpaceId, slot: u64) -> Result<usize, Error> {
    let slot = usize::try_from(slot).map_err(|_| Error::InvalidArgument)?;
    match k.caps.get(space, slot) {
        Err(CSpaceError::EmptySlot) => Ok(slot),
        _ => Err(Error::InvalidArgument),
    }
}

// ---------------------------------------------------------------------------------------------
// User memory

fn address_space(k: &mut Kernel, thread: ThreadId) -> Option<&mut AddressSpace> {
    let space = k.sched.thread(thread)?.space?;
    match k.objects.get_mut(space) {
        Some(Object::AddressSpace(a)) => Some(a),
        _ => None,
    }
}

fn check_buffer(k: &mut Kernel, va: u64) -> Result<(), Error> {
    let cur = k.sched.current();
    match address_space(k, cur) {
        Some(a) if a.accessible(va, MESSAGE_BYTES, Access::UserWrite) => Ok(()),
        _ => Err(Error::InvalidArgument),
    }
}

fn read_message(k: &mut Kernel, thread: ThreadId, va: u64) -> Result<Message, Error> {
    let mut bytes = [0u8; MESSAGE_BYTES];
    let ok = address_space(k, thread).is_some_and(|a| a.read(va, &mut bytes, Access::UserRead));
    if !ok {
        return Err(Error::InvalidArgument);
    }
    let message = ipc::from_bytes(&bytes);
    ipc::validate(&message)?;
    Ok(message)
}

// ---------------------------------------------------------------------------------------------
// IPC

fn caps_error(e: CSpaceError) -> Error {
    match e {
        CSpaceError::MissingAuthority | CSpaceError::RightsNotSubset => Error::PermissionDenied,
        CSpaceError::OccupiedSlot => Error::InvalidOperation,
        CSpaceError::NoSuchSpace | CSpaceError::SlotOutOfRange | CSpaceError::EmptySlot => {
            Error::InvalidCapability
        }
    }
}

/// Moves `message` from `from` to `to`: transfers its capabilities (each needs GRANT and lands
/// in the receiver's first empty slots, as a child of the sender's capability so the sender can
/// revoke it) and writes it into `to`'s buffer. Nothing changes on error.
fn deliver(
    k: &mut Kernel,
    from: ThreadId,
    to: ThreadId,
    mut message: Message,
    buffer: u64,
) -> Result<(), Error> {
    let from_space = k.sched.thread(from).and_then(|t| t.cspace);
    let to_space = k.sched.thread(to).and_then(|t| t.cspace);
    let mut installed: Vec<usize> = Vec::new();
    let mut result = Ok(());
    for i in 0..message.info.caps() {
        let (Some(fs), Some(ts)) = (from_space, to_space) else {
            result = Err(Error::InvalidCapability);
            break;
        };
        let source = usize::try_from(message.caps[i]).unwrap_or(usize::MAX);
        let step = k.caps.get(fs, source).map_err(caps_error).and_then(|c| {
            let dest = k.caps.first_empty_slot(ts).ok_or(Error::InvalidOperation)?;
            k.caps
                .transfer((fs, source), (ts, dest), c.rights())
                .map_err(caps_error)?;
            Ok(dest)
        });
        match step {
            Ok(dest) => {
                installed.push(dest);
                message.caps[i] = dest as u64;
            }
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    if result.is_ok() {
        let written = address_space(k, to)
            .is_some_and(|a| a.write(buffer, ipc::as_bytes(&message), Access::UserWrite));
        if !written {
            result = Err(Error::InvalidArgument);
        }
    }
    if result.is_err()
        && let Some(ts) = to_space
    {
        for slot in installed {
            let _ = k.caps.delete(ts, slot);
        }
    }
    result
}

fn send(k: &mut Kernel, slot: u64, buffer: u64, call: bool) -> Step {
    let c = cap(k, slot, Rights::WRITE)?;
    let ep = endpoint_cap(k, slot, Rights::WRITE)?;
    let cur = k.sched.current();
    let message = read_message(k, cur, buffer)?;
    let badge = c.badge();
    if let Some(receiver) = endpoint(k, ep).receivers.pop_front() {
        let rbuf = k.sched.thread(receiver).map_or(0, |t| t.ipc.buffer);
        if let Err(e) = deliver(k, cur, receiver, message, rbuf) {
            endpoint(k, ep).receivers.push_front(receiver);
            return Err(e);
        }
        k.sched.wake(receiver, [0, badge, message.label]);
        if call {
            if let Some(r) = k.sched.thread_mut(receiver) {
                r.reply_to = Some(cur);
            }
            k.sched.current_tcb().ipc.buffer = buffer;
            k.sched.block_current(Wait::Reply(receiver));
            return Ok(Outcome::Blocked);
        }
        return Ok(Outcome::Done(0, 0));
    }
    k.sched.current_tcb().ipc = Ipc {
        message,
        badge,
        call,
        buffer,
    };
    endpoint(k, ep).senders.push_back(cur);
    k.sched.block_current(Wait::Send(ep));
    Ok(Outcome::Blocked)
}

/// Receives on `ep` into `buffer` (already checked), blocking if no sender waits.
fn recv(k: &mut Kernel, ep: ObjectId, buffer: u64) -> Outcome {
    let cur = k.sched.current();
    while let Some(sender) = endpoint(k, ep).senders.pop_front() {
        let Some(ipc) = k.sched.thread(sender).map(|t| t.ipc) else {
            continue;
        };
        match deliver(k, sender, cur, ipc.message, buffer) {
            Ok(()) => {
                if ipc.call {
                    if let Some(s) = k.sched.thread_mut(sender) {
                        s.state = State::Blocked(Wait::Reply(cur));
                    }
                    k.sched.current_tcb().reply_to = Some(sender);
                } else {
                    k.sched.wake(sender, [0; 3]);
                }
                return Outcome::Done(ipc.badge, ipc.message.label);
            }
            Err(e) => {
                k.sched.wake(sender, [e.raw(), 0, 0]);
            }
        }
    }
    k.sched.current_tcb().ipc.buffer = buffer;
    endpoint(k, ep).receivers.push_back(cur);
    k.sched.block_current(Wait::Recv(ep));
    Outcome::Blocked
}

fn reply_recv(k: &mut Kernel, slot: u64, buffer: u64) -> Step {
    let ep = endpoint_cap(k, slot, Rights::READ)?;
    check_buffer(k, buffer)?;
    let cur = k.sched.current();
    if let Some(caller) = k.sched.current_tcb().reply_to {
        let message = read_message(k, cur, buffer)?;
        k.sched.current_tcb().reply_to = None;
        if k.sched.is_blocked_on(caller, Wait::Reply(cur)) {
            let cbuf = k.sched.thread(caller).map_or(0, |t| t.ipc.buffer);
            let result = deliver(k, cur, caller, message, cbuf);
            k.sched
                .wake(caller, status(result.map(|()| (0, message.label))));
        }
    }
    Ok(recv(k, ep, buffer))
}

fn signal(k: &mut Kernel, n: ObjectId) {
    if let Some(Object::Notification(note)) = k.objects.get_mut(n)
        && let Some((waiter, count)) = note.signal()
    {
        k.sched.wake(waiter, [0, count, 0]);
    }
}

/// Called by the I/O APIC vector of `gsi` (after EOI): signals the notification bound to it.
pub fn irq_fired(gsi: u8) {
    objects::try_with(|k| {
        let bound = k.objects.ids().find_map(|(_, o)| match o {
            Object::Irq(IrqLine {
                gsi: g,
                notification: Some(n),
            }) if *g == gsi => Some(*n),
            _ => None,
        });
        if let Some(n) = bound {
            signal(k, n);
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Threads

/// Stops `id` for good: takes it off every wait queue, fails callers waiting for its reply,
/// frees its CSpace if no other thread shares it, and removes it from the scheduler.
pub fn kill_thread(k: &mut Kernel, id: ThreadId, why: Exit) {
    let Some(tcb) = k.sched.thread(id) else {
        return;
    };
    if tcb.state == State::Dead {
        return;
    }
    let cspace = tcb.cspace;
    match tcb.state {
        State::Blocked(Wait::Send(ep) | Wait::Recv(ep)) => {
            if let Some(Object::Endpoint(e)) = k.objects.get_mut(ep) {
                e.remove(id);
            }
        }
        State::Blocked(Wait::Notification(n)) => {
            if let Some(Object::Notification(note)) = k.objects.get_mut(n) {
                note.waiters.retain(|t| *t != id);
            }
        }
        _ => {}
    }
    let callers: Vec<ThreadId> = k
        .sched
        .threads()
        .filter(|t| t.state == State::Blocked(Wait::Reply(id)))
        .map(|t| t.id)
        .collect();
    for c in callers {
        k.sched.wake(c, [Error::Closed.raw(), 0, 0]);
    }
    k.sched.kill(id, why);
    let notify = match k.objects.get_mut(id) {
        Some(Object::Thread(t)) => {
            t.exit = Some(why);
            t.exit_notification.take()
        }
        _ => None,
    };
    if let Some(n) = notify {
        signal(k, n);
    }
    // A CSpace that a CSpace object owns lives until that object is destroyed; the others
    // (made by the kernel for init and its test processes) end with their last thread.
    if let Some(space) = cspace
        && !cspace_is_object(k, space)
        && !k
            .sched
            .threads()
            .any(|t| t.id != id && t.state != State::Dead && t.cspace == Some(space))
    {
        let _ = k.caps.destroy_space(space);
    }
}

/// Whether a CSpace object owns `space`.
fn cspace_is_object(k: &Kernel, space: SpaceId) -> bool {
    k.objects
        .ids()
        .any(|(_, o)| matches!(o, Object::CSpace(s) if *s == space))
}

/// Whether a thread that has not ended runs in `space`.
fn cspace_in_use(k: &Kernel, space: SpaceId) -> bool {
    k.sched
        .threads()
        .any(|t| t.cspace == Some(space) && !matches!(t.state, State::Dead | State::Inactive))
}

/// Kills the running user thread after a CPU exception in ring 3 and runs something else.
pub fn user_fault(what: core::fmt::Arguments<'_>, rip: u64) -> ! {
    let id = objects::with(|k| {
        let id = k.sched.current();
        kill_thread(k, id, Exit::Faulted);
        id
    });
    kprintln!("chisel: thread {id} killed: {what} at {rip:#x}");
    loop {
        scheduler::reschedule();
    }
}

// ---------------------------------------------------------------------------------------------
// Objects

/// Destroys `id`: tears down its kernel state, deletes every capability to it and credits its
/// budget. Refuses the root budget, budgets still paying for objects, and address spaces a live
/// thread runs in.
pub fn destroy_object(k: &mut Kernel, id: ObjectId) -> Result<(), Error> {
    if id == k.objects.root_budget() {
        return Err(Error::InvalidOperation);
    }
    match k.objects.get(id).ok_or(Error::InvalidCapability)? {
        Object::Budget(_) if k.objects.pays_for_anything(id) => {
            return Err(ObjectError::InUse.into());
        }
        Object::AddressSpace(_)
            if k.sched
                .threads()
                .any(|t| t.space == Some(id) && t.state != State::Dead) =>
        {
            return Err(ObjectError::InUse.into());
        }
        Object::CSpace(space) if cspace_in_use(k, *space) => {
            return Err(ObjectError::InUse.into());
        }
        Object::AddressSpace(_) => quiesce_devices_of(k, id),
        Object::PciDevice(_) => release_pci_device(k, id),
        Object::Thread(_) => kill_thread(k, id, Exit::Destroyed),
        Object::Irq(line) => ioapic::set_masked(line.gsi, true),
        Object::Notification(_) => {
            let lines: Vec<ObjectId> = k
                .objects
                .ids()
                .filter(|(_, o)| matches!(o, Object::Irq(l) if l.notification == Some(id)))
                .map(|(i, _)| i)
                .collect();
            for line in lines {
                if let Some(Object::Irq(l)) = k.objects.get_mut(line) {
                    l.notification = None;
                    ioapic::set_masked(l.gsi, true);
                }
            }
        }
        _ => {}
    }
    let waiters: Vec<ThreadId> = match k.objects.get(id).expect("object checked above") {
        Object::Endpoint(e) => e.senders.iter().chain(&e.receivers).copied().collect(),
        Object::Notification(n) => n.waiters.iter().copied().collect(),
        _ => Vec::new(),
    };
    let cspace = match k.objects.get(id) {
        Some(Object::CSpace(space)) => Some(*space),
        _ => None,
    };
    k.objects.remove(id)?;
    k.caps.delete_object(id);
    if let Some(space) = cspace {
        let _ = k.caps.destroy_space(space);
    }
    for t in waiters {
        k.sched.wake(t, [Error::Closed.raw(), 0, 0]);
    }
    Ok(())
}

/// Destroys everything `budget` pays for (child budgets first, recursively), then the budget.
/// The root budget is refused before anything is destroyed.
pub fn reclaim_budget(k: &mut Kernel, budget: ObjectId) -> Result<(), Error> {
    if budget == k.objects.root_budget() {
        return Err(Error::InvalidOperation);
    }
    // The whole subtree, parents before children, found iteratively: budget hierarchies are
    // built by user space and may be arbitrarily deep, and the kernel stack is not.
    let mut subtree = alloc::vec![budget];
    let mut i = 0;
    while i < subtree.len() {
        let parent = subtree[i];
        subtree.extend(
            k.objects
                .ids()
                .filter(|(id, o)| {
                    matches!(o, Object::Budget(_))
                        && *id != parent
                        && k.objects.charge_of(*id).map(|c| c.0) == Some(parent)
                })
                .map(|(id, _)| id),
        );
        i += 1;
    }
    // Every thread the subtree pays for stops first, so none of them pins an address space or
    // CSpace that another budget of the subtree pays for.
    loop {
        let thread = k
            .objects
            .ids()
            .find(|(id, o)| {
                matches!(o, Object::Thread(_))
                    && k.objects
                        .charge_of(*id)
                        .is_some_and(|c| subtree.contains(&c.0))
            })
            .map(|(id, _)| id);
        let Some(thread) = thread else { break };
        destroy_object(k, thread)?;
    }
    // Then the rest, deepest budgets first.
    for &b in subtree.iter().rev() {
        loop {
            let object = k
                .objects
                .ids()
                .find(|(id, _)| *id != b && k.objects.charge_of(*id).map(|c| c.0) == Some(b))
                .map(|(id, _)| id);
            let Some(object) = object else { break };
            destroy_object(k, object)?;
        }
        destroy_object(k, b)?;
    }
    Ok(())
}

fn now_ns() -> u64 {
    scheduler::now_ticks() * TICK_NS
}

fn map_error(e: MapUserError) -> Error {
    match e {
        MapUserError::BadAddress | MapUserError::WritableExecutable => Error::InvalidArgument,
        MapUserError::AlreadyMapped => Error::InvalidOperation,
        MapUserError::OutOfMemory => Error::OutOfMemory,
    }
}

fn invoke(k: &mut Kernel, slot: u64, m: u64, a: [u64; 4]) -> Step {
    let space = current_space(k)?;
    match m {
        method::DESCRIBE => {
            let c = cap(k, slot, Rights::default())?;
            let ty = k
                .objects
                .get(c.object())
                .ok_or(Error::InvalidCapability)?
                .object_type();
            Ok(Outcome::Done(ty as u64, u64::from(c.rights().bits())))
        }
        method::DESTROY => {
            let c = cap(k, slot, Rights::WRITE)?;
            destroy_object(k, c.object())?;
            if k.sched
                .thread(k.sched.current())
                .is_some_and(|t| t.state == State::Dead)
            {
                return Ok(Outcome::Exited);
            }
            Ok(Outcome::Done(0, 0))
        }
        method::BUDGET_READ => {
            let b = typed_cap(k, slot, Rights::READ, ObjectType::Budget)?.object();
            let budget = k.objects.budget_mut(b).ok_or(Error::InvalidCapability)?;
            Ok(Outcome::Done(
                budget.memory_used_bytes(),
                budget.limits().memory_bytes(),
            ))
        }
        method::BUDGET_CREATE => {
            let b = typed_cap(k, slot, Rights::WRITE, ObjectType::Budget)?.object();
            let ty = ObjectType::from_raw(a[0]).ok_or(Error::InvalidArgument)?;
            let dest = empty_slot(k, space, a[1])?;
            let id = match ty {
                ObjectType::Budget => k.objects.create_budget(b, a[2], a[3], now_ns())?,
                ObjectType::Thread => create_thread(k, b)?,
                ObjectType::CSpace => create_cspace(k, b, a[2])?,
                ObjectType::Irq
                | ObjectType::IrqControl
                | ObjectType::IoPort
                | ObjectType::PciDevice => {
                    return Err(Error::InvalidArgument);
                }
                _ => k.objects.create(ty, b)?,
            };
            k.caps
                .insert(space, dest, id, Rights::ALL, 0)
                .map_err(caps_error)?;
            Ok(Outcome::Done(dest as u64, 0))
        }
        method::THREAD_START => {
            let t = typed_cap(k, slot, Rights::WRITE, ObjectType::Thread)?.object();
            let (rip, rsp, rdi) = (a[0], a[1], a[2]);
            if rip >= carv_abi::USER_TOP || rsp > carv_abi::USER_TOP {
                return Err(Error::InvalidArgument);
            }
            let as_id = if a[3] == u64::MAX {
                k.sched.current_tcb().space.ok_or(Error::InvalidOperation)?
            } else {
                typed_cap(k, a[3], Rights::WRITE, ObjectType::AddressSpace)?.object()
            };
            let Some(Object::AddressSpace(aspace)) = k.objects.get(as_id) else {
                return Err(Error::InvalidCapability);
            };
            let root = aspace.root();
            let mut entry = UserContext::new(rip, rsp);
            entry.rdi = rdi;
            start_thread(k, t, as_id, root, space, entry)?;
            Ok(Outcome::Done(0, 0))
        }
        method::ADDRESS_SPACE_MAP => {
            let s = typed_cap(k, slot, Rights::WRITE, ObjectType::AddressSpace)?.object();
            let (va, flags) = (a[0], a[1]);
            if flags & !(map::WRITE | map::EXEC) != 0 {
                return Err(Error::InvalidArgument);
            }
            map_page(k, s, va, flags & map::WRITE != 0, flags & map::EXEC != 0)?;
            Ok(Outcome::Done(0, 0))
        }
        method::IRQ_CONTROL_GET => {
            typed_cap(k, slot, Rights::WRITE, ObjectType::IrqControl)?;
            let gsi = u8::try_from(a[0]).map_err(|_| Error::InvalidArgument)?;
            if gsi >= ioapic::MAX_GSI || !ioapic::has_input(gsi) {
                return Err(Error::InvalidArgument);
            }
            if ioapic::is_level_triggered(gsi) {
                return Err(Error::InvalidOperation);
            }
            let claimed = k
                .objects
                .ids()
                .any(|(_, o)| matches!(o, Object::Irq(l) if l.gsi == gsi));
            if claimed {
                return Err(Error::InvalidOperation);
            }
            let dest = empty_slot(k, space, a[1])?;
            // The Irq object is paid for by the budget the calling thread runs on.
            let payer = k
                .sched
                .current_tcb()
                .budget
                .unwrap_or_else(|| k.objects.root_budget());
            let line = IrqLine {
                gsi,
                notification: None,
            };
            let id = k
                .objects
                .insert(payer, Object::Irq(line), object_bytes(ObjectType::Irq))?;
            k.caps
                .insert(space, dest, id, Rights::ALL, 0)
                .map_err(caps_error)?;
            Ok(Outcome::Done(dest as u64, 0))
        }
        method::IRQ_BIND | method::IRQ_UNBIND => {
            let irq = typed_cap(k, slot, Rights::WRITE, ObjectType::Irq)?.object();
            let notification = if m == method::IRQ_BIND {
                Some(typed_cap(k, a[0], Rights::WRITE, ObjectType::Notification)?.object())
            } else {
                None
            };
            let Some(Object::Irq(line)) = k.objects.get_mut(irq) else {
                return Err(Error::InvalidCapability);
            };
            line.notification = notification;
            ioapic::set_masked(line.gsi, notification.is_none());
            Ok(Outcome::Done(0, 0))
        }
        method::ADDRESS_SPACE_WRITE => {
            let s = typed_cap(k, slot, Rights::WRITE, ObjectType::AddressSpace)?.object();
            let cur = k.sched.current();
            write_address_space(k, cur, s, a[0], a[1], a[2])?;
            Ok(Outcome::Done(0, 0))
        }
        method::CSPACE_COPY => {
            let target = typed_cap(k, slot, Rights::WRITE, ObjectType::CSpace)?.object();
            let rights = u8::try_from(a[2])
                .ok()
                .and_then(Rights::from_bits)
                .ok_or(Error::InvalidArgument)?;
            cspace_copy(k, space, a[0], target, a[1], rights, a[3])?;
            Ok(Outcome::Done(0, 0))
        }
        method::THREAD_BIND_CSPACE => {
            let t = typed_cap(k, slot, Rights::WRITE, ObjectType::Thread)?.object();
            let c = typed_cap(k, a[0], Rights::WRITE, ObjectType::CSpace)?.object();
            if k.sched.thread(t).map(|tcb| tcb.state) != Some(State::Inactive) {
                return Err(Error::InvalidOperation);
            }
            thread_object(k, t)?.cspace = Some(c);
            Ok(Outcome::Done(0, 0))
        }
        method::THREAD_BIND_EXIT => {
            let t = typed_cap(k, slot, Rights::WRITE, ObjectType::Thread)?.object();
            let n = typed_cap(k, a[0], Rights::WRITE, ObjectType::Notification)?.object();
            let ended = thread_object(k, t)?.exit.is_some();
            if ended {
                // Too late to wait for: report the end at once.
                signal(k, n);
            } else {
                thread_object(k, t)?.exit_notification = Some(n);
            }
            Ok(Outcome::Done(0, 0))
        }
        method::THREAD_READ => {
            let t = typed_cap(k, slot, Rights::READ, ObjectType::Thread)?.object();
            Ok(Outcome::Done(thread_state(k, t)?, thread_exit(k, t)?))
        }
        method::IO_PORT_GET => {
            typed_cap(k, slot, Rights::WRITE, ObjectType::IrqControl)?;
            let dest = empty_slot(k, space, a[2])?;
            let payer = k
                .sched
                .current_tcb()
                .budget
                .unwrap_or_else(|| k.objects.root_budget());
            let id = create_io_port(k, payer, a[0], a[1])?;
            if let Err(e) = k.caps.insert(space, dest, id, Rights::ALL, 0) {
                let _ = k.objects.remove(id);
                return Err(caps_error(e));
            }
            Ok(Outcome::Done(dest as u64, 0))
        }
        method::IO_PORT_IN => {
            let p = typed_cap(k, slot, Rights::READ, ObjectType::IoPort)?.object();
            let address = io_port_address(k, p, a[0], a[1])?;
            Ok(Outcome::Done(io_port_in(address, a[1]), 0))
        }
        method::IO_PORT_OUT => {
            let p = typed_cap(k, slot, Rights::WRITE, ObjectType::IoPort)?.object();
            let address = io_port_address(k, p, a[0], a[1])?;
            io_port_out(address, a[1], a[2]);
            Ok(Outcome::Done(0, 0))
        }
        method::BUDGET_RECLAIM => {
            let b = typed_cap(k, slot, Rights::WRITE, ObjectType::Budget)?.object();
            let result = reclaim_budget(k, b);
            // The caller's own thread may have been paid for by the reclaimed budget: it must
            // not be resumed, even if reclaiming failed part-way.
            if k.sched
                .thread(k.sched.current())
                .is_none_or(|t| t.state == State::Dead)
            {
                return Ok(Outcome::Exited);
            }
            result?;
            Ok(Outcome::Done(0, 0))
        }
        method::PCI_DEVICE_GET => {
            typed_cap(k, slot, Rights::WRITE, ObjectType::IrqControl)?;
            let dest = empty_slot(k, space, a[2])?;
            let payer = k
                .sched
                .current_tcb()
                .budget
                .unwrap_or_else(|| k.objects.root_budget());
            let (id, location) = create_pci_device(k, payer, a[0], a[1])?;
            if let Err(e) = k.caps.insert(space, dest, id, Rights::ALL, 0) {
                let _ = k.objects.remove(id);
                return Err(caps_error(e));
            }
            Ok(Outcome::Done(dest as u64, location))
        }
        method::PCI_CONFIG_READ => {
            let d = typed_cap(k, slot, Rights::READ, ObjectType::PciDevice)?.object();
            if !carv_pci::config_offset_valid(a[0]) {
                return Err(Error::InvalidArgument);
            }
            let config = pci_device(k, d)?.device.config_phys;
            Ok(Outcome::Done(u64::from(pci::config_read(config, a[0])), 0))
        }
        method::PCI_CONFIG_WRITE => {
            let d = typed_cap(k, slot, Rights::WRITE, ObjectType::PciDevice)?.object();
            let value = u32::try_from(a[1]).map_err(|_| Error::InvalidArgument)?;
            if !carv_pci::config_offset_valid(a[0]) {
                return Err(Error::InvalidArgument);
            }
            if !carv_pci::config_writable(a[0]) {
                return Err(Error::PermissionDenied);
            }
            let config = pci_device(k, d)?.device.config_phys;
            pci::config_write(config, a[0], value);
            Ok(Outcome::Done(0, 0))
        }
        method::PCI_BAR_INFO => {
            let d = typed_cap(k, slot, Rights::READ, ObjectType::PciDevice)?.object();
            let index = usize::try_from(a[0])
                .ok()
                .filter(|i| *i < 6)
                .ok_or(Error::InvalidArgument)?;
            let bar = pci_device(k, d)?.bars[index];
            Ok(Outcome::Done(bar.word(), bar.size))
        }
        method::PCI_BAR_MAP => {
            let d = typed_cap(k, slot, Rights::WRITE, ObjectType::PciDevice)?.object();
            let target = target_space(k, a[2])?;
            map_bar(k, d, a[0], a[1], target)?;
            Ok(Outcome::Done(0, 0))
        }
        method::PCI_DMA_MAP => {
            let d = typed_cap(k, slot, Rights::WRITE, ObjectType::PciDevice)?.object();
            let target = target_space(k, a[2])?;
            let phys = map_dma(k, d, a[0], a[1], target)?;
            Ok(Outcome::Done(phys, 0))
        }
        method::FRAME_MAP => {
            let write = a[1] == map::WRITE;
            if a[1] != 0 && !write {
                return Err(Error::InvalidArgument);
            }
            let need = if write {
                Rights::READ | Rights::WRITE
            } else {
                Rights::READ
            };
            let f = typed_cap(k, slot, need, ObjectType::Frame)?.object();
            let target = target_space(k, a[2])?;
            map_frame(k, f, a[0], write, target)?;
            Ok(Outcome::Done(0, 0))
        }
        method::ADDRESS_SPACE_UNMAP => {
            let s = typed_cap(k, slot, Rights::WRITE, ObjectType::AddressSpace)?.object();
            unmap_page(k, s, a[0])?;
            Ok(Outcome::Done(0, 0))
        }
        _ => Err(Error::InvalidOperation),
    }
}

// ---------------------------------------------------------------------------------------------
// PCI devices, DMA and shared frames (ADR-0006)

/// The address-space object a mapping method names: slot `slot` (needs `WRITE`), or the
/// caller's own for `u64::MAX`.
fn target_space(k: &mut Kernel, slot: u64) -> Result<ObjectId, Error> {
    if slot == u64::MAX {
        k.sched.current_tcb().space.ok_or(Error::InvalidOperation)
    } else {
        Ok(typed_cap(k, slot, Rights::WRITE, ObjectType::AddressSpace)?.object())
    }
}

fn pci_device(k: &mut Kernel, id: ObjectId) -> Result<&mut PciDeviceObject, Error> {
    match k.objects.get_mut(id) {
        Some(Object::PciDevice(d)) => Ok(d),
        _ => Err(Error::InvalidCapability),
    }
}

fn space_mut(k: &mut Kernel, id: ObjectId) -> Result<&mut AddressSpace, Error> {
    match k.objects.get_mut(id) {
        Some(Object::AddressSpace(a)) => Ok(a),
        _ => Err(Error::InvalidCapability),
    }
}

/// `PCI_DEVICE_GET`: a PciDevice object for the `index`-th function with id `id`
/// (`vendor << 16 | device`), paid for by `payer`. Returns the object and its location.
pub fn create_pci_device(
    k: &mut Kernel,
    payer: ObjectId,
    id: u64,
    index: u64,
) -> Result<(ObjectId, u64), Error> {
    if id >> 32 != 0 {
        return Err(Error::InvalidArgument);
    }
    let (vendor, device_id) = ((id >> 16) as u16, id as u16);
    let index = usize::try_from(index).map_err(|_| Error::InvalidArgument)?;
    let device = pci::devices()
        .into_iter()
        .filter(|d| d.vendor == vendor && d.device_id == device_id)
        .nth(index)
        .ok_or(Error::InvalidArgument)?;
    // Bridges (host, ISA/LPC, PCI-to-PCI) hold the platform together; only endpoints are
    // handed out.
    if device.header_type != 0 || device.class == 0x06 {
        return Err(Error::PermissionDenied);
    }
    let claimed = k.objects.ids().any(
        |(_, o)| matches!(o, Object::PciDevice(d) if d.device.config_phys == device.config_phys),
    );
    if claimed {
        return Err(Error::InvalidOperation);
    }
    let bars = pci::size_bars(device.config_phys);
    let location =
        carv_abi::pci::location(device.segment, device.bus, device.device, device.function);
    let object = Object::PciDevice(PciDeviceObject {
        device,
        bars,
        mappings: Vec::new(),
        dma_spaces: Vec::new(),
    });
    let id = k
        .objects
        .insert(payer, object, object_bytes(ObjectType::PciDevice))?;
    Ok((id, location))
}

/// Forgets mapping records of address spaces that no longer exist, and BAR records none of
/// whose pages are still mapped there (`ADDRESS_SPACE_UNMAP` took them all), so that mapping
/// and unmapping a BAR repeatedly does not fill [`MAX_PCI_RECORDS`].
fn prune_pci_records(k: &mut Kernel, d: ObjectId) {
    let Ok(dev) = pci_device(k, d) else { return };
    let mappings = dev.mappings.clone();
    let bars = dev.bars;
    let dma_spaces = dev.dma_spaces.clone();
    let space_alive =
        |k: &Kernel, s: ObjectId| matches!(k.objects.get(s), Some(Object::AddressSpace(_)));
    let keep: Vec<bool> = mappings
        .iter()
        .map(|m| match k.objects.get(m.space) {
            Some(Object::AddressSpace(a)) => {
                let b = bars[m.bar];
                (0..b.size / 4096).any(|i| {
                    let va = m.va + i * 4096;
                    a.kind_of(va) == Some(PageKind::Device)
                        && a.translate(va).map(|t| t.0.as_u64()) == Some(b.address + i * 4096)
                })
            }
            _ => false,
        })
        .collect();
    let dma_keep: Vec<bool> = dma_spaces.iter().map(|s| space_alive(k, *s)).collect();
    let Ok(dev) = pci_device(k, d) else { return };
    let mut i = 0;
    dev.mappings.retain(|_| {
        i += 1;
        keep[i - 1]
    });
    let mut j = 0;
    dev.dma_spaces.retain(|_| {
        j += 1;
        dma_keep[j - 1]
    });
}

fn records_full(dev: &PciDeviceObject) -> bool {
    dev.mappings.len() + dev.dma_spaces.len() >= MAX_PCI_RECORDS
}

/// `PCI_BAR_MAP`: maps memory BAR `bar` of PciDevice `d` at `va` in address space `target`.
pub fn map_bar(
    k: &mut Kernel,
    d: ObjectId,
    bar: u64,
    va: u64,
    target: ObjectId,
) -> Result<(), Error> {
    let index = usize::try_from(bar)
        .ok()
        .filter(|i| *i < 6)
        .ok_or(Error::InvalidArgument)?;
    prune_pci_records(k, d);
    let dev = pci_device(k, d)?;
    let b = dev.bars[index];
    if !b.is_memory() || !b.address.is_multiple_of(4096) || b.size < 4096 {
        return Err(Error::InvalidArgument);
    }
    if records_full(dev) {
        return Err(Error::InvalidOperation);
    }
    if !va.is_multiple_of(4096)
        || va
            .checked_add(b.size)
            .is_none_or(|end| end > carv_abi::USER_TOP)
    {
        return Err(Error::InvalidArgument);
    }
    let pages = b.size / 4096;
    let charge = pages
        .checked_mul(objects::PAGE_BYTES)
        .ok_or(Error::BudgetExhausted)?;
    space_mut(k, target)?;
    k.objects.charge_more(target, charge)?;
    let aspace = space_mut(k, target).expect("checked above");
    for i in 0..pages {
        let phys = x86_64::PhysAddr::new(b.address + i * 4096);
        if let Err(e) = aspace.map_device(va + i * 4096, phys, true) {
            for j in 0..i {
                aspace.unmap_device(va + j * 4096, x86_64::PhysAddr::new(b.address + j * 4096));
            }
            k.objects.uncharge(target, charge);
            return Err(map_error(e));
        }
    }
    pci_device(k, d)?.mappings.push(BarMapping {
        space: target,
        va,
        bar: index,
    });
    Ok(())
}

/// `PCI_DMA_MAP`: maps `pages` contiguous zeroed frames at `va` in `target` for PciDevice `d`
/// and returns the first frame's physical address.
pub fn map_dma(
    k: &mut Kernel,
    d: ObjectId,
    va: u64,
    pages: u64,
    target: ObjectId,
) -> Result<u64, Error> {
    if pages == 0 || pages > carv_abi::pci::MAX_DMA_PAGES {
        return Err(Error::InvalidArgument);
    }
    prune_pci_records(k, d);
    let dev = pci_device(k, d)?;
    let known = dev.dma_spaces.contains(&target);
    if !known && records_full(dev) {
        return Err(Error::InvalidOperation);
    }
    space_mut(k, target)?;
    let charge = pages * objects::PAGE_BYTES;
    k.objects.charge_more(target, charge)?;
    let Some(first) = crate::mm::frame::allocate_contiguous(pages as usize) else {
        k.objects.uncharge(target, charge);
        return Err(Error::OutOfMemory);
    };
    let base = first.start().as_u64();
    // SAFETY: the frames were just allocated, so nothing else references them, and the HHDM
    // maps all usable RAM writable.
    unsafe {
        core::ptr::write_bytes(
            (crate::mm::paging::hhdm_offset() + base) as *mut u8,
            0,
            (pages * 4096) as usize,
        );
    }
    let result = space_mut(k, target)
        .expect("checked above")
        .map_dma(va, first.start(), pages);
    if let Err(e) = result {
        for i in 0..pages as usize {
            crate::mm::frame::free(crate::mm::frame::Frame::from_index(first.index() + i));
        }
        k.objects.uncharge(target, charge);
        return Err(map_error(e));
    }
    if !known {
        pci_device(k, d)?.dma_spaces.push(target);
    }
    Ok(base)
}

/// `FRAME_MAP`: maps Frame object `f` at `va` in address space `target`.
pub fn map_frame(
    k: &mut Kernel,
    f: ObjectId,
    va: u64,
    write: bool,
    target: ObjectId,
) -> Result<(), Error> {
    let frame = match k.objects.get(f) {
        Some(Object::Frame(fo)) => fo.frame(),
        _ => return Err(Error::InvalidCapability),
    };
    space_mut(k, target)?;
    k.objects.charge_more(target, objects::PAGE_BYTES)?;
    if !crate::mm::shared::acquire(frame) {
        k.objects.uncharge(target, objects::PAGE_BYTES);
        return Err(Error::InvalidCapability);
    }
    let result = space_mut(k, target)
        .expect("checked above")
        .map_shared(va, frame.start(), write);
    if let Err(e) = result {
        crate::mm::shared::release(frame);
        k.objects.uncharge(target, objects::PAGE_BYTES);
        return Err(map_error(e));
    }
    Ok(())
}

/// `ADDRESS_SPACE_UNMAP`: unmaps the page at `va` of address space `s` and credits its charge.
pub fn unmap_page(k: &mut Kernel, s: ObjectId, va: u64) -> Result<(), Error> {
    match space_mut(k, s)?.unmap(va) {
        Ok(_) => {
            k.objects.uncharge(s, objects::PAGE_BYTES);
            Ok(())
        }
        Err(UnmapUserError::Dma) => Err(Error::InvalidOperation),
        Err(UnmapUserError::NotMapped) => Err(Error::InvalidArgument),
    }
}

/// Before address space `space` goes: every device with DMA pages in it stops mastering the bus
/// (its frames are about to be freed), and BAR mappings into it are forgotten.
fn quiesce_devices_of(k: &mut Kernel, space: ObjectId) {
    let devices: Vec<ObjectId> = k
        .objects
        .ids()
        .filter(|(_, o)| matches!(o, Object::PciDevice(_)))
        .map(|(id, _)| id)
        .collect();
    for d in devices {
        let Ok(dev) = pci_device(k, d) else { continue };
        if dev.dma_spaces.contains(&space) {
            pci::stop_bus_master(dev.device.config_phys);
            dev.dma_spaces.retain(|s| *s != space);
        }
        dev.mappings.retain(|m| m.space != space);
    }
}

/// Before PciDevice `d` goes: the device stops mastering the bus and its BARs are unmapped from
/// every address space that still maps them.
fn release_pci_device(k: &mut Kernel, d: ObjectId) {
    prune_pci_records(k, d);
    let Ok(dev) = pci_device(k, d) else { return };
    pci::stop_bus_master(dev.device.config_phys);
    let mappings = core::mem::take(&mut dev.mappings);
    let bars = dev.bars;
    for m in mappings {
        let b = bars[m.bar];
        let mut unmapped = 0;
        if let Ok(aspace) = space_mut(k, m.space) {
            for i in 0..b.size / 4096 {
                let phys = x86_64::PhysAddr::new(b.address + i * 4096);
                if aspace.unmap_device(m.va + i * 4096, phys) {
                    unmapped += 1;
                }
            }
        }
        k.objects.uncharge(m.space, unmapped * objects::PAGE_BYTES);
    }
}

/// Starts inactive thread `t` in address space `as_id` (page-table root `root`) at `entry`, in
/// the CSpace bound with `THREAD_BIND_CSPACE` or else `caller_space`.
pub fn start_thread(
    k: &mut Kernel,
    t: ObjectId,
    as_id: ObjectId,
    root: x86_64::structures::paging::PhysFrame,
    caller_space: SpaceId,
    entry: UserContext,
) -> Result<(), Error> {
    let cspace = match thread_object(k, t)?.cspace {
        Some(bound) => match k.objects.get(bound) {
            Some(Object::CSpace(s)) => *s,
            // The bound CSpace was destroyed before the thread started.
            _ => return Err(Error::InvalidCapability),
        },
        None => caller_space,
    };
    if k.sched.start(t, as_id, cspace, root, entry) {
        Ok(())
    } else {
        Err(Error::InvalidOperation)
    }
}

/// The registry state of thread object `t`.
pub fn thread_object(k: &mut Kernel, t: ObjectId) -> Result<&mut ThreadObject, Error> {
    match k.objects.get_mut(t) {
        Some(Object::Thread(o)) => Ok(o),
        _ => Err(Error::InvalidCapability),
    }
}

/// `THREAD_READ`'s state word for thread object `t`.
pub fn thread_state(k: &mut Kernel, t: ObjectId) -> Result<u64, Error> {
    if thread_object(k, t)?.exit.is_some() {
        return Ok(carv_abi::thread_state::DEAD);
    }
    Ok(match k.sched.thread(t).map(|tcb| tcb.state) {
        Some(State::Inactive) => carv_abi::thread_state::INACTIVE,
        Some(State::Dead) | None => carv_abi::thread_state::DEAD,
        Some(_) => carv_abi::thread_state::ALIVE,
    })
}

/// `THREAD_READ`'s exit word for thread object `t`.
pub fn thread_exit(k: &mut Kernel, t: ObjectId) -> Result<u64, Error> {
    Ok(match thread_object(k, t)?.exit {
        None => carv_abi::thread_exit::NONE,
        Some(Exit::Destroyed) => carv_abi::thread_exit::DESTROYED,
        Some(Exit::Faulted) => carv_abi::thread_exit::FAULTED,
    })
}

/// Creates a CSpace object of `slots` slots (0: the default size) paid for by `budget`.
pub fn create_cspace(k: &mut Kernel, budget: ObjectId, slots: u64) -> Result<ObjectId, Error> {
    let slots = match slots {
        0 => carv_abi::cspace::DEFAULT_SLOTS,
        n if n <= carv_abi::cspace::MAX_SLOTS => n,
        _ => return Err(Error::InvalidArgument),
    };
    // Charge before the slot table is allocated, so an exhausted budget allocates nothing.
    let caps = &mut k.caps;
    let mut made = None;
    let result = k
        .objects
        .insert_with(budget, objects::cspace_bytes(slots), || {
            let space = caps.create_space(slots as usize);
            made = Some(space);
            Object::CSpace(space)
        });
    match result {
        Ok(id) => Ok(id),
        Err(e) => {
            // `insert` cannot fail once the charge succeeded, but never leak the table.
            if let Some(space) = made {
                let _ = k.caps.destroy_space(space);
            }
            Err(e.into())
        }
    }
}

/// `CSPACE_COPY`: copies the capability in slot `from` of `space` into empty slot `to` of
/// CSpace object `target` with `rights`, as a child of the source (needs `GRANT` on it), with
/// `badge` (0 keeps the source's; a nonzero badge needs an unbadged source).
pub fn cspace_copy(
    k: &mut Kernel,
    space: SpaceId,
    from: u64,
    target: ObjectId,
    to: u64,
    rights: Rights,
    badge: u64,
) -> Result<(), Error> {
    let Some(Object::CSpace(target_space)) = k.objects.get(target) else {
        return Err(Error::InvalidCapability);
    };
    let target_space = *target_space;
    let from = usize::try_from(from).map_err(|_| Error::InvalidCapability)?;
    k.caps.get(space, from).map_err(caps_error)?;
    let to = empty_slot(k, target_space, to)?;
    k.caps
        .transfer_badged((space, from), (target_space, to), rights, badge)
        .map_err(caps_error)
}

/// Ports the kernel drives itself and never hands out: the 8259 PICs, the PIT and port B, PCI
/// configuration access, and QEMU's `isa-debug-exit`. COM1 is *not* here: the kernel's own
/// diagnostics share it with the console service (ADR-0005).
const KERNEL_PORTS: [IoPortRange; 6] = [
    IoPortRange {
        base: 0x20,
        count: 2,
    },
    IoPortRange {
        base: 0x40,
        count: 4,
    },
    IoPortRange {
        base: 0x61,
        count: 1,
    },
    IoPortRange {
        base: 0xA0,
        count: 2,
    },
    IoPortRange {
        base: 0xCF8,
        count: 8,
    },
    // `-device isa-debug-exit,iobase=0xf4,iosize=0x04` (xtask): all four ports exit QEMU.
    IoPortRange {
        base: 0xF4,
        count: 4,
    },
];

/// `IO_PORT_GET`: an IoPort object for `count` ports from `base`, paid for by `payer`.
pub fn create_io_port(
    k: &mut Kernel,
    payer: ObjectId,
    base: u64,
    count: u64,
) -> Result<ObjectId, Error> {
    if count == 0
        || count > carv_abi::io_port::MAX_PORTS
        || base.checked_add(count).is_none_or(|end| end > 0x1_0000)
    {
        return Err(Error::InvalidArgument);
    }
    let range = IoPortRange {
        base: base as u16,
        count: count as u16,
    };
    if KERNEL_PORTS.iter().any(|r| r.overlaps(range)) {
        return Err(Error::PermissionDenied);
    }
    let claimed = k
        .objects
        .ids()
        .any(|(_, o)| matches!(o, Object::IoPort(r) if r.overlaps(range)));
    if claimed {
        return Err(Error::InvalidOperation);
    }
    Ok(k.objects.insert(
        payer,
        Object::IoPort(range),
        object_bytes(ObjectType::IoPort),
    )?)
}

/// The port at `offset` of IoPort object `port`, for an access of `width` bytes that must lie
/// wholly inside the range.
fn io_port_address(k: &Kernel, port: ObjectId, offset: u64, width: u64) -> Result<u16, Error> {
    let Some(Object::IoPort(range)) = k.objects.get(port) else {
        return Err(Error::InvalidCapability);
    };
    if !matches!(width, 1 | 2 | 4)
        || offset
            .checked_add(width)
            .is_none_or(|end| end > u64::from(range.count))
    {
        return Err(Error::InvalidArgument);
    }
    Ok(range.base + offset as u16)
}

fn io_port_in(address: u16, width: u64) -> u64 {
    use x86_64::instructions::port::Port;
    // SAFETY: the caller holds a READ capability to an IoPort object covering this access, and
    // IoPort objects never cover a port the kernel drives (`KERNEL_PORTS`); reading a device
    // register cannot break the kernel's memory safety.
    unsafe {
        match width {
            1 => u64::from(Port::<u8>::new(address).read()),
            2 => u64::from(Port::<u16>::new(address).read()),
            _ => u64::from(Port::<u32>::new(address).read()),
        }
    }
}

fn io_port_out(address: u16, width: u64, value: u64) {
    use x86_64::instructions::port::Port;
    // SAFETY: as in `io_port_in`, with a WRITE capability. Devices behind user-owned ports are
    // user-driven; none of them is one the kernel relies on.
    unsafe {
        match width {
            1 => Port::<u8>::new(address).write(value as u8),
            2 => Port::<u16>::new(address).write(value as u16),
            _ => Port::<u32>::new(address).write(value as u32),
        }
    }
}

/// `ADDRESS_SPACE_WRITE`: copies `len` bytes from `thread`'s memory at `src` to `va` in
/// address-space object `target`, which no live thread may be running in (so a running
/// program's code stays unwritable: W^X holds for every address space in use).
pub fn write_address_space(
    k: &mut Kernel,
    thread: ThreadId,
    target: ObjectId,
    va: u64,
    src: u64,
    len: u64,
) -> Result<(), Error> {
    if len > carv_abi::WRITE_MAX_BYTES {
        return Err(Error::InvalidArgument);
    }
    if k.sched
        .threads()
        .any(|t| t.space == Some(target) && !matches!(t.state, State::Dead | State::Inactive))
    {
        return Err(Error::InvalidOperation);
    }
    let source_ok =
        address_space(k, thread).is_some_and(|a| a.accessible(src, len as usize, Access::UserRead));
    let target_ok = va
        .checked_add(len)
        .is_some_and(|end| end <= carv_abi::USER_TOP)
        && match k.objects.get(target) {
            Some(Object::AddressSpace(a)) => a.accessible(va, len as usize, Access::Kernel),
            _ => return Err(Error::InvalidCapability),
        };
    if !source_ok || !target_ok {
        return Err(Error::InvalidArgument);
    }
    // Both ranges were checked whole, so the copy cannot stop part-way; a small bounce buffer
    // keeps the kernel stack shallow.
    let mut buffer = [0u8; 256];
    let mut done = 0u64;
    while done < len {
        let n = (len - done).min(buffer.len() as u64);
        let chunk = &mut buffer[..n as usize];
        let read =
            address_space(k, thread).is_some_and(|a| a.read(src + done, chunk, Access::UserRead));
        let written = read
            && match k.objects.get_mut(target) {
                Some(Object::AddressSpace(a)) => a.write(va + done, chunk, Access::Kernel),
                _ => false,
            };
        if !written {
            return Err(Error::InvalidArgument);
        }
        done += n;
    }
    Ok(())
}

/// Creates an inactive thread object paid for by `budget`.
pub fn create_thread(k: &mut Kernel, budget: ObjectId) -> Result<ObjectId, Error> {
    let id = k.objects.insert(
        budget,
        Object::Thread(ThreadObject::default()),
        object_bytes(ObjectType::Thread),
    )?;
    if k.sched.create_user_thread(id, budget).is_none() {
        let _ = k.objects.remove(id);
        return Err(Error::OutOfMemory);
    }
    Ok(id)
}

/// Maps one zeroed page at `va` into address-space object `space`, charging its budget.
pub fn map_page(
    k: &mut Kernel,
    space: ObjectId,
    va: u64,
    write: bool,
    exec: bool,
) -> Result<(), Error> {
    k.objects.charge_more(space, objects::PAGE_BYTES)?;
    let result = match k.objects.get_mut(space) {
        Some(Object::AddressSpace(a)) => a.map_zeroed(va, write, exec).map_err(map_error),
        _ => Err(Error::InvalidCapability),
    };
    if result.is_err() {
        k.objects.uncharge(space, objects::PAGE_BYTES);
    }
    result
}

// ---------------------------------------------------------------------------------------------
// Building processes from the kernel (init, tests)

/// A user process built by the kernel: one thread, its address space and CSpace.
#[derive(Clone, Copy, Debug)]
pub struct Process {
    /// The thread object (also the thread id).
    pub thread: ObjectId,
    /// The address-space object.
    pub space: ObjectId,
    /// The CSpace the thread names capabilities in.
    #[cfg_attr(not(test), allow(dead_code))]
    pub cspace: SpaceId,
}

/// Creates an empty process paid for by `budget`, with the initial CSpace layout of
/// [`carv_abi::init`]: the budget, its own thread and address space, and (if `irq_control`)
/// the IRQ-control capability.
pub fn create_process(
    k: &mut Kernel,
    budget: ObjectId,
    irq_control: bool,
) -> Result<Process, Error> {
    let space = k.objects.create(ObjectType::AddressSpace, budget)?;
    let cspace = k.caps.create_space(init::CSPACE_SLOTS);
    let thread = match create_thread(k, budget) {
        Ok(t) => t,
        Err(e) => {
            let _ = k.objects.remove(space);
            let _ = k.caps.destroy_space(cspace);
            return Err(e);
        }
    };
    let mut installs = alloc::vec![
        (init::ROOT_BUDGET, budget),
        (init::THREAD, thread),
        (init::ADDRESS_SPACE, space),
    ];
    if irq_control {
        let existing = k
            .objects
            .ids()
            .find(|(_, o)| matches!(o, Object::IrqControl))
            .map(|(i, _)| i);
        let control = match existing {
            Some(c) => c,
            None => {
                let root = k.objects.root_budget();
                k.objects.insert(
                    root,
                    Object::IrqControl,
                    object_bytes(ObjectType::IrqControl),
                )?
            }
        };
        installs.push((init::IRQ_CONTROL, control));
    }
    for (slot, object) in installs {
        k.caps
            .insert(cspace, slot as usize, object, Rights::ALL, 0)
            .map_err(caps_error)?;
    }
    Ok(Process {
        thread,
        space,
        cspace,
    })
}

/// Maps `bytes` at page-aligned `va` into `space` (fresh pages with the given permissions) and
/// copies them in.
pub fn load(
    k: &mut Kernel,
    space: ObjectId,
    va: u64,
    bytes: &[u8],
    write: bool,
    exec: bool,
) -> Result<(), Error> {
    let pages = bytes.len().div_ceil(4096).max(1) as u64;
    for i in 0..pages {
        map_page(k, space, va + i * 4096, write, exec)?;
    }
    match k.objects.get_mut(space) {
        Some(Object::AddressSpace(a)) => {
            if a.write(va, bytes, Access::Kernel) {
                Ok(())
            } else {
                Err(Error::InvalidArgument)
            }
        }
        _ => Err(Error::InvalidCapability),
    }
}

/// Validates an ELF image, maps its segments into `space` (charging every page) and returns
/// its entry point.
pub fn load_elf(k: &mut Kernel, space: ObjectId, bytes: &[u8]) -> Result<u64, Error> {
    let mut segments = [crate::elf::LoadSegment::default(); crate::elf::MAX_SEGMENTS];
    let image = crate::elf::validate(crate::elf::Module { bytes }, &mut segments)
        .map_err(|_| Error::InvalidArgument)?;
    let reserved_pages = image
        .segments
        .iter()
        .try_fold(0u64, |total, segment| {
            let start = segment.virtual_address & !4095;
            let end = segment
                .virtual_address
                .checked_add(segment.memory_size)?
                .checked_add(4095)?
                & !4095;
            total.checked_add((end - start) / 4096)
        })
        .ok_or(Error::InvalidArgument)?;
    let reserved_charge = reserved_pages
        .checked_mul(objects::PAGE_BYTES)
        .ok_or(Error::BudgetExhausted)?;
    if !matches!(k.objects.get(space), Some(Object::AddressSpace(_))) {
        return Err(Error::InvalidCapability);
    }
    k.objects.charge_more(space, reserved_charge)?;
    let Some(Object::AddressSpace(a)) = k.objects.get_mut(space) else {
        k.objects.uncharge(space, reserved_charge);
        return Err(Error::InvalidCapability);
    };
    let before = a.mapped_pages();
    let result = image.map_into(a);
    let mapped_charge = (a.mapped_pages() - before) as u64 * objects::PAGE_BYTES;
    k.objects
        .uncharge(space, reserved_charge.saturating_sub(mapped_charge));
    result.map_err(|_| Error::InvalidArgument)
}

/// Maps the initial stack ([`carv_abi::init::STACK_PAGES`] pages below
/// [`carv_abi::init::STACK_TOP`]) and returns a SysV-aligned initial stack pointer.
pub fn map_stack(k: &mut Kernel, space: ObjectId) -> Result<u64, Error> {
    for i in 1..=init::STACK_PAGES {
        map_page(k, space, init::STACK_TOP - i * 4096, true, false)?;
    }
    Ok(init::STACK_TOP - 8)
}

/// Starts the process's thread at `rip` with stack `rsp` and first argument `rdi`.
pub fn start(k: &mut Kernel, p: &Process, rip: u64, rsp: u64, rdi: u64) -> Result<(), Error> {
    let Some(Object::AddressSpace(a)) = k.objects.get(p.space) else {
        return Err(Error::InvalidCapability);
    };
    let root = a.root();
    let mut entry = UserContext::new(rip, rsp);
    entry.rdi = rdi;
    if k.sched.start(p.thread, p.space, p.cspace, root, entry) {
        Ok(())
    } else {
        Err(Error::InvalidOperation)
    }
}
