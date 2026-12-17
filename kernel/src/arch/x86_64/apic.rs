//! Local APIC (xAPIC, memory-mapped) and its timer (P1.5).
//!
//! The APIC registers live at the physical base from `IA32_APIC_BASE`, normally `0xFEE0_0000`.
//! That is device memory, not RAM, so Limine's direct map does not cover it (a write there
//! page-faulted on the first attempt); [`init`] maps the page uncached at
//! [`super::super::super::mm::paging::KERNEL_MMIO_BASE`] and reaches it with volatile accesses.
//! The timer runs periodically at 1 kHz on
//! [`TIMER_VECTOR`] after being calibrated against the HPET (with a PIT fallback); every tick bumps
//! [`ticks`]. Hardware
//! IRQ routing to user space (I/O APIC, `Irq` capabilities) is in [`super::ioapic`] (P2.8).

use core::sync::atomic::{AtomicU64, Ordering};

use x86_64::registers::model_specific::Msr;
use x86_64::structures::idt::InterruptStackFrame;

use x86_64::PhysAddr;
use x86_64::VirtAddr;
use x86_64::structures::paging::Page;

use super::{hpet::Hpet, pit};
use crate::mm::paging;

/// IDT vector the timer fires on (first vector past the CPU exceptions).
pub const TIMER_VECTOR: u8 = 32;
/// Vector the APIC reports spurious interrupts on; its handler does nothing (no EOI either).
pub const SPURIOUS_VECTOR: u8 = 0xFF;
/// Timer frequency the kernel keeps.
pub const TIMER_HZ: u64 = 1000;

const IA32_APIC_BASE: u32 = 0x1B;
const APIC_BASE_ENABLE: u64 = 1 << 11;

// Register offsets (xAPIC).
const REG_ID: u64 = 0x020;
const REG_TPR: u64 = 0x080;
const REG_EOI: u64 = 0x0B0;
const REG_SVR: u64 = 0x0F0;
const REG_LVT_TIMER: u64 = 0x320;
const REG_TIMER_INITIAL: u64 = 0x380;
const REG_TIMER_CURRENT: u64 = 0x390;
const REG_TIMER_DIVIDE: u64 = 0x3E0;

const SVR_ENABLE: u32 = 1 << 8;
const LVT_MASKED: u32 = 1 << 16;
const LVT_PERIODIC: u32 = 1 << 17;
/// The LVT timer-mode field (bits 17–18: one-shot, periodic, TSC-deadline, reserved).
const LVT_MODE: u32 = 0b11 << 17;
/// Divide-configuration value for "divide by 16".
const DIVIDE_BY_16: u32 = 0b0011;
const CALIBRATION_MS: u64 = 10;

/// Virtual address of the register page once [`init`] has run (0 before).
static BASE: AtomicU64 = AtomicU64::new(0);
/// Timer interrupts handled since [`init`].
static TICKS: AtomicU64 = AtomicU64::new(0);
/// The initial count [`init`] programmed for the periodic timer (0 before).
static PERIOD: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static HPET_TICKS_PER_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static PIT_TICKS_PER_MS: AtomicU64 = AtomicU64::new(0);

/// What [`init`] found and programmed; printed at boot.
#[derive(Clone, Copy, Debug)]
pub struct Info {
    /// Physical base of the register page.
    pub phys_base: u64,
    /// This CPU's APIC id.
    pub id: u32,
    /// Timer ticks (after divide-by-16) per millisecond used for the periodic timer.
    pub ticks_per_ms: u32,
    /// Timer ticks per millisecond measured against the HPET, if one was available.
    pub hpet_ticks_per_ms: Option<u32>,
    /// Timer ticks per millisecond measured against the PIT reference.
    pub pit_ticks_per_ms: u32,
}

fn read(reg: u64) -> u32 {
    let base = BASE.load(Ordering::Relaxed);
    debug_assert!(base != 0, "apic used before init");
    // SAFETY: `base` is the HHDM alias of the APIC register page, set by `init`; registers are
    // 32-bit, 16-byte aligned, and reads have no side effects except on EOI/ISR (not read here).
    unsafe { core::ptr::read_volatile((base + reg) as *const u32) }
}

fn write(reg: u64, value: u32) {
    let base = BASE.load(Ordering::Relaxed);
    debug_assert!(base != 0, "apic used before init");
    // SAFETY: as in `read`; the caller only writes documented register values.
    unsafe { core::ptr::write_volatile((base + reg) as *mut u32, value) }
}

/// Enables the local APIC, calibrates its timer against `hpet` (or the PIT when absent), and starts
/// it periodic at [`TIMER_HZ`]. The PIT measurement is retained as an independent reference. Call
/// once, after paging and the IDT are up and the PICs are masked; interrupts may stay disabled —
/// the timer simply queues its first tick.
///
/// # Panics
/// If the register page cannot be mapped, or either calibration measures no APIC timer ticks.
pub fn init(hpet: Option<&Hpet>) -> Info {
    let mut msr = Msr::new(IA32_APIC_BASE);
    // SAFETY: IA32_APIC_BASE exists on every x86_64 CPU; we only set the global-enable bit and
    // keep the base the firmware chose.
    let raw = unsafe {
        let v = msr.read();
        if v & APIC_BASE_ENABLE == 0 {
            msr.write(v | APIC_BASE_ENABLE);
        }
        v | APIC_BASE_ENABLE
    };
    let phys_base = raw & 0x000F_FFFF_FFFF_F000;
    let page = Page::containing_address(VirtAddr::new(paging::KERNEL_MMIO_BASE));
    // SAFETY: `phys_base` is the local APIC register page reported by IA32_APIC_BASE — device
    // memory, never RAM the frame allocator covers.
    if let Err(e) = unsafe { paging::map_mmio(page, PhysAddr::new(phys_base)) } {
        panic!("mapping the local APIC page {phys_base:#x}: {e}");
    }
    BASE.store(page.start_address().as_u64(), Ordering::Relaxed);

    write(REG_SVR, SVR_ENABLE | u32::from(SPURIOUS_VECTOR));
    write(REG_TPR, 0);
    write(REG_LVT_TIMER, LVT_MASKED);
    write(REG_TIMER_DIVIDE, DIVIDE_BY_16);

    let pit_ticks_per_ms = calibrate_pit();
    let hpet_ticks_per_ms = hpet.and_then(calibrate_hpet);
    let ticks_per_ms = hpet_ticks_per_ms.unwrap_or(pit_ticks_per_ms);
    #[cfg(test)]
    {
        HPET_TICKS_PER_MS.store(u64::from(hpet_ticks_per_ms.unwrap_or(0)), Ordering::Relaxed);
        PIT_TICKS_PER_MS.store(u64::from(pit_ticks_per_ms), Ordering::Relaxed);
    }

    // 1 kHz periodic on TIMER_VECTOR.
    TICKS.store(0, Ordering::Relaxed);
    write(REG_LVT_TIMER, LVT_PERIODIC | u32::from(TIMER_VECTOR));
    let period = ticks_per_ms * (1000 / TIMER_HZ) as u32;
    PERIOD.store(u64::from(period), Ordering::Relaxed);
    write(REG_TIMER_INITIAL, period);

    Info {
        phys_base,
        id: read(REG_ID) >> 24,
        ticks_per_ms,
        hpet_ticks_per_ms,
        pit_ticks_per_ms,
    }
}

/// PIT calibrations taken; the smallest wins (see [`calibrate_pit`]).
const PIT_ROUNDS: usize = 3;
/// HPET calibrations tried before giving up on a clean one (see [`calibrate_hpet`]).
const HPET_ROUNDS: usize = 8;
/// Most femtoseconds the HPET may advance across the APIC counter start or read for a clean
/// sample.
const HPET_READ_SLACK_FS: u64 = 50 * 1_000_000_000;

/// APIC timer ticks counted while `wait` waits [`CALIBRATION_MS`].
fn count_during(wait: impl FnOnce(u64)) -> u32 {
    write(REG_TIMER_INITIAL, u32::MAX);
    wait(CALIBRATION_MS);
    let elapsed = u32::MAX - read(REG_TIMER_CURRENT);
    write(REG_TIMER_INITIAL, 0);
    elapsed
}

/// Calibrates against the PIT. A wait can only overshoot (a vCPU descheduled after the PIT
/// fired still counts APIC ticks), which inflates the result and slows the timer, so the
/// smallest of [`PIT_ROUNDS`] measurements is the closest.
fn calibrate_pit() -> u32 {
    let ticks_per_ms = (0..PIT_ROUNDS)
        .map(|_| count_during(pit::busy_wait_ms) / CALIBRATION_MS as u32)
        .min()
        .unwrap_or(0);
    assert!(
        ticks_per_ms > 0,
        "APIC timer did not count during calibration"
    );
    ticks_per_ms
}

/// Calibrates against the HPET, dividing by the time that actually passed rather than the time
/// asked for, so an overshooting wait does not skew the rate. The HPET is read on both sides
/// of the write that starts the APIC count and of the read that ends it; a sample where either
/// pair is more than [`HPET_READ_SLACK_FS`] apart (the CPU was away between them) is taken
/// again. `None` after [`HPET_ROUNDS`] unclean samples: boot then keeps the PIT calibration
/// rather than panicking, so a host too busy for a clean HPET window cannot stop the kernel.
fn calibrate_hpet(clock: &Hpet) -> Option<u32> {
    for _ in 0..HPET_ROUNDS {
        let pre = clock.now();
        write(REG_TIMER_INITIAL, u32::MAX);
        let start = clock.now();
        clock.busy_wait_ms(CALIBRATION_MS);
        let before = clock.now();
        let counted = u64::from(u32::MAX - read(REG_TIMER_CURRENT));
        let after = clock.now();
        write(REG_TIMER_INITIAL, 0);
        let sample = HpetSample {
            counted,
            start_gap_fs: clock.elapsed_fs(pre, start),
            run_fs: clock.elapsed_fs(start, before),
            end_gap_fs: clock.elapsed_fs(before, after),
        };
        if let Some(ticks_per_ms) = sample.ticks_per_ms() {
            assert!(
                ticks_per_ms > 0,
                "APIC timer did not count during calibration"
            );
            return Some(ticks_per_ms);
        }
    }
    None
}

/// One HPET calibration measurement: APIC ticks counted and the HPET times around it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HpetSample {
    /// APIC timer ticks counted between the start write and the end read.
    pub counted: u64,
    /// HPET femtoseconds across the write that started the APIC count.
    pub start_gap_fs: u64,
    /// HPET femtoseconds from just after the start write to just before the end read.
    pub run_fs: u64,
    /// HPET femtoseconds across the read that ended the APIC count.
    pub end_gap_fs: u64,
}

impl HpetSample {
    /// APIC ticks per millisecond, divided by the time that actually passed (`run_fs`), not
    /// the time asked for. `None` when either endpoint gap is over [`HPET_READ_SLACK_FS`] (the
    /// CPU was away and the count cannot be placed in time) or no time passed.
    pub(crate) fn ticks_per_ms(self) -> Option<u32> {
        if self.start_gap_fs > HPET_READ_SLACK_FS
            || self.end_gap_fs > HPET_READ_SLACK_FS
            || self.run_fs == 0
        {
            return None;
        }
        let rate = u128::from(self.counted) * u128::from(Hpet::FS_PER_MS) / u128::from(self.run_fs);
        Some(u32::try_from(rate).unwrap_or(u32::MAX))
    }
}

/// Returns the HPET and PIT calibration measurements captured during [`init`].
#[cfg(test)]
pub(crate) fn calibration_ticks_per_ms() -> (Option<u32>, u32) {
    let hpet = HPET_TICKS_PER_MS.load(Ordering::Relaxed) as u32;
    (
        (hpet != 0).then_some(hpet),
        PIT_TICKS_PER_MS.load(Ordering::Relaxed) as u32,
    )
}

/// This CPU's local APIC id.
pub fn id() -> u8 {
    (read(REG_ID) >> 24) as u8
}

/// Timer ticks since [`init`] (1 kHz once interrupts are enabled).
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Whether the timer registers still hold what [`init`] programmed: periodic and unmasked on
/// [`TIMER_VECTOR`], divide by 16, and the calibrated period as initial count. With the
/// calibration checked against the HPET and the PIT, this pins the timer's rate without counting
/// interrupts, which an emulator may drop or merge when its host is busy.
pub fn timer_programmed() -> bool {
    let period = PERIOD.load(Ordering::Relaxed);
    read(REG_LVT_TIMER) & (LVT_MODE | LVT_MASKED | 0xff) == LVT_PERIODIC | u32::from(TIMER_VECTOR)
        && read(REG_TIMER_DIVIDE) & 0b1011 == DIVIDE_BY_16
        && period != 0
        && u64::from(read(REG_TIMER_INITIAL)) == period
}

/// Whether `ticks` timer interrupts in `ms` milliseconds is consistent with a running 1 kHz
/// timer: at least one arrived, and no more than 10% over the rate. Fewer than the rate is
/// accepted: under emulation (QEMU's TCG) a descheduled vCPU loses periodic interrupts, so a
/// busy host showed as few as 43 in 100 ms. More than the rate never comes from that, so a
/// timer running too fast still fails.
pub const fn tick_count_plausible(ticks: u64, ms: u64) -> bool {
    ticks >= 1 && ticks * 100 <= ms * (TIMER_HZ / 1000) * 110
}

/// Signals end-of-interrupt for the interrupt being handled.
pub fn eoi() {
    write(REG_EOI, 0);
}

/// Vector 32: count the tick, acknowledge it, then let the scheduler charge the running thread
/// and preempt it if it was in ring 3 (kernel code is never preempted).
pub extern "x86-interrupt" fn timer_interrupt(frame: InterruptStackFrame) {
    TICKS.fetch_add(1, Ordering::Relaxed);
    eoi();
    crate::scheduler::timer_tick(frame.code_segment.rpl() == x86_64::PrivilegeLevel::Ring3);
}

/// Vector 0xFF: a spurious interrupt needs no EOI and no work.
pub extern "x86-interrupt" fn spurious_interrupt(_frame: InterruptStackFrame) {}
