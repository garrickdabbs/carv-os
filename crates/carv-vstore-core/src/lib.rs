//! The versioned object store's core (P5.2), pure and host-tested: the on-disk format v1 of
//! `docs/vstore-format.md` (ADR-0007) over a [`BlockDevice`], with copy-on-write commits through
//! A/B superblocks, BLAKE3 object IDs with deduplication, mkfs, open and path operations, and
//! the history API (P5.4): `log`, reads at any retained commit, undo and restore as forward
//! commits, snapshots and GC with the retention policy.
//!
//! ```
//! use carv_vstore_core::{CommitMeta, MkfsOptions, RamDevice, Store};
//!
//! let mut store = Store::mkfs(RamDevice::new(1024), MkfsOptions::default()).unwrap();
//! let mut tx = store.begin(1_797_379_200).unwrap();
//! tx.mkdir("/home").unwrap();
//! tx.write_file("/home/notes.txt", b"hello\n").unwrap();
//! tx.commit(&CommitMeta::default()).unwrap();
//!
//! let mut store = Store::open(store.into_device()).unwrap();
//! assert_eq!(store.read_file("/home/notes.txt").unwrap(), b"hello\n");
//! ```
//!
//! The crate does not know about capabilities, budgets or IPC: the `vstore` service (P5.5)
//! decides who may do what and passes provenance in [`CommitMeta`]. With the `std` feature it
//! also offers `FileDevice`, a volume in a host file, which `cargo xtask mkfs` uses to prepare
//! `data.img` (P5.6).

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

pub mod crash;
mod device;
mod error;
#[cfg(feature = "std")]
mod file;
pub mod format;
mod history;
mod path;
mod store;

pub use device::{Block, BlockDevice, RamDevice};
pub use error::{DeviceError, Error, Result};
#[cfg(feature = "std")]
pub use file::FileDevice;
pub use format::{BLOCK_SIZE, EntryKind, Id, Kind, MAX_FILE_SIZE, MAX_PATH_DEPTH, Pointer};
pub use history::{GcStats, LogEntry};
pub use path::parse as parse_path;
pub use store::{CommitMeta, DirEntry, Metadata, MkfsOptions, Store, Transaction};

#[cfg(test)]
mod crash_tests;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod tests;
