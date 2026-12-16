//! `randcheck`, the random number test client (P4.3). It reads [`randcheck::SAMPLE_BYTES`]
//! from `randd` in [`randd::MAX_BYTES`]-sized requests and prints a [`randcheck::Summary`]. The
//! `rand` smoke scenario boots twice and checks that both samples are plausible and differ. On
//! host targets it builds as an empty stub.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(check::main);

#[cfg(target_os = "none")]
mod check {
    use carv_rt::carv_abi::init;
    use carv_rt::{println, sys};
    use randcheck::{SAMPLE_BYTES, Summary};
    use randd::{MAX_BYTES, Status, request, unpack};

    /// The `rand` endpoint (svcmgr::USES_SLOT).
    const RAND: u64 = init::FIRST_FREE + 6;
    /// The console endpoint (svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = init::FIRST_FREE + 1;

    /// Reads the sample and prints its summary.
    pub fn main() {
        carv_rt::console::set_console_cap(CONSOLE);
        let mut sample = [0u8; SAMPLE_BYTES];
        if let Err(e) = read(&mut sample) {
            println!("randcheck: failed: {e:?}");
            return;
        }
        let s = Summary::of(&sample);
        println!(
            "randcheck: {SAMPLE_BYTES} bytes from rand: {} zero, {} distinct values, digest {:016x}",
            s.zero_bytes, s.distinct, s.digest
        );
        if s.plausible(SAMPLE_BYTES) {
            println!("randcheck: sample looks random");
        } else {
            println!("randcheck: sample does NOT look random");
        }
    }

    fn read(sample: &mut [u8]) -> Result<(), Status> {
        for chunk in sample.chunks_mut(MAX_BYTES) {
            let mut m = request(chunk.len());
            sys::call(RAND, &mut m).map_err(|_| Status::BadRequest)?;
            unpack(&m, chunk)?;
        }
        Ok(())
    }
}
