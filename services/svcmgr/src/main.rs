//! `svcmgr`, the CarvOS service manager (P3.3); see the library half (`lib.rs`) for what it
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
    use carv_rt::carv_abi::{self, ObjectType, Rights, init, thread_state};
    use carv_rt::slots::SlotAllocator;
    use carv_rt::spawn::{self, Child, Grant, Spec, SysKernel};
    use carv_rt::{println, runtime, sys};
    use svcmgr::{Decision, READY_SLOT, Service};

    /// A service and what `svcmgr` knows about its current run.
    struct Running<'a> {
        config: Service<'a>,
        image: &'a [u8],
        hash: Hash,
        child: Option<Child>,
        restarts: u32,
        killed: bool,
        /// Its last run ended but could not be reclaimed yet: keep the child (and the slots and
        /// budget it holds) and retry on the next wake-up instead of starting another run.
        unreclaimed: bool,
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

        let mut slots = SlotAllocator::new(
            init::FIRST_FREE,
            (svcmgr::CSPACE_SLOTS - init::FIRST_FREE) as usize,
        );
        let Some(events) = slots.allocate() else {
            return;
        };
        if let Err(e) =
            sys::budget_create(init::ROOT_BUDGET, ObjectType::Notification, events, 0, 0)
        {
            println!("svcmgr: cannot create its notification: {e:?}");
            return;
        }

        let mut services: Vec<Running<'_>> = Vec::new();
        for config in configs {
            let Some(file) = initrd.find(config.name) else {
                println!("svcmgr: {}: not in the initrd; skipped", config.name);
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
            services.push(Running {
                config,
                image: file.data,
                hash: file.hash,
                child: None,
                restarts: 0,
                killed: false,
                unreclaimed: false,
            });
        }
        for s in &mut services {
            start(s, events, &mut slots);
        }

        loop {
            if sys::wait(events).is_err() {
                println!("svcmgr: lost its notification; stopping");
                return;
            }
            for s in &mut services {
                supervise(s, events, &mut slots);
            }
        }
    }

    /// Checks one service after a wake-up: restarts it if it ended, or runs the `kill-once`
    /// test hook if it is up.
    fn supervise(s: &mut Running<'_>, events: u64, slots: &mut SlotAllocator) {
        let Some(child) = s.child else {
            return;
        };
        let ended = match sys::thread_read(child.thread) {
            Ok(status) if status.state == thread_state::DEAD => Some(status.exit),
            Ok(_) => None,
            // The thread object is gone: the service destroyed its own thread (exited) or
            // someone holding its capability destroyed it.
            Err(_) => Some(carv_abi::thread_exit::DESTROYED),
        };
        match ended {
            Some(exit) => {
                if !s.unreclaimed {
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
                match svcmgr::decide(s.restarts) {
                    Decision::Restart(n) => {
                        s.restarts = n;
                        println!(
                            "svcmgr: restarting {} ({n} of {})",
                            s.config.name,
                            svcmgr::MAX_RESTARTS
                        );
                        start(s, events, slots);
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

    /// Starts one run of a service (`spawn` waits out the CPU a just-reclaimed run gives back
    /// only at the next period; see `carv_rt::spawn::BUDGET_RETRIES`). The log line
    /// comes first: once started, the service prints too, and until the console service (P3.4)
    /// two programs' `debug_putc` output interleaves byte by byte.
    fn start(s: &mut Running<'_>, events: u64, slots: &mut SlotAllocator) {
        let grants = [Grant {
            slot: events,
            rights: Rights::WRITE,
        }];
        let spec = Spec {
            grants: &grants,
            arg: u64::from(s.restarts) + 1,
            exit_notification: Some(events),
            ..Spec::new(s.image, s.config.cpu_ns, s.config.memory_bytes)
        };
        debug_assert_eq!(READY_SLOT, init::FIRST_FREE);
        println!(
            "svcmgr: starting {} (run {}, blake3 {}…)",
            s.config.name,
            s.restarts + 1,
            Hex(&s.hash[..8])
        );
        let result = spawn::spawn(&mut SysKernel, init::ROOT_BUDGET, slots, &spec);
        match result {
            Ok(child) => s.child = Some(child),
            Err(e) => println!("svcmgr: starting {} failed: {e:?}", s.config.name),
        }
    }
}
