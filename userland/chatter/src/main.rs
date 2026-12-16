//! `chatter`, a console test client (P3.4). `svcmgr` runs two copies in the `console` smoke
//! scenario, each holding a differently badged capability to the `cons` endpoint at
//! `svcmgr::CONSOLE_SLOT`. Both write [`LINES`] lines at once, in pieces, so a console that mixed
//! clients' bytes would garble them; copy 2 then reads one typed line and echoes it back. The
//! start argument is the copy's number. On host targets it builds as an empty stub so workspace
//! host checks can include the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

/// Lines each copy writes.
pub const LINES: u32 = 30;

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(main);

#[cfg(target_os = "none")]
fn main() {
    use carv_rt::{console, print, println, runtime, sys};

    /// Where `svcmgr` puts a `console` service's endpoint capability (svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = carv_rt::carv_abi::init::FIRST_FREE + 1;

    let me = runtime::start_arg();
    console::set_console_cap(CONSOLE);
    for n in 1..=LINES {
        // Three separate writes per line, with a yield between, so the other copy's writes land
        // in the middle of ours.
        print!("chatter {me}: line {n:02} of {LINES}: ");
        sys::yield_now();
        print!("the quick brown fox jumps over ");
        sys::yield_now();
        println!("the lazy dog ({me}/{n})");
    }
    if me == 2 {
        println!("chatter 2: waiting for a line");
        let mut buf = [0u8; 128];
        match console::read_line(&mut buf) {
            Ok(n) => match core::str::from_utf8(&buf[..n]) {
                Ok(text) => println!("chatter 2: read \"{text}\""),
                Err(_) => println!("chatter 2: read {n} bytes that are not UTF-8"),
            },
            Err(e) => println!("chatter 2: reading failed: {e:?}"),
        }
    }
}
