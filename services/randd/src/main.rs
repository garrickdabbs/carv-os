//! `randd`, the CarvOS random number service (P4.3); see the library half (`lib.rs`) for the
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
    use carv_virtio::CarvHal;
    use carv_virtio::virtio_drivers::device::rng::VirtIORng;
    use carv_virtio::virtio_drivers::transport::pci::PciTransport;
    use randd::{MAX_BYTES, Status, decode_request, error, reply_with};

    // The CSpace `svcmgr` gives a service (services/svcmgr/src/lib.rs).
    const READY: u64 = init::FIRST_FREE;
    /// The console endpoint (`svcmgr.conf` `console`, svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = init::FIRST_FREE + 1;
    const PCI: u64 = init::FIRST_FREE + 4;
    const ENDPOINT: u64 = init::FIRST_FREE + 5;
    /// Reads in a row that may return no bytes before a request fails.
    const ATTEMPTS: usize = 16;

    type Rng = VirtIORng<CarvHal, PciTransport>;

    /// Opens the device, reports ready and serves `rand` until the endpoint fails.
    pub fn main() {
        let run = runtime::start_arg();
        // Whole lines through `cons`: per-byte kernel output from several services interleaves.
        carv_rt::console::set_console_cap(CONSOLE);
        let transport = match carv_virtio::open(PCI) {
            Ok(t) => t,
            Err(e) => {
                println!("randd: cannot open the device: {e:?}");
                return;
            }
        };
        let mut rng = match Rng::new(transport) {
            Ok(r) => r,
            Err(e) => {
                println!("randd: virtio-rng refused: {e:?}");
                return;
            }
        };
        let mut probe = [0u8; 8];
        match fill(&mut rng, &mut probe) {
            Ok(()) => println!("randd: virtio-rng up (run {run})"),
            Err(_) => {
                println!("randd: virtio-rng returned no bytes");
                return;
            }
        }
        if let Err(e) = sys::signal(READY) {
            println!("randd: cannot signal svcmgr: {e:?}");
        }
        let e = serve(&mut rng);
        println!("randd: endpoint failed: {e:?}");
    }

    /// Fills `out` from the device, which may return fewer bytes than asked per request. Only
    /// reads that return nothing count toward [`ATTEMPTS`]: a device that hands out a byte at a
    /// time still fills every request.
    fn fill(rng: &mut Rng, out: &mut [u8]) -> Result<(), Status> {
        let mut done = 0;
        let mut empty = 0;
        while done < out.len() {
            match rng.request_entropy(&mut out[done..]) {
                Ok(0) => {
                    empty += 1;
                    if empty >= ATTEMPTS {
                        return Err(Status::DeviceError);
                    }
                }
                Ok(n) => {
                    done += n.min(out.len() - done);
                    empty = 0;
                }
                Err(_) => return Err(Status::DeviceError),
            }
        }
        Ok(())
    }

    fn serve(rng: &mut Rng) -> carv_rt::SysError {
        let mut message = Message::default();
        if let Err(e) = sys::recv(ENDPOINT, &mut message) {
            return e;
        }
        loop {
            message = match decode_request(&message) {
                Some(count) => {
                    let mut bytes = [0u8; MAX_BYTES];
                    match fill(rng, &mut bytes[..count]) {
                        Ok(()) => reply_with(&bytes[..count]),
                        Err(status) => error(status),
                    }
                }
                None => error(Status::BadRequest),
            };
            if let Err(e) = sys::reply_recv(ENDPOINT, &mut message) {
                return e;
            }
        }
    }
}
