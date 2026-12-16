//! PCI configuration access for `virtio-drivers`, over a raw accessor with BAR emulation.

use carv_pci::{Bar, BarShadow};
use virtio_drivers::transport::pci::bus::{ConfigurationAccess, DeviceFunction};

/// Raw 32-bit configuration access to the one function a driver holds (on the target, the
/// `PCI_CONFIG_READ`/`WRITE` methods of its PciDevice capability).
pub trait RawConfig {
    /// Reads the register at `offset`.
    fn read(&self, offset: u64) -> u32;
    /// Writes the register at `offset`; the kernel ignores writes it refuses.
    fn write(&mut self, offset: u64, value: u32);
}

/// `virtio_drivers` configuration access for one function: BAR registers come from a
/// [`BarShadow`], everything else from the [`RawConfig`]. Every device-function argument names
/// the one function the driver holds, whatever its number.
#[derive(Clone, Debug)]
pub struct ShadowConfig<R: RawConfig> {
    raw: R,
    bars: BarShadow,
}

impl<R: RawConfig> ShadowConfig<R> {
    /// Wraps `raw` for a function with these BARs (as `PCI_BAR_INFO` reports them).
    pub fn new(raw: R, bars: &[Bar; 6]) -> Self {
        Self {
            raw,
            bars: BarShadow::new(bars),
        }
    }
}

impl<R: RawConfig + Clone> ConfigurationAccess for ShadowConfig<R> {
    fn read_word(&self, _device_function: DeviceFunction, register_offset: u8) -> u32 {
        let offset = u64::from(register_offset);
        self.bars
            .read(offset)
            .unwrap_or_else(|| self.raw.read(offset))
    }

    fn write_word(&mut self, _device_function: DeviceFunction, register_offset: u8, data: u32) {
        let offset = u64::from(register_offset);
        if !self.bars.write(offset, data) {
            self.raw.write(offset, data);
        }
    }

    unsafe fn unsafe_clone(&self) -> Self {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carv_abi::pci::bar;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::vec::Vec;
    use virtio_drivers::transport::pci::bus::{BarInfo, Command, MemoryBarType, PciRoot};

    /// A fake function: 256 bytes of registers; records every write that reaches it.
    #[derive(Clone)]
    struct Fake {
        regs: Rc<RefCell<[u32; 64]>>,
        writes: Rc<RefCell<Vec<(u64, u32)>>>,
    }

    impl RawConfig for Fake {
        fn read(&self, offset: u64) -> u32 {
            self.regs.borrow()[offset as usize / 4]
        }
        fn write(&mut self, offset: u64, value: u32) {
            self.writes.borrow_mut().push((offset, value));
            self.regs.borrow_mut()[offset as usize / 4] = value;
        }
    }

    #[test]
    fn virtio_drivers_sizes_bars_without_touching_the_real_registers() {
        let fake = Fake {
            regs: Rc::new(RefCell::new([0; 64])),
            writes: Rc::new(RefCell::new(Vec::new())),
        };
        fake.regs.borrow_mut()[0] = 0x1042_1af4;
        fake.regs.borrow_mut()[1] = 0x0010_0000 | 0x2; // capabilities list, memory decoding on
        let mut bars = [Bar::default(); 6];
        bars[1] = Bar {
            address: 0xfebd_1000,
            size: 0x1000,
            flags: 0,
        };
        bars[4] = Bar {
            address: 0x80_0000_4000,
            size: 0x4000,
            flags: bar::WIDE | bar::PREFETCHABLE,
        };
        let df = DeviceFunction {
            bus: 0,
            device: 2,
            function: 0,
        };
        let mut root = PciRoot::new(ShadowConfig::new(fake.clone(), &bars));
        assert_eq!(
            root.bar_info(df, 4).unwrap(),
            Some(BarInfo::Memory {
                address_type: MemoryBarType::Width64,
                prefetchable: true,
                address: 0x80_0000_4000,
                size: 0x4000,
            })
        );
        assert_eq!(
            root.bar_info(df, 1).unwrap(),
            Some(BarInfo::Memory {
                address_type: MemoryBarType::Width32,
                prefetchable: false,
                address: 0xfebd_1000,
                size: 0x1000,
            })
        );
        root.set_command(df, Command::MEMORY_SPACE | Command::BUS_MASTER);
        let writes = fake.writes.borrow();
        assert!(
            writes.iter().all(|(offset, _)| *offset == 0x04),
            "only the command register reached the device: {writes:?}"
        );
        assert_eq!(writes.last(), Some(&(0x04, 0x6)));
    }
}
