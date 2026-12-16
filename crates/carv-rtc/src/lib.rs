//! The CMOS real-time clock (P4.4), pure and host-tested: reading its registers consistently,
//! decoding them (BCD or binary, 12- or 24-hour), and converting between calendar dates and
//! Unix time. The `timed` service does the port I/O through an IoPort capability for ports
//! 0x70–0x71 (ADR-0005) and serves the result.
//!
//! The RTC keeps no time zone: CarvOS treats it as UTC, which is what QEMU's default
//! `-rtc base=utc` gives.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use core::fmt;

/// Register: seconds.
pub const SECONDS: u8 = 0x00;
/// Register: minutes.
pub const MINUTES: u8 = 0x02;
/// Register: hours (bit 7 is PM in 12-hour mode).
pub const HOURS: u8 = 0x04;
/// Register: day of the month.
pub const DAY: u8 = 0x07;
/// Register: month.
pub const MONTH: u8 = 0x08;
/// Register: year within the century.
pub const YEAR: u8 = 0x09;
/// Register: status A (bit 7: update in progress).
pub const STATUS_A: u8 = 0x0a;
/// Register: status B (bit 1: 24-hour mode, bit 2: binary rather than BCD).
pub const STATUS_B: u8 = 0x0b;
/// Register: century (BCD or binary like the others), where the firmware keeps one. 0x32 is
/// the conventional location, and QEMU's; the ACPI FADT can name another.
pub const CENTURY: u8 = 0x32;

const UPDATE_IN_PROGRESS: u8 = 0x80;
const BINARY: u8 = 0x04;
const HOURS_24: u8 = 0x02;
const PM: u8 = 0x80;

/// Access to the CMOS registers (`timed` implements it with port I/O, tests with an array).
pub trait Cmos {
    /// Reads register `register`.
    fn read(&mut self, register: u8) -> u8;
}

/// The clock registers as read, before decoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Raw {
    /// [`SECONDS`].
    pub seconds: u8,
    /// [`MINUTES`].
    pub minutes: u8,
    /// [`HOURS`].
    pub hours: u8,
    /// [`DAY`].
    pub day: u8,
    /// [`MONTH`].
    pub month: u8,
    /// [`YEAR`].
    pub year: u8,
    /// [`CENTURY`].
    pub century: u8,
    /// [`STATUS_B`].
    pub status_b: u8,
}

impl Raw {
    fn read_once(cmos: &mut impl Cmos) -> Self {
        Self {
            seconds: cmos.read(SECONDS),
            minutes: cmos.read(MINUTES),
            hours: cmos.read(HOURS),
            day: cmos.read(DAY),
            month: cmos.read(MONTH),
            year: cmos.read(YEAR),
            century: cmos.read(CENTURY),
            status_b: cmos.read(STATUS_B),
        }
    }
}

/// Reads the clock registers consistently: waits until no update is in progress, then reads
/// them until two reads in a row agree (an update can still start in between). Gives up after
/// `attempts` reads.
pub fn read_stable(cmos: &mut impl Cmos, attempts: usize) -> Option<Raw> {
    let mut previous: Option<Raw> = None;
    for _ in 0..attempts {
        if cmos.read(STATUS_A) & UPDATE_IN_PROGRESS != 0 {
            previous = None;
            continue;
        }
        let now = Raw::read_once(cmos);
        if previous == Some(now) {
            return Some(now);
        }
        previous = Some(now);
    }
    None
}

/// A UTC calendar date and time of day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DateTime {
    /// Year, e.g. 2026.
    pub year: u32,
    /// Month, 1–12.
    pub month: u8,
    /// Day of the month, 1–31.
    pub day: u8,
    /// Hour, 0–23.
    pub hour: u8,
    /// Minute, 0–59.
    pub minute: u8,
    /// Second, 0–59.
    pub second: u8,
}

fn from_bcd(v: u8) -> Option<u8> {
    let (hi, lo) = (v >> 4, v & 0xf);
    (hi < 10 && lo < 10).then_some(hi * 10 + lo)
}

/// Decodes the registers; `None` if a field is out of range (a clock that was never set, or a
/// read that caught garbage). A century register outside 19–21 is ignored and 20 assumed.
pub fn decode(raw: &Raw) -> Option<DateTime> {
    let binary = raw.status_b & BINARY != 0;
    let num = |v: u8| if binary { Some(v) } else { from_bcd(v) };
    let twelve_hour = raw.status_b & HOURS_24 == 0;
    // The PM bit only means something in 12-hour mode; in 24-hour mode it makes the hour invalid.
    let pm = twelve_hour && raw.hours & PM != 0;
    let mut hour = num(if twelve_hour {
        raw.hours & !PM
    } else {
        raw.hours
    })?;
    if twelve_hour {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour %= 12;
        if pm {
            hour += 12;
        }
    }
    let century = match num(raw.century) {
        Some(c @ 19..=21) => u32::from(c),
        _ => 20,
    };
    let t = DateTime {
        year: century * 100 + u32::from(num(raw.year).filter(|y| *y <= 99)?),
        month: num(raw.month)?,
        day: num(raw.day)?,
        hour,
        minute: num(raw.minutes)?,
        second: num(raw.seconds)?,
    };
    t.valid().then_some(t)
}

const fn leap(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

const fn days_in_month(year: u32, month: u8) -> u8 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to the given date (proleptic Gregorian; H. Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: u32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl DateTime {
    /// Whether every field is in range for its month and year.
    pub fn valid(&self) -> bool {
        (1..=12).contains(&self.month)
            && self.day >= 1
            && self.day <= days_in_month(self.year, self.month)
            && self.hour < 24
            && self.minute < 60
            && self.second < 60
    }

    /// Seconds since 1970-01-01 00:00:00 UTC (negative before then).
    pub fn unix_seconds(&self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// The date and time `seconds` after 1970-01-01 00:00:00 UTC (H. Hinnant's
    /// `civil_from_days`); `None` for years outside 0–9999.
    pub fn from_unix(seconds: i64) -> Option<Self> {
        let days = seconds.div_euclid(86_400);
        let secs = seconds.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        if !(0..=9999).contains(&year) {
            return None;
        }
        Some(Self {
            year: year as u32,
            month: month as u8,
            day: day as u8,
            hour: (secs / 3600) as u8,
            minute: (secs / 60 % 60) as u8,
            second: (secs % 60) as u8,
        })
    }
}

/// `YYYY-MM-DD HH:MM:SS UTC`.
impl fmt::Display for DateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::format;

    struct Fake {
        regs: [u8; 0x40],
        /// Reads of STATUS_A that report an update in progress before it clears.
        busy: usize,
        /// After this many register reads, the seconds tick once.
        tick_after: Option<usize>,
        reads: usize,
    }

    impl Cmos for Fake {
        fn read(&mut self, register: u8) -> u8 {
            self.reads += 1;
            if self.tick_after == Some(self.reads) {
                self.regs[SECONDS as usize] += 1;
            }
            if register == STATUS_A && self.busy > 0 {
                self.busy -= 1;
                return UPDATE_IN_PROGRESS;
            }
            self.regs[register as usize]
        }
    }

    fn bcd_clock() -> Fake {
        let mut regs = [0u8; 0x40];
        // 2026-12-16 12:45:07, BCD, 24-hour, century 20.
        regs[SECONDS as usize] = 0x07;
        regs[MINUTES as usize] = 0x45;
        regs[HOURS as usize] = 0x12;
        regs[DAY as usize] = 0x16;
        regs[MONTH as usize] = 0x12;
        regs[YEAR as usize] = 0x26;
        regs[CENTURY as usize] = 0x20;
        regs[STATUS_B as usize] = HOURS_24;
        Fake {
            regs,
            busy: 0,
            tick_after: None,
            reads: 0,
        }
    }

    #[test]
    fn decodes_bcd_24_hour_and_converts_to_unix() {
        let mut c = bcd_clock();
        let t = decode(&read_stable(&mut c, 8).unwrap()).unwrap();
        assert_eq!(format!("{t}"), "2026-12-16 12:45:07 UTC");
        // date -u -d '2026-12-16 12:45:07' +%s
        assert_eq!(t.unix_seconds(), 1_797_425_107);
        assert_eq!(DateTime::from_unix(t.unix_seconds()), Some(t));
    }

    #[test]
    fn decodes_binary_and_12_hour_modes() {
        let raw = Raw {
            seconds: 59,
            minutes: 0,
            hours: PM | 12,
            day: 29,
            month: 2,
            year: 24,
            century: 0,
            status_b: BINARY,
        };
        let t = decode(&raw).unwrap();
        assert_eq!(format!("{t}"), "2024-02-29 12:00:59 UTC", "12 PM is noon");
        let midnight = Raw { hours: 12, ..raw };
        assert_eq!(decode(&midnight).unwrap().hour, 0, "12 AM is midnight");
        let not_leap = Raw { year: 25, ..raw };
        assert_eq!(decode(&not_leap), None);
        let bad_bcd = Raw {
            seconds: 0x5a,
            status_b: HOURS_24,
            ..raw
        };
        assert_eq!(decode(&bad_bcd), None);
        // 24-hour mode: a set PM bit is an invalid hour, not midnight.
        let pm_in_24 = Raw {
            hours: PM,
            status_b: BINARY | HOURS_24,
            ..raw
        };
        assert_eq!(decode(&pm_in_24), None);
        // Binary years above 99 are not a year within the century.
        let year_100 = Raw {
            year: 100,
            status_b: BINARY | HOURS_24,
            hours: 0,
            ..raw
        };
        assert_eq!(decode(&year_100), None);
    }

    #[test]
    fn waits_out_updates_and_rereads_until_stable() {
        let mut c = bcd_clock();
        c.busy = 3;
        c.tick_after = Some(6);
        let raw = read_stable(&mut c, 16).unwrap();
        assert_eq!(
            raw.seconds, 0x08,
            "the read that straddled the tick was discarded"
        );
        let mut always_busy = bcd_clock();
        always_busy.busy = usize::MAX;
        assert_eq!(read_stable(&mut always_busy, 16), None);
    }

    #[test]
    fn unix_round_trips_across_eras() {
        for s in [
            0i64,
            -1,
            951_782_400,   // 2000-02-29
            4_107_542_400, // 2100-03-01
            253_402_300_799,
        ] {
            let t = DateTime::from_unix(s).unwrap();
            assert!(t.valid(), "{t}");
            assert_eq!(t.unix_seconds(), s, "{t}");
        }
        assert_eq!(
            format!("{}", DateTime::from_unix(0).unwrap()),
            "1970-01-01 00:00:00 UTC"
        );
        assert_eq!(DateTime::from_unix(253_402_300_800), None);
    }
}
