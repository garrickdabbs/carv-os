//! A block device that loses power on cue (P5.3), for crash-consistency tests.
//!
//! [`CrashDevice`] keeps a durable image and the writes issued since the last flush. After a
//! chosen number of writes and flushes it "loses power": every further operation fails. The
//! image a reboot would find is then [`CrashDevice::crash_image`]: the durable image plus any
//! subset of the unflushed writes, applied in any order, each possibly torn at sector
//! granularity. That is what the format's device contract allows (format §3).
//!
//! The simulator is stricter than that contract in one way: each flush makes its writes durable
//! in a seeded random order, so two writes to one block in the same flush interval may leave
//! either one on disk (as a device that completes queued writes out of order could). Live reads
//! still see the latest write. The store never writes a block twice in one flush interval; this
//! is what catches it if it does.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::device::{Block, BlockDevice, RamDevice};
use crate::error::DeviceError;
use crate::format::BLOCK_SIZE;

/// Bytes per sector: the unit a torn write is made of.
const SECTOR: usize = 512;

/// A device that crashes after a set number of writes and flushes.
#[derive(Clone, Debug)]
pub struct CrashDevice {
    /// What reads see: every write, in order.
    live: RamDevice,
    /// What survives a crash.
    durable: RamDevice,
    /// Writes since the last flush, oldest first.
    pending: Vec<(u64, Box<Block>)>,
    ops: u64,
    crash_at: Option<u64>,
    crashed: bool,
    rng: XorShift,
}

impl CrashDevice {
    /// Wraps an image; it never crashes until [`crash_after`](Self::crash_after) is called.
    pub fn new(image: RamDevice) -> Self {
        CrashDevice {
            live: image.clone(),
            durable: image,
            pending: Vec::new(),
            ops: 0,
            crash_at: None,
            crashed: false,
            rng: XorShift::new(0),
        }
    }

    /// Like [`new`](Self::new), with `seed` choosing the order in which each flush applies the
    /// writes it drains.
    pub fn with_seed(image: RamDevice, seed: u64) -> Self {
        CrashDevice {
            rng: XorShift::new(seed),
            ..CrashDevice::new(image)
        }
    }

    /// Loses power once `ops` more writes and flushes have succeeded: the next one fails, and
    /// so does everything after it.
    pub fn crash_after(&mut self, ops: u64) {
        self.crash_at = Some(self.ops + ops);
    }

    /// Writes and flushes that have succeeded so far.
    pub fn ops(&self) -> u64 {
        self.ops
    }

    /// Whether the device has lost power.
    pub fn crashed(&self) -> bool {
        self.crashed
    }

    /// Writes issued since the last successful flush.
    pub fn unflushed(&self) -> usize {
        self.pending.len()
    }

    /// Whether a write to `block` was issued since the last successful flush.
    pub fn unflushed_write_to(&self, block: u64) -> bool {
        self.pending.iter().any(|(b, _)| *b == block)
    }

    /// What a reboot could find, chosen by `seed`: the durable image plus a random subset of
    /// the unflushed writes in a random order, some of them torn sector by sector.
    pub fn crash_image(&self, seed: u64) -> RamDevice {
        let mut rng = XorShift::new(seed);
        let mut image = self.durable.clone();
        let mut order: Vec<usize> = (0..self.pending.len()).collect();
        for i in (1..order.len()).rev() {
            let j = rng.below(i as u64 + 1) as usize;
            order.swap(i, j);
        }
        for i in order {
            let mode = rng.below(4);
            if mode == 0 {
                continue; // lost
            }
            let (block, data) = &self.pending[i];
            let start = *block as usize * BLOCK_SIZE;
            let dst = &mut image.as_bytes_mut()[start..start + BLOCK_SIZE];
            for s in 0..BLOCK_SIZE / SECTOR {
                // mode 1: torn, each sector new or old; otherwise whole.
                if mode != 1 || rng.below(2) == 0 {
                    let r = s * SECTOR..(s + 1) * SECTOR;
                    dst[r.clone()].copy_from_slice(&data[r]);
                }
            }
        }
        image
    }

    /// Counts one write or flush, or loses power if its time has come.
    fn step(&mut self) -> Result<(), DeviceError> {
        if self.crashed || self.crash_at.is_some_and(|at| self.ops >= at) {
            self.crashed = true;
            return Err(DeviceError::Io);
        }
        self.ops += 1;
        Ok(())
    }
}

impl BlockDevice for CrashDevice {
    fn block_count(&self) -> u64 {
        self.durable.block_count()
    }

    fn read(&mut self, index: u64, buf: &mut Block) -> Result<(), DeviceError> {
        if self.crashed {
            return Err(DeviceError::Io);
        }
        // Reads see the newest write, flushed or not.
        self.live.read(index, buf)
    }

    fn write(&mut self, index: u64, buf: &Block) -> Result<(), DeviceError> {
        if index >= self.block_count() {
            return Err(DeviceError::OutOfRange);
        }
        self.step()?;
        self.live.write(index, buf)?;
        self.pending.push((index, Box::new(*buf)));
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.step()?;
        // A flush waits for every queued write, but the device may complete them in any order:
        // two writes to one block in the same flush interval can land either way round.
        let mut pending = core::mem::take(&mut self.pending);
        for i in (1..pending.len()).rev() {
            let j = self.rng.below(i as u64 + 1) as usize;
            pending.swap(i, j);
        }
        for (block, data) in pending {
            self.durable.write(block, &data)?;
        }
        Ok(())
    }
}

/// A small deterministic generator; quality does not matter here.
#[derive(Clone, Debug)]
struct XorShift(u64);

impl XorShift {
    fn new(seed: u64) -> Self {
        // splitmix64, so that nearby seeds start far apart.
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        XorShift((z ^ (z >> 31)) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
