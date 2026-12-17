//! The block device the store runs on, and a RAM implementation for tests and for building
//! images on the host.

use alloc::vec::Vec;

use crate::error::DeviceError;
use crate::format::BLOCK_SIZE;

/// One 4 KiB block.
pub type Block = [u8; BLOCK_SIZE];

/// A device of 4096-byte blocks (format §3).
///
/// A read returns the latest data written to the block, flushed or not (read-after-write
/// visibility): a device that queues writes serves reads from its queued view. Writes that are
/// not yet flushed may be lost, reordered or torn *by a crash*; [`flush`](Self::flush) makes
/// every earlier write durable. The store's crash safety rests on exactly that contract.
pub trait BlockDevice {
    /// Number of blocks on the device.
    fn block_count(&self) -> u64;
    /// Reads block `index` into `buf`.
    fn read(&mut self, index: u64, buf: &mut Block) -> Result<(), DeviceError>;
    /// Writes `buf` to block `index`.
    fn write(&mut self, index: u64, buf: &Block) -> Result<(), DeviceError>;
    /// Makes every earlier write durable.
    fn flush(&mut self) -> Result<(), DeviceError>;
}

impl<D: BlockDevice + ?Sized> BlockDevice for &mut D {
    fn block_count(&self) -> u64 {
        (**self).block_count()
    }
    fn read(&mut self, index: u64, buf: &mut Block) -> Result<(), DeviceError> {
        (**self).read(index, buf)
    }
    fn write(&mut self, index: u64, buf: &Block) -> Result<(), DeviceError> {
        (**self).write(index, buf)
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        (**self).flush()
    }
}

/// A device held in memory; writes are durable at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RamDevice {
    bytes: Vec<u8>,
}

impl RamDevice {
    /// A zero-filled device of `blocks` blocks.
    pub fn new(blocks: u64) -> Self {
        let len = usize::try_from(blocks)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .expect("RamDevice size overflows usize");
        RamDevice {
            bytes: alloc::vec![0; len],
        }
    }

    /// Wraps an image; its length must be a multiple of the block size.
    pub fn from_bytes(bytes: Vec<u8>) -> Option<Self> {
        bytes
            .len()
            .is_multiple_of(BLOCK_SIZE)
            .then_some(RamDevice { bytes })
    }

    /// The whole image.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The whole image, writable (tests use it to damage blocks).
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Takes the image back.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn range(&self, index: u64) -> Result<core::ops::Range<usize>, DeviceError> {
        let start = usize::try_from(index)
            .ok()
            .and_then(|i| i.checked_mul(BLOCK_SIZE))
            .ok_or(DeviceError::OutOfRange)?;
        let end = start
            .checked_add(BLOCK_SIZE)
            .filter(|&e| e <= self.bytes.len())
            .ok_or(DeviceError::OutOfRange)?;
        Ok(start..end)
    }
}

impl BlockDevice for RamDevice {
    fn block_count(&self) -> u64 {
        (self.bytes.len() / BLOCK_SIZE) as u64
    }
    fn read(&mut self, index: u64, buf: &mut Block) -> Result<(), DeviceError> {
        let r = self.range(index)?;
        buf.copy_from_slice(&self.bytes[r]);
        Ok(())
    }
    fn write(&mut self, index: u64, buf: &Block) -> Result<(), DeviceError> {
        let r = self.range(index)?;
        self.bytes[r].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
}
