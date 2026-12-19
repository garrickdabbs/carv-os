//! [`FileDevice`]: a volume in a host file (`std` feature), for `cargo xtask mkfs` (P5.6).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::{BLOCK_SIZE, Block, BlockDevice, DeviceError};

/// A block device backed by a host file of whole blocks, such as `target/data.img`.
#[derive(Debug)]
pub struct FileDevice {
    file: File,
    blocks: u64,
}

impl FileDevice {
    /// Uses `file`, opened for reading and writing; its length must be a whole number of
    /// blocks.
    pub fn new(file: File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        if len % BLOCK_SIZE as u64 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{len} bytes is not a whole number of {BLOCK_SIZE}-byte blocks"),
            ));
        }
        Ok(Self {
            file,
            blocks: len / BLOCK_SIZE as u64,
        })
    }

    /// Gives the file back.
    pub fn into_file(self) -> File {
        self.file
    }

    fn offset(&self, index: u64) -> Result<u64, DeviceError> {
        if index >= self.blocks {
            return Err(DeviceError::OutOfRange);
        }
        Ok(index * BLOCK_SIZE as u64)
    }
}

impl BlockDevice for FileDevice {
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, index: u64, buf: &mut Block) -> Result<(), DeviceError> {
        let at = self.offset(index)?;
        self.file
            .seek(SeekFrom::Start(at))
            .and_then(|_| self.file.read_exact(buf))
            .map_err(|_| DeviceError::Io)
    }

    fn write(&mut self, index: u64, buf: &Block) -> Result<(), DeviceError> {
        let at = self.offset(index)?;
        self.file
            .seek(SeekFrom::Start(at))
            .and_then(|_| self.file.write_all(buf))
            .map_err(|_| DeviceError::Io)
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.file.sync_data().map_err(|_| DeviceError::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommitMeta, MkfsOptions, Store};

    #[test]
    fn a_volume_in_a_file_survives_closing_and_reopening() {
        let path =
            std::env::temp_dir().join(format!("carv-vstore-file-{}.img", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(512 * BLOCK_SIZE as u64).unwrap();
        let mut store =
            Store::mkfs(FileDevice::new(file).unwrap(), MkfsOptions::default()).unwrap();
        let mut tx = store.begin(1).unwrap();
        tx.write_file("f", b"on disk").unwrap();
        tx.commit(&CommitMeta::default()).unwrap();
        drop(store);
        let file = File::options().read(true).write(true).open(&path).unwrap();
        let mut dev = FileDevice::new(file).unwrap();
        assert_eq!(dev.block_count(), 512);
        let mut buf = [0; BLOCK_SIZE];
        assert_eq!(dev.read(512, &mut buf), Err(DeviceError::OutOfRange));
        let mut store = Store::open(dev).unwrap();
        assert_eq!(store.read_file("f").unwrap(), b"on disk");
        // A file of part of a block is refused.
        let odd = store.into_device().into_file();
        odd.set_len(512 * BLOCK_SIZE as u64 + 1).unwrap();
        assert!(FileDevice::new(odd).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
