//! `svcmgr`, the CarvOS service manager (P3.3, P3.4); see the library half (`lib.rs`) for what it
//! does and its configuration file. On host targets it builds as an empty stub so workspace
//! host checks can include the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(service_manager::main);

#[cfg(target_os = "none")]
mod service_manager {
    extern crate alloc;

    use alloc::vec::Vec;

    use carv_initrd::{Hash, Hex, Initrd};
    use carv_rt::carv_abi::{ObjectType, Rights, init, thread_exit, thread_state};
    use carv_rt::slots::SlotAllocator;
    use carv_rt::spawn::{self, Child, Grant, Spec, SysKernel};
    use carv_rt::{println, runtime, sys};
    use svcmgr::{
        CONSOLE_SLOT, ConsoleRole, DEVICE_CONTROL_SLOT, Decision, IRQ_SLOT, PORTS_SLOT, READY_SLOT,
        Service,
    };

    /// A service and what `svcmgr` knows about its current run.
    struct Running<'a> {
        config: Service<'a>,
        image: &'a [u8],
        hash: Hash,
        /// Badge on the current run's console capability: a new one for every run, so `cons`
        /// never glues what a dead run left half-written to its successor's first line.
        badge: u64,
        /// `svcmgr`'s IoPort capability for the service, created once.
        ports: Option<u64>,
        /// `svcmgr`'s Irq capability for the service, created once.
        irq: Option<u64>,
        child: Option<Child>,
        restarts: u32,
        killed: bool,
        /// Its last run ended but could not be reclaimed yet: keep the child (and the slots and
        /// budget it holds) and retry on the next wake-up instead of starting another run.
        unreclaimed: bool,
    }

    /// What every run is started with.
    struct Shared {
        /// `svcmgr`'s notification: services signal readiness on it and their ends arrive on it.
        events: u64,
        /// The console endpoint (unbadged), if any service uses the console.
        console: Option<u64>,
        /// The badge the next console client run gets (0 is the server's).
        next_badge: core::cell::Cell<u64>,
    }

    /// The service manager's main loop.
    pub fn main() {
        let len = runtime::start_arg();
        if len == 0 || len > init::INITRD_MAX_BYTES {
            println!("svcmgr: no initrd; nothing to supervise");
            return;
        }
        // SAFETY: the parent (init) mapped `len` bytes of initrd read-only at INITRD_BASE in this
        // address space before starting us and nothing unmaps or writes them while we run; the
        // range lies below the heap and above the program image, so no Rust object aliases it.
        let bytes: &'static [u8] =
            unsafe { core::slice::from_raw_parts(init::INITRD_BASE as *const u8, len as usize) };
        let initrd = match Initrd::parse(bytes) {
            Ok(rd) => rd,
            Err(e) => {
                println!("svcmgr: bad initrd: {e}");
                return;
            }
        };
        println!("svcmgr: initrd holds {} files ({len} bytes)", initrd.len());
        let Some(text) = initrd
            .find(svcmgr::CONFIG_FILE)
            .and_then(|f| core::str::from_utf8(f.data).ok())
        else {
            println!("svcmgr: no {}; nothing to start", svcmgr::CONFIG_FILE);
            return;
        };
        let configs = match svcmgr::parse_config(text) {
            Ok(c) => c,
            Err(e) => {
                println!("svcmgr: {e}");
                return;
            }
        };

        // Slot DEVICE_CONTROL_SLOT holds init's IRQ-control grant; the rest are ours to use.
        let first = DEVICE_CONTROL_SLOT + 1;
        let mut slots = SlotAllocator::new(first, (svcmgr::CSPACE_SLOTS - first) as usize);
        let Some(events) = create(&mut slots, ObjectType::Notification) else {
            return;
        };
        let console = if configs.iter().any(|c| c.console != ConsoleRole::None) {
            match create(&mut slots, ObjectType::Endpoint) {
                Some(ep) => Some(ep),
                None => return,
            }
        } else {
            None
        };
        let shared = Shared {
            events,
            console,
            next_badge: core::cell::Cell::new(1),
        };

        let mut services: Vec<Running<'_>> = Vec::new();
        for config in configs {
            let Some(file) = initrd.find(config.binary) else {
                println!(
                    "svcmgr: {}: {} is not in the initrd; skipped",
                    config.name, config.binary
                );
                continue;
            };
            // The provenance record: which exact program runs as this service.
            if !file.verify() {
                println!(
                    "svcmgr: {}: BLAKE3 mismatch, refusing to run it (expected {})",
                    config.name,
                    Hex(&file.hash)
                );
                continue;
            }
            println!(
                "svcmgr: {}: {} bytes, blake3 {}",
                config.name,
                file.data.len(),
                Hex(&file.hash)
            );
            let mut s = Running {
                config,
                image: file.data,
                hash: file.hash,
                badge: 0,
                ports: None,
                irq: None,
                child: None,
                restarts: 0,
                killed: false,
                unreclaimed: false,
            };
            if devices(&mut s, &mut slots) {
                services.push(s);
            }
        }
        // Announce every service before starting any: once the console is up, services' lines
        // go through it while ours still go straight to the UART, and the two would interleave.
        for s in &services {
            announce(s);
        }
        for s in &mut services {
            launch(s, &shared, &mut slots);
        }

        loop {
            if sys::wait(events).is_err() {
                println!("svcmgr: lost its notification; stopping");
                return;
            }
            for s in &mut services {
                supervise(s, &shared, &mut slots);
            }
        }
    }

    /// Creates a kernel object on `svcmgr`'s own budget in a fresh slot.
    fn create(slots: &mut SlotAllocator, ty: ObjectType) -> Option<u64> {
        let slot = slots.allocate()?;
        match sys::budget_create(init::ROOT_BUDGET, ty, slot, 0, 0) {
            Ok(_) => Some(slot),
            Err(e) => {
                println!("svcmgr: cannot create its {ty:?}: {e:?}");
                slots.free(slot);
                None
            }
        }
    }

    /// Creates the device capabilities a service's configuration asks for, from the
    /// IRQ-control capability `init` granted. They are kept for the service's later runs.
    /// Returns false (and logs why) if the service cannot get them.
    fn devices(s: &mut Running<'_>, slots: &mut SlotAllocator) -> bool {
        if acquire_devices(s, slots) {
            return true;
        }
        // Give back what was acquired, so the ports and interrupt stay free for others.
        for slot in [s.ports.take(), s.irq.take()].into_iter().flatten() {
            if sys::destroy(slot).is_ok() {
                slots.free(slot);
            }
        }
        false
    }

    fn acquire_devices(s: &mut Running<'_>, slots: &mut SlotAllocator) -> bool {
        if let Some((base, count)) = s.config.ports {
            let Some(slot) = slots.allocate() else {
                return false;
            };
            match sys::io_port_get(DEVICE_CONTROL_SLOT, u64::from(base), u64::from(count), slot) {
                Ok(_) => s.ports = Some(slot),
                Err(e) => {
                    println!(
                        "svcmgr: {}: ports {base:#x}:{count} refused ({e:?}); skipped",
                        s.config.name
                    );
                    slots.free(slot);
                    return false;
                }
            }
        }
        if let Some(gsi) = s.config.irq {
            let Some(slot) = slots.allocate() else {
                return false;
            };
            match sys::irq_control_get(DEVICE_CONTROL_SLOT, u64::from(gsi), slot) {
                Ok(_) => s.irq = Some(slot),
                Err(e) => {
                    println!(
                        "svcmgr: {}: irq {gsi} refused ({e:?}); skipped",
                        s.config.name
                    );
                    slots.free(slot);
                    return false;
                }
            }
        }
        true
    }

    /// The capabilities one run of a service gets, at the slots `lib.rs` documents.
    fn grants_for(s: &Running<'_>, shared: &Shared) -> Vec<Grant> {
        let mut grants = alloc::vec![Grant {
            slot: shared.events,
            to: READY_SLOT,
            rights: Rights::WRITE,
            badge: 0,
        }];
        if let Some(console) = shared.console {
            match s.config.console {
                // The server's copy stays unbadged: it tells its clients apart by their badges.
                ConsoleRole::Server => grants.push(Grant {
                    slot: console,
                    to: CONSOLE_SLOT,
                    rights: Rights::READ | Rights::WRITE,
                    badge: 0,
                }),
                ConsoleRole::Client => grants.push(Grant {
                    slot: console,
                    to: CONSOLE_SLOT,
                    rights: Rights::WRITE,
                    badge: s.badge,
                }),
                ConsoleRole::None => {}
            }
        }
        if let Some(ports) = s.ports {
            grants.push(Grant {
                slot: ports,
                to: PORTS_SLOT,
                rights: Rights::READ | Rights::WRITE,
                badge: 0,
            });
        }
        if let Some(irq) = s.irq {
            grants.push(Grant {
                slot: irq,
                to: IRQ_SLOT,
                rights: Rights::WRITE,
                badge: 0,
            });
        }
        grants
    }

    /// Checks one service after a wake-up: restarts it if it ended, or runs the `kill-once`
    /// test hook if it is up.
    fn supervise(s: &mut Running<'_>, shared: &Shared, slots: &mut SlotAllocator) {
        let Some(child) = s.child else {
            return;
        };
        let ended = match sys::thread_read(child.thread) {
            Ok(status) if status.state == thread_state::DEAD => Some(status.exit),
            Ok(_) => None,
            // The thread object is gone: the service destroyed its own thread (exited) or
            // someone holding its capability destroyed it.
            Err(_) => Some(thread_exit::DESTROYED),
        };
        match ended {
            Some(exit) => {
                // A one-shot service that ended on its own is simply done; say nothing, since
                // other services may be writing to the console right now.
                let quiet = !s.config.restart && exit != thread_exit::FAULTED;
                if !quiet && !s.unreclaimed {
                    println!(
                        "svcmgr: {} {} (run {})",
                        s.config.name,
                        svcmgr::exit_reason(exit),
                        s.restarts + 1
                    );
                }
                if let Err(e) = child.reclaim(&mut SysKernel, slots) {
                    if !s.unreclaimed {
                        println!(
                            "svcmgr: {}: reclaiming failed ({e:?}); not restarting it until it \
                             can be reclaimed",
                            s.config.name
                        );
                    }
                    s.unreclaimed = true;
                    return;
                }
                s.unreclaimed = false;
                s.child = None;
                if !s.config.restart {
                    return;
                }
                match svcmgr::decide(s.restarts) {
                    Decision::Restart(n) => {
                        s.restarts = n;
                        println!(
                            "svcmgr: restarting {} ({n} of {})",
                            s.config.name,
                            svcmgr::MAX_RESTARTS
                        );
                        announce(s);
                        launch(s, shared, slots);
                    }
                    Decision::GiveUp => println!(
                        "svcmgr: {} restarted {} times; giving up",
                        s.config.name,
                        svcmgr::MAX_RESTARTS
                    ),
                }
            }
            None if s.config.kill_once && !s.killed => {
                s.killed = true;
                println!("svcmgr: killing {} (kill-once test)", s.config.name);
                if let Err(e) = sys::destroy(child.thread) {
                    println!("svcmgr: killing {} failed: {e:?}", s.config.name);
                }
            }
            None => {}
        }
    }

    /// Logs the start of a service's next run.
    fn announce(s: &Running<'_>) {
        println!(
            "svcmgr: starting {} (run {}, blake3 {}…)",
            s.config.name,
            s.restarts + 1,
            Hex(&s.hash[..8])
        );
    }

    /// Starts one run of a service (`spawn` waits out the CPU a just-reclaimed run gives back
    /// only at the next period; see `carv_rt::spawn::BUDGET_RETRIES`).
    fn launch(s: &mut Running<'_>, shared: &Shared, slots: &mut SlotAllocator) {
        if s.config.console == ConsoleRole::Client {
            s.badge = shared.next_badge.get();
            shared.next_badge.set(s.badge + 1);
        }
        let grants = grants_for(s, shared);
        let spec = Spec {
            grants: &grants,
            arg: s.config.arg.unwrap_or(u64::from(s.restarts) + 1),
            exit_notification: Some(shared.events),
            ..Spec::new(s.image, s.config.cpu_ns, s.config.memory_bytes)
        };
        match spawn::spawn(&mut SysKernel, init::ROOT_BUDGET, slots, &spec) {
            Ok(child) => s.child = Some(child),
            Err(e) => println!("svcmgr: starting {} failed: {e:?}", s.config.name),
        }
    }
}
