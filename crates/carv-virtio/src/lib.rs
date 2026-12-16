//! User-space virtio driver support (P4.1, ADR-0006).
//!
//! A driver service holds one `PciDevice` capability and runs a driver from the
//! [`virtio-drivers`](virtio_drivers) crate on top of it. This crate supplies what that crate
//! needs from the platform:
//!
//! - [`ShadowConfig`]: PCI configuration access through `PCI_CONFIG_READ`/`WRITE`, with the BAR
//!   registers answered from the kernel's description (`carv_pci::BarShadow`), since the kernel
//!   refuses BAR writes and `virtio-drivers` sizes BARs by writing to them;
//! - [`BouncePool`]: the allocator behind `Hal::share`. A driver cannot learn the physical
//!   address of its heap, so every buffer handed to the device is copied through a physically
//!   contiguous DMA region the kernel mapped (`PCI_DMA_MAP`);
//! - on the CarvOS target, `CarvHal` (the `virtio_drivers::Hal` implementation) and `open`,
//!   which maps the device's BARs, turns on memory decoding and bus mastering and builds the
//!   `PciTransport`.
//!
//! The logic is pure and tested on the host; only `hal` touches the kernel.
//!
//! Interrupts are not wired yet: drivers poll the device's used rings (and yield while they
//! wait). MSI-X delivery is a later addendum (ADR-0006, *Consequences*).

#![no_std]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(test)]
extern crate std;

mod config;
mod pool;

#[cfg(target_os = "none")]
mod hal;

pub use config::{RawConfig, ShadowConfig};
pub use pool::{BouncePool, GRANULE};

#[cfg(target_os = "none")]
pub use hal::{CarvHal, OpenError, open};

pub use virtio_drivers;

/// Where a driver's BARs are mapped: BAR `i` at `MMIO_BASE + i * BAR_STRIDE`.
pub const MMIO_BASE: u64 = 0x10_0000_0000;
/// Address space reserved for each BAR (BARs larger than this are not mapped).
pub const BAR_STRIDE: u64 = 0x1000_0000;
/// Where a driver's DMA pages start: the bounce pool, then `dma_alloc` allocations.
pub const DMA_BASE: u64 = 0x20_0000_0000;
/// Pages of the bounce pool (256 KiB): room for every buffer a driver has in flight at once.
pub const BOUNCE_PAGES: u64 = 64;
