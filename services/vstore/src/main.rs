//! `vstore`, the CarvOS versioned object store service (P5.5); see the library half (`lib.rs`)
//! for the protocol and the rules. On host targets it builds as an empty stub so workspace host
//! checks can include the crate.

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
    extern crate alloc;

    use blkd::{Attach, Buffer, Clients, MAX_CLIENTS};
    use carv_rt::carv_abi::{Message, MessageInfo, ObjectType, Rights, init, map};
    use carv_rt::slots::SlotAllocator;
    use carv_rt::sys::{self, Space};
    use carv_rt::{println, runtime};
    use carv_vstore_core::{Block, BlockDevice, DeviceError, Error, MkfsOptions, Store};
    use svcmgr::identity::{self, Identity};
    use vstore::{BUFFER_BYTES, Identities, Outcome, Status, Vstore};

    // The CSpace `svcmgr` gives a service (services/svcmgr/src/lib.rs).
    const READY: u64 = svcmgr::READY_SLOT;
    const CONSOLE: u64 = svcmgr::CONSOLE_SLOT;
    const ENDPOINT: u64 = svcmgr::SERVES_SLOT;
    /// `uses=blk,time`, in that order.
    const BLK: u64 = svcmgr::USES_SLOT;
    const TIME: u64 = svcmgr::USES_SLOT + 1;

    /// Where the identity table is mapped (read-only).
    const IDENTITY_VA: u64 = 0x30_0000_0000;
    /// Where `blkd`'s buffer is mapped.
    const BLK_BUFFER_VA: u64 = 0x30_0000_1000;
    /// Where client buffer `i` is mapped.
    const WINDOWS: u64 = 0x31_0000_0000;
    /// Stack pages to add below the four every program starts with: the store's tree walks
    /// and the BLAKE3 hasher need more than 16 KiB.
    const EXTRA_STACK_PAGES: u64 = 60;

    /// Blocks at each end of the disk that must be zero before it is formatted (1 MiB).
    const BLANK_CHECK_BLOCKS: u64 = 256;

    /// Opens (or, on a blank disk, formats) the volume, reports ready and serves `vstore`.
    pub fn main() {
        let run = runtime::start_arg();
        carv_rt::console::set_console_cap(CONSOLE);
        for i in 1..=EXTRA_STACK_PAGES {
            let va = init::STACK_TOP - (init::STACK_PAGES + i) * 4096;
            if let Err(e) = sys::map_page(init::ADDRESS_SPACE, va, map::WRITE) {
                println!("vstore: cannot grow its stack: {e:?}");
                return;
            }
        }
        if let Err(e) = sys::frame_map(svcmgr::IDENTITY_SLOT, IDENTITY_VA, 0, Space::Own) {
            println!("vstore: no identity table: {e:?}");
            return;
        }
        let dev = match Disk::attach() {
            Ok(d) => d,
            Err(e) => {
                println!("vstore: cannot use blkd: {e:?}");
                return;
            }
        };
        let Some(now) = clock() else {
            println!("vstore: timed cannot tell the time; not starting without it");
            return;
        };
        let store = match Store::open(dev) {
            Ok(s) => s,
            Err(Error::NotAVolume) => match format_blank(now, run) {
                Some(s) => s,
                None => return,
            },
            Err(e) => {
                println!("vstore: cannot open the volume: {e:?}");
                return;
            }
        };
        let blocks = store.superblock().total_blocks;
        let mut v = match Vstore::new(store, run, now) {
            Ok(v) => v,
            Err(e) => {
                println!("vstore: cannot count what principals stored: {e:?}");
                return;
            }
        };
        println!(
            "vstore: volume up (run {run}): {} of {blocks} blocks free{}",
            v.store().free_blocks(),
            if v.store().degraded() {
                ", opened from the older superblock"
            } else {
                ""
            }
        );
        match v.store().list("") {
            Ok(top) => println!(
                "vstore: / holds {}",
                vstore::describe_top(top.into_iter().map(|e| e.name).collect())
            ),
            Err(e) => println!("vstore: cannot list /: {e:?}"),
        }
        if let Err(e) = sys::signal(READY) {
            println!("vstore: cannot signal svcmgr: {e:?}");
        }
        let mut server = Server {
            v,
            clients: Clients::new(),
            slots: SlotAllocator::new(
                svcmgr::MINT_FIRST_OWN_SLOT,
                (svcmgr::MINT_CSPACE_SLOTS - svcmgr::MINT_FIRST_OWN_SLOT) as usize,
            ),
            buffer: alloc::boxed::Box::new([0; BUFFER_BYTES]),
        };
        server.serve();
    }

    /// Formats the disk if it is blank; anything else that is not a volume is left alone.
    ///
    /// "Blank" means the first and the last [`BLANK_CHECK_BLOCKS`] blocks are all zero , and so are both superblock slots: every partition table (MBR, GPT and its backup
    /// at the end) and the headers of the common filesystems and volume formats (ext, FAT,
    /// NTFS, XFS, btrfs, ISO 9660, LVM, LUKS) live there, so a disk that holds one is never
    /// formatted. Reading every block would take minutes on a large disk.
    fn format_blank(now: i64, run: u64) -> Option<Store<Disk>> {
        let mut dev = match Disk::attach() {
            Ok(d) => d,
            Err(e) => {
                println!("vstore: cannot use blkd: {e:?}");
                return None;
            }
        };
        let mut block: Block = [0; carv_vstore_core::BLOCK_SIZE];
        let n = dev.block_count();
        // Through the second superblock slot as well.
        let head = 0..n.min(BLANK_CHECK_BLOCKS.max(carv_vstore_core::format::SUPERBLOCK_B + 1));
        let tail = n.saturating_sub(BLANK_CHECK_BLOCKS).max(head.end)..n;
        for at in head.chain(tail) {
            if dev.read(at, &mut block).is_err() || block.iter().any(|&b| b != 0) {
                println!("vstore: the disk holds something that is not a volume; leaving it");
                return None;
            }
        }
        let mut volume_id = [0u8; 16];
        volume_id[..8].copy_from_slice(&now.to_le_bytes());
        volume_id[8..].copy_from_slice(&run.to_le_bytes());
        match Store::mkfs(
            dev,
            MkfsOptions {
                volume_id,
                time: now,
            },
        ) {
            Ok(s) => {
                println!("vstore: formatted a blank disk");
                Some(s)
            }
            Err(e) => {
                println!("vstore: cannot format the disk: {e:?}");
                None
            }
        }
    }

    /// Unix seconds from `timed`, or `None` if it cannot be asked: commits are never stamped
    /// with a made-up time, because retention and `LOG` order by it.
    fn clock() -> Option<i64> {
        let mut m = timed::request();
        sys::call(TIME, &mut m).ok()?;
        timed::decode_reply(&m).ok()
    }

    /// The disk, through `blkd`: one 4 KiB block per request through its buffer.
    struct Disk {
        blocks: u64,
    }

    const SECTORS_PER_BLOCK: u64 = (carv_vstore_core::BLOCK_SIZE as u64) / blkd::SECTOR_BYTES;

    impl Disk {
        fn attach() -> Result<Self, blkd::Status> {
            let info = blkd::Info::decode(&blk_call(blkd::Request::Info)?)?;
            Self::map_buffer()?;
            Ok(Self {
                blocks: info.capacity / SECTORS_PER_BLOCK,
            })
        }

        /// Attaches to `blkd` and maps the buffer it returns, in place of any buffer mapped
        /// before (attaching again, or after `blkd` took the buffer back).
        fn map_buffer() -> Result<(), blkd::Status> {
            let attached = blk_call(blkd::Request::Attach)?;
            if attached.info.caps() != 1 {
                return Err(blkd::Status::BadRequest);
            }
            // Nothing is mapped there the first time, so the error is expected then.
            let _ = sys::unmap_page(init::ADDRESS_SPACE, BLK_BUFFER_VA);
            sys::frame_map(attached.caps[0], BLK_BUFFER_VA, map::WRITE, Space::Own)
                .map_err(|_| blkd::Status::NoBuffer)
        }

        /// Sends `request`, with `data` in the buffer first if given. If `blkd` has taken the
        /// buffer back (`NotAttached`), attaches again and retries once.
        fn transfer(request: blkd::Request, data: Option<&Block>) -> Result<(), DeviceError> {
            for retry in [false, true] {
                if let Some(d) = data {
                    Self::buffer().copy_from_slice(d);
                }
                match blk_call(request) {
                    Ok(_) => return Ok(()),
                    Err(blkd::Status::NotAttached) if !retry => {
                        Self::map_buffer().map_err(|_| DeviceError::Io)?;
                    }
                    Err(_) => return Err(DeviceError::Io),
                }
            }
            Err(DeviceError::Io)
        }

        fn buffer() -> &'static mut [u8; carv_vstore_core::BLOCK_SIZE] {
            // SAFETY: BLK_BUFFER_VA is the page `attach` mapped writable; only this thread
            // uses it, and blkd only touches it while this thread waits in `call`.
            unsafe { &mut *(BLK_BUFFER_VA as *mut [u8; carv_vstore_core::BLOCK_SIZE]) }
        }
    }

    fn blk_call(request: blkd::Request) -> Result<Message, blkd::Status> {
        let mut m = request.encode();
        sys::call(BLK, &mut m).map_err(|_| blkd::Status::BadRequest)?;
        blkd::reply(&m)?;
        Ok(m)
    }

    impl BlockDevice for Disk {
        fn block_count(&self) -> u64 {
            self.blocks
        }

        fn read(&mut self, index: u64, buf: &mut Block) -> Result<(), DeviceError> {
            if index >= self.blocks {
                return Err(DeviceError::OutOfRange);
            }
            Self::transfer(
                blkd::Request::Read {
                    sector: index * SECTORS_PER_BLOCK,
                    count: SECTORS_PER_BLOCK,
                },
                None,
            )?;
            buf.copy_from_slice(Self::buffer());
            Ok(())
        }

        fn write(&mut self, index: u64, buf: &Block) -> Result<(), DeviceError> {
            if index >= self.blocks {
                return Err(DeviceError::OutOfRange);
            }
            Self::transfer(
                blkd::Request::Write {
                    sector: index * SECTORS_PER_BLOCK,
                    count: SECTORS_PER_BLOCK,
                },
                Some(buf),
            )
        }

        fn flush(&mut self) -> Result<(), DeviceError> {
            Self::transfer(blkd::Request::Flush, None)
        }
    }

    /// `svcmgr`'s identity table, read where it is mapped.
    struct Table;

    impl Identities for Table {
        fn lookup(&self, badge: u64) -> Option<Identity> {
            let mut copy = [0u8; identity::TABLE_BYTES];
            let words = identity::TABLE_BYTES / 8;
            for i in 0..words {
                // SAFETY: IDENTITY_VA is the identity Frame mapped read-only in `main` for the
                // life of the service, `i` < 512 words keeps the read inside its 4096 bytes,
                // and volatile reads see svcmgr's writes, which only ever touch whole words.
                let w = unsafe { (IDENTITY_VA as *const u64).add(i).read_volatile() };
                copy[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
            }
            identity::lookup(&copy, badge)
        }
    }

    struct Server {
        v: Vstore<Disk>,
        clients: Clients,
        slots: SlotAllocator,
        buffer: alloc::boxed::Box<[u8; BUFFER_BYTES]>,
    }

    /// Requests that need the capability's buffer.
    fn uses_buffer(label: u64) -> bool {
        !matches!(
            label,
            vstore::INFO | vstore::ATTACH | vstore::BEGIN | vstore::ABORT | vstore::EXTEND
        )
    }

    /// Requests that need the time whatever the capability: most commit, or may.
    fn needs_time(label: u64) -> bool {
        matches!(
            label,
            vstore::WRITE
                | vstore::MKDIR
                | vstore::REMOVE
                | vstore::RENAME
                | vstore::COMMIT
                // Makes room by dropping what expired capabilities staged.
                | vstore::BEGIN
                | vstore::RESTORE
                | vstore::UNDO
                | vstore::SNAPSHOT
                // `At::Ago` counts back from now.
                | vstore::READ_AT
                | vstore::STAT_AT
                | vstore::LIST_AT
        )
    }

    impl Server {
        /// Serves until the endpoint fails or the store is poisoned; either way the service
        /// then ends, and `svcmgr` restarts it (reopening the volume).
        fn serve(&mut self) {
            let mut message = Message::default();
            let mut received = match sys::recv(ENDPOINT, &mut message) {
                Ok(r) => r,
                Err(e) => return println!("vstore: endpoint failed: {e:?}"),
            };
            loop {
                // A capability a client sends anyway stays in the slot it landed in (ABI v1
                // cannot delete just a capability), so that slot is never handed out again.
                let count = message.info.caps().min(message.caps.len());
                for &slot in &message.caps[..count] {
                    self.slots.reserve(slot);
                }
                if self.v.store().poisoned() {
                    // A superblock write failed while handling the last request (answered with
                    // IoError): only reopening can tell what the disk holds. Ending lets svcmgr
                    // restart the service; this caller sees what it would of any crash.
                    return println!("vstore: a commit failed mid-publish; ending to reopen");
                }
                message = self.handle(received.badge, &message);
                received = match sys::reply_recv(ENDPOINT, &mut message) {
                    Ok(r) => r,
                    Err(e) => return println!("vstore: endpoint failed: {e:?}"),
                };
            }
        }

        fn handle(&mut self, badge: u64, request: &Message) -> Message {
            let buffer = if uses_buffer(request.label) {
                match self.clients.lookup(badge) {
                    Some(b) => Some(b),
                    None if self.v.cap(badge, &Table).is_none() => {
                        return vstore::error(Status::UnknownCapability);
                    }
                    None => return vstore::error(Status::NotAttached),
                }
            } else {
                None
            };
            if let Some(b) = buffer {
                // SAFETY: the window is a whole page this process mapped writable for the
                // client's buffer (`make_buffer`); the client may write it concurrently, which
                // only changes what this request sees.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        window_va(b.window) as *const u8,
                        self.buffer.as_mut_ptr(),
                        BUFFER_BYTES,
                    );
                }
            }
            let now = if needs_time(request.label) || self.v.expires(badge) {
                match clock() {
                    Some(t) => t,
                    // Refused before anything is staged or committed.
                    None => return vstore::error(Status::IoError),
                }
            } else {
                0
            };
            let outcome = self.v.handle(badge, &Table, request, &mut self.buffer, now);
            if let Some(b) = buffer {
                // SAFETY: as above, copying the other way.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        self.buffer.as_ptr(),
                        window_va(b.window) as *mut u8,
                        BUFFER_BYTES,
                    );
                }
            }
            match outcome {
                Outcome::Reply(m) => m,
                Outcome::Attach => self.attach(badge),
                Outcome::Mint { badge } => self.mint(badge),
            }
        }

        /// Mints a capability with `badge` and replies carrying it.
        fn mint(&mut self, badge: u64) -> Message {
            let Some(slot) = self.slots.allocate() else {
                self.v.forget(badge);
                return vstore::error(Status::Busy);
            };
            let rights = Rights::WRITE | Rights::GRANT;
            if let Err(e) = sys::cspace_copy(svcmgr::OWN_CSPACE_SLOT, ENDPOINT, slot, rights, badge)
            {
                println!("vstore: cannot mint a capability: {e:?}");
                self.slots.free(slot);
                self.v.forget(badge);
                return vstore::error(Status::Busy);
            }
            // The badge names it in a later EXTEND; it is no use to anyone else.
            let mut reply = vstore::message(vstore::OK, &[badge]);
            reply.caps[0] = slot;
            reply.info = MessageInfo::new(1, 1).expect("one word, one capability");
            reply
        }

        fn attach(&mut self, badge: u64) -> Message {
            let buffer = match self.clients.plan_attach(badge) {
                Attach::Existing(b) => b,
                Attach::Fresh(window) => match self.make_buffer(badge, window) {
                    Some(b) => b,
                    None => return vstore::error(Status::Busy),
                },
                Attach::Evict(old) => {
                    self.drop_buffer(old);
                    match self.make_buffer(badge, old.window) {
                        Some(b) => b,
                        None => return vstore::error(Status::Busy),
                    }
                }
            };
            let mut reply = vstore::message(vstore::OK, &[]);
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
        /// memory alive for it, no longer connected to the store).
        fn drop_buffer(&mut self, b: Buffer) {
            let _ = sys::unmap_page(init::ADDRESS_SPACE, window_va(b.window));
            let _ = sys::destroy(b.frame);
            self.slots.free(b.frame);
            self.clients.remove(b.window);
        }
    }

    fn window_va(window: usize) -> u64 {
        WINDOWS + window as u64 * BUFFER_BYTES as u64
    }
}
