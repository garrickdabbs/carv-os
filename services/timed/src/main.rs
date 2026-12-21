//! `timed`, the CarvOS wall-clock time service (P4.4, uptime P6.7); see the library half (`lib.rs`) for the
//! protocol. On host targets it builds as an empty stub so workspace host checks can include
//! the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(service::main);

#[cfg(target_os = "none")]
mod service {
    use carv_rt::carv_abi::{Message, init};
    use carv_rt::{println, runtime, sys};
    use carv_rtc::{Cmos, DateTime, decode, read_stable};
    use timed::{Status, error, is_request, is_uptime_request, reply, uptime};

    // The CSpace `svcmgr` gives a service (services/svcmgr/src/lib.rs).
    const READY: u64 = init::FIRST_FREE;
    /// The console endpoint (`svcmgr.conf` `console`, svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = init::FIRST_FREE + 1;
    /// Ports 0x70 (register select) and 0x71 (data) (`ports=0x70:2`, svcmgr::PORTS_SLOT).
    const PORTS: u64 = init::FIRST_FREE + 2;
    const ENDPOINT: u64 = init::FIRST_FREE + 5;
    /// Register reads before giving up on a consistent snapshot (an update takes under 2 ms).
    const ATTEMPTS: usize = 10_000;

    /// The CMOS through the IoPort capability.
    struct Ports;

    impl Cmos for Ports {
        fn read(&mut self, register: u8) -> u8 {
            // Bit 7 of the index port is the NMI mask; leave NMIs enabled.
            if sys::io_port_out(PORTS, 0, 1, u64::from(register & 0x7f)).is_err() {
                return 0xff;
            }
            sys::io_port_in(PORTS, 1, 1).map_or(0xff, |v| v as u8)
        }
    }

    fn now() -> Result<DateTime, Status> {
        let raw = read_stable(&mut Ports, ATTEMPTS).ok_or(Status::ClockError)?;
        decode(&raw).ok_or(Status::ClockError)
    }

    /// Reads the clock once to check it, reports ready and serves `time`.
    pub fn main() {
        let run = runtime::start_arg();
        // Whole lines through `cons`: per-byte kernel output from several services interleaves.
        carv_rt::console::set_console_cap(CONSOLE);
        let started = match now() {
            Ok(t) => {
                println!("timed: rtc up (run {run}): {t}");
                t.unix_seconds()
            }
            Err(e) => {
                println!("timed: cannot read the rtc: {e:?}");
                return;
            }
        };
        if let Err(e) = sys::signal(READY) {
            println!("timed: cannot signal svcmgr: {e:?}");
        }
        let mut message = Message::default();
        if let Err(e) = sys::recv(ENDPOINT, &mut message) {
            println!("timed: endpoint failed: {e:?}");
            return;
        }
        loop {
            message = if is_request(&message) {
                match now() {
                    Ok(t) => reply(t.unix_seconds()),
                    Err(status) => error(status),
                }
            } else if is_uptime_request(&message) {
                match now() {
                    Ok(t) => reply(uptime(started, t.unix_seconds())),
                    Err(status) => error(status),
                }
            } else {
                error(Status::BadRequest)
            };
            if let Err(e) = sys::reply_recv(ENDPOINT, &mut message) {
                println!("timed: endpoint failed: {e:?}");
                return;
            }
        }
    }
}
