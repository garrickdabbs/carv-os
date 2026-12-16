//! `blkd`, the CarvOS block device service (P4.1); see the library half (`lib.rs`) for the
//! protocol. On host targets it builds as an empty stub so workspace host checks can include
//! the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(block::main);

#[cfg(target_os = "none")]
mod block {
    extern crate alloc;

    use alloc::vec;

    use blkd::{
        Attach, BUFFER_BYTES, Buffer, Clients, Info, MAX_CLIENTS, Request, SECTOR_BYTES, Status,
    };
    use carv_rt::carv_abi::{Message, MessageInfo, ObjectType, init, map};
    use carv_rt::slots::SlotAllocator;
    use carv_rt::sys::{self, Space};
    use carv_rt::{println, runtime};
    use carv_virtio::CarvHal;
    use carv_virtio::virtio_drivers::device::blk::VirtIOBlk;
    use carv_virtio::virtio_drivers::transport::pci::PciTransport;

    // The CSpace `svcmgr` gives a service (services/svcmgr/src/lib.rs).
    const READY: u64 = init::FIRST_FREE;
    /// The console endpoint (`svcmgr.conf` `console`, svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = init::FIRST_FREE + 1;
    const PCI: u64 = init::FIRST_FREE + 4;
    const ENDPOINT: u64 = init::FIRST_FREE + 5;
    /// Slots from here on are ours: buffer frames and capabilities clients' messages bring.
    const FIRST_OWN_SLOT: u64 = init::FIRST_FREE + 10;
    /// Where client buffer `i` is mapped.
    const WINDOWS: u64 = 0x30_0000_0000;

    type Disk = VirtIOBlk<CarvHal, PciTransport>;

    /// Opens the disk, reports ready and serves `blk` until the endpoint fails.
    pub fn main() {
        let run = runtime::start_arg();
        // Whole lines through `cons`: per-byte kernel output from several services interleaves.
        carv_rt::console::set_console_cap(CONSOLE);
        let transport = match carv_virtio::open(PCI) {
            Ok(t) => t,
            Err(e) => {
                println!("blkd: cannot open the device: {e:?}");
                return;
            }
        };
        let disk = match Disk::new(transport) {
            Ok(d) => d,
            Err(e) => {
                println!("blkd: virtio-blk refused: {e:?}");
                return;
            }
        };
        let info = Info {
            capacity: disk.capacity(),
            read_only: disk.readonly(),
        };
        println!(
            "blkd: virtio-blk up (run {run}): {} sectors ({} MiB){}",
            info.capacity,
            (info.capacity * SECTOR_BYTES) >> 20,
            if info.read_only { ", read-only" } else { "" }
        );
        if let Err(e) = sys::signal(READY) {
            println!("blkd: cannot signal svcmgr: {e:?}");
        }
        let mut server = Server {
            disk,
            info,
            clients: Clients::new(),
            slots: SlotAllocator::new(
                FIRST_OWN_SLOT,
                (carv_rt::carv_abi::cspace::DEFAULT_SLOTS - FIRST_OWN_SLOT) as usize,
            ),
            sectors: vec![0u8; BUFFER_BYTES as usize],
        };
        let e = server.serve();
        println!("blkd: endpoint failed: {e:?}");
    }

    struct Server {
        disk: Disk,
        info: Info,
        clients: Clients,
        slots: SlotAllocator,
        /// Bounce for sector data between the device and a client's buffer.
        sectors: alloc::vec::Vec<u8>,
    }

    impl Server {
        fn serve(&mut self) -> carv_rt::SysError {
            let mut message = Message::default();
            let mut received = match sys::recv(ENDPOINT, &mut message) {
                Ok(r) => r,
                Err(e) => return e,
            };
            loop {
                // No request carries capabilities. One a client sends anyway lands in our first
                // free slot and stays (ABI v1 has no way to delete just a capability), so the
                // allocator must not hand that slot out again.
                self.reserve_received(&message);
                message = match Request::decode(&message) {
                    Some(request) => self.handle(received.badge, request),
                    None => blkd::error(Status::BadRequest),
                };
                received = match sys::reply_recv(ENDPOINT, &mut message) {
                    Ok(r) => r,
                    Err(e) => return e,
                };
            }
        }

        /// Marks the slots that capabilities in `message` arrived in as taken.
        fn reserve_received(&mut self, message: &Message) {
            let count = message.info.caps().min(message.caps.len());
            for &slot in &message.caps[..count] {
                self.slots.reserve(slot);
            }
        }

        fn handle(&mut self, badge: u64, request: Request) -> Message {
            let result = match request {
                Request::Info => return self.info.encode(),
                Request::Attach => return self.attach(badge),
                Request::Read { sector, count } => self.read(badge, sector, count),
                Request::Write { sector, count } => self.write(badge, sector, count),
                Request::Flush => self.disk.flush().map_err(|_| Status::DeviceError),
            };
            match result {
                Ok(()) => blkd::message(blkd::OK, &[]),
                Err(status) => blkd::error(status),
            }
        }

        fn attach(&mut self, badge: u64) -> Message {
            let buffer = match self.clients.plan_attach(badge) {
                Attach::Existing(b) => b,
                Attach::Fresh(window) => match self.make_buffer(badge, window) {
                    Some(b) => b,
                    None => return blkd::error(Status::NoBuffer),
                },
                Attach::Evict(old) => {
                    self.drop_buffer(old);
                    match self.make_buffer(badge, old.window) {
                        Some(b) => b,
                        None => return blkd::error(Status::NoBuffer),
                    }
                }
            };
            let mut reply = blkd::message(blkd::OK, &[]);
            reply.caps[0] = buffer.frame;
            reply.info = MessageInfo::new(0, 1).expect("one capability");
            reply
        }

        /// A new zeroed frame on our budget, mapped in `window`.
        fn make_buffer(&mut self, badge: u64, window: usize) -> Option<Buffer> {
            debug_assert!(window < MAX_CLIENTS);
            let slot = self.slots.allocate()?;
            if sys::budget_create(init::ROOT_BUDGET, ObjectType::Frame, slot, 0, 0).is_err() {
                self.slots.free(slot);
                return None;
            }
            if sys::frame_map(slot, window_va(window), map::WRITE, Space::Own).is_err() {
                let _ = sys::destroy(slot);
                self.slots.free(slot);
                return None;
            }
            Some(self.clients.insert(badge, window, slot))
        }

        /// Takes a buffer back: unmapped here and destroyed (the client's mapping keeps the
        /// memory alive for it, but no longer connected to the disk).
        fn drop_buffer(&mut self, b: Buffer) {
            let _ = sys::unmap_page(init::ADDRESS_SPACE, window_va(b.window));
            let _ = sys::destroy(b.frame);
            self.slots.free(b.frame);
            self.clients.remove(b.window);
        }

        fn range(&mut self, badge: u64, sector: u64, count: u64) -> Result<Buffer, Status> {
            Request::check_range(sector, count, self.info.capacity)?;
            self.clients.lookup(badge).ok_or(Status::NotAttached)
        }

        fn read(&mut self, badge: u64, sector: u64, count: u64) -> Result<(), Status> {
            let b = self.range(badge, sector, count)?;
            let len = (count * SECTOR_BYTES) as usize;
            self.disk
                .read_blocks(sector as usize, &mut self.sectors[..len])
                .map_err(|_| Status::DeviceError)?;
            // SAFETY: the window is a whole page this process mapped writable for the client's
            // buffer (`make_buffer`) and `len` is at most a page; the client may write the same
            // memory concurrently, which only changes what it reads back.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    self.sectors.as_ptr(),
                    window_va(b.window) as *mut u8,
                    len,
                );
            }
            Ok(())
        }

        fn write(&mut self, badge: u64, sector: u64, count: u64) -> Result<(), Status> {
            if self.info.read_only {
                return Err(Status::ReadOnly);
            }
            let b = self.range(badge, sector, count)?;
            let len = (count * SECTOR_BYTES) as usize;
            // SAFETY: as in `read`, copying the other way: the bytes are taken once, so a client
            // changing its buffer meanwhile only changes what is written.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    window_va(b.window) as *const u8,
                    self.sectors.as_mut_ptr(),
                    len,
                );
            }
            self.disk
                .write_blocks(sector as usize, &self.sectors[..len])
                .map_err(|_| Status::DeviceError)
        }
    }

    fn window_va(window: usize) -> u64 {
        WINDOWS + window as u64 * BUFFER_BYTES
    }
}
