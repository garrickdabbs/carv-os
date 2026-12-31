//! `authd`, the CarvOS user account and login service (P7.1 to P7.4); see the library half
//! (`lib.rs`) for the records it keeps and what a session gets. This half creates the admin user
//! on first boot, checks the accounts it finds on later ones, logs users in on the console and
//! serves the account commands of the session that runs, `grant` among them.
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

    use alloc::boxed::Box;
    use alloc::collections::BTreeMap;
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec::Vec;

    use authd::entry::{Entry, Typed};
    use authd::lockout::Lockout;
    use authd::password::{self, HashError, SALT_BYTES};
    use authd::policy::{self, GRANTS_DIR, POLICY_DIR, RULES_FILE};
    use authd::request::{self, Command, Conversation, allowed};
    use authd::session::{self, Session};
    use authd::user::{decode_next_uid, encode_next_uid, is_name};
    use authd::{
        ADMIN, Cost, FIRST_USER_UID, NEXT_UID_FILE, PASSWORD_FILE, PasswordHash, USERS_DIR, User,
    };
    use carv_fs::client::{self, Dir};
    use carv_initrd::Initrd;
    use carv_rt::carv_abi::{Message, MessageInfo, ObjectType, Rights, init, map, thread_state};
    use carv_rt::console::{self, MAX_CHUNK};
    use carv_rt::slots::SlotAllocator;
    use carv_rt::spawn::{self, Grant, Region, Spec, SysKernel};
    use carv_rt::sync::SpinLock;
    use carv_rt::{pipe, println, runtime, sys};
    use carv_value::Value;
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
    /// Stack of the thread that waits for a session's shell to end.
    const WATCHER_STACK_BYTES: usize = 16 << 10;
    /// Most capabilities for `grant` one run makes: each holds a slot here and in `vstore` for
    /// good, and logging in needs some too.
    const MAX_GRANTS: usize = 64;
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
        let names = report(&mut root)?;
        create_policy_dirs(&mut root)?;
        let mut login = match shell {
            Some((bytes, a)) => Some(Login::new(root, bytes, &a, names)?),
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
        commit(root, "authd: create admin", |root| {
            for dir in missing {
                root.mkdir(dir).map_err(at(dir))?;
            }
            write_next_uid(root, FIRST_USER_UID)?;
            write_user(root, &user)
        })?;
        println!("authd: created {} (uid {})", user.name, user.uid);
        check_admin(root, password)
    }

    /// Creates the directories for the policy and the record of grants where they are missing:
    /// on a new volume, and on one from before P7.4.
    fn create_policy_dirs(root: &mut Dir) -> Result<(), String> {
        let mut missing = Vec::new();
        for dir in [POLICY_DIR, GRANTS_DIR] {
            if !root.is_dir(dir).map_err(at(dir))? {
                missing.push(dir);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        commit(root, "authd: create the policy directories", |root| {
            missing
                .iter()
                .try_for_each(|dir| root.mkdir(dir).map_err(at(dir)))
        })
    }

    /// The rules in force now, saying on the console what is wrong with the file, if anything.
    fn rules(root: &mut Dir) -> Result<Vec<policy::Rule>, String> {
        let file = match root.stat(RULES_FILE) {
            // Too long already: `in_force` refuses it, so there is no need to read it all.
            Ok(s) if s.size > policy::MAX_RULES_BYTES as u64 => {
                Some(alloc::vec![b'#'; policy::MAX_RULES_BYTES + 1])
            }
            Ok(_) => Some(root.read_all(RULES_FILE).map_err(at(RULES_FILE))?),
            Err(Status::NotFound) => None,
            Err(e) => return Err(at(RULES_FILE)(e)),
        };
        let (rules, wrong) = policy::in_force(file.as_deref());
        if let Some(e) = wrong {
            println!("authd: /{RULES_FILE} is not in force: {e}");
        }
        Ok(rules)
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

    /// Reads every account, says how many there are and returns their names by uid; a damaged
    /// one is an error.
    fn report(root: &mut Dir) -> Result<BTreeMap<u64, String>, String> {
        let mut users = BTreeMap::new();
        for entry in root.list(USERS_DIR).map_err(at(USERS_DIR))? {
            if is_name(&entry.name) {
                let user = read_user(root, &entry.name)?;
                users.insert(user.uid, user.name);
            }
        }
        let next = next_uid(root)?;
        println!("authd: accounts up: {} (next uid {next})", users.len());
        Ok(users)
    }

    /// The uid the next new user gets.
    fn next_uid(root: &mut Dir) -> Result<u64, String> {
        let path = format!("{USERS_DIR}/{NEXT_UID_FILE}");
        let bytes = root.read_all(&path).map_err(at(&path))?;
        decode_next_uid(&bytes).ok_or_else(|| format!("{path} is damaged"))
    }

    /// Makes `change` one commit with `message`, or no change at all.
    fn commit(
        root: &mut Dir,
        message: &str,
        change: impl FnOnce(&mut Dir) -> Result<(), String>,
    ) -> Result<(), String> {
        root.begin().map_err(at(message))?;
        if let Err(e) = change(root) {
            let _ = root.abort();
            return Err(e);
        }
        root.commit(message).map_err(at(message))
    }

    fn write_user(root: &mut Dir, user: &User) -> Result<(), String> {
        let path = User::path(&user.name);
        root.write(&path, &user.encode(), false).map_err(at(&path))
    }

    fn write_next_uid(root: &mut Dir, uid: u64) -> Result<(), String> {
        let path = format!("{USERS_DIR}/{NEXT_UID_FILE}");
        root.write(&path, &encode_next_uid(uid), false)
            .map_err(at(&path))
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
            if let Some(chosen) = keyboard.ask_new().map_err(fail)? {
                break chosen;
            }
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

        /// Asks for a new password twice, until both agree and it meets the rules; `None` if
        /// that was cancelled.
        fn ask_new(&mut self) -> carv_rt::Result<Option<Zeroizing<String>>> {
            loop {
                let Some(first) = self.ask("New password: ", false)? else {
                    return Ok(None);
                };
                if let Err(e) = password::check_new(&first) {
                    println!("authd: {e}");
                    continue;
                }
                let Some(second) = self.ask("Repeat it: ", false)? else {
                    return Ok(None);
                };
                if first == second {
                    return Ok(Some(first));
                }
                println!("authd: the two passwords differ");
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
        /// What sessions call, badged with their user's uid ([`request`]); unbadged for us.
        endpoint: u64,
        /// The answer to the watcher thread's last call, sent with the next receive.
        owed: Option<Message>,
        /// Every user's name by uid.
        names: BTreeMap<u64, String>,
        lockout: Lockout,
        /// Home directory capabilities by user and storage limit, kept for the user's next
        /// login: ABI v1 cannot delete a capability, so each keeps its slot for good.
        homes: BTreeMap<(u64, u64), u64>,
        /// Capabilities made for `grant`, kept for the same reason and extended when asked for
        /// again: by user, directory and whether they may write.
        grants: BTreeMap<(u64, String, bool), Granted>,
        /// How many of them this run has made.
        grants_made: usize,
    }

    /// A capability made for `grant`.
    #[derive(Clone, Copy)]
    struct Granted {
        slot: u64,
        /// What `vstore` knows it by.
        badge: u64,
    }

    /// What to attach to a command's last reply, and what the session has been given already.
    #[derive(Default)]
    struct Handover {
        attach: Option<u64>,
        given: Vec<u64>,
    }

    impl Login {
        fn new(
            root: Dir,
            archive: &'static [u8],
            files: &Initrd<'static>,
            names: BTreeMap<u64, String>,
        ) -> Result<Self, String> {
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
            let mut create = |ty| {
                let slot = slots.allocate().ok_or("no free slot")?;
                sys::budget_create(init::ROOT_BUDGET, ty, slot, 0, 0)
                    .map_err(|e| format!("cannot create a {ty:?}: {e:?}"))?;
                Ok::<_, String>(slot)
            };
            let ended = create(ObjectType::Notification)?;
            let endpoint = create(ObjectType::Endpoint)?;
            let thread = create(ObjectType::Thread)?;
            start_watcher(thread, endpoint, ended)
                .map_err(|e| format!("cannot start its watcher thread: {e:?}"))?;
            Ok(Self {
                root,
                archive,
                shell: shell.data,
                shell_hash: shell.hash,
                slots,
                ended,
                endpoint,
                owed: None,
                names,
                lockout: Lockout::new(),
                homes: BTreeMap::new(),
                grants: BTreeMap::new(),
                grants_made: 0,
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

        /// The user called `name`, if `password` is right and the name is not locked; says on
        /// the console why not.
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
            // The session's own password asked again (`passwd`) counts the same.
            if let Some(secs) = self.lockout.failed(name, user.is_some(), uptime()?) {
                println!("authd: too many failed logins: wait {secs} s");
            }
            Ok(None)
        }

        /// Starts `user`'s shell, serves its commands until it ends and destroys what is left
        /// of it.
        fn session(&mut self, user: &User) -> Result<(), String> {
            let home = self.home(user)?;
            let admin = user.groups.iter().any(|g| g == ADMIN);
            // Name, our slot, and the badge to add (0: as it is).
            let mut held = Vec::from([
                ("vstore", home, 0),
                ("time", TIME, 0),
                (request::AUTH, self.endpoint, user.uid),
            ]);
            if admin {
                held.push((svcmgr::SVC, SVC, 0));
            }
            let record = Session {
                name: user.name.clone(),
                groups: user.groups.clone(),
                uses: held.iter().map(|(name, ..)| name.to_string()).collect(),
            }
            .encode();
            // The shell passes these on to the programs it starts, so they come with GRANT.
            let rights = Rights::WRITE | Rights::GRANT;
            let fixed = [
                (CONSOLE_SLOT, CONSOLE_SLOT, 0),
                (self.endpoint, request::NAMES_SLOT, request::NAMES_BADGE),
            ];
            let uses = held
                .iter()
                .enumerate()
                .map(|(i, (_, slot, badge))| (*slot, USES_SLOT + i as u64, *badge));
            let grants: Vec<Grant> = fixed
                .into_iter()
                .chain(uses)
                .map(|(slot, to, badge)| Grant {
                    slot,
                    to,
                    rights,
                    badge,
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
            let served = self.serve(user, child.thread);
            child
                .reclaim(&mut SysKernel, &mut self.slots)
                .map_err(|e| format!("cannot reclaim the last one: {e:?}"))?;
            println!("authd: {} logged out", user.name);
            served
        }

        /// Answers what `user`'s session asks until its shell's `thread` is dead.
        fn serve(&mut self, user: &User, thread: u64) -> Result<(), String> {
            let mut conversation = Conversation::new();
            let mut handover = Handover::default();
            let mut m = Message::default();
            let mut received = match self.owed.take() {
                Some(reply) => {
                    m = reply;
                    sys::reply_recv(self.endpoint, &mut m)
                }
                None => sys::recv(self.endpoint, &mut m),
            };
            loop {
                let from = received
                    .map_err(|e| format!("lost its endpoint: {e:?}"))?
                    .badge;
                let reply = if from == WATCHER {
                    if !sys::thread_read(thread).is_ok_and(|s| s.state != thread_state::DEAD) {
                        // Answered with the next receive, in the next session.
                        self.owed = Some(Message::default());
                        return Ok(());
                    }
                    Message::default()
                } else if from == request::NAMES_BADGE {
                    match request::parse_name_request(&m) {
                        Some(0) => request::name_reply(Some(request::SYSTEM)),
                        Some(uid) => request::name_reply(self.names.get(&uid).map(String::as_str)),
                        None => pipe::bare_reply(pipe::REFUSED),
                    }
                } else if from == user.uid {
                    let mut reply =
                        conversation.reply(&m, |command| self.run(user, command, &mut handover));
                    if let Some(slot) = handover.attach.take() {
                        reply.caps[0] = slot;
                        reply.info = MessageInfo::new(reply.info.words(), 1).unwrap_or_default();
                    }
                    reply
                } else {
                    pipe::bare_reply(pipe::REFUSED)
                };
                m = reply;
                received = sys::reply_recv(self.endpoint, &mut m);
            }
        }

        /// Runs an account command for the session of `user`.
        fn run(
            &mut self,
            user: &User,
            command: Command,
            handover: &mut Handover,
        ) -> Result<Value, String> {
            // As the account is now: its groups may have changed since the login.
            let caller = find_user(&mut self.root, &user.name)?
                .filter(|u| u.uid == user.uid)
                .ok_or("your account is gone")?;
            allowed(&caller, &command)?;
            match command {
                Command::UserAdd { name, groups } => self.add(&caller, &name, groups),
                Command::UserDel { name, remove_home } => self.delete(&caller, &name, remove_home),
                Command::Passwd { name } => self.passwd(&caller, name.as_deref()),
                Command::Groups { name } => {
                    let groups = match name {
                        Some(n) => self.existing(&n)?.groups,
                        None => caller.groups,
                    };
                    Ok(Value::List(groups.into_iter().map(Value::Str).collect()))
                }
                Command::Offers => Ok(policy::offers(&rules(&mut self.root)?, &caller)),
                Command::Grant { path, write, secs } => {
                    self.grant(&caller, path, write, secs, handover)
                }
            }
        }

        /// Gives `caller` the directory `path` for a while, if the policy allows it. The record
        /// is written first, so nobody holds a grant the history does not show.
        fn grant(
            &mut self,
            caller: &User,
            path: String,
            write: bool,
            secs: Option<u64>,
            handover: &mut Handover,
        ) -> Result<Value, String> {
            let access = policy::access_name(write);
            let rules = rules(&mut self.root)?;
            let secs = policy::decide(&rules, caller, &path, write, secs)
                .ok_or_else(|| format!("the policy does not let you {access} /{path}"))?;
            if !self.root.is_dir(&path).map_err(at(&path))? {
                return Err(format!("/{path} is not a directory"));
            }
            let now = ask_timed(&mut timed::request())?;
            let until = now.saturating_add_unsigned(secs);
            let value = policy::grant_value(caller, &path, write, until);
            let file = policy::record_path(&caller.name);
            let message = format!(
                "authd: granted {} {access} /{path} for {secs}s",
                caller.name
            );
            commit(&mut self.root, &message, |root| {
                root.write(&file, &policy::record(&value), false)
                    .map_err(at(&file))
            })?;
            let key = (caller.uid, path, write);
            if let Some(held) = self.grants.get(&key).copied() {
                match self.root.extend(held.badge, until) {
                    Ok(()) => {
                        handover.give(held.slot);
                        return Ok(value);
                    }
                    // `vstore` forgot it: it restarted, or the directory was replaced.
                    Err(Status::UnknownCapability) => {}
                    Err(e) => return Err(at(&key.1)(e)),
                }
                self.grants.remove(&key);
            }
            if self.grants_made >= MAX_GRANTS {
                return Err(String::from(
                    "no room for another grant until authd restarts",
                ));
            }
            let who = self.acting_for(caller);
            let (slot, badge) = self
                .root
                .derive_for(&key.1, write, &who, Some(until))
                .map_err(at(&key.1))?;
            self.grants_made += 1;
            reserve_taken(&mut self.slots);
            self.grants.insert(key, Granted { slot, badge });
            handover.give(slot);
            Ok(value)
        }

        /// Whom a capability for `user`'s session acts for.
        fn acting_for(&self, user: &User) -> client::Session {
            client::Session {
                uid: user.uid,
                storage_bytes: user.limits.storage_bytes,
                program: self.shell_hash,
            }
        }

        fn existing(&mut self, name: &str) -> Result<User, String> {
            find_user(&mut self.root, name)?.ok_or_else(|| format!("no user called {name}"))
        }

        fn add(&mut self, caller: &User, name: &str, groups: Vec<String>) -> Result<Value, String> {
            let home = User::home_of(name);
            if name == request::SYSTEM || find_user(&mut self.root, name)?.is_some() {
                return Err(format!("the name {name} is taken"));
            }
            match self.root.stat(&home) {
                Err(Status::NotFound) => {}
                // Whatever it holds is not the new user's.
                Ok(_) => return Err(format!("/{home} already exists")),
                Err(e) => return Err(at(&home)(e)),
            }
            let password = new_password(&mut Keyboard::new())?;
            let hash = PasswordHash::new(&password, salt()?, Cost::DEFAULT).map_err(hashing)?;
            let uid = next_uid(&mut self.root)?;
            let user = User::new(name, uid, groups, hash);
            let message = format!("authd: {} added {name}", caller.name);
            commit(&mut self.root, &message, |root| {
                write_next_uid(root, uid + 1)?;
                write_user(root, &user)?;
                root.mkdir(&home).map_err(at(&home))
            })?;
            self.names.insert(uid, String::from(name));
            // Failures from before the account existed are not its owner's.
            self.lockout.succeeded(name);
            Ok(Value::Str(format!("added {name} (uid {uid})")))
        }

        fn delete(
            &mut self,
            caller: &User,
            name: &str,
            remove_home: bool,
        ) -> Result<Value, String> {
            let user = self.existing(name)?;
            let home = &user.home;
            let has_home = self.root.is_dir(home).map_err(at(home))?;
            let doomed = match has_home && remove_home {
                true => self.root.tree(home).map_err(|(p, e)| at(&p)(e))?,
                false => Vec::new(),
            };
            let kept = user.retired_home();
            let message = format!("authd: {} deleted {name}", caller.name);
            // Taking the directory away also ends every capability `vstore` minted for it.
            commit(&mut self.root, &message, |root| {
                let path = User::path(name);
                root.remove(&path).map_err(at(&path))?;
                for p in &doomed {
                    root.remove(p).map_err(at(p))?;
                }
                match has_home && !remove_home {
                    true => root.rename(home, &kept).map_err(at(home)),
                    false => Ok(()),
                }
            })?;
            self.names.remove(&user.uid);
            self.lockout.succeeded(name);
            Ok(Value::Str(match has_home && !remove_home {
                true => format!("deleted {name}; the files are in /{kept}"),
                false => format!("deleted {name}"),
            }))
        }

        /// Changes the password of `name`, or the caller's own, which must be typed first.
        fn passwd(&mut self, caller: &User, name: Option<&str>) -> Result<Value, String> {
            let name = name.unwrap_or(&caller.name);
            let own = name == caller.name;
            // One keyboard for all three questions, so nothing typed ahead is lost.
            let mut keyboard = Keyboard::new();
            if own {
                let current = keyboard
                    .ask("Current password: ", false)
                    .map_err(|e| format!("no console input: {e:?}"))?
                    .ok_or("cancelled")?;
                if self.check(name, &current)?.is_none() {
                    return Err(String::from("the password is unchanged"));
                }
            }
            let mut user = self.existing(name)?;
            let password = new_password(&mut keyboard)?;
            user.password =
                PasswordHash::new(&password, salt()?, Cost::DEFAULT).map_err(hashing)?;
            let message = match own {
                true => format!("authd: {name} changed their password"),
                false => format!("authd: {} set the password of {name}", caller.name),
            };
            commit(&mut self.root, &message, |root| write_user(root, &user))?;
            self.lockout.succeeded(name);
            Ok(Value::Str(format!("changed the password of {name}")))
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
            let who = self.acting_for(user);
            let (cap, _) = self
                .root
                .derive_for(&user.home, true, &who, None)
                .map_err(at(&user.home))?;
            // It landed in the first empty slot, as buffers `vstore` sends do.
            reserve_taken(&mut self.slots);
            self.homes.insert(key, cap);
            Ok(cap)
        }
    }

    impl Handover {
        /// Attaches the capability in `slot` to the reply unless this session has it already.
        fn give(&mut self, slot: u64) {
            if !self.given.contains(&slot) {
                self.given.push(slot);
                self.attach = Some(slot);
            }
        }
    }

    /// The badge of the watcher's calls: it uses the endpoint as created.
    const WATCHER: u64 = 0;
    /// The endpoint and notification the watcher thread uses, set before it starts.
    static WATCHED: SpinLock<(u64, u64)> = SpinLock::new((0, 0));

    /// Starts the thread that turns "the shell ended" notifications into calls on `endpoint`,
    /// so one receive loop sees both a session's commands and its end.
    fn start_watcher(thread: u64, endpoint: u64, ended: u64) -> carv_rt::Result<()> {
        *WATCHED.lock() = (endpoint, ended);
        // The stack lives as long as the process: leak it.
        let stack = Box::leak(alloc::vec![0u8; WATCHER_STACK_BYTES].into_boxed_slice());
        let top = (stack.as_ptr() as u64 + WATCHER_STACK_BYTES as u64) & !15;
        sys::thread_start(
            thread,
            watcher as extern "C" fn(u64) -> ! as usize as u64,
            top - 8,
            thread,
            None,
        )
    }

    extern "C" fn watcher(thread: u64) -> ! {
        let (endpoint, ended) = *WATCHED.lock();
        loop {
            if sys::wait(ended).is_err() {
                runtime::exit_thread(thread);
            }
            let mut m = Message::default();
            let _ = sys::call(endpoint, &mut m);
        }
    }

    /// A new password typed at the console, for an account command.
    fn new_password(keyboard: &mut Keyboard) -> Result<Zeroizing<String>, String> {
        keyboard
            .ask_new()
            .map_err(|e| format!("no console input: {e:?}"))?
            .ok_or_else(|| String::from("cancelled"))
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
        ask_timed(&mut timed::uptime_request())
    }

    fn ask_timed(m: &mut Message) -> Result<i64, String> {
        sys::call(TIME, m).map_err(|e| format!("timed: {e:?}"))?;
        timed::decode_reply(m).map_err(|e| format!("timed: {e:?}"))
    }

    fn at(path: &str) -> impl Fn(Status) -> String + '_ {
        move |e| format!("{path}: {e:?}")
    }

    fn hashing(e: HashError) -> String {
        format!("hashing failed: {e:?}")
    }
}
