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

    use alloc::boxed::Box;
    use alloc::string::ToString;
    use alloc::vec::Vec;

    use carv_initrd::{Hash, Hex, Initrd};
    use carv_rt::carv_abi::map;
    use carv_rt::carv_abi::{Message, ObjectType, Rights, init, thread_exit, thread_state};
    use carv_rt::slots::SlotAllocator;
    use carv_rt::spawn::{self, Child, Grant, Region, Spec, SysKernel};
    use carv_rt::sync::SpinLock;
    use carv_rt::sys::Space;
    use carv_rt::{println, runtime, sys};
    use svcmgr::{
        CONSOLE_SLOT, ConsoleRole, DEVICE_CONTROL_SLOT, Decision, IDENTITY_SLOT, IRQ_SLOT,
        MINT_CSPACE_SLOTS, OWN_CSPACE_SLOT, PCI_SLOT, PORTS_SLOT, PROGRAMS_CSPACE_SLOTS,
        READY_SLOT, SERVES_SLOT, Service, USES_SLOT, control, identity,
    };

    /// Where `svcmgr` maps the identity table (above the heap's range).
    const IDENTITY_VA: u64 = 0x30_0000_0000;

    /// A service and what `svcmgr` knows about its current run.
    struct Running<'a> {
        config: Service<'a>,
        /// Its index in the configuration: its identity table entry and budget id.
        index: usize,
        image: &'a [u8],
        hash: Hash,
        /// Badge on the current run's console and endpoint capabilities: a new one for every
        /// run, so `cons` never glues what a dead run left half-written to its successor's first
        /// line and no server mistakes a new run for the old one.
        badge: u64,
        /// `svcmgr`'s IoPort capability for the service, created once.
        ports: Option<u64>,
        /// `svcmgr`'s Irq capability for the service, created once.
        irq: Option<u64>,
        /// `svcmgr`'s PciDevice capability for the service, created once.
        pci: Option<u64>,
        child: Option<Child>,
        restarts: u32,
        killed: bool,
        /// Its last run ended but could not be reclaimed yet: keep the child (and the slots and
        /// budget it holds) and retry on the next wake-up instead of starting another run.
        unreclaimed: bool,
        /// The archive of the programs it may start (`programs=`), mapped into every run.
        programs: Option<Vec<u8>>,
        /// Its row in [`TABLE`].
        row: usize,
    }

    /// What the `svc` server thread knows of the services: kept up to date by the main loop
    /// ([`publish`]), read by the server ([`answer`]).
    struct Table {
        /// One per supervised service, in order.
        rows: Vec<Entry>,
        /// Rows the server was asked to stop, for the main loop to act on.
        kills: Vec<usize>,
    }

    /// One service in [`Table`].
    struct Entry {
        /// What `LIST` reports (`memory_used` is read when asked).
        row: control::Row,
        /// The current run's budget, while it may be read: cleared before the run is reclaimed,
        /// so the server never reads a slot that has been reused.
        budget: Option<u64>,
        /// The current run's badge (0 when none), to tell callers apart.
        badge: u64,
        /// Configured with `control`.
        control: bool,
    }

    static TABLE: SpinLock<Table> = SpinLock::new(Table {
        rows: Vec::new(),
        kills: Vec::new(),
    });
    /// The `svc` endpoint and `svcmgr`'s notification, set before the server thread starts.
    static SERVER: SpinLock<(u64, u64)> = SpinLock::new((0, 0));
    /// Stack of the `svc` server thread.
    const SERVER_STACK_BYTES: usize = 16 << 10;

    /// What every run is started with.
    struct Shared {
        /// `svcmgr`'s notification: services signal readiness on it and their ends arrive on it.
        events: u64,
        /// The console endpoint (unbadged), if any service uses the console.
        console: Option<u64>,
        /// The named endpoints services serve (`serves=`), unbadged.
        endpoints: Vec<(&'static str, u64)>,
        /// The badge the next console client run gets (0 is the server's).
        next_badge: core::cell::Cell<u64>,
        /// The identity table Frame, mapped writable at [`IDENTITY_VA`], if a service mints.
        identities: Option<u64>,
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
        let mut endpoints = Vec::new();
        for name in svcmgr::served(&configs) {
            match create(&mut slots, ObjectType::Endpoint) {
                Some(ep) => endpoints.push((name, ep)),
                None => return,
            }
        }
        // `svc`, which `svcmgr` serves itself (P6.7), joins the others so `grants_for` hands it
        // out like any `uses=` endpoint; a thread of its own answers it.
        let svc = if svcmgr::serves_svc(&configs) {
            match (
                create(&mut slots, ObjectType::Endpoint),
                create(&mut slots, ObjectType::Thread),
            ) {
                (Some(ep), Some(thread)) => {
                    endpoints.push((svcmgr::SVC, ep));
                    Some((ep, thread))
                }
                _ => return,
            }
        } else {
            None
        };
        let identities = if configs.iter().any(|c| c.mint) {
            let Some(frame) = create(&mut slots, ObjectType::Frame) else {
                return;
            };
            if let Err(e) = sys::frame_map(frame, IDENTITY_VA, map::WRITE, Space::Own) {
                println!("svcmgr: cannot map the identity table: {e:?}");
                return;
            }
            Some(frame)
        } else {
            None
        };
        let shared = Shared {
            events,
            console,
            endpoints,
            next_badge: core::cell::Cell::new(1),
            identities,
        };

        let mut services: Vec<Running<'_>> = Vec::new();
        for (index, config) in configs.into_iter().enumerate() {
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
            let programs = if config.programs.is_empty() {
                None
            } else {
                match program_archive(&initrd, &config.programs, &config.uses) {
                    Ok(archive) => Some(archive),
                    Err(e) => {
                        println!("svcmgr: {}: {e}; skipped", config.name);
                        continue;
                    }
                }
            };
            let mut s = Running {
                config,
                index,
                image: file.data,
                hash: file.hash,
                badge: 0,
                ports: None,
                irq: None,
                pci: None,
                child: None,
                restarts: 0,
                killed: false,
                unreclaimed: false,
                programs,
                row: services.len(),
            };
            if devices(&mut s, &mut slots) {
                TABLE.lock().rows.push(Entry {
                    row: control::Row {
                        name: s.config.name.to_string(),
                        run: 1,
                        state: control::State::Failed,
                        cpu_ns: s.config.cpu_ns,
                        memory_used: 0,
                        memory_limit: s.config.memory_bytes,
                    },
                    budget: None,
                    badge: 0,
                    control: s.config.control,
                });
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
            publish(s);
        }
        if let Some((ep, thread)) = svc
            && let Err(e) = start_server(thread, ep, events)
        {
            println!("svcmgr: cannot serve svc: {e:?}");
        }

        loop {
            if sys::wait(events).is_err() {
                println!("svcmgr: lost its notification; stopping");
                return;
            }
            let kills = core::mem::take(&mut TABLE.lock().kills);
            for row in kills {
                if let Some(s) = services.iter().find(|s| s.row == row) {
                    kill(s);
                }
            }
            for s in &mut services {
                supervise(s, &shared, &mut slots);
                publish(s);
            }
        }
    }

    /// Stops a service's run because a `control` client asked (`svc` `KILL`): its thread is
    /// destroyed, and [`supervise`] then handles the end like any other.
    fn kill(s: &Running<'_>) {
        let Some(child) = s.child else {
            return;
        };
        println!("svcmgr: stopping {} (asked through svc)", s.config.name);
        if let Err(e) = sys::destroy(child.thread) {
            println!("svcmgr: stopping {} failed: {e:?}", s.config.name);
        }
    }

    /// Copies what `LIST` reports about `s` into [`TABLE`].
    fn publish(s: &Running<'_>) {
        let mut table = TABLE.lock();
        let Some(entry) = table.rows.get_mut(s.row) else {
            return;
        };
        let state = match (s.child, s.unreclaimed) {
            (Some(_), false) => control::State::Running,
            (Some(_), true) => control::State::Ending,
            (None, _) if s.config.restart => control::State::Failed,
            (None, _) => control::State::Done,
        };
        entry.row.run = s.restarts + 1;
        entry.row.state = state;
        entry.budget = match (s.child, s.unreclaimed) {
            (Some(child), false) => Some(child.budget),
            _ => None,
        };
        entry.badge = s.badge;
    }

    /// Starts `thread` serving `svc` (the shell's `ps` and `kill`, P6.7).
    fn start_server(thread: u64, endpoint: u64, events: u64) -> carv_rt::Result<()> {
        *SERVER.lock() = (endpoint, events);
        // The stack lives as long as `svcmgr`: leak it.
        let stack = Box::leak(alloc::vec![0u8; SERVER_STACK_BYTES].into_boxed_slice());
        let top = (stack.as_ptr() as u64 + SERVER_STACK_BYTES as u64) & !15;
        sys::thread_start(
            thread,
            serve as extern "C" fn(u64) -> ! as usize as u64,
            top - 8,
            thread,
            None,
        )
    }

    /// Answers `svc` requests forever.
    extern "C" fn serve(thread: u64) -> ! {
        let (endpoint, events) = *SERVER.lock();
        let mut m = Message::default();
        let mut received = sys::recv(endpoint, &mut m);
        loop {
            let badge = match received {
                Ok(r) => r.badge,
                Err(_) => runtime::exit_thread(thread),
            };
            m = answer(&m, badge, events);
            received = sys::reply_recv(endpoint, &mut m);
        }
    }

    /// The reply to one `svc` request from the run with `badge`.
    fn answer(m: &Message, badge: u64, events: u64) -> Message {
        let mut table = TABLE.lock();
        match control::parse(m) {
            Some(control::Request::List(index)) => {
                let total = table.rows.len() as u64;
                let Some(entry) = usize::try_from(index).ok().and_then(|i| table.rows.get(i))
                else {
                    return control::end(total);
                };
                let mut row = entry.row.clone();
                row.memory_used = entry
                    .budget
                    .and_then(|b| sys::budget_read(b).ok())
                    .map_or(0, |u| u.memory_used);
                row.encode(total)
            }
            Some(control::Request::Kill(name)) => {
                if !control::may_kill(table.rows.iter().map(|e| (e.badge, e.control)), badge) {
                    return control::error(control::Status::NotPermitted);
                }
                let Some(i) = table.rows.iter().position(|e| e.row.name == name) else {
                    return control::error(control::Status::NoSuchService);
                };
                if table.rows[i].row.state != control::State::Running {
                    return control::error(control::Status::NotRunning);
                }
                table.kills.push(i);
                drop(table);
                let _ = sys::signal(events);
                control::message(control::OK, &[])
            }
            None => control::error(control::Status::BadRequest),
        }
    }

    /// Packs the initrd files `names` (each checked against its hash) into an archive of their
    /// own, for a service with `programs=`, with [`svcmgr::USES_FILE`] naming its `uses=`
    /// endpoints in slot order.
    fn program_archive(
        initrd: &Initrd<'_>,
        names: &[&str],
        uses: &[&str],
    ) -> Result<Vec<u8>, &'static str> {
        let mut manifest = alloc::string::String::new();
        for name in uses {
            manifest.push_str(name);
            manifest.push('\n');
        }
        let mut files = alloc::vec![(svcmgr::USES_FILE, manifest.as_bytes())];
        for &name in names {
            let file = initrd
                .find(name)
                .ok_or("a program it lists is not in the initrd")?;
            if !file.verify() {
                return Err("a program it lists fails its BLAKE3 check");
            }
            files.push((name, file.data));
        }
        carv_initrd::build(&files).map_err(|_| "cannot pack its programs")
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
        for slot in [s.ports.take(), s.irq.take(), s.pci.take()]
            .into_iter()
            .flatten()
        {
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
        if let Some(m) = s.config.pci {
            let Some(slot) = slots.allocate() else {
                return false;
            };
            let id = carv_rt::carv_abi::pci::id(m.vendor, m.device);
            match sys::pci_device_get(DEVICE_CONTROL_SLOT, id, u64::from(m.index), slot) {
                Ok(f) => {
                    println!(
                        "svcmgr: {}: pci {:04x}:{:04x}@{} at {:02x}:{:02x}.{}",
                        s.config.name,
                        m.vendor,
                        m.device,
                        m.index,
                        (f.location >> 8) & 0xff,
                        (f.location >> 3) & 31,
                        f.location & 7
                    );
                    s.pci = Some(slot);
                }
                Err(e) => {
                    println!(
                        "svcmgr: {}: pci {:04x}:{:04x}@{} refused ({e:?}); skipped",
                        s.config.name, m.vendor, m.device, m.index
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
        // `delegate`: the service may pass its console and client capabilities on.
        let delegated = |rights: Rights| {
            if s.config.delegate {
                rights | Rights::GRANT
            } else {
                rights
            }
        };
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
                    rights: delegated(Rights::WRITE),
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
        if let Some(pci) = s.pci {
            grants.push(Grant {
                slot: pci,
                to: PCI_SLOT,
                rights: Rights::READ | Rights::WRITE,
                badge: 0,
            });
        }
        let endpoint = |name: &str| {
            shared
                .endpoints
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, ep)| *ep)
        };
        if let Some(ep) = s.config.serves.and_then(endpoint) {
            // A minting server copies its endpoint (badged) into its own CSpace and hands the
            // copies to clients, which takes GRANT on the source.
            let rights = if s.config.mint {
                Rights::READ | Rights::WRITE | Rights::GRANT
            } else {
                Rights::READ | Rights::WRITE
            };
            grants.push(Grant {
                slot: ep,
                to: SERVES_SLOT,
                rights,
                badge: 0,
            });
        }
        if let (true, Some(table)) = (s.config.mint, shared.identities) {
            grants.push(Grant {
                slot: table,
                to: IDENTITY_SLOT,
                rights: Rights::READ,
                badge: 0,
            });
        }
        for (i, name) in s.config.uses.iter().enumerate() {
            if let Some(ep) = endpoint(name) {
                grants.push(Grant {
                    slot: ep,
                    to: USES_SLOT + i as u64,
                    rights: delegated(Rights::WRITE),
                    badge: s.badge,
                });
            }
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
                // The run is over: its badge must stop naming an identity at once, so a minting
                // server treats its capabilities (and anything they left open) as gone.
                s.badge = 0;
                record_identity(s, shared);
                // The server must stop reading the run's budget before it is reclaimed.
                if let Some(entry) = TABLE.lock().rows.get_mut(s.row) {
                    entry.budget = None;
                    entry.badge = 0;
                }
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

    /// Writes the identity table entry of the run about to start (badge word last, so a
    /// minting server reading the table never pairs a badge with another run's fields); a run
    /// without a badge clears the entry.
    fn record_identity(s: &Running<'_>, shared: &Shared) {
        if shared.identities.is_none() || s.index >= identity::ENTRIES {
            return;
        }
        let entry = svcmgr::identity_of(&s.config, s.index, s.badge, s.hash).encode();
        let base = (IDENTITY_VA as usize + s.index * identity::ENTRY_BYTES) as *mut u64;
        let word = |i: usize| {
            let mut w = [0; 8];
            w.copy_from_slice(&entry[i * 8..i * 8 + 8]);
            u64::from_le_bytes(w)
        };
        // SAFETY: `shared.identities` is the Frame mapped writable at IDENTITY_VA for the whole
        // life of `svcmgr` (`main`), and entry `s.index` < ENTRIES lies inside its 4096 bytes.
        // Readers (minting servers) only read it; volatile writes keep the order below.
        unsafe {
            base.write_volatile(0);
            for i in 1..identity::ENTRY_BYTES / 8 {
                base.add(i).write_volatile(word(i));
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            base.write_volatile(word(0));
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
        if s.config.console == ConsoleRole::Client || !s.config.uses.is_empty() {
            s.badge = shared.next_badge.get();
            shared.next_badge.set(s.badge + 1);
        }
        record_identity(s, shared);
        let grants = grants_for(s, shared);
        let regions: Vec<Region<'_>> = s
            .programs
            .iter()
            .map(|archive| Region {
                va: init::INITRD_BASE,
                bytes: archive,
                writable: false,
            })
            .collect();
        let arg = match &s.programs {
            Some(archive) => archive.len() as u64,
            None => s.config.arg.unwrap_or(u64::from(s.restarts) + 1),
        };
        let cspace_slots = if s.config.mint {
            MINT_CSPACE_SLOTS
        } else if s.programs.is_some() {
            PROGRAMS_CSPACE_SLOTS
        } else {
            0
        };
        let spec = Spec {
            grants: &grants,
            regions: &regions,
            arg,
            exit_notification: Some(shared.events),
            own_cspace: s.config.mint.then_some(OWN_CSPACE_SLOT),
            cspace_slots,
            ..Spec::new(s.image, s.config.cpu_ns, s.config.memory_bytes)
        };
        match spawn::spawn(&mut SysKernel, init::ROOT_BUDGET, slots, &spec) {
            Ok(child) => s.child = Some(child),
            Err(e) => {
                println!("svcmgr: starting {} failed: {e:?}", s.config.name);
                s.badge = 0;
                record_identity(s, shared);
            }
        }
    }
}
