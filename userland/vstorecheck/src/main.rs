//! `vstorecheck`, the `vstore` test client (P5.5). Through the directory capability `svcmgr`
//! gives it (`uses=vstore`), it writes `/home/a/note` in a transaction, reads `log` for it and
//! prints the principal and program hash of the newest commit; then it derives a read-only
//! capability for `/home/a`, reads the note through it and checks that a write is refused,
//! checks that a path cannot lead upwards, and that its storage limit refuses a change too large
//! for it. The note holds a generation number, so a second boot on the same disk shows the first
//! boot's commit survived. The `vstore` smoke scenario checks its output. On host targets it
//! builds as an empty stub.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(check::main);

#[cfg(target_os = "none")]
mod check {
    use carv_rt::carv_abi::{Message, init, map};
    use carv_rt::println;
    use carv_rt::sys::{self, Space};
    use vstore::{BUFFER_BYTES, LOG_RECORD_BYTES, LogRecord, Status};

    /// The console endpoint (svcmgr::CONSOLE_SLOT).
    const CONSOLE: u64 = init::FIRST_FREE + 1;
    /// The `vstore` capability (svcmgr::USES_SLOT): the volume's root.
    const ROOT: u64 = init::FIRST_FREE + 6;
    /// Where the root capability's buffer is mapped; the next pages hold derived ones'.
    const BUFFERS: u64 = 0x30_0000_0000;
    const NOTE: &str = "home/a/note";

    /// A capability and its buffer.
    struct Dir {
        cap: u64,
        buffer: u64,
    }

    impl Dir {
        fn attach(cap: u64, buffer: u64) -> Result<Self, Status> {
            let mut m = vstore::message(vstore::ATTACH, &[]);
            sys::call(cap, &mut m).map_err(|_| Status::BadRequest)?;
            vstore::reply(&m)?;
            if m.info.caps() != 1 {
                return Err(Status::BadRequest);
            }
            sys::frame_map(m.caps[0], buffer, map::WRITE, Space::Own).map_err(|_| Status::Busy)?;
            Ok(Self { cap, buffer })
        }

        fn buf(&self) -> &'static mut [u8; BUFFER_BYTES] {
            // SAFETY: `buffer` is the page `attach` mapped writable for this capability; only
            // this thread uses it, and vstore only reads or writes it while this thread waits
            // in `call`.
            unsafe { &mut *(self.buffer as *mut [u8; BUFFER_BYTES]) }
        }

        /// Puts `parts` in the buffer one after another and calls with `words`.
        fn call(&self, label: u64, parts: &[&[u8]], words: &[u64]) -> Result<Message, Status> {
            let mut at = 0;
            for p in parts {
                self.buf()[at..at + p.len()].copy_from_slice(p);
                at += p.len();
            }
            let mut m = vstore::message(label, words);
            sys::call(self.cap, &mut m).map_err(|_| Status::BadRequest)?;
            vstore::reply(&m)?;
            Ok(m)
        }

        fn path(&self, label: u64, path: &str) -> Result<Message, Status> {
            self.call(label, &[path.as_bytes()], &[path.len() as u64])
        }

        fn write(&self, path: &str, data: &[u8], mode: u64) -> Result<(), Status> {
            let words = [path.len() as u64, data.len() as u64, mode];
            self.call(vstore::WRITE, &[path.as_bytes(), data], &words)
                .map(|_| ())
        }

        /// A small file's bytes (one buffer at most).
        fn read(&self, path: &str) -> Result<([u8; 64], usize), Status> {
            let m = self.call(vstore::READ, &[path.as_bytes()], &[path.len() as u64, 0])?;
            let mut out = [0; 64];
            let n = (m.words[0] as usize).min(out.len());
            out[..n].copy_from_slice(&self.buf()[..n]);
            Ok((out, n))
        }

        fn derive(&self, path: &str, rights: u64) -> Result<u64, Status> {
            let m = self.call(
                vstore::DERIVE,
                &[path.as_bytes()],
                &[path.len() as u64, rights],
            )?;
            if m.info.caps() != 1 {
                return Err(Status::BadRequest);
            }
            Ok(m.caps[0])
        }
    }

    /// Runs the check, printing each step.
    pub fn main() {
        carv_rt::console::set_console_cap(CONSOLE);
        match run() {
            Ok(()) => println!("vstorecheck: done"),
            Err(e) => println!("vstorecheck: failed: {e:?}"),
        }
    }

    fn generation(bytes: &[u8]) -> Option<u64> {
        core::str::from_utf8(bytes)
            .ok()?
            .strip_prefix("generation ")?
            .parse()
            .ok()
    }

    fn run() -> Result<(), Status> {
        let root = Dir::attach(ROOT, BUFFERS)?;
        let info = root.call(vstore::INFO, &[], &[])?;
        println!(
            "vstorecheck: principal {} budget {} storage limit {}",
            info.words[0], info.words[1], info.words[4]
        );
        for dir in ["home", "home/a"] {
            match root.path(vstore::MKDIR, dir) {
                Ok(_) | Err(Status::AlreadyExists) => {}
                Err(e) => return Err(e),
            }
        }
        let next = match root.read(NOTE) {
            Ok((bytes, n)) => {
                let g = generation(&bytes[..n]).ok_or(Status::IoError)?;
                println!("vstorecheck: read back generation {g}");
                g + 1
            }
            Err(Status::NotFound) => {
                println!("vstorecheck: no note yet");
                1
            }
            Err(e) => return Err(e),
        };

        // One transaction, two files, one commit.
        let mut text = [0u8; 32];
        let len = {
            use core::fmt::Write;
            let mut w = Cursor(&mut text, 0);
            let _ = write!(w, "generation {next}");
            w.1
        };
        root.call(vstore::BEGIN, &[], &[])?;
        root.write(NOTE, &text[..len], vstore::REPLACE)?;
        root.write("home/a/seen", b"vstorecheck was here", vstore::REPLACE)?;
        let message = b"vstorecheck";
        let c = root.call(vstore::COMMIT, &[message], &[message.len() as u64])?;
        println!(
            "vstorecheck: committed generation {next} ({} new bytes)",
            c.words[0]
        );

        let log = root.call(vstore::LOG, &[NOTE.as_bytes()], &[NOTE.len() as u64, 0])?;
        let count = log.words[0] as usize;
        if count == 0 {
            return Err(Status::NotFound);
        }
        let newest: &[u8; LOG_RECORD_BYTES] = root.buf()[..LOG_RECORD_BYTES]
            .try_into()
            .map_err(|_| Status::BadRequest)?;
        let newest = LogRecord::decode(newest);
        let mut hex = [0u8; 64];
        for (i, b) in newest.program.iter().enumerate() {
            hex[i * 2] = b"0123456789abcdef"[(b >> 4) as usize];
            hex[i * 2 + 1] = b"0123456789abcdef"[(b & 15) as usize];
        }
        println!(
            "vstorecheck: log {NOTE}: {count} commits, newest principal={} program={}",
            newest.principal,
            core::str::from_utf8(&hex).unwrap_or("?")
        );

        // A read-only capability for /home/a: reads work, writes do not.
        let ro = Dir::attach(root.derive("home/a", 0)?, BUFFERS + 0x1000)?;
        let (bytes, n) = ro.read("note")?;
        if generation(&bytes[..n]) != Some(next) {
            return Err(Status::IoError);
        }
        match ro.write("note", b"overwritten", vstore::REPLACE) {
            Err(Status::ReadOnly) => println!("vstorecheck: read-only capability refused a write"),
            Ok(()) => {
                println!("vstorecheck: read-only capability allowed a write");
                return Err(Status::BadRequest);
            }
            Err(e) => return Err(e),
        }
        match ro.read("../a/note") {
            Err(Status::InvalidPath) => println!("vstorecheck: a path cannot lead upwards"),
            Ok(_) => {
                println!("vstorecheck: a path led upwards");
                return Err(Status::BadRequest);
            }
            Err(e) => return Err(e),
        }

        // More than the storage limit, in one transaction: refused at commit, nothing kept.
        let limit = info.words[4];
        if limit != 0 {
            root.call(vstore::BEGIN, &[], &[])?;
            use core::fmt::Write;
            // Separate files, each numbered so that nothing deduplicates.
            let mut chunk = [0x5au8; 4000];
            let mut staged = 0u64;
            let mut name = [0u8; 16];
            while staged <= limit {
                chunk[..8].copy_from_slice(&staged.to_le_bytes());
                let mut c = Cursor(&mut name, 0);
                let _ = write!(c, "home/a/big{}", staged / chunk.len() as u64);
                let len = c.1;
                let path = core::str::from_utf8(&name[..len]).map_err(|_| Status::BadRequest)?;
                root.write(path, &chunk, vstore::REPLACE)?;
                staged += chunk.len() as u64;
            }
            match root.call(vstore::COMMIT, &[], &[0]) {
                Err(Status::OverQuota) => {
                    println!("vstorecheck: storage limit refused {staged} bytes")
                }
                Ok(_) => {
                    println!("vstorecheck: storage limit allowed {staged} bytes");
                    return Err(Status::BadRequest);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// A `core::fmt::Write` into a byte array.
    struct Cursor<'a>(&'a mut [u8], usize);

    impl core::fmt::Write for Cursor<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let end = self.1 + s.len();
            self.0
                .get_mut(self.1..end)
                .ok_or(core::fmt::Error)?
                .copy_from_slice(s.as_bytes());
            self.1 = end;
            Ok(())
        }
    }
}
