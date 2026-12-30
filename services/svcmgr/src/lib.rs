//! The pure parts of `svcmgr`, the CarvOS service manager (P3.3): its configuration file and
//! its restart policy, unit-tested on the host. The program itself is `main.rs`.
//!
//! `svcmgr` is started by `init` with a copy of the initrd (`carv-initrd`) mapped at
//! `carv_abi::init::INITRD_BASE` and the initrd's length as its start argument. It reads
//! [`CONFIG_FILE`] from the initrd, starts every service listed there with `carv_rt::spawn` —
//! each on its own child budget, holding only the capabilities `svcmgr` grants it — records the
//! BLAKE3 hash of every binary it runs, and restarts a service whose thread ends (it exited,
//! faulted or was destroyed) up to [`MAX_RESTARTS`] times.
//!
//! # `svcmgr.conf`
//!
//! One service per line; `#` starts a comment. The first word names the service; the rest are
//! `key=value` settings or flags:
//!
//! | Word | Meaning | Default |
//! |---|---|---|
//! | `binary=<file>` | the program in the initrd | the service's name |
//! | `memory=<n>[K\|M]` | memory budget in bytes, KiB or MiB | [`DEFAULT_MEMORY_BYTES`] |
//! | `cpu=<n>us\|ms` | CPU time per 10 ms period | [`DEFAULT_CPU_NS`] |
//! | `arg=<n>` | the start argument (not with `mint`) | the run number (1, 2, … across restarts) |
//! | `console-server` | serves the console: gets the console endpoint unbadged (slot [`CONSOLE_SLOT`]) | off |
//! | `console` | a console client: gets the console endpoint, write-only, badged with a number of its own (slot [`CONSOLE_SLOT`]) | off |
//! | `ports=<base>:<count>` | an IoPort capability (slot [`PORTS_SLOT`]); base in hex with `0x` or decimal | none |
//! | `irq=<gsi>` | an Irq capability for that global system interrupt (slot [`IRQ_SLOT`]) | none |
//! | `pci=<vendor>:<device>[@<n>]` | a PciDevice capability for the `n`-th (from 0) function with that id, ids in hex (slot [`PCI_SLOT`], ADR-0006) | none |
//! | `serves=<name>` | serves the endpoint called `name`: gets it unbadged (slot [`SERVES_SLOT`]) | none |
//! | `uses=<name>[,<name>…]` | a client of those endpoints: gets each, write-only and badged with a number of its own, at slots [`USES_SLOT`] onwards in the order listed (at most [`MAX_USES`]) | none |
//! | `principal=<uid>` | the user the service acts for, recorded in its [`identity`] (`vstore` writes it into every commit the service makes) | 0, the system |
//! | `storage=<n>[K\|M]` | storage its principal may use in `vstore`, in bytes, KiB or MiB; 0 is no limit | 0 |
//! | `mint` | for a `serves=` service that hands out capabilities of its own (`vstore`): its endpoint comes with `GRANT`, it gets a write-only capability to its own CSpace (slot [`OWN_CSPACE_SLOT`], [`MINT_CSPACE_SLOTS`] slots) to mint badged copies, and a read-only capability to the [`identity`] table (slot [`IDENTITY_SLOT`]) | off |
//! | `programs=<file>[,<file>…]` | programs the service may start itself (the shell, P6.3), or other initrd files it reads (`authd`'s `admin-password` in test images, P7.1): `svcmgr` packs those initrd files into an archive of their own (`carv-initrd`), adds [`USES_FILE`], maps it read-only at `carv_abi::init::INITRD_BASE` and passes its length as the start argument (not with `arg=`); the service gets [`PROGRAMS_CSPACE_SLOTS`] slots for its children's capabilities | none |
//! | `delegate` | its console and `uses=` capabilities come with `GRANT`, so it can pass them on to programs it starts (the shell, P6.3) | off |
//! | `control` | with `uses=svc`: it may also stop services through [`SVC`], not only list them (the shell's `kill`, P6.7) | off |
//! | `login` | it may ask a minting server for capabilities that act for any user (`vstore`'s `DERIVE_FOR`): only `authd`, which checks passwords (P7.2) | off |
//! | `restart=no` | leave the service stopped when it ends (for programs that finish) | restart |
//! | `kill-once` | test hook: kill the service once after it reports ready, to exercise restarts | off |
//!
//! Every service also gets, in slot [`READY_SLOT`], a notification it signals once it is ready.
//! Every endpoint a service `uses=` must be one some service `serves=`, except [`SVC`], which
//! `svcmgr` serves itself ([`control`]): `uses=svc` lists the services, and with `control` also
//! stops them. Each run of a client gets
//! a new badge, shared by all its endpoint and console capabilities, so a server never mixes up
//! a dead run's state with its successor's.
//! `svcmgr` records each badged run's principal, storage limit and binary hash in the
//! [`identity`] table before starting it, so a `mint` server can tell who a badge belongs to
//! without trusting the client.
//! Device capabilities are created once, from the IRQ-control capability `init` grants `svcmgr`,
//! and granted afresh to every run of the service.
//!
//! ```text
//! # name  settings
//! cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4
//! blkd    memory=8M cpu=1ms pci=1af4:1042 serves=blk
//! ```

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::vec::Vec;
use core::fmt;

/// The configuration file's name in the initrd.
pub const CONFIG_FILE: &str = "svcmgr.conf";
/// The service manager's own binary in the initrd (started by `init`).
pub const BINARY: &str = "svcmgr";
/// Slots in the CSpace `init` gives `svcmgr`; each running service takes four for its budget,
/// thread, address space and CSpace.
pub const CSPACE_SLOTS: u64 = 256;
/// Memory `init` carves out for `svcmgr`, which pays for its own image, initrd copy and heap and
/// for every service's budget. 224 MiB since P7.2: the initrd carries the shell's coreutils,
/// `svcmgr` holds both the initrd and the shell's program archive, and `authd` pays for a copy of
/// that archive and for a user's session.
pub const MEMORY_BYTES: u64 = 224 << 20;
/// CPU time per 10 ms period `init` carves out for `svcmgr` (services' CPU comes out of it).
pub const CPU_NS: u64 = 6_000_000;
/// Of [`CPU_NS`], what `svcmgr` keeps for itself so it can always run to supervise; services
/// share the rest ([`SERVICES_CPU_NS`]), and a configuration asking for more is refused.
pub const OWN_CPU_NS: u64 = 1_000_000;
/// CPU time per period all services together may reserve.
pub const SERVICES_CPU_NS: u64 = CPU_NS - OWN_CPU_NS;
/// Memory budget of a service that sets none.
pub const DEFAULT_MEMORY_BYTES: u64 = 4 << 20;
/// CPU budget per period of a service that sets none.
pub const DEFAULT_CPU_NS: u64 = 1_000_000;
/// How many times a service is restarted before `svcmgr` gives up on it.
pub const MAX_RESTARTS: u32 = 3;
/// The capability slot (in the service's CSpace) of the notification a service signals once it
/// is ready; `svcmgr` also learns of a service's end through it.
pub const READY_SLOT: u64 = carv_abi::init::FIRST_FREE;
/// The service's console endpoint capability (`console` or `console-server`).
pub const CONSOLE_SLOT: u64 = carv_abi::init::FIRST_FREE + 1;
/// The service's IoPort capability (`ports=`).
pub const PORTS_SLOT: u64 = carv_abi::init::FIRST_FREE + 2;
/// The service's Irq capability (`irq=`).
pub const IRQ_SLOT: u64 = carv_abi::init::FIRST_FREE + 3;
/// The service's PciDevice capability (`pci=`).
pub const PCI_SLOT: u64 = carv_abi::init::FIRST_FREE + 4;
/// The endpoint the service serves (`serves=`).
pub const SERVES_SLOT: u64 = carv_abi::init::FIRST_FREE + 5;
/// The first endpoint the service uses (`uses=`); the rest follow in order.
pub const USES_SLOT: u64 = carv_abi::init::FIRST_FREE + 6;
/// Most endpoints one service may use.
pub const MAX_USES: usize = 4;
/// The endpoint `svcmgr` serves itself ([`control`]): `uses=svc` lists the services (the
/// shell's `ps`), and `control` adds stopping them (`kill`). No service may `serves=` it.
pub const SVC: &str = "svc";
/// The file in a `programs=` archive that names the service's `uses=` endpoints, one per line
/// in slot order (from [`USES_SLOT`]), so the service knows what each capability it may pass on
/// is (the shell's `--grant <name>`, P6.3). Program names cannot contain a `.`, so it never
/// collides with one.
pub const USES_FILE: &str = ".uses";
/// CSpace slots of a service with `programs=`: room for the capabilities of the programs it
/// starts.
pub const PROGRAMS_CSPACE_SLOTS: u64 = 256;
/// The [`identity`] table frame of a `mint` service (read-only).
pub const IDENTITY_SLOT: u64 = carv_abi::init::FIRST_FREE + 10;
/// A `mint` service's write-only capability to its own CSpace.
pub const OWN_CSPACE_SLOT: u64 = carv_abi::init::FIRST_FREE + 11;
/// The first slot a `mint` service may use for itself.
pub const MINT_FIRST_OWN_SLOT: u64 = carv_abi::init::FIRST_FREE + 12;
/// Slots in a `mint` service's CSpace: every capability it mints keeps a slot (ABI v1 cannot
/// delete a single capability), so it gets the largest CSpace there is.
pub const MINT_CSPACE_SLOTS: u64 = carv_abi::cspace::MAX_SLOTS;
/// The slot in `svcmgr`'s own CSpace where `init` puts the IRQ-control capability, from which
/// `svcmgr` creates device capabilities.
pub const DEVICE_CONTROL_SLOT: u64 = carv_abi::init::FIRST_FREE;

/// How a service uses the console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleRole {
    /// No console capability.
    None,
    /// Serves the console.
    Server,
    /// Writes to (and reads from) the console.
    Client,
}

/// One service from [`CONFIG_FILE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service<'a> {
    /// The service's name, used in the log.
    pub name: &'a str,
    /// Binary name in the initrd.
    pub binary: &'a str,
    /// Memory budget in bytes.
    pub memory_bytes: u64,
    /// CPU time per period in nanoseconds.
    pub cpu_ns: u64,
    /// Test hook: kill it once after it reports ready.
    pub kill_once: bool,
    /// Fixed start argument, instead of the run number.
    pub arg: Option<u64>,
    /// Console capability.
    pub console: ConsoleRole,
    /// I/O ports: first port and count.
    pub ports: Option<(u16, u16)>,
    /// Global system interrupt.
    pub irq: Option<u8>,
    /// PCI function: vendor, device and which match (from 0).
    pub pci: Option<PciMatch>,
    /// The endpoint it serves.
    pub serves: Option<&'a str>,
    /// The endpoints it uses, in slot order.
    pub uses: Vec<&'a str>,
    /// Restart when it ends.
    pub restart: bool,
    /// The user it acts for (0 = the system).
    pub principal: u64,
    /// Storage its principal may use in `vstore`, in bytes (0 = no limit).
    pub storage_bytes: u64,
    /// It mints badged copies of the endpoint it serves.
    pub mint: bool,
    /// Initrd files it may start itself (`programs=`).
    pub programs: Vec<&'a str>,
    /// Its console and `uses=` capabilities carry `GRANT` (`delegate`).
    pub delegate: bool,
    /// It may stop services through [`SVC`] (`control`).
    pub control: bool,
    /// It may act for any user it has logged in (`login`).
    pub login: bool,
}

/// Which PCI function a `pci=` setting names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciMatch {
    /// Vendor id.
    pub vendor: u16,
    /// Device id.
    pub device: u16,
    /// Which of the functions with that id, from 0 in enumeration order.
    pub index: u16,
}

impl<'a> Service<'a> {
    /// A service with every setting at its default.
    pub const fn new(name: &'a str) -> Self {
        Self {
            name,
            binary: name,
            memory_bytes: DEFAULT_MEMORY_BYTES,
            cpu_ns: DEFAULT_CPU_NS,
            kill_once: false,
            arg: None,
            console: ConsoleRole::None,
            ports: None,
            irq: None,
            pci: None,
            serves: None,
            uses: Vec::new(),
            restart: true,
            principal: 0,
            storage_bytes: 0,
            mint: false,
            programs: Vec::new(),
            delegate: false,
            control: false,
            login: false,
        }
    }
}

/// A configuration error, with its 1-based line number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigError<'a> {
    /// The offending line.
    pub line: usize,
    /// The offending word.
    pub word: &'a str,
    /// What is wrong with it.
    pub reason: &'static str,
}

impl fmt::Display for ConfigError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{CONFIG_FILE} line {}: `{}`: {}",
            self.line, self.word, self.reason
        )
    }
}

/// Parses [`CONFIG_FILE`].
pub fn parse_config(text: &str) -> Result<Vec<Service<'_>>, ConfigError<'_>> {
    let mut services: Vec<Service<'_>> = Vec::new();
    let mut reserved = 0;
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let content = raw.split('#').next().unwrap_or("");
        let mut words = content.split_whitespace();
        let Some(name) = words.next() else {
            continue;
        };
        if services.iter().any(|s| s.name == name) {
            return Err(ConfigError {
                line,
                word: name,
                reason: "service listed twice",
            });
        }
        let mut service = Service::new(name);
        for word in words {
            let bad = |reason| ConfigError { line, word, reason };
            match word.split_once('=') {
                Some(("binary", v)) if !v.is_empty() => service.binary = v,
                Some(("arg", v)) => service.arg = Some(parse_number(v).ok_or(bad("bad number"))?),
                Some(("restart", "no")) => service.restart = false,
                Some(("ports", v)) => {
                    let (base, count) = v.split_once(':').ok_or(bad("want <base>:<count>"))?;
                    let base = parse_number(base).and_then(|b| u16::try_from(b).ok());
                    let count = parse_number(count).and_then(|c| u16::try_from(c).ok());
                    match (base, count) {
                        (Some(b), Some(c)) if c > 0 => service.ports = Some((b, c)),
                        _ => return Err(bad("bad port range")),
                    }
                }
                Some(("pci", v)) => {
                    service.pci =
                        Some(parse_pci(v).ok_or(bad("want <vendor>:<device>[@<n>] in hex"))?);
                }
                Some(("serves", v)) => {
                    if !is_name(v) {
                        return Err(bad("bad endpoint name"));
                    }
                    if v == SVC {
                        return Err(bad("svcmgr serves this endpoint itself"));
                    }
                    if service.serves.is_some() {
                        return Err(bad("a service serves one endpoint"));
                    }
                    service.serves = Some(v);
                }
                Some(("uses", v)) => {
                    for name in v.split(',') {
                        if !is_name(name) {
                            return Err(bad("bad endpoint name"));
                        }
                        if service.uses.contains(&name) {
                            return Err(bad("endpoint used twice"));
                        }
                        service.uses.push(name);
                    }
                    if service.uses.len() > MAX_USES {
                        return Err(bad("too many endpoints"));
                    }
                }
                Some(("irq", v)) => {
                    let gsi = parse_number(v).and_then(|g| u8::try_from(g).ok());
                    service.irq = Some(gsi.ok_or(bad("bad interrupt number"))?);
                }
                None if word == "console" || word == "console-server" => {
                    if service.console != ConsoleRole::None {
                        return Err(bad("console role given twice"));
                    }
                    service.console = if word == "console" {
                        ConsoleRole::Client
                    } else {
                        ConsoleRole::Server
                    };
                }
                Some(("memory", v)) => {
                    service.memory_bytes = parse_size(v).ok_or(bad("bad memory size"))?;
                }
                Some(("cpu", v)) => {
                    service.cpu_ns = parse_cpu(v).ok_or(bad("bad CPU time"))?;
                    if service.cpu_ns == 0 || service.cpu_ns > SERVICES_CPU_NS {
                        return Err(bad(
                            "CPU time must be above 0 and within what services share",
                        ));
                    }
                }
                None if word == "kill-once" => service.kill_once = true,
                None if word == "mint" => service.mint = true,
                None if word == "delegate" => service.delegate = true,
                None if word == "control" => service.control = true,
                None if word == "login" => service.login = true,
                Some(("programs", v)) => {
                    for file in v.split(',') {
                        if !is_name(file) {
                            return Err(bad("bad program name"));
                        }
                        if service.programs.contains(&file) {
                            return Err(bad("program listed twice"));
                        }
                        service.programs.push(file);
                    }
                }
                Some(("principal", v)) => {
                    service.principal = parse_number(v).ok_or(bad("bad uid"))?;
                }
                Some(("storage", v)) => {
                    service.storage_bytes = parse_size(v).ok_or(bad("bad storage size"))?;
                }
                _ => return Err(bad("unknown setting")),
            }
        }
        if service.mint && service.serves.is_none() {
            return Err(ConfigError {
                line,
                word: "mint",
                reason: "only a service that serves an endpoint can mint",
            });
        }
        if service.mint && service.arg.is_some() {
            // A minting service puts the run number in every badge it mints, so a fixed
            // argument would let a restarted service reissue the badges of its last run.
            return Err(ConfigError {
                line,
                word: "mint",
                reason: "a mint service needs the run number as its argument, not arg=",
            });
        }
        if !service.programs.is_empty() && (service.arg.is_some() || service.mint) {
            // Its start argument is the length of its program archive.
            return Err(ConfigError {
                line,
                word: "programs",
                reason: "a service with programs= gets its archive's length as its argument",
            });
        }
        if service.control && !service.uses.contains(&SVC) {
            return Err(ConfigError {
                line,
                word: "control",
                reason: "control stops services through svc: it needs uses=svc",
            });
        }
        if service.login && service.uses.is_empty() {
            return Err(ConfigError {
                line,
                word: "login",
                reason: "login acts for users at the servers it uses: it needs uses=",
            });
        }
        reserved += service.cpu_ns;
        if reserved > SERVICES_CPU_NS {
            return Err(ConfigError {
                line,
                word: name,
                reason: "services' CPU times add up to more than svcmgr can give (5 ms per period)",
            });
        }
        services.push(service);
    }
    let servers = services
        .iter()
        .filter(|s| s.console == ConsoleRole::Server)
        .count();
    if servers > 1 {
        return Err(ConfigError {
            line: 0,
            word: "console-server",
            reason: "only one service can serve the console",
        });
    }
    if services.len() > identity::ENTRIES && services.iter().any(|s| s.mint) {
        // A service past the table's end would have no identity, and every request it made
        // of a minting service would be refused.
        return Err(ConfigError {
            line: 0,
            word: "mint",
            reason: "a mint service needs every service in the identity table (64 at most)",
        });
    }
    for (i, s) in services.iter().enumerate() {
        if let Some(name) = s.serves
            && services[..i].iter().any(|o| o.serves == Some(name))
        {
            return Err(ConfigError {
                line: 0,
                word: name,
                reason: "two services serve this endpoint",
            });
        }
        for name in &s.uses {
            if *name != SVC && !services.iter().any(|o| o.serves == Some(name)) {
                return Err(ConfigError {
                    line: 0,
                    word: name,
                    reason: "no service serves this endpoint",
                });
            }
        }
    }
    Ok(services)
}

/// Endpoint names: 1 to 16 ASCII letters, digits, `-` or `_`.
fn is_name(v: &str) -> bool {
    (1..=16).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_pci(v: &str) -> Option<PciMatch> {
    let (id, index) = match v.split_once('@') {
        Some((id, n)) => (id, n.parse().ok()?),
        None => (v, 0),
    };
    let (vendor, device) = id.split_once(':')?;
    Some(PciMatch {
        vendor: u16::from_str_radix(vendor, 16).ok()?,
        device: u16::from_str_radix(device, 16).ok()?,
        index,
    })
}

/// Whether any service uses [`SVC`], so `svcmgr` must serve it.
pub fn serves_svc(services: &[Service<'_>]) -> bool {
    services.iter().any(|s| s.uses.contains(&SVC))
}

/// The endpoints the services serve, each once, in the order first served.
pub fn served<'a>(services: &[Service<'a>]) -> Vec<&'a str> {
    services.iter().filter_map(|s| s.serves).collect()
}

fn parse_number(v: &str) -> Option<u64> {
    match v.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => v.parse().ok(),
    }
}

fn parse_size(v: &str) -> Option<u64> {
    let (digits, unit) = match v.as_bytes().last()? {
        b'K' => (&v[..v.len() - 1], 1 << 10),
        b'M' => (&v[..v.len() - 1], 1 << 20),
        _ => (v, 1),
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

fn parse_cpu(v: &str) -> Option<u64> {
    let (digits, unit) = if let Some(d) = v.strip_suffix("us") {
        (d, 1_000)
    } else {
        (v.strip_suffix("ms")?, 1_000_000)
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

/// The identity table: who each badge `svcmgr` hands out belongs to.
///
/// One 4 KiB Frame, written only by `svcmgr` and mapped read-only by every `mint` service.
/// Entry `i` ([`ENTRY_BYTES`](identity::ENTRY_BYTES) bytes at `i * ENTRY_BYTES`) describes the
/// current run of the `i`-th service of [`CONFIG_FILE`]: before starting a run with a badge,
/// `svcmgr` writes the entry with the badge word zeroed, then the badge word last, so a reader
/// that finds a badge also finds the rest of its entry. Badge 0 marks an empty entry (a service whose run has no badge).
///
/// | Bytes | Field |
/// |---|---|
/// | 0..8 | badge |
/// | 8..16 | principal (uid) |
/// | 16..20 | budget id: the service's index in [`CONFIG_FILE`] plus 1, the same across restarts |
/// | 20..24 | flags: [`LOGIN`](identity::LOGIN) (P7.2) |
/// | 24..32 | storage limit in bytes (0 = none) |
/// | 32..64 | BLAKE3 of the binary |
///
/// All integers are little-endian.
pub mod identity {
    /// Bytes of the table.
    pub const TABLE_BYTES: usize = 4096;
    /// Bytes of one entry.
    pub const ENTRY_BYTES: usize = 64;
    /// Entries in the table: services past this many get none.
    pub const ENTRIES: usize = TABLE_BYTES / ENTRY_BYTES;

    /// Flag: the run may act for any user (`login` in [`CONFIG_FILE`](super::CONFIG_FILE)).
    pub const LOGIN: u32 = 1;

    /// One badge's identity.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Identity {
        /// The badge on the run's endpoint and console capabilities (nonzero).
        pub badge: u64,
        /// The user it acts for.
        pub principal: u64,
        /// The budget its storage is charged to (at most 32 bits).
        pub budget: u64,
        /// It may ask for capabilities that act for any user ([`LOGIN`]).
        pub login: bool,
        /// Storage its principal may use, in bytes (0 = no limit).
        pub storage_bytes: u64,
        /// BLAKE3 of the program's binary, as `svcmgr` verified it.
        pub program: [u8; 32],
    }

    impl Identity {
        /// The entry's bytes.
        pub fn encode(&self) -> [u8; ENTRY_BYTES] {
            let mut out = [0; ENTRY_BYTES];
            let flags = if self.login { LOGIN } else { 0 };
            let budget = (self.budget & u64::from(u32::MAX)) | u64::from(flags) << 32;
            for (i, w) in [self.badge, self.principal, budget, self.storage_bytes]
                .into_iter()
                .enumerate()
            {
                out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
            }
            out[32..].copy_from_slice(&self.program);
            out
        }

        /// Decodes an entry; `None` for an empty one.
        pub fn decode(bytes: &[u8; ENTRY_BYTES]) -> Option<Self> {
            let word = |i: usize| {
                let mut w = [0; 8];
                w.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
                u64::from_le_bytes(w)
            };
            let mut program = [0; 32];
            program.copy_from_slice(&bytes[32..]);
            let id = Self {
                badge: word(0),
                principal: word(1),
                budget: word(2) & u64::from(u32::MAX),
                login: (word(2) >> 32) as u32 & LOGIN != 0,
                storage_bytes: word(3),
                program,
            };
            (id.badge != 0).then_some(id)
        }
    }

    /// The identity of `badge` in a copy of the table; `None` for badge 0 or an unknown badge.
    pub fn lookup(table: &[u8; TABLE_BYTES], badge: u64) -> Option<Identity> {
        if badge == 0 {
            return None;
        }
        table
            .as_chunks::<ENTRY_BYTES>()
            .0
            .iter()
            .filter_map(Identity::decode)
            .find(|id| id.badge == badge)
    }
}

/// The [`SVC`] protocol: what a client of `svcmgr` may ask about the services (P6.7).
///
/// | Request | Words | Reply |
/// |---|---|---|
/// | [`LIST`](control::LIST) | index | [`OK`](control::OK): the number of services, then, for an index below it, the service's name (two words, [`pack_name`](control::pack_name)), its run, state and CPU ([`Row::encode`](control::Row::encode)), memory in use and memory limit |
/// | [`KILL`](control::KILL) | name (two words) | [`OK`](control::OK) once `svcmgr` has queued the stop, or [`ERROR`](control::ERROR) with a [`Status`](control::Status) |
///
/// `KILL` destroys the service's thread, so it ends as if it had faulted and `svcmgr`'s restart
/// policy applies: a service with `restart` comes back with a new run (up to
/// [`MAX_RESTARTS`]). Only the current run of a service configured with
/// `control` may ask ([`may_kill`](control::may_kill)); `svcmgr` tells callers apart by the badge
/// on their `svc` capability, which is new for every run.
pub mod control {
    use alloc::string::String;
    use carv_abi::{Message, MessageInfo};

    /// Request: one service's row (word 0: its index).
    pub const LIST: u64 = 1;
    /// Request: stop a service (words 0 and 1: its name).
    pub const KILL: u64 = 2;
    /// Reply: done.
    pub const OK: u64 = 0x100;
    /// Reply: failed; word 0 is a [`Status`].
    pub const ERROR: u64 = 0x101;

    /// Why a request failed.
    #[repr(u64)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Status {
        /// Unknown label or unexpected words.
        BadRequest = 1,
        /// No service has that name.
        NoSuchService = 2,
        /// The caller's service is not configured with `control`.
        NotPermitted = 3,
        /// The service is not running.
        NotRunning = 4,
    }

    impl Status {
        /// The status for a code, if it is one.
        pub const fn from_raw(raw: u64) -> Option<Self> {
            Some(match raw {
                1 => Self::BadRequest,
                2 => Self::NoSuchService,
                3 => Self::NotPermitted,
                4 => Self::NotRunning,
                _ => return None,
            })
        }

        /// What it means, for a message.
        pub const fn text(self) -> &'static str {
            match self {
                Self::BadRequest => "bad request",
                Self::NoSuchService => "no such service",
                Self::NotPermitted => "not permitted (the shell's service needs `control`)",
                Self::NotRunning => "not running",
            }
        }
    }

    /// Where a service is in its life.
    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum State {
        /// A run is going.
        Running = 1,
        /// Its last run ended and is not reclaimed yet.
        Ending = 2,
        /// It ended and is not restarted (`restart=no`).
        Done = 3,
        /// It could not be started, or was restarted too often and given up on.
        Failed = 4,
    }

    impl State {
        /// The state for a code, if it is one.
        pub const fn from_raw(raw: u8) -> Option<Self> {
            Some(match raw {
                1 => Self::Running,
                2 => Self::Ending,
                3 => Self::Done,
                4 => Self::Failed,
                _ => return None,
            })
        }

        /// Its name, as `ps` shows it.
        pub const fn name(self) -> &'static str {
            match self {
                Self::Running => "running",
                Self::Ending => "ending",
                Self::Done => "done",
                Self::Failed => "failed",
            }
        }
    }

    /// One service, as [`LIST`] reports it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Row {
        /// Its name in `svcmgr.conf` (at most 16 bytes).
        pub name: String,
        /// Its current or last run, from 1.
        pub run: u32,
        /// Where it is in its life.
        pub state: State,
        /// CPU time it may use per 10 ms period, in nanoseconds (kept to whole microseconds).
        pub cpu_ns: u64,
        /// Memory its current run's budget holds, in bytes (0 when no run is going).
        pub memory_used: u64,
        /// Its memory budget, in bytes.
        pub memory_limit: u64,
    }

    impl Row {
        /// The [`OK`] reply to `LIST` for this row, `total` services in all.
        pub fn encode(&self, total: u64) -> Message {
            let [lo, hi] = pack_name(&self.name);
            let status = u64::from(self.run & 0xffff)
                | (self.state as u64) << 16
                | (self.cpu_ns / 1000).min(u64::from(u32::MAX)) << 32;
            message(
                OK,
                &[total, lo, hi, status, self.memory_used, self.memory_limit],
            )
        }
    }

    /// The [`OK`] reply to `LIST` for an index past the last service.
    pub fn end(total: u64) -> Message {
        message(OK, &[total])
    }

    /// A message with `label` and `words`.
    pub fn message(label: u64, words: &[u64]) -> Message {
        let mut m = Message {
            label,
            ..Message::default()
        };
        m.words[..words.len()].copy_from_slice(words);
        m.info = MessageInfo::new(words.len(), 0).expect("at most six words");
        m
    }

    /// A [`LIST`] request for the service at `index`.
    pub fn list(index: u64) -> Message {
        message(LIST, &[index])
    }

    /// A [`KILL`] request for the service called `name`.
    pub fn kill(name: &str) -> Message {
        message(KILL, &pack_name(name))
    }

    /// An [`ERROR`] reply.
    pub fn error(status: Status) -> Message {
        message(ERROR, &[status as u64])
    }

    /// A request, as the server sees it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Request {
        /// [`LIST`] for this index.
        List(u64),
        /// [`KILL`] for this name.
        Kill(String),
    }

    /// The request a message carries, or `None` for a bad one.
    pub fn parse(m: &Message) -> Option<Request> {
        if m.info.caps() != 0 {
            return None;
        }
        match (m.label, m.info.words()) {
            (LIST, 1) => Some(Request::List(m.words[0])),
            (KILL, 2) => unpack_name([m.words[0], m.words[1]]).map(Request::Kill),
            _ => None,
        }
    }

    /// What a `LIST` reply says: the number of services and, for an index below it, its row.
    pub fn decode_list(m: &Message) -> Result<(u64, Option<Row>), Status> {
        match (m.label, m.info.words()) {
            (OK, 1) => Ok((m.words[0], None)),
            (OK, 6) => {
                let status = m.words[3];
                let row = Row {
                    name: unpack_name([m.words[1], m.words[2]]).ok_or(Status::BadRequest)?,
                    run: (status & 0xffff) as u32,
                    state: State::from_raw((status >> 16) as u8).ok_or(Status::BadRequest)?,
                    cpu_ns: (status >> 32) * 1000,
                    memory_used: m.words[4],
                    memory_limit: m.words[5],
                };
                Ok((m.words[0], Some(row)))
            }
            _ => Err(failure(m)),
        }
    }

    /// What a `KILL` reply says.
    pub fn decode_kill(m: &Message) -> Result<(), Status> {
        match (m.label, m.info.words()) {
            (OK, 0) => Ok(()),
            _ => Err(failure(m)),
        }
    }

    fn failure(m: &Message) -> Status {
        match m.label {
            ERROR => Status::from_raw(m.words[0]).unwrap_or(Status::BadRequest),
            _ => Status::BadRequest,
        }
    }

    /// A name of up to 16 bytes in two little-endian words, zero-padded (longer names are cut).
    pub fn pack_name(name: &str) -> [u64; 2] {
        let mut bytes = [0u8; 16];
        let n = name.len().min(16);
        bytes[..n].copy_from_slice(&name.as_bytes()[..n]);
        let word = |i: usize| {
            let mut w = [0; 8];
            w.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
            u64::from_le_bytes(w)
        };
        [word(0), word(1)]
    }

    /// The name [`pack_name`] packed, or `None` if it is empty, not UTF-8 or has a zero byte
    /// before its last.
    pub fn unpack_name(words: [u64; 2]) -> Option<String> {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&words[0].to_le_bytes());
        bytes[8..].copy_from_slice(&words[1].to_le_bytes());
        let len = bytes.iter().position(|&b| b == 0).unwrap_or(16);
        if len == 0 || bytes[len..].iter().any(|&b| b != 0) {
            return None;
        }
        core::str::from_utf8(&bytes[..len]).ok().map(String::from)
    }

    /// Whether the run whose `svc` capability carries `badge` may stop services: it must be the
    /// current run (a nonzero badge `svcmgr` gave it) of a service configured with `control`.
    /// `runs` holds each service's current badge (0 when no run is going) and `control` flag.
    pub fn may_kill(runs: impl IntoIterator<Item = (u64, bool)>, badge: u64) -> bool {
        badge != 0 && runs.into_iter().any(|(b, control)| b == badge && control)
    }
}

/// The identity entry for a run of `service`, the `index`-th service of [`CONFIG_FILE`], with
/// `badge` and binary hash `program`.
pub fn identity_of(
    service: &Service<'_>,
    index: usize,
    badge: u64,
    program: [u8; 32],
) -> identity::Identity {
    identity::Identity {
        badge,
        principal: service.principal,
        budget: index as u64 + 1,
        login: service.login,
        storage_bytes: service.storage_bytes,
        program,
    }
}

/// The length of the `programs=` archive a service with start argument `arg` was given, or
/// `None` if it has none and `arg` is its run number (for a service that works either way). The
/// two cannot be confused: runs count up to [`MAX_RESTARTS`] + 1, and an archive, which always
/// holds [`USES_FILE`], is longer than that.
pub const fn archive_len(arg: u64) -> Option<u64> {
    if arg > MAX_RESTARTS as u64 + 1 && arg <= carv_abi::init::INITRD_MAX_BYTES {
        Some(arg)
    } else {
        None
    }
}

/// What to do about a service whose thread ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Start it again; this is restart number `n` (1-based).
    Restart(u32),
    /// It has been restarted [`MAX_RESTARTS`] times already: leave it stopped.
    GiveUp,
}

/// The restart policy: a service that ended after `restarts` earlier restarts.
pub const fn decide(restarts: u32) -> Decision {
    if restarts < MAX_RESTARTS {
        Decision::Restart(restarts + 1)
    } else {
        Decision::GiveUp
    }
}

/// Words for a [`carv_abi::thread_exit`] reason in the log.
pub const fn exit_reason(exit: u64) -> &'static str {
    match exit {
        carv_abi::thread_exit::FAULTED => "faulted",
        carv_abi::thread_exit::DESTROYED => "was destroyed",
        _ => "ended",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    #[test]
    fn svc_is_served_by_svcmgr_and_control_needs_it() {
        let ok = parse_config("cons console-server\nsh console uses=svc control\n").unwrap();
        assert!(ok[1].control);
        assert!(serves_svc(&ok));
        assert!(!serves_svc(&parse_config("cons console-server\n").unwrap()));
        assert!(svcmgr_svc_refused("x serves=svc\n"));
        assert!(svcmgr_svc_refused("sh control\n"));
        assert!(svcmgr_svc_refused("t serves=time\nsh uses=time control\n"));
    }

    fn svcmgr_svc_refused(text: &str) -> bool {
        parse_config(text).is_err()
    }

    #[test]
    fn control_messages_round_trip() {
        use control::*;
        for name in ["a", "cons", "sixteen-letters!"] {
            assert_eq!(unpack_name(pack_name(name)).as_deref(), Some(name));
        }
        assert_eq!(unpack_name([0, 0]), None);
        assert_eq!(unpack_name([0x61, 0x61]), None, "zero byte before the end");
        let row = Row {
            name: "vstore".into(),
            run: 2,
            state: State::Running,
            cpu_ns: 500_000,
            memory_used: 123 << 10,
            memory_limit: 16 << 20,
        };
        assert_eq!(decode_list(&row.encode(5)), Ok((5, Some(row))));
        assert_eq!(decode_list(&end(5)), Ok((5, None)));
        assert_eq!(
            decode_list(&error(Status::BadRequest)),
            Err(Status::BadRequest)
        );
        assert_eq!(parse(&list(3)), Some(Request::List(3)));
        assert_eq!(parse(&kill("cons")), Some(Request::Kill("cons".into())));
        assert_eq!(parse(&message(KILL, &[0, 0])), None);
        assert_eq!(parse(&message(LIST, &[])), None);
        assert_eq!(decode_kill(&message(OK, &[])), Ok(()));
        assert_eq!(
            decode_kill(&error(Status::NotPermitted)),
            Err(Status::NotPermitted)
        );
        for raw in 1..=4 {
            assert_eq!(Status::from_raw(raw).map(|s| s as u64), Some(raw));
            assert_eq!(State::from_raw(raw as u8).map(|s| s as u64), Some(raw));
        }
    }

    #[test]
    fn only_a_current_control_run_may_kill() {
        let runs = [(7, true), (8, false), (0, true)];
        assert!(control::may_kill(runs, 7));
        assert!(!control::may_kill(runs, 8));
        assert!(!control::may_kill(runs, 0), "badge 0 is no run");
        assert!(!control::may_kill(runs, 9));
    }

    #[test]
    fn parses_services_settings_and_comments() {
        let text = "# services\n\ncons memory=4M cpu=1ms  # console\nblkd memory=512K cpu=500us kill-once\nnetd\n";
        let services = parse_config(text).unwrap();
        assert_eq!(
            services,
            vec![
                Service {
                    memory_bytes: 4 << 20,
                    cpu_ns: 1_000_000,
                    ..Service::new("cons")
                },
                Service {
                    memory_bytes: 512 << 10,
                    cpu_ns: 500_000,
                    kill_once: true,
                    ..Service::new("blkd")
                },
                Service::new("netd"),
            ]
        );
        assert!(parse_config("").unwrap().is_empty());
        assert_eq!(parse_config("x memory=100").unwrap()[0].memory_bytes, 100);
    }

    #[test]
    fn parses_console_device_and_lifecycle_settings() {
        let text = "cons console-server ports=0x3f8:8 irq=4\nchat1 binary=chatter arg=1 console restart=no\n";
        let services = parse_config(text).unwrap();
        assert_eq!(
            services[0],
            Service {
                console: ConsoleRole::Server,
                ports: Some((0x3f8, 8)),
                irq: Some(4),
                ..Service::new("cons")
            }
        );
        assert_eq!(
            services[1],
            Service {
                binary: "chatter",
                arg: Some(1),
                console: ConsoleRole::Client,
                restart: false,
                ..Service::new("chat1")
            }
        );
        let reason = |t| parse_config(t).unwrap_err().reason;
        assert_eq!(reason("a ports=0x3f8"), "want <base>:<count>");
        assert_eq!(reason("a ports=0x10000:1"), "bad port range");
        assert_eq!(reason("a ports=8:0"), "bad port range");
        assert_eq!(reason("a irq=256"), "bad interrupt number");
        assert_eq!(
            reason("a console console-server"),
            "console role given twice"
        );
        assert_eq!(reason("a restart=sometimes"), "unknown setting");
        assert_eq!(reason("a binary="), "unknown setting");
        assert_eq!(
            reason("a console-server\nb console-server"),
            "only one service can serve the console"
        );
    }

    #[test]
    fn parses_identity_and_minting_settings() {
        let text = "vstore serves=vstore mint\ncheck uses=vstore principal=1000 storage=64K\n";
        let services = parse_config(text).unwrap();
        assert!(services[0].mint);
        assert_eq!(services[0].principal, 0, "the system by default");
        assert_eq!(services[1].principal, 1000);
        assert_eq!(services[1].storage_bytes, 64 << 10);
        let reason = |t| parse_config(t).unwrap_err().reason;
        assert_eq!(
            reason("a mint"),
            "only a service that serves an endpoint can mint"
        );
        assert_eq!(
            reason("a serves=a mint arg=3"),
            "a mint service needs the run number as its argument, not arg="
        );
        let many: std::string::String = (0..identity::ENTRIES)
            .map(|i| std::format!("s{i} cpu=1us\n"))
            .collect();
        assert_eq!(parse_config(&many).unwrap().len(), identity::ENTRIES);
        let with_minter = std::format!("{many}m serves=m mint cpu=1us\n");
        assert_eq!(
            reason(&with_minter),
            "a mint service needs every service in the identity table (64 at most)"
        );
        assert_eq!(reason("a principal=alice"), "bad uid");
        assert_eq!(reason("a storage=1G"), "bad storage size");
    }

    #[test]
    fn identities_round_trip_and_are_found_by_badge() {
        let config = parse_config("a\nb principal=7 storage=1M\n").unwrap();
        let id = identity_of(&config[1], 1, 42, [9; 32]);
        assert_eq!(
            id,
            identity::Identity {
                badge: 42,
                principal: 7,
                budget: 2,
                login: false,
                storage_bytes: 1 << 20,
                program: [9; 32],
            }
        );
        assert_eq!(identity::Identity::decode(&id.encode()), Some(id));
        let authd = parse_config("s serves=vstore\na uses=vstore login\n").unwrap();
        let login = identity_of(&authd[1], 1, 43, [9; 32]);
        assert!(login.login && !identity_of(&authd[0], 0, 44, [9; 32]).login);
        assert_eq!(identity::Identity::decode(&login.encode()), Some(login));
        assert!(parse_config("a login\n").is_err());
        assert_eq!(
            identity::Identity::decode(&[0; identity::ENTRY_BYTES]),
            None,
            "badge 0 is an empty entry"
        );
        let mut table = [0u8; identity::TABLE_BYTES];
        let at = 5 * identity::ENTRY_BYTES;
        table[at..at + identity::ENTRY_BYTES].copy_from_slice(&id.encode());
        assert_eq!(identity::lookup(&table, 42), Some(id));
        assert_eq!(identity::lookup(&table, 43), None);
        assert_eq!(identity::lookup(&table, 0), None);
    }

    #[test]
    fn parses_pci_functions_and_named_endpoints() {
        let text = "blkd pci=1af4:1042 serves=blk\nnetd pci=1af4:1041@1 serves=net uses=blk\nchk restart=no uses=blk,net\n";
        let services = parse_config(text).unwrap();
        assert_eq!(
            services[0].pci,
            Some(PciMatch {
                vendor: 0x1af4,
                device: 0x1042,
                index: 0
            })
        );
        assert_eq!(services[0].serves, Some("blk"));
        assert_eq!(services[1].pci.unwrap().index, 1);
        assert_eq!(services[2].uses, vec!["blk", "net"]);
        assert_eq!(served(&services), vec!["blk", "net"]);
        let reason = |t| parse_config(t).unwrap_err().reason;
        assert_eq!(reason("a pci=1af4"), "want <vendor>:<device>[@<n>] in hex");
        assert_eq!(
            reason("a pci=1af4:xyz"),
            "want <vendor>:<device>[@<n>] in hex"
        );
        assert_eq!(
            reason("a pci=1af4:1042@-1"),
            "want <vendor>:<device>[@<n>] in hex"
        );
        assert_eq!(reason("a uses=blk"), "no service serves this endpoint");
        assert_eq!(
            reason("a serves=blk\nb serves=blk"),
            "two services serve this endpoint"
        );
        assert_eq!(
            reason("a serves=x serves=y"),
            "a service serves one endpoint"
        );
        assert_eq!(reason("a serves="), "bad endpoint name");
        assert_eq!(reason("a serves=no/slash"), "bad endpoint name");
        assert_eq!(reason("a serves=x uses=x,x"), "endpoint used twice");
        assert_eq!(reason("a serves=x uses=x uses=x"), "endpoint used twice");
        assert_eq!(
            reason("a serves=a\nb serves=b\nc serves=c\nd serves=d\ne serves=e uses=a,b,c,d,e"),
            "too many endpoints"
        );
        assert!(
            parse_config("a serves=a uses=a").is_ok(),
            "a server may call itself"
        );
    }

    #[test]
    fn reports_the_line_and_word_of_an_error() {
        let e = parse_config("cons\nblkd colour=blue\n").unwrap_err();
        assert_eq!(
            (e.line, e.word, e.reason),
            (2, "colour=blue", "unknown setting")
        );
        assert_eq!(
            std::format!("{e}"),
            "svcmgr.conf line 2: `colour=blue`: unknown setting"
        );
        assert_eq!(
            parse_config("a memory=4G").unwrap_err().reason,
            "bad memory size"
        );
        assert_eq!(
            parse_config("a memory=").unwrap_err().reason,
            "bad memory size"
        );
        assert_eq!(parse_config("a cpu=5").unwrap_err().reason, "bad CPU time");
        assert_eq!(parse_config("a cpu=0ms").unwrap_err().line, 1);
        assert_eq!(
            parse_config("a cpu=7ms").unwrap_err().line,
            1,
            "above svcmgr's own"
        );
        assert_eq!(
            parse_config("a cpu=6ms").unwrap_err().word,
            "cpu=6ms",
            "would leave svcmgr no CPU to supervise with"
        );
        assert!(parse_config("a cpu=5ms").is_ok());
        let e = parse_config("a cpu=2ms\nb cpu=2ms\nc cpu=2ms\n").unwrap_err();
        assert_eq!(
            (e.line, e.word),
            (3, "c"),
            "together they leave svcmgr no CPU"
        );
        assert_eq!(
            parse_config("a\na").unwrap_err().reason,
            "service listed twice"
        );
        assert!(parse_config("a memory=99999999999999999999M").is_err());
    }

    #[test]
    fn restarts_up_to_the_limit_then_gives_up() {
        assert_eq!(decide(0), Decision::Restart(1));
        assert_eq!(decide(MAX_RESTARTS - 1), Decision::Restart(MAX_RESTARTS));
        assert_eq!(decide(MAX_RESTARTS), Decision::GiveUp);
        assert_eq!(exit_reason(carv_abi::thread_exit::FAULTED), "faulted");
        assert_eq!(
            exit_reason(carv_abi::thread_exit::DESTROYED),
            "was destroyed"
        );
    }

    #[test]
    fn run_numbers_are_told_from_archive_lengths() {
        for run in 0..=u64::from(MAX_RESTARTS) + 1 {
            assert_eq!(archive_len(run), None);
        }
        let smallest = carv_initrd::build(&[(USES_FILE, b"")]).unwrap().len() as u64;
        assert_eq!(archive_len(smallest), Some(smallest));
        let max = carv_abi::init::INITRD_MAX_BYTES;
        assert_eq!(archive_len(max), Some(max));
        assert_eq!(archive_len(max + 1), None);
    }

    #[test]
    fn programs_and_delegate_are_parsed_and_checked() {
        let s = parse_config("sh console delegate programs=echo,ls\n").unwrap();
        assert_eq!(s[0].programs, vec!["echo", "ls"]);
        assert!(s[0].delegate);
        assert!(!parse_config("x\n").unwrap()[0].delegate);
        let err = |text| parse_config(text).unwrap_err().reason;
        assert_eq!(err("sh programs=echo,echo\n"), "program listed twice");
        assert_eq!(err("sh programs=a/b\n"), "bad program name");
        assert_eq!(err("sh programs=\n"), "bad program name");
        assert_eq!(
            err("sh programs=echo arg=3\n"),
            "a service with programs= gets its archive's length as its argument"
        );
    }
}
