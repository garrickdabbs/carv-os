//! `blkcheck`, the block device test client (P4.1). It reads [`blkcheck::SECTOR`] through
//! `blkd`; if the sector holds the pattern of generation `n` it says so, then writes generation
//! `n + 1` (1 on a blank disk), flushes and reads it back. The `blk` smoke scenario boots twice
//! on one fresh disk, so the second boot proves the first boot's write reached the disk. On host
//! targets it builds as an empty stub.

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
    use blkcheck::{SECTOR, SECTOR_BYTES, fill, parse};
    use blkd::{Info, Request, Status};
    use carv_rt::carv_abi::{Message, init, map};
    use carv_rt::println;
    use carv_rt::sys::{self, Space};

    /// The `blk` endpoint (svcmgr::USES_SLOT).
    const BLK: u64 = init::FIRST_FREE + 6;
    /// The console endpoint (svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = init::FIRST_FREE + 1;
    /// Where the buffer frame is mapped.
    const BUFFER: u64 = 0x30_0000_0000;

    fn call(request: Request) -> Result<Message, Status> {
        let mut m = request.encode();
        sys::call(BLK, &mut m).map_err(|_| Status::BadRequest)?;
        blkd::reply(&m)?;
        Ok(m)
    }

    fn buffer() -> &'static mut [u8; SECTOR_BYTES] {
        // SAFETY: BUFFER is the page `attach` mapped writable below; only this thread uses it,
        // and blkd only touches it while this thread waits in `call`.
        unsafe { &mut *(BUFFER as *mut [u8; SECTOR_BYTES]) }
    }

    /// Runs the check, printing each step.
    pub fn main() {
        carv_rt::console::set_console_cap(CONSOLE);
        if let Err(e) = run() {
            println!("blkcheck: failed: {e:?}");
        }
    }

    fn run() -> Result<(), Status> {
        let reply = call(Request::Info)?;
        let info = Info::decode(&reply)?;
        println!("blkcheck: disk has {} sectors", info.capacity);
        let attached = call(Request::Attach)?;
        if attached.info.caps() != 1 {
            return Err(Status::BadRequest);
        }
        sys::frame_map(attached.caps[0], BUFFER, map::WRITE, Space::Own)
            .map_err(|_| Status::NoBuffer)?;
        let one = Request::Read {
            sector: SECTOR,
            count: 1,
        };
        call(one)?;
        let next = match parse(buffer()) {
            Some(n) => {
                println!("blkcheck: read back pattern {n} from sector {SECTOR}");
                n + 1
            }
            None => {
                println!("blkcheck: sector {SECTOR} holds no pattern");
                1
            }
        };
        fill(buffer(), next);
        call(Request::Write {
            sector: SECTOR,
            count: 1,
        })?;
        call(Request::Flush)?;
        buffer().fill(0);
        call(one)?;
        if parse(buffer()) != Some(next) {
            println!("blkcheck: sector {SECTOR} did not read back what was written");
            return Err(Status::DeviceError);
        }
        println!("blkcheck: wrote pattern {next} to sector {SECTOR}");
        Ok(())
    }
}
