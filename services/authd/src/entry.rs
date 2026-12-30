//! Reading a login name or a password from raw console input. A password is never echoed.

use alloc::string::String;
use alloc::vec::Vec;

use zeroize::{Zeroize, Zeroizing};

use crate::password::MAX_BYTES;

const CTRL_C: u8 = 0x03;
const BACKSPACE: u8 = 0x08;
const CTRL_U: u8 = 0x15;
const DELETE: u8 = 0x7f;

/// What the user finished typing.
#[derive(Debug, PartialEq, Eq)]
pub enum Typed {
    /// A line, without its line end.
    Line(Zeroizing<String>),
    /// A line that is not UTF-8 or is longer than any password.
    Unusable,
    /// `^C`: start over.
    Cancelled,
}

/// Collects typed bytes into a line. Backspace removes a character and `^U` the whole line;
/// other control bytes are ignored. The bytes are cleared when it is dropped.
pub struct Entry {
    line: Vec<u8>,
    too_long: bool,
    /// The last byte was a carriage return, so a line feed right after belongs to it.
    after_return: bool,
}

impl Default for Entry {
    fn default() -> Self {
        Self::new()
    }
}

impl Entry {
    /// An empty line.
    pub fn new() -> Self {
        Self {
            // All it will ever hold, so growing never leaves a copy behind.
            line: Vec::with_capacity(MAX_BYTES),
            too_long: false,
            after_return: false,
        }
    }

    /// Takes one typed byte; returns what was typed once a line ends.
    pub fn feed(&mut self, byte: u8) -> Option<Typed> {
        let after_return = core::mem::replace(&mut self.after_return, byte == b'\r');
        match byte {
            b'\n' if after_return => None,
            b'\r' | b'\n' => Some(self.finish()),
            CTRL_C => {
                self.clear();
                Some(Typed::Cancelled)
            }
            CTRL_U => {
                self.clear();
                None
            }
            BACKSPACE | DELETE => {
                // A whole UTF-8 character: its continuation bytes, then its first.
                while let Some(b) = self.line.pop() {
                    if b & 0xc0 != 0x80 {
                        break;
                    }
                }
                None
            }
            0..=0x1f => None,
            _ => {
                if self.line.len() < MAX_BYTES {
                    self.line.push(byte);
                } else {
                    self.too_long = true;
                }
                None
            }
        }
    }

    /// [`feed`](Self::feed) for a line that may be seen (a login name): adds what to show for
    /// the byte to `echo`.
    pub fn feed_visible(&mut self, byte: u8, echo: &mut Vec<u8>) -> Option<Typed> {
        let before = self.chars();
        let grown = self.line.len();
        let typed = self.feed(byte);
        if typed.is_none() {
            if self.line.len() > grown {
                echo.push(byte);
            }
            for _ in self.chars()..before {
                echo.extend(b"\x08 \x08");
            }
        }
        typed
    }

    fn chars(&self) -> usize {
        self.line.iter().filter(|&&b| b & 0xc0 != 0x80).count()
    }

    fn finish(&mut self) -> Typed {
        let typed = match core::str::from_utf8(&self.line) {
            Ok(s) if !self.too_long => Typed::Line(Zeroizing::new(String::from(s))),
            _ => Typed::Unusable,
        };
        self.clear();
        typed
    }

    fn clear(&mut self) {
        self.line.zeroize();
        self.too_long = false;
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(bytes: &[u8]) -> Vec<Typed> {
        let mut e = Entry::new();
        bytes.iter().filter_map(|&b| e.feed(b)).collect()
    }

    fn line(s: &str) -> Typed {
        Typed::Line(Zeroizing::new(String::from(s)))
    }

    #[test]
    fn every_line_end_ends_one_line() {
        assert_eq!(
            typed(b"one\rtwo\nthree\r\nfour\r"),
            [line("one"), line("two"), line("three"), line("four")]
        );
        assert_eq!(typed(b"\r\r"), [line(""), line("")]);
        assert_eq!(typed(b"unfinished"), []);
    }

    #[test]
    fn editing_works_without_an_echo() {
        assert_eq!(typed(b"\x7fabx\x7fc\r"), [line("abc")]);
        assert_eq!(typed("né\x08o\r".as_bytes()), [line("no")]);
        assert_eq!(typed(b"wrong\x15right\r"), [line("right")]);
        assert_eq!(
            typed(b"wrong\x03right\r"),
            [Typed::Cancelled, line("right")]
        );
        assert_eq!(typed(b"a\x1b\x01b\r"), [line("ab")]);
    }

    #[test]
    fn visible_lines_echo_what_is_kept() {
        let shown = |bytes: &[u8]| {
            let (mut e, mut echo) = (Entry::new(), Vec::new());
            for &b in bytes {
                e.feed_visible(b, &mut echo);
            }
            echo
        };
        assert_eq!(shown(b"al\x1bice\r"), b"alice");
        assert_eq!(shown(b"ab\x7f\x7f\x7fc"), b"ab\x08 \x08\x08 \x08c");
        assert_eq!(shown(b"ab\x15"), b"ab\x08 \x08\x08 \x08");
    }

    #[test]
    fn unusable_lines_are_reported_and_do_not_spoil_the_next() {
        let mut bytes = Vec::from([b'x'; MAX_BYTES]);
        bytes.push(b'\r');
        assert_eq!(typed(&bytes), [line(&"x".repeat(MAX_BYTES))]);
        bytes.insert(0, b'x');
        bytes.extend(b"ok\r");
        assert_eq!(typed(&bytes), [Typed::Unusable, line("ok")]);
        assert_eq!(typed(b"\xff\rok\r"), [Typed::Unusable, line("ok")]);
    }
}
