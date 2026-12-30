//! `authd`, the CarvOS user account and login service (P7.1, P7.2); see the library half
//! (`lib.rs`) for the records it keeps and what a session gets. This half creates the admin user
//! on first boot, checks the accounts it finds on later ones, and logs users in on the console.
//! On host targets it builds as an empty stub so workspace host checks can include the crate.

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

    use alloc::collections::BTreeMap;
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec::Vec;

    use authd::entry::{Entry, Typed};
    use authd::lockout::Lockout;
    use authd::password::{self, HashError, SALT_BYTES};
    use authd::session::{self, Session};
    use authd::user::{decode_next_uid, encode_next_uid, is_name};
    use authd::{
        ADMIN, Cost, FIRST_USER_UID, NEXT_UID_FILE, PASSWORD_FILE, PasswordHash, USERS_DIR, User,
    };
    use carv_fs::client::{self, Dir};
    use carv_initrd::Initrd;
    use carv_rt::carv_abi::{ObjectType, Rights, init, map, thread_state};
    use carv_rt::console::{self, MAX_CHUNK};
    use carv_rt::slots::SlotAllocator;
    use carv_rt::spawn::{self, Grant, Region, Spec, SysKernel};
    use carv_rt::{println, runtime, sys};
    use svcmgr::{CONSOLE_SLOT, READY_SLOT, USES_SLOT};
    use vstore::Status;
    use zeroize::Zeroizing;

    /// The endpoints `authd` uses, in the order `svcmgr.conf` must list them; setup alone
    /// (without `sh`) needs only the first two.
    const USES: [&str; 4] = ["vstore", "rand", "time", svcmgr::SVC];
    /// The volume's root.
    const ROOT: u64 = USES_SLOT;
    const RAND: u64 = USES_SLOT + 1;
    const TIME: u64 = USES_SLOT + 2;
    const SVC: u64 = USES_SLOT + 3;
    /// The program a session runs.
    const SHELL: &str = "sh";
    /// The first slot `authd` hands out (below it: what `svcmgr` granted).
    const FIRST_OWN_SLOT: u64 = init::FIRST_FREE + 16;
    /// Stack pages to add below the four every program starts with: hashing a password while
    /// checking a login needs more than 16 KiB.
    const EXTRA_STACK_PAGES: u64 = 28;
    /// Where the root capability's buffer is mapped.
    const ROOT_BUFFER: u64 = 0x30_0000_0000;

    /// Sets up the accounts if there are none and checks them, then logs users in until it
    /// fails. Without a shell in its archive it ends after the setup (`restart=no`).
    pub fn main() {
        console::set_console_cap(CONSOLE_SLOT);
        match run() {
            Ok(()) => println!("authd: done"),
            Err(e) => println!("authd: {e}"),
        }
    }

    fn run() -> Result<(), String> {
        for i in 1..=EXTRA_STACK_PAGES {
            let va = init::STACK_TOP - (init::STACK_PAGES + i) * 4096;
            sys::map_page(init::ADDRESS_SPACE, va, map::WRITE)
                .map_err(|e| format!("cannot grow its stack: {e:?}"))?;
        }
        let archive = archive()?;
        let supplied = match &archive {
            Some((_, a)) => supplied_password(a)?,
            None => None,
        };
        let shell = archive.filter(|(_, a)| a.find(SHELL).is_some());
        if supplied.is_some() && shell.is_some() {
            // Every session maps the archive, so its programs could read the password.
            return Err(format!(
                "{PASSWORD_FILE} and {SHELL} in one archive; stopping"
            ));
        }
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
        let mut login = match shell {
            Some((bytes, a)) => Some(Login::new(root, bytes, &a)?),
            None => None,
        };
        sys::signal(READY_SLOT).map_err(|e| format!("cannot signal svcmgr: {e:?}"))?;
        match &mut login {
            Some(login) => loop {
                login.once()?;
            },
            None => Ok(()),
        }
    }

    /// The archive `svcmgr` mapped (`programs=`), checked, and its bytes.
    fn archive() -> Result<Option<(&'static [u8], Initrd<'static>)>, String> {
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
        match archive.files().find(|f| !f.verify()) {
            Some(f) => Err(format!("{} fails its BLAKE3 check", f.name)),
            None => Ok(Some((bytes, archive))),
        }
    }

    /// The admin password a test image carries ([`PASSWORD_FILE`]), if it does.
    fn supplied_password(archive: &Initrd<'static>) -> Result<Option<&'static str>, String> {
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
        let mut keyboard = Keyboard::new();
        let chosen = loop {
            let Some(first) = keyboard.ask("New password: ", false).map_err(fail)? else {
                continue;
            };
            if let Err(e) = password::check_new(&first) {
                println!("authd: {e}");
                continue;
            }
            let Some(second) = keyboard.ask("Repeat it: ", false).map_err(fail)? else {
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
        fn new() -> Self {
            Self {
                chunk: Zeroizing::new([0; MAX_CHUNK]),
                len: 0,
                used: 0,
                entry: Entry::new(),
            }
        }

        /// Shows `prompt` and reads one line, echoing it only if it is `visible`; `None` if it
        /// was cancelled or is not usable.
        fn ask(
            &mut self,
            prompt: &str,
            visible: bool,
        ) -> carv_rt::Result<Option<Zeroizing<String>>> {
            console::write_now(prompt.as_bytes())?;
            let typed = loop {
                if self.used == self.len {
                    self.len = console::read_raw(&mut self.chunk)?;
                    self.used = 0;
                }
                let byte = self.chunk[self.used];
                self.used += 1;
                let typed = if visible {
                    let mut echo = Vec::new();
                    let typed = self.entry.feed_visible(byte, &mut echo);
                    console::write_now(&echo)?;
                    typed
                } else {
                    self.entry.feed(byte)
                };
                if let Some(typed) = typed {
                    break typed;
                }
            };
            // The line end was not echoed.
            console::write_now(b"\n")?;
            Ok(match typed {
                Typed::Line(line) => Some(line),
                Typed::Cancelled => None,
                Typed::Unusable => {
                    println!("authd: that is too long or not text");
                    None
                }
            })
        }
    }

    /// Logging users in, one session at a time.
    struct Login {
        root: Dir,
        /// The program archive, mapped into every session.
        archive: &'static [u8],
        shell: &'static [u8],
        shell_hash: [u8; 32],
        slots: SlotAllocator,
        /// Signalled when a session's shell ends.
        ended: u64,
        lockout: Lockout,
        /// Home directory capabilities by user and storage limit, kept for the user's next
        /// login: ABI v1 cannot delete a capability, so each keeps its slot for good.
        homes: BTreeMap<(u64, u64), u64>,
    }

    impl Login {
        fn new(root: Dir, archive: &'static [u8], files: &Initrd<'static>) -> Result<Self, String> {
            let uses = files
                .find(svcmgr::USES_FILE)
                .and_then(|f| core::str::from_utf8(f.data).ok())
                .unwrap_or("");
            if !uses.lines().eq(USES) {
                return Err(format!("login needs uses={}", USES.join(",")));
            }
            let shell = files.find(SHELL).ok_or("no shell in the archive")?;
            let mut slots = SlotAllocator::new(
                FIRST_OWN_SLOT,
                (svcmgr::PROGRAMS_CSPACE_SLOTS - FIRST_OWN_SLOT) as usize,
            );
            reserve_taken(&mut slots);
            let ended = slots.allocate().ok_or("no free slot")?;
            sys::budget_create(init::ROOT_BUDGET, ObjectType::Notification, ended, 0, 0)
                .map_err(|e| format!("cannot create a notification: {e:?}"))?;
            Ok(Self {
                root,
                archive,
                shell: shell.data,
                shell_hash: shell.hash,
                slots,
                ended,
                lockout: Lockout::new(),
                homes: BTreeMap::new(),
            })
        }

        /// Asks for a name and a password once; if they are right, runs the session to its end.
        fn once(&mut self) -> Result<(), String> {
            let fail = |e| format!("no console input: {e:?}");
            console::set_raw(true).map_err(fail)?;
            let mut keyboard = Keyboard::new();
            let user = loop {
                let Some(name) = keyboard.ask("login: ", true).map_err(fail)? else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                let Some(password) = keyboard.ask("Password: ", false).map_err(fail)? else {
                    continue;
                };
                match self.check(&name, &password) {
                    Ok(Some(user)) => break user,
                    Ok(None) => {}
                    // One bad record, or a service that is restarting, must not end login.
                    Err(e) => println!("authd: {e}"),
                }
            };
            // Whatever was typed ahead of the shell is dropped with the keyboard.
            drop(keyboard);
            if let Err(e) = self.session(&user) {
                println!("authd: cannot start a session: {e}");
            }
            Ok(())
        }

        /// The user called `name`, if `password` is right and the name is not locked.
        fn check(&mut self, name: &str, password: &str) -> Result<Option<User>, String> {
            // Without the time there is no lockout, so no login either.
            let now = uptime()?;
            if let Some(left) = self.lockout.locked(name, now) {
                println!("authd: too many failed logins: wait {left} s");
                return Ok(None);
            }
            let user = match is_name(name) {
                true => find_user(&mut self.root, name)?,
                false => None,
            };
            let right = match &user {
                Some(u) => u.password.verify(password).map_err(hashing)?,
                None => {
                    // The same work as for a real user, so the time taken does not tell.
                    PasswordHash::new(password, salt()?, Cost::DEFAULT).map_err(hashing)?;
                    false
                }
            };
            if right {
                self.lockout.succeeded(name);
                return Ok(user);
            }
            println!("Login incorrect");
            if let Some(secs) = self.lockout.failed(name, user.is_some(), uptime()?) {
                println!("authd: too many failed logins: wait {secs} s");
            }
            Ok(None)
        }

        /// Starts `user`'s shell, waits for it to end and destroys what is left of it.
        fn session(&mut self, user: &User) -> Result<(), String> {
            let home = self.home(user)?;
            let admin = user.groups.iter().any(|g| g == ADMIN);
            let mut held = Vec::from([("vstore", home), ("time", TIME)]);
            if admin {
                held.push((svcmgr::SVC, SVC));
            }
            let record = Session {
                name: user.name.clone(),
                groups: user.groups.clone(),
                uses: held.iter().map(|(name, _)| name.to_string()).collect(),
            }
            .encode();
            // The shell passes these on to the programs it starts, so they come with GRANT.
            let rights = Rights::WRITE | Rights::GRANT;
            let caps = core::iter::once((CONSOLE_SLOT, CONSOLE_SLOT)).chain(
                held.iter()
                    .enumerate()
                    .map(|(i, (_, slot))| (*slot, USES_SLOT + i as u64)),
            );
            let grants: Vec<Grant> = caps
                .map(|(slot, to)| Grant {
                    slot,
                    to,
                    rights,
                    badge: 0,
                })
                .collect();
            let regions = [
                Region {
                    va: init::INITRD_BASE,
                    bytes: self.archive,
                    writable: false,
                },
                Region {
                    va: session::SESSION_VA,
                    bytes: &record,
                    writable: false,
                },
            ];
            let arg = session::pack_arg(self.archive.len() as u64, record.len() as u64)
                .ok_or("the program archive is too large")?;
            let spec = Spec {
                cspace_slots: svcmgr::PROGRAMS_CSPACE_SLOTS,
                grants: &grants,
                regions: &regions,
                arg,
                exit_notification: Some(self.ended),
                ..Spec::new(self.shell, user.limits.cpu_ns, user.limits.memory_bytes)
            };
            println!("authd: {} logged in (uid {})", user.name, user.uid);
            let child = spawn::spawn(&mut SysKernel, init::ROOT_BUDGET, &mut self.slots, &spec)
                .map_err(|e| format!("{e:?}"))?;
            while sys::thread_read(child.thread).is_ok_and(|s| s.state != thread_state::DEAD) {
                sys::wait(self.ended).map_err(|e| format!("lost its notification: {e:?}"))?;
            }
            child
                .reclaim(&mut SysKernel, &mut self.slots)
                .map_err(|e| format!("cannot reclaim the last one: {e:?}"))?;
            println!("authd: {} logged out", user.name);
            Ok(())
        }

        /// A capability for `user`'s home that acts for them.
        fn home(&mut self, user: &User) -> Result<u64, String> {
            let key = (user.uid, user.limits.storage_bytes);
            if let Some(&cap) = self.homes.get(&key) {
                // INFO needs no buffer; it fails once `vstore` has forgotten the capability.
                if Dir::new(cap, 0).info().is_ok() {
                    return Ok(cap);
                }
                self.homes.remove(&key);
            }
            let who = client::Session {
                uid: user.uid,
                storage_bytes: user.limits.storage_bytes,
                program: self.shell_hash,
            };
            let cap = self
                .root
                .derive_for(&user.home, &who)
                .map_err(at(&user.home))?;
            // It landed in the first empty slot, as buffers `vstore` sends do.
            reserve_taken(&mut self.slots);
            self.homes.insert(key, cap);
            Ok(cap)
        }
    }

    /// Keeps `slots` from handing out slots that received capabilities have landed in.
    fn reserve_taken(slots: &mut SlotAllocator) {
        for slot in FIRST_OWN_SLOT..svcmgr::PROGRAMS_CSPACE_SLOTS {
            if sys::describe(slot).is_ok() {
                slots.reserve(slot);
            }
        }
    }

    /// The user called `name`, or `None` if there is none.
    fn find_user(root: &mut Dir, name: &str) -> Result<Option<User>, String> {
        let path = User::path(name);
        match root.stat(&path) {
            Ok(_) => read_user(root, name).map(Some),
            Err(Status::NotFound) => Ok(None),
            Err(e) => Err(at(&path)(e)),
        }
    }

    /// Seconds on `timed`'s clock that only counts up.
    fn uptime() -> Result<i64, String> {
        let mut m = timed::uptime_request();
        sys::call(TIME, &mut m).map_err(|e| format!("timed: {e:?}"))?;
        timed::decode_reply(&m).map_err(|e| format!("timed: {e:?}"))
    }

    fn at(path: &str) -> impl Fn(Status) -> String + '_ {
        move |e| format!("{path}: {e:?}")
    }

    fn hashing(e: HashError) -> String {
        format!("hashing failed: {e:?}")
    }
}
