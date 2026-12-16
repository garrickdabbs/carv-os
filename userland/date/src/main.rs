//! `date` (P4.4): asks `timed` for the wall-clock time and prints it, as
//! `date: YYYY-MM-DD HH:MM:SS UTC (unix N)`, then `date: done`. The `date` smoke scenario compares it with the
//! host's clock. On host targets it builds as an empty stub.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(show::main);

#[cfg(target_os = "none")]
mod show {
    use carv_rt::carv_abi::init;
    use carv_rt::{println, sys};
    use carv_rtc::DateTime;

    /// The console endpoint (svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = init::FIRST_FREE + 1;
    /// The `time` endpoint (svcmgr::USES_SLOT).
    const TIME: u64 = init::FIRST_FREE + 6;

    /// Prints the time, or why there is none.
    pub fn main() {
        carv_rt::console::set_console_cap(CONSOLE);
        let mut m = timed::request();
        if let Err(e) = sys::call(TIME, &mut m) {
            println!("date: cannot reach timed: {e:?}");
            return;
        }
        match timed::decode_reply(&m) {
            Ok(s) => match DateTime::from_unix(s) {
                Some(t) => println!("date: {t} (unix {s})"),
                None => println!("date: unix {s}"),
            },
            Err(e) => println!("date: timed failed: {e:?}"),
        }
        println!("date: done");
    }
}
