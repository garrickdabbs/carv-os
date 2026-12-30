//! The `virtio_drivers::Hal` implementation and device setup, on the CarvOS target.

use core::ptr::NonNull;

use carv_pci::Bar;
use carv_rt::sync::SpinLock;
use carv_rt::sys::{self, Space};
use virtio_drivers::transport::pci::PciTransport;
use virtio_drivers::transport::pci::bus::{DeviceFunction, PciRoot};
use virtio_drivers::transport::{DeviceStatus, Transport};
use virtio_drivers::{BufferDirection, Hal, PhysAddr};

use crate::{BAR_STRIDE, BOUNCE_PAGES, BouncePool, DMA_BASE, MMIO_BASE, RawConfig, ShadowConfig};

const PAGE: u64 = 4096;
/// Bit 1 of the command register: respond to memory accesses.
const MEMORY_SPACE: u32 = 1 << 1;
/// Bit 2: master the bus (DMA).
const BUS_MASTER: u32 = 1 << 2;

/// What the HAL knows about the device it drives. A driver process drives one device.
struct Device {
    /// The PciDevice capability.
    slot: u64,
    /// BARs and where they are mapped (memory BARs only).
    bars: [Bar; 6],
    mapped: [Option<u64>; 6],
    /// Next free page for `dma_alloc`.
    next_dma: u64,
    /// The bounce pool: its virtual and physical base, and the allocator.
    pool_va: u64,
    pool_phys: u64,
    pool: BouncePool,
}

static DEVICE: SpinLock<Option<Device>> = SpinLock::new(None);

fn with_device<R>(f: impl FnOnce(&mut Device) -> R) -> R {
    let mut guard = DEVICE.lock();
    f(guard.as_mut().expect("carv_virtio::open has not run"))
}

/// Configuration access through the PciDevice capability.
#[derive(Clone, Copy, Debug)]
struct Kernel(u64);

impl RawConfig for Kernel {
    fn read(&self, offset: u64) -> u32 {
        sys::pci_config_read(self.0, offset).unwrap_or(u32::MAX)
    }

    fn write(&mut self, offset: u64, value: u32) {
        // Refused writes (identity registers, the interrupt line) are simply dropped, as a
        // read-only register would drop them.
        let _ = sys::pci_config_write(self.0, offset, value);
    }
}

/// Why [`open`] failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// A capability method failed.
    Sys(carv_rt::SysError),
    /// `virtio-drivers` rejected the device.
    Virtio(virtio_drivers::transport::pci::VirtioPciError),
    /// The device did not finish resetting within [`RESET_POLLS`] polls.
    ResetTimeout,
}

/// Polls (each followed by a yield) to wait for a device reset to complete.
pub const RESET_POLLS: u32 = 100_000;

impl From<carv_rt::SysError> for OpenError {
    fn from(e: carv_rt::SysError) -> Self {
        Self::Sys(e)
    }
}

/// Sets up the device behind the PciDevice capability in `slot` for `virtio-drivers`: maps its memory BARs at [`MMIO_BASE`], maps the bounce
/// pool at [`DMA_BASE`], enables memory decoding, resets the device, then enables bus mastering
/// and returns the transport.
/// Call once per process.
pub fn open(slot: u64) -> Result<PciTransport, OpenError> {
    let mut bars = [Bar::default(); 6];
    let mut mapped = [None; 6];
    for (i, bar) in bars.iter_mut().enumerate() {
        let (word, size) = sys::pci_bar_info(slot, i as u64)?;
        *bar = Bar::from_words(word, size);
        if bar.is_memory() && bar.size <= BAR_STRIDE && bar.address.is_multiple_of(PAGE) {
            let va = MMIO_BASE + i as u64 * BAR_STRIDE;
            sys::pci_bar_map(slot, i as u64, va, Space::Own)?;
            mapped[i] = Some(va);
        }
    }
    let pool_phys = sys::pci_dma_map(slot, DMA_BASE, BOUNCE_PAGES, Space::Own)?;
    *DEVICE.lock() = Some(Device {
        slot,
        bars,
        mapped,
        next_dma: DMA_BASE + BOUNCE_PAGES * PAGE,
        pool_va: DMA_BASE,
        pool_phys,
        pool: BouncePool::new((BOUNCE_PAGES * PAGE) as usize),
    });
    // Memory decoding only for now: a previous run of this driver may have been killed with
    // its virtqueues live, and the kernel only turned bus mastering off. Bus mastering comes
    // back on after the device has been reset, so it cannot resume DMA into frames the kernel
    // has since handed to someone else.
    let mut kernel = Kernel(slot);
    let command = kernel.read(carv_abi::pci::COMMAND_REGISTER) & 0xffff & !BUS_MASTER;
    kernel.write(carv_abi::pci::COMMAND_REGISTER, command | MEMORY_SPACE);
    let mut root = PciRoot::new(ShadowConfig::new(kernel, &bars));
    // `ShadowConfig` reaches the one function the capability names, whatever this says.
    let function = DeviceFunction {
        bus: 0,
        device: 0,
        function: 0,
    };
    // SAFETY: this process creates one transport at most: a second `open` fails at
    // `pci_dma_map` above, because the kernel refuses to map over the bounce pool, which stays
    // mapped until the process ends. Nothing else here touches the device while a driver uses
    // the transport: `root` goes unused, and the command register is written before it returns.
    let mut transport = unsafe { PciTransport::new::<CarvHal, _>(&mut root, function) }
        .map_err(OpenError::Virtio)?;
    // Virtio 1.2 §4.1.4.3.1: after writing 0 to `device_status` the driver waits until it
    // reads back 0, which means the reset (and any DMA it stops) is complete.
    transport.set_status(DeviceStatus::empty());
    let mut polls = 0u32;
    while !transport.get_status().is_empty() {
        polls += 1;
        if polls >= RESET_POLLS {
            return Err(OpenError::ResetTimeout);
        }
        sys::yield_now();
    }
    Kernel(slot).write(
        carv_abi::pci::COMMAND_REGISTER,
        command | MEMORY_SPACE | BUS_MASTER,
    );
    Ok(transport)
}

/// The `virtio_drivers` HAL for a CarvOS driver process (after [`open`]).
#[derive(Debug)]
pub struct CarvHal;

// SAFETY: `dma_alloc` returns pages the kernel just mapped for this process alone, zeroed, page
// aligned and physically contiguous, at addresses never handed out twice; `mmio_phys_to_virt`
// only returns addresses inside BARs mapped by `open`; `share` hands the device a bounce range
// no other buffer uses until `unshare` returns it. `access_platform` changes nothing: CarvOS
// programs no IOMMU, so the device uses physical addresses either way.
unsafe impl Hal for CarvHal {
    fn dma_alloc(
        pages: usize,
        _direction: BufferDirection,
        _access_platform: bool,
    ) -> (PhysAddr, NonNull<u8>) {
        with_device(|d| {
            let va = d.next_dma;
            let phys = sys::pci_dma_map(d.slot, va, pages as u64, Space::Own)
                .unwrap_or_else(|e| panic!("carv-virtio: DMA allocation of {pages} pages: {e:?}"));
            d.next_dma += pages as u64 * PAGE;
            (
                phys,
                NonNull::new(va as *mut u8).expect("DMA_BASE is not null"),
            )
        })
    }

    unsafe fn dma_dealloc(
        _paddr: PhysAddr,
        _vaddr: NonNull<u8>,
        _pages: usize,
        _access_platform: bool,
    ) -> i32 {
        // DMA pages stay mapped until the process ends (the kernel refuses to unmap them while
        // the device might write to them); devices are set up once per run, so nothing grows.
        0
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, size: usize) -> NonNull<u8> {
        with_device(|d| {
            let va = d
                .bars
                .iter()
                .zip(d.mapped)
                .find_map(|(bar, va)| {
                    let va = va?;
                    bar.covers(paddr, size as u64)
                        .then(|| va + (paddr - bar.address))
                })
                .unwrap_or_else(|| panic!("carv-virtio: {paddr:#x}+{size} is in no mapped BAR"));
            NonNull::new(va as *mut u8).expect("MMIO_BASE is not null")
        })
    }

    unsafe fn share(
        buffer: NonNull<[u8]>,
        direction: BufferDirection,
        _access_platform: bool,
    ) -> PhysAddr {
        let len = buffer.len();
        with_device(|d| {
            let offset = d
                .pool
                .alloc(len)
                .unwrap_or_else(|| panic!("carv-virtio: bounce pool full ({len} bytes)"));
            let bounce = (d.pool_va + offset as u64) as *mut u8;
            if direction != BufferDirection::DeviceToDriver {
                // SAFETY: the caller guarantees `buffer` is valid for `len` bytes and not
                // accessed elsewhere during this call; `bounce` is `len` bytes of the pool this
                // process mapped, reserved just now.
                unsafe {
                    core::ptr::copy_nonoverlapping(buffer.as_ptr().cast::<u8>(), bounce, len)
                };
            }
            d.pool_phys + offset as u64
        })
    }

    unsafe fn unshare(
        paddr: PhysAddr,
        buffer: NonNull<[u8]>,
        direction: BufferDirection,
        _access_platform: bool,
    ) {
        let len = buffer.len();
        with_device(|d| {
            let offset = (paddr - d.pool_phys) as usize;
            if direction != BufferDirection::DriverToDevice {
                let bounce = (d.pool_va + offset as u64) as *const u8;
                // SAFETY: `paddr` came from `share` for this buffer, so `bounce` is its `len`
                // reserved bytes; the device is done with them, and the caller guarantees
                // `buffer` is valid and unaliased.
                unsafe {
                    core::ptr::copy_nonoverlapping(bounce, buffer.as_ptr().cast::<u8>(), len)
                };
            }
            d.pool.free(offset, len);
        })
    }
}
