//! PCI logic shared by the kernel and user-space drivers (ADR-0006), pure and host-tested.
//!
//! - [`decode_bar`] turns a BAR register's value and its sizing read-back into a [`Bar`]: the
//!   kernel sizes every BAR of a function once, when a driver first gets a `PciDevice`
//!   capability, and reports it through `PCI_BAR_INFO`.
//! - [`BarShadow`] lets a driver run code that sizes BARs itself (the `virtio-drivers` crate
//!   writes all ones to a BAR register and reads the mask back, then restores it). The kernel
//!   refuses writes to BAR registers, so that a driver can never move a BAR over RAM and then
//!   map it; the shadow answers those accesses from the kernel's description instead, exactly as
//!   the hardware would.
//! - [`config_writable`] is the rule the kernel applies to `PCI_CONFIG_WRITE`.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use carv_abi::pci::{self, bar};

/// Offset of BAR 0 in a type-0 configuration header.
pub const BAR0: u64 = 0x10;
/// Offset just past BAR 5.
pub const BAR_END: u64 = BAR0 + 4 * pci::BARS;

/// One base address register, as the firmware assigned it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bar {
    /// Base address (memory) or first port (I/O), without flag bits.
    pub address: u64,
    /// Size in bytes; 0 for an unimplemented BAR or the upper half of a 64-bit one.
    pub size: u64,
    /// [`carv_abi::pci::bar`] flags.
    pub flags: u64,
}

impl Bar {
    /// The `PCI_BAR_INFO` address word: the address with the flags in its low bits.
    pub const fn word(&self) -> u64 {
        self.address | self.flags
    }

    /// Builds a BAR back from `PCI_BAR_INFO`'s two result words.
    /// An I/O BAR's flags are only bits 0–1 (bits 2–3 are port bits); a memory BAR's are 0–3.
    pub const fn from_words(word: u64, size: u64) -> Self {
        let flags = if word & bar::IO != 0 {
            bar::IO_FLAGS
        } else {
            bar::FLAGS
        };
        Self {
            address: word & !flags,
            size,
            flags: word & flags,
        }
    }

    /// Whether this is a memory BAR that exists.
    pub const fn is_memory(&self) -> bool {
        self.size != 0 && self.flags & bar::IO == 0
    }

    /// Whether the BAR covers the bytes `[address, address + len)`.
    pub const fn covers(&self, address: u64, len: u64) -> bool {
        match address.checked_add(len) {
            Some(end) => {
                self.size != 0 && address >= self.address && end <= self.address + self.size
            }
            None => false,
        }
    }
}

/// Decodes BAR `index` from the register values the firmware left (`original`, the register
/// and, for a 64-bit BAR, the next one) and the values read back after writing all ones to both
/// (`sized`). Returns the BAR and how many registers it takes (1 or 2). An unimplemented BAR
/// decodes as size 0.
pub fn decode_bar(original: [u32; 2], sized: [u32; 2]) -> (Bar, u64) {
    let lo = original[0];
    if lo & 1 == 1 {
        // I/O space: bits 2.. are the port; 16-bit decoders read back the top bits as zero.
        let mask = sized[0] & !0x3;
        let size = if mask == 0 {
            0
        } else {
            u64::from((!mask).wrapping_add(1) & 0xffff)
        };
        let bar = Bar {
            address: u64::from(lo & !0x3),
            size,
            flags: bar::IO,
        };
        return (bar, 1);
    }
    let wide = (lo >> 1) & 0b11 == 0b10;
    let prefetchable = lo & 0b1000 != 0;
    let mut flags = 0;
    if wide {
        flags |= bar::WIDE;
    }
    if prefetchable {
        flags |= bar::PREFETCHABLE;
    }
    let (address, mask) = if wide {
        (
            u64::from(original[1]) << 32 | u64::from(lo & !0xf),
            u64::from(sized[1]) << 32 | u64::from(sized[0] & !0xf),
        )
    } else {
        (
            u64::from(lo & !0xf),
            u64::from(sized[0] & !0xf) | 0xffff_ffff_0000_0000,
        )
    };
    let size = if mask & 0xffff_ffff == 0 && !wide || mask == 0 {
        0
    } else {
        (!mask).wrapping_add(1)
    };
    (
        Bar {
            address,
            size,
            flags,
        },
        if wide { 2 } else { 1 },
    )
}

/// Whether `PCI_CONFIG_WRITE` may write the 32-bit register at `offset`: the command/status
/// register and everything from [`carv_abi::pci::FIRST_OPEN_REGISTER`] on (capabilities such as
/// MSI-X and virtio's, and device-specific space). Identity registers, BARs, the expansion ROM
/// and the interrupt line are the firmware's.
pub const fn config_writable(offset: u64) -> bool {
    offset == pci::COMMAND_REGISTER
        || (offset >= pci::FIRST_OPEN_REGISTER && offset < pci::CONFIG_BYTES)
}

/// Whether `offset` is a valid configuration register offset (4-byte aligned, inside the 4 KiB
/// configuration space).
pub const fn config_offset_valid(offset: u64) -> bool {
    offset.is_multiple_of(4) && offset < pci::CONFIG_BYTES
}

/// Answers a driver's accesses to the BAR registers from the kernel's description of the BARs
/// (see the crate documentation): reads give the register value, or the size mask while the
/// driver is sizing; writes of all ones start sizing and any other write ends it. Every other
/// register is not the shadow's business ([`BarShadow::read`] returns `None`).
#[derive(Clone, Debug, Default)]
pub struct BarShadow {
    /// Register values the firmware left, and the sizing read-back, per BAR register.
    registers: [(u32, u32); 6],
    sizing: [bool; 6],
}

impl BarShadow {
    /// Builds the shadow from the six BARs as `PCI_BAR_INFO` reports them (the upper half of a
    /// 64-bit BAR reports size 0 and is filled in from the lower).
    pub fn new(bars: &[Bar; 6]) -> Self {
        let mut registers = [(0u32, 0u32); 6];
        let mut i = 0;
        while i < 6 {
            let b = bars[i];
            if b.size == 0 {
                i += 1;
                continue;
            }
            if b.flags & bar::IO != 0 {
                let mask = !(b.size as u32 - 1) & !0x3;
                registers[i] = (b.address as u32 | 1, mask | 1);
                i += 1;
                continue;
            }
            let mut type_bits = 0u32;
            if b.flags & bar::WIDE != 0 {
                type_bits |= 0b100;
            }
            if b.flags & bar::PREFETCHABLE != 0 {
                type_bits |= 0b1000;
            }
            let mask = !(b.size - 1);
            registers[i] = (
                b.address as u32 | type_bits,
                (mask as u32 & !0xf) | type_bits,
            );
            if b.flags & bar::WIDE != 0 && i + 1 < 6 {
                registers[i + 1] = ((b.address >> 32) as u32, (mask >> 32) as u32);
                i += 2;
            } else {
                i += 1;
            }
        }
        Self {
            registers,
            sizing: [false; 6],
        }
    }

    fn index(offset: u64) -> Option<usize> {
        (BAR0..BAR_END)
            .contains(&offset)
            .then(|| ((offset - BAR0) / 4) as usize)
    }

    /// The value a read of `offset` returns, if it is a BAR register.
    pub fn read(&self, offset: u64) -> Option<u32> {
        let i = Self::index(offset)?;
        let (value, sized) = self.registers[i];
        Some(if self.sizing[i] { sized } else { value })
    }

    /// Takes a write of `value` to `offset`; returns false if it is not a BAR register (the
    /// caller forwards it to the kernel).
    pub fn write(&mut self, offset: u64, value: u32) -> bool {
        match Self::index(offset) {
            Some(i) => {
                self.sizing[i] = value == u32::MAX;
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_32_bit_64_bit_io_and_absent_bars() {
        // 32-bit non-prefetchable 4 KiB at 0xfebd_1000.
        let (b, n) = decode_bar([0xfebd_1000, 0], [0xffff_f000, 0]);
        assert_eq!((b.address, b.size, b.flags, n), (0xfebd_1000, 0x1000, 0, 1));
        // 64-bit prefetchable 16 KiB at 0x80_0000_4000 (QEMU's virtio modern BAR 4).
        let (b, n) = decode_bar([0x0000_400c, 0x80], [0xffff_c00c, 0xffff_ffff]);
        assert_eq!(
            (b.address, b.size, b.flags, n),
            (0x80_0000_4000, 0x4000, bar::WIDE | bar::PREFETCHABLE, 2)
        );
        // I/O, 32 ports at 0xc040.
        let (b, n) = decode_bar([0xc041, 0], [0xffff_ffe1, 0]);
        assert_eq!((b.address, b.size, b.flags, n), (0xc040, 32, bar::IO, 1));
        // Unimplemented.
        let (b, _) = decode_bar([0, 0], [0, 0]);
        assert_eq!(b.size, 0);
        assert!(!b.is_memory());
        let (io, _) = decode_bar([0x1, 0], [0x1, 0]);
        assert_eq!(io.size, 0);
    }

    #[test]
    fn bar_words_round_trip_and_cover_ranges() {
        let b = Bar {
            address: 0x80_0000_4000,
            size: 0x4000,
            flags: bar::WIDE,
        };
        assert_eq!(Bar::from_words(b.word(), b.size), b);
        assert!(b.is_memory());
        // Four ports at 0xc044: bit 2 is a port bit, not WIDE.
        let (io, _) = decode_bar([0xc045, 0], [0xffff_fffd, 0]);
        assert_eq!((io.address, io.size, io.flags), (0xc044, 4, bar::IO));
        assert_eq!(Bar::from_words(io.word(), io.size), io);
        let shadow = BarShadow::new(&[
            io,
            Bar::default(),
            Bar::default(),
            Bar::default(),
            Bar::default(),
            Bar::default(),
        ]);
        assert_eq!(shadow.read(BAR0), Some(0xc045));
        assert!(b.covers(0x80_0000_4000, 0x4000));
        assert!(b.covers(0x80_0000_7000, 0x1000));
        assert!(!b.covers(0x80_0000_7001, 0x1000));
        assert!(!b.covers(0x80_0000_3fff, 2));
        assert!(!b.covers(u64::MAX, 2));
    }

    #[test]
    fn only_command_and_open_registers_are_writable() {
        assert!(config_writable(0x04));
        assert!(config_writable(0x40));
        assert!(config_writable(0xffc));
        for offset in [0x00, 0x08, 0x0c, 0x10, 0x24, 0x30, 0x3c, 0x1000] {
            assert!(!config_writable(offset), "{offset:#x}");
        }
        assert!(config_offset_valid(0xffc));
        assert!(!config_offset_valid(0x1000));
        assert!(!config_offset_valid(0x42));
    }

    #[test]
    fn shadow_answers_sizing_like_the_hardware() {
        let originals = [
            ([0xfebd_1000u32, 0u32], [0xffff_f000u32, 0u32]),
            ([0x0000_400c, 0x80], [0xffff_c00c, 0xffff_ffff]),
            ([0xc041, 0], [0xffff_ffe1, 0]),
        ];
        // Lay the three out as BAR 0 (32-bit), BAR 1+2 (64-bit) and BAR 3 (I/O).
        let mut bars = [Bar::default(); 6];
        bars[0] = decode_bar(originals[0].0, originals[0].1).0;
        bars[1] = decode_bar(originals[1].0, originals[1].1).0;
        bars[3] = decode_bar(originals[2].0, originals[2].1).0;
        let mut shadow = BarShadow::new(&bars);
        let expect = [
            (0x10, 0xfebd_1000, 0xffff_f000),
            (0x14, 0x0000_400c, 0xffff_c00c),
            (0x18, 0x80, 0xffff_ffff),
            (0x1c, 0xc041, 0xffff_ffe1),
            (0x20, 0, 0),
        ];
        for (offset, value, sized) in expect {
            assert_eq!(shadow.read(offset), Some(value), "{offset:#x}");
            assert!(shadow.write(offset, u32::MAX));
            assert_eq!(shadow.read(offset), Some(sized), "{offset:#x} sized");
            assert!(shadow.write(offset, value));
            assert_eq!(shadow.read(offset), Some(value), "{offset:#x} restored");
        }
        // Decoding what the shadow answers gives the same BARs back.
        let read = |o| shadow.read(o).unwrap();
        let mut sizer = shadow.clone();
        let mut sized = |o| {
            sizer.write(o, u32::MAX);
            sizer.read(o).unwrap()
        };
        let again = decode_bar([read(0x14), read(0x18)], [sized(0x14), sized(0x18)]).0;
        assert_eq!(again, bars[1]);
        assert_eq!(shadow.read(0x04), None);
        assert!(!shadow.write(0x28, 0));
    }
}
