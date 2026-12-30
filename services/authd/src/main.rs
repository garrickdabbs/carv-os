//! `authd`, the CarvOS user account service (P7.1); see the library half (`lib.rs`) for the
//! records it keeps. This half creates the admin user on first boot and checks the accounts it
//! finds on later ones; login is P7.2. On host targets it builds as an empty stub so workspace
//! host checks can include the crate.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(service::main);

#[cfg(target_os = "none")]
mod service {
    extern crate alloc;

    use alloc::format;
    use alloc::string::String;
    use alloc::vec::Vec;

    use authd::entry::{Entry, Typed};
    use authd::password::{self, HashError, SALT_BYTES};
    use authd::user::{decode_next_uid, encode_next_uid, is_name};
    use authd::{
        ADMIN, Cost, FIRST_USER_UID, NEXT_UID_FILE, PASSWORD_FILE, PasswordHash, USERS_DIR, User,
    };
    use carv_fs::client::Dir;
    use carv_initrd::Initrd;
    use carv_rt::carv_abi::init;
    use carv_rt::console::{self, MAX_CHUNK};
    use carv_rt::{println, runtime, sys};
    use svcmgr::{CONSOLE_SLOT, READY_SLOT, USES_SLOT};
    use vstore::Status;
    use zeroize::Zeroizing;

    /// The volume's root (`uses=vstore,rand`).
    const ROOT: u64 = USES_SLOT;
    /// The `rand` endpoint.
    const RAND: u64 = USES_SLOT + 1;
    /// Where the root capability's buffer is mapped.
    const ROOT_BUFFER: u64 = 0x30_0000_0000;

    /// Sets up the accounts if there are none and checks them. With nothing to serve before
    /// login (P7.2) it then ends, which returns its memory: run it with `restart=no`.
    pub fn main() {
        console::set_console_cap(CONSOLE_SLOT);
        match run() {
            Ok(()) => println!("authd: done"),
            Err(e) => println!("authd: {e}"),
        }
    }

    fn run() -> Result<(), String> {
        let supplied = supplied_password()?;
        let mut root = Dir::new(ROOT, ROOT_BUFFER);
        if !root.is_dir(USERS_DIR).map_err(at(USERS_DIR))? {
            match supplied {
                Some(p) => {
                    password::check_new(p).map_err(|e| format!("{PASSWORD_FILE}: {e}"))?;
                    create_admin(&mut root, p)?;
                }
                None => create_admin(&mut root, &ask_new_password()?)?,
            }
        } else if let Some(p) = supplied {
            // A test image on a volume already set up: check the stored hash against it.
            check_admin(&mut root, p)?;
        }
        report(&mut root)?;
        sys::signal(READY_SLOT).map_err(|e| format!("cannot signal svcmgr: {e:?}"))
    }

    /// The admin password a test image carries ([`PASSWORD_FILE`]), if it does.
    fn supplied_password() -> Result<Option<&'static str>, String> {
        let Some(len) = svcmgr::archive_len(runtime::start_arg()) else {
            return Ok(None);
        };
        // SAFETY: svcmgr mapped `len` bytes read-only at INITRD_BASE in this address space
        // before starting us (`programs=`, which `archive_len` tells from a run number), and
        // nothing unmaps or writes them while we run; the range lies below the heap and above
        // the program image, so no Rust object aliases it.
        let bytes: &'static [u8] =
            unsafe { core::slice::from_raw_parts(init::INITRD_BASE as *const u8, len as usize) };
        let archive = Initrd::parse(bytes).map_err(|e| format!("bad archive: {e}"))?;
        let Some(file) = archive.find(PASSWORD_FILE) else {
            return Ok(None);
        };
        core::str::from_utf8(file.data)
            .map(Some)
            .map_err(|_| format!("{PASSWORD_FILE} is not UTF-8"))
    }

    /// Creates the users directory with the admin's record, the uid counter and the admin's
    /// home, all in one commit, then checks the password against what was stored.
    fn create_admin(root: &mut Dir, password: &str) -> Result<(), String> {
        println!("authd: hashing the password");
        let hash = PasswordHash::new(password, salt()?, Cost::DEFAULT).map_err(hashing)?;
        let user = User::admin(hash);
        // `mkfs` volumes have the parents, one `vstore` formatted itself does not.
        let mut missing: Vec<&str> = Vec::new();
        for dir in ["system", USERS_DIR, "home", &user.home] {
            if !root.is_dir(dir).map_err(at(dir))? {
                missing.push(dir);
            }
        }
        root.begin().map_err(at(USERS_DIR))?;
        let staged = (|| {
            for dir in missing {
                root.mkdir(dir).map_err(at(dir))?;
            }
            let next = format!("{USERS_DIR}/{NEXT_UID_FILE}");
            root.write(&next, &encode_next_uid(FIRST_USER_UID), false)
                .map_err(at(&next))?;
            let path = User::path(&user.name);
            root.write(&path, &user.encode(), false).map_err(at(&path))
        })();
        if let Err(e) = staged {
            let _ = root.abort();
            return Err(e);
        }
        root.commit("authd: create admin").map_err(at(USERS_DIR))?;
        println!("authd: created {} (uid {})", user.name, user.uid);
        check_admin(root, password)
    }

    /// Checks `password` against the admin's stored record.
    fn check_admin(root: &mut Dir, password: &str) -> Result<(), String> {
        let stored = read_user(root, ADMIN)?.password;
        if stored.verify(password).map_err(hashing)? {
            println!("authd: the stored admin password verifies");
            Ok(())
        } else {
            Err(String::from("the stored admin password does not verify"))
        }
    }

    /// Reads every account and says how many there are; a damaged one is an error.
    fn report(root: &mut Dir) -> Result<(), String> {
        let mut users = 0;
        for entry in root.list(USERS_DIR).map_err(at(USERS_DIR))? {
            if is_name(&entry.name) {
                read_user(root, &entry.name)?;
                users += 1;
            }
        }
        let next = format!("{USERS_DIR}/{NEXT_UID_FILE}");
        let bytes = root.read_all(&next).map_err(at(&next))?;
        let next = decode_next_uid(&bytes).ok_or_else(|| format!("{next} is damaged"))?;
        println!("authd: accounts up: {users} (next uid {next})");
        Ok(())
    }

    fn read_user(root: &mut Dir, name: &str) -> Result<User, String> {
        let path = User::path(name);
        let bytes = root.read_all(&path).map_err(at(&path))?;
        User::decode(name, &bytes).ok_or_else(|| format!("{path} is damaged"))
    }

    /// Fresh random salt from `randd`.
    fn salt() -> Result<[u8; SALT_BYTES], String> {
        let mut out = [0; SALT_BYTES];
        let mut m = randd::request(out.len());
        sys::call(RAND, &mut m).map_err(|e| format!("rand: {e:?}"))?;
        randd::unpack(&m, &mut out).map_err(|e| format!("rand: {e:?}"))?;
        Ok(out)
    }

    /// Asks for the admin's password twice, until both agree and it meets the rules.
    fn ask_new_password() -> Result<Zeroizing<String>, String> {
        let fail = |e| format!("no console input: {e:?}");
        println!("authd: first boot: choose a password for the user {ADMIN}");
        console::set_raw(true).map_err(fail)?;
        let mut keyboard = Keyboard {
            chunk: Zeroizing::new([0; MAX_CHUNK]),
            len: 0,
            used: 0,
            entry: Entry::new(),
        };
        let chosen = loop {
            let Some(first) = keyboard.ask("New password: ").map_err(fail)? else {
                continue;
            };
            if let Err(e) = password::check_new(&first) {
                println!("authd: {e}");
                continue;
            }
            let Some(second) = keyboard.ask("Repeat it: ").map_err(fail)? else {
                continue;
            };
            if first == second {
                break first;
            }
            println!("authd: the two passwords differ");
        };
        console::set_raw(false).map_err(fail)?;
        Ok(chosen)
    }

    /// Raw console input, read a chunk at a time: what follows a line end is kept for the next
    /// question.
    struct Keyboard {
        chunk: Zeroizing<[u8; MAX_CHUNK]>,
        len: usize,
        used: usize,
        entry: Entry,
    }

    impl Keyboard {
        /// Shows `prompt` and reads one line without echoing it; `None` if it was cancelled or
        /// cannot be a password.
        fn ask(&mut self, prompt: &str) -> carv_rt::Result<Option<Zeroizing<String>>> {
            console::write_now(prompt.as_bytes())?;
            let typed = loop {
                if self.used == self.len {
                    self.len = console::read_raw(&mut self.chunk)?;
                    self.used = 0;
                }
                let byte = self.chunk[self.used];
                self.used += 1;
                if let Some(typed) = self.entry.feed(byte) {
                    break typed;
                }
            };
            // The line end was not echoed either.
            console::write_now(b"\n")?;
            Ok(match typed {
                Typed::Line(line) => Some(line),
                Typed::Cancelled => None,
                Typed::Unusable => {
                    println!("authd: that is not a usable password");
                    None
                }
            })
        }
    }

    fn at(path: &str) -> impl Fn(Status) -> String + '_ {
        move |e| format!("{path}: {e:?}")
    }

    fn hashing(e: HashError) -> String {
        format!("hashing failed: {e:?}")
    }
}
