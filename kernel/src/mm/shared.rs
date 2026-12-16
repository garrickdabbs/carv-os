//! Reference counts of frames shared between address spaces (ADR-0006).
//!
//! A Frame object's frame can be mapped into any number of address spaces with `FRAME_MAP`.
//! The frame is freed only when the last holder lets go: the Frame object itself (one reference
//! from creation until it is destroyed) and every mapping (one each, dropped by
//! `ADDRESS_SPACE_UNMAP` or when the address space is destroyed). So destroying a Frame object
//! never leaves another address space mapping freed memory, and a server that mapped a client's
//! buffer cannot be made to fault by the client destroying it.

use alloc::collections::BTreeMap;

use super::frame::{self, Frame};
use crate::sync::{SpinLock, without_interrupts};

/// Holders of each shared frame, by physical address.
static COUNTS: SpinLock<BTreeMap<u64, u32>> = SpinLock::new(BTreeMap::new());

/// Registers a freshly allocated frame with one holder (its Frame object).
pub fn adopt(f: Frame) {
    without_interrupts(|| COUNTS.lock().insert(f.start().as_u64(), 1));
}

/// Adds a holder to a frame registered with [`adopt`]. Returns false (and changes nothing) for a
/// frame that is not shared.
pub fn acquire(f: Frame) -> bool {
    without_interrupts(|| match COUNTS.lock().get_mut(&f.start().as_u64()) {
        Some(n) => {
            *n += 1;
            true
        }
        None => false,
    })
}

/// Drops one holder; frees the frame when it was the last.
///
/// # Panics
/// If the frame is not shared: a mapping or object released a reference it never held.
pub fn release(f: Frame) {
    let last = without_interrupts(|| {
        let mut counts = COUNTS.lock();
        let n = counts
            .get_mut(&f.start().as_u64())
            .unwrap_or_else(|| panic!("releasing unshared frame {:#x}", f.start().as_u64()));
        *n -= 1;
        if *n == 0 {
            counts.remove(&f.start().as_u64());
            true
        } else {
            false
        }
    });
    if last {
        frame::free(f);
    }
}

/// How many holders `f` has (0: not shared). For tests and diagnostics.
#[cfg_attr(not(test), allow(dead_code))]
pub fn holders(f: Frame) -> u32 {
    without_interrupts(|| COUNTS.lock().get(&f.start().as_u64()).copied().unwrap_or(0))
}
