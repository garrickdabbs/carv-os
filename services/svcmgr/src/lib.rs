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
//! One service per line; `#` starts a comment. The first word names the service's binary in the
//! initrd; the rest are `key=value` settings or flags:
//!
//! | Word | Meaning | Default |
//! |---|---|---|
//! | `memory=<n>[K\|M]` | memory budget in bytes, KiB or MiB | [`DEFAULT_MEMORY_BYTES`] |
//! | `cpu=<n>us\|ms` | CPU time per 10 ms period | [`DEFAULT_CPU_NS`] |
//! | `kill-once` | test hook: kill the service once after it reports ready, to exercise restarts | off |
//!
//! ```text
//! # name  settings
//! cons    memory=4M cpu=1ms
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
/// for every service's budget.
pub const MEMORY_BYTES: u64 = 96 << 20;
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

/// One service from [`CONFIG_FILE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service<'a> {
    /// Binary name in the initrd.
    pub name: &'a str,
    /// Memory budget in bytes.
    pub memory_bytes: u64,
    /// CPU time per period in nanoseconds.
    pub cpu_ns: u64,
    /// Test hook: kill it once after it reports ready.
    pub kill_once: bool,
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
        let mut service = Service {
            name,
            memory_bytes: DEFAULT_MEMORY_BYTES,
            cpu_ns: DEFAULT_CPU_NS,
            kill_once: false,
        };
        for word in words {
            let bad = |reason| ConfigError { line, word, reason };
            match word.split_once('=') {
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
                _ => return Err(bad("unknown setting")),
            }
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
    Ok(services)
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
    fn parses_services_settings_and_comments() {
        let text = "# services\n\ncons memory=4M cpu=1ms  # console\nblkd memory=512K cpu=500us kill-once\nnetd\n";
        let services = parse_config(text).unwrap();
        assert_eq!(
            services,
            vec![
                Service {
                    name: "cons",
                    memory_bytes: 4 << 20,
                    cpu_ns: 1_000_000,
                    kill_once: false
                },
                Service {
                    name: "blkd",
                    memory_bytes: 512 << 10,
                    cpu_ns: 500_000,
                    kill_once: true
                },
                Service {
                    name: "netd",
                    memory_bytes: DEFAULT_MEMORY_BYTES,
                    cpu_ns: DEFAULT_CPU_NS,
                    kill_once: false
                },
            ]
        );
        assert!(parse_config("").unwrap().is_empty());
        assert_eq!(parse_config("x memory=100").unwrap()[0].memory_bytes, 100);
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
}
