//! `sh`, the CarvOS typed shell (P6.3); see the library half (`lib.rs`) for the line editor,
//! the parser, the built-ins and how results are shown. This half talks to the console, starts
//! programs from the archive `svcmgr` maps in (`programs=`) and serves their `carv_rt::pipe`
//! calls. On host targets it builds as an empty stub.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
carv_rt::entry!(shell::main);

#[cfg(target_os = "none")]
mod shell {
    extern crate alloc;

    use alloc::boxed::Box;
    use alloc::collections::{BTreeMap, VecDeque};
    use alloc::string::{String, ToString};
    use alloc::vec::Vec;

    use authd::request::{self, Command};
    use authd::session::{self, Session};
    use carv_fs::client::{self, Dir};
    use carv_fs::{CAP_READ, CAP_WRITE, CWD_SLOT, EntryKind};
    use carv_initrd::Initrd;
    use carv_rt::carv_abi::{Message, ObjectType, Rights, init, thread_state};
    use carv_rt::pipe::{self, Assembler, Request};
    use carv_rt::slots::SlotAllocator;
    use carv_rt::spawn::{self, Child, Grant, Spec, SysKernel};
    use carv_rt::{console, println, runtime, sys};
    use carv_value::schema::Schema;
    use carv_value::{Value, cbor};
    use sh::{Builtin, CapRow, Context, LineEditor, PROMPT, Stage, User};
    use svcmgr::control;

    /// The console capability (`svcmgr::CONSOLE_SLOT`), with `GRANT` under `delegate`.
    const CONSOLE: u64 = svcmgr::CONSOLE_SLOT;
    /// CSpace slots `svcmgr` gives a service with `programs=`.
    const SLOTS: u64 = svcmgr::PROGRAMS_CSPACE_SLOTS;
    /// The first slot the shell hands out (below it: what `svcmgr` granted).
    const FIRST_OWN_SLOT: u64 = init::FIRST_FREE + 16;
    /// CPU per period for each program the shell starts.
    const STAGE_CPU_NS: u64 = 500_000;
    /// Memory for each program the shell starts.
    const STAGE_MEMORY_BYTES: u64 = 2 << 20;
    /// Stack of the thread that waits for programs to end.
    const WATCHER_STACK_BYTES: usize = 16 << 10;
    /// Stack of the thread that runs the shell: the 4-page start stack is too small for
    /// decoding and printing schemas in a debug build.
    const SHELL_STACK_BYTES: usize = 256 << 10;
    /// Most values one stage may write.
    const MAX_STAGE_VALUES: usize = 4096;
    /// The badge of the watcher's calls (stages get 1, 2, …).
    const WATCHER: u64 = 0;

    /// The program archive and what the shell keeps between lines.
    struct Shell {
        archive: Initrd<'static>,
        /// Names of the `uses=` capabilities at `svcmgr::USES_SLOT` onwards, in order.
        uses: Vec<String>,
        editor: LineEditor,
        slots: SlotAllocator,
        /// The endpoint stages call (unbadged; READ for us).
        endpoint: u64,
        /// Signalled when a started program's thread ends.
        exits: u64,
        /// The thread that turns program ends into calls on `endpoint`.
        watcher: u64,
        /// The badge the next stage gets.
        next_badge: u64,
        /// A reply owed to the watcher, sent with the next receive.
        owed: Option<Message>,
        /// The `vstore` root capability `svcmgr` gave (`uses=vstore`), if any.
        root: Option<Dir>,
        /// Directories `authd` granted for a while (P7.4), the latest last. Each is in the
        /// place its path names, in front of whatever the shell's own store has there.
        mounts: Vec<Mount>,
        /// How many pages after [`client::CWD_BUFFER`] hold a capability's buffer.
        buffers: u64,
        /// Who logged in, if `authd` started this shell.
        session: Option<Session>,
        /// `logout` was typed: end after this line.
        leaving: bool,
        /// The working directory, absolute (`/home`).
        cwd: String,
        /// Capabilities derived for directories programs worked in, by the capability they came
        /// from (the root's or a mount's), path below that and whether they may write; kept because ABI v1 cannot delete a capability, so
        /// each new one holds a slot for good.
        dir_caps: BTreeMap<(u64, String, bool), u64>,
    }

    /// A granted directory.
    struct Mount {
        /// From the volume's top, without the `/`.
        path: String,
        write: bool,
        dir: Dir,
    }

    /// The capability that `path` (absolute, normalized) is reached through and the path below
    /// it: of the mounts the deepest, then latest, one it lies in, or else the root.
    fn reach<'a>(
        root: Option<&'a mut Dir>,
        mounts: &'a mut [Mount],
        path: &str,
    ) -> Option<(&'a mut Dir, String)> {
        let path = path.trim_start_matches('/');
        let below = |m: &Mount| {
            let rest = path.strip_prefix(m.path.as_str())?;
            (rest.is_empty() || rest.starts_with('/'))
                .then(|| rest.trim_start_matches('/').to_string())
        };
        let mount = mounts
            .iter_mut()
            .filter_map(|m| below(m).map(|rest| (m, rest)))
            .max_by_key(|(m, _)| m.path.len());
        match mount {
            Some((m, rest)) => Some((&mut m.dir, rest)),
            None => root.map(|r| (r, path.to_string())),
        }
    }

    impl Context for Shell {
        fn program_schema(&self, name: &str) -> Option<Schema> {
            program(&self.archive, name).and_then(sh::embedded_schema)
        }

        fn programs(&self) -> Vec<String> {
            self.archive
                .files()
                .map(|f| f.name.to_string())
                .filter(|n| is_command(n))
                .collect()
        }

        fn history(&self) -> Vec<String> {
            self.editor.history().to_vec()
        }

        fn cwd(&self) -> String {
            self.cwd.clone()
        }

        fn change_dir(&mut self, dir: &str) -> Result<(), String> {
            let (base, rel) =
                reach(self.root.as_mut(), &mut self.mounts, dir).ok_or_else(|| {
                    String::from(
                        "cd: the shell holds no vstore capability (start it with uses=vstore)",
                    )
                })?;
            if rel.is_empty() {
                // Always there, unless it is a grant that is over.
                base.info().map_err(|e| carv_fs::failure("cd", dir, e))?;
            } else {
                match base.stat(&rel) {
                    Ok(s) if s.kind == EntryKind::Dir => {}
                    Ok(_) => return Err(alloc::format!("cd: {dir}: not a directory")),
                    Err(e) => return Err(carv_fs::failure("cd", dir, e)),
                }
            }
            self.cwd = dir.to_string();
            Ok(())
        }

        fn caps(&self) -> Vec<CapRow> {
            let names = self.cap_names();
            (0..SLOTS)
                .filter_map(|slot| {
                    let d = sys::describe(slot).ok()?;
                    let kind = match d.object_type {
                        Some(t) => alloc::format!("{t:?}"),
                        None => String::from("unknown"),
                    };
                    let name = match names.get(&slot) {
                        Some(n) => n.clone(),
                        // The only others sent to the shell are `vstore`'s buffer pages.
                        None if d.object_type == Some(ObjectType::Frame) => {
                            String::from("vstore buffer")
                        }
                        None => String::new(),
                    };
                    Some(CapRow {
                        slot,
                        kind,
                        rights: d.rights.bits(),
                        name,
                    })
                })
                .collect()
        }

        fn services(&mut self) -> Result<Vec<control::Row>, String> {
            let svc = self
                .uses_slot(svcmgr::SVC)
                .ok_or_else(|| sh::no_cap("ps", svcmgr::SVC))?;
            let mut rows = Vec::new();
            let mut index = 0;
            loop {
                let mut m = control::list(index);
                sys::call(svc, &mut m)
                    .map_err(|e| alloc::format!("ps: cannot reach svcmgr: {e:?}"))?;
                match control::decode_list(&m) {
                    Ok((_, Some(row))) => rows.push(row),
                    Ok((_, None)) => return Ok(rows),
                    Err(e) => return Err(alloc::format!("ps: svcmgr: {}", e.text())),
                }
                index += 1;
            }
        }

        fn kill(&mut self, name: &str) -> Result<(), String> {
            let svc = self
                .uses_slot(svcmgr::SVC)
                .ok_or_else(|| sh::no_cap("kill", svcmgr::SVC))?;
            let mut m = control::kill(name);
            sys::call(svc, &mut m)
                .map_err(|e| alloc::format!("kill: cannot reach svcmgr: {e:?}"))?;
            control::decode_kill(&m).map_err(|e| alloc::format!("kill: {name}: {}", e.text()))
        }

        fn now(&mut self) -> Result<i64, String> {
            self.ask_timed("date", timed::request())
        }

        fn uptime(&mut self) -> Result<i64, String> {
            self.ask_timed("uptime", timed::uptime_request())
        }

        fn clear(&mut self) {
            // Cursor home, then erase the whole screen (ANSI).
            let _ = console::write_now(b"\x1b[H\x1b[2J");
        }

        fn whoami(&mut self) -> Result<User, String> {
            let (Some(session), Some(root)) = (&self.session, &mut self.root) else {
                return Err(String::from("whoami: nobody is logged in to this shell"));
            };
            // The uid that counts is the one `vstore` records for this shell's changes.
            let uid = root
                .principal()
                .map_err(|e| carv_fs::failure("whoami", "vstore", e))?;
            Ok(User {
                name: session.name.clone(),
                uid,
                groups: session.groups.clone(),
            })
        }

        fn account(&mut self, command: &Command) -> Result<Value, String> {
            let verb = command.verb();
            let auth = self
                .uses_slot(request::AUTH)
                .ok_or_else(|| sh::no_cap(verb, request::AUTH))?;
            // `authd` may ask for passwords on the console before it answers; we do not read
            // from it meanwhile.
            let mut received = None;
            let answer = request::ask(command, |m| {
                sys::call(auth, m).ok()?;
                if m.info.caps() == 1 {
                    received = Some(m.caps[0]);
                }
                Some(())
            });
            if let Some(cap) = received {
                // It landed in our first empty slot; keep the allocator from handing that out.
                self.slots.reserve(cap);
            }
            let value = answer
                .ok_or_else(|| alloc::format!("{verb}: authd did not answer"))?
                .map_err(|e| alloc::format!("{verb}: {e}"))?;
            if let Command::Grant { path, write, .. } = command {
                self.mount(path, *write, received);
            }
            Ok(value)
        }

        fn logout(&mut self) -> Result<(), String> {
            if self.session.is_none() {
                return Err(String::from("logout: nobody is logged in to this shell"));
            }
            self.leaving = true;
            Ok(())
        }
    }

    impl Shell {
        /// The slot of the `uses=` capability called `name`, if the shell holds one.
        fn uses_slot(&self, name: &str) -> Option<u64> {
            let i = self.uses.iter().position(|u| u == name)?;
            Some(svcmgr::USES_SLOT + i as u64)
        }

        /// Puts a granted directory in its place: the capability that came with the grant, or the
        /// one that came with an earlier grant of the same, which works again.
        fn mount(&mut self, path: &str, write: bool, cap: Option<u64>) {
            let same = |m: &Mount| m.path == path && m.write == write;
            let old = self.mounts.iter().position(same);
            let old = old.map(|i| self.mounts.remove(i));
            let mount = match cap {
                Some(cap) => {
                    self.buffers += 1;
                    Mount {
                        path: path.to_string(),
                        write,
                        dir: Dir::new(cap, client::CWD_BUFFER + self.buffers * 4096),
                    }
                }
                None => match old {
                    Some(m) => m,
                    None => return,
                },
            };
            self.mounts.push(mount);
        }

        /// Sends `timed` the request `m` through the shell's `time` capability.
        fn ask_timed(&self, builtin: &str, mut m: Message) -> Result<i64, String> {
            let time = self
                .uses_slot("time")
                .ok_or_else(|| sh::no_cap(builtin, "time"))?;
            sys::call(time, &mut m)
                .map_err(|e| alloc::format!("{builtin}: cannot reach timed: {e:?}"))?;
            timed::decode_reply(&m).map_err(|e| alloc::format!("{builtin}: timed failed: {e:?}"))
        }

        /// What the shell holds each capability it knows of for, by slot (`caps`).
        fn cap_names(&self) -> BTreeMap<u64, String> {
            let mut names = BTreeMap::new();
            let mut name = |slot: u64, n: String| {
                names.insert(slot, n);
            };
            name(init::ROOT_BUDGET, "budget (own)".into());
            name(init::THREAD, "start thread".into());
            name(init::ADDRESS_SPACE, "address space (own)".into());
            name(svcmgr::READY_SLOT, "ready (svcmgr)".into());
            name(CONSOLE, "console".into());
            for (i, u) in self.uses.iter().enumerate() {
                name(svcmgr::USES_SLOT + i as u64, alloc::format!("uses {u}"));
            }
            name(request::NAMES_SLOT, "user names".into());
            name(RUNNER, "shell thread".into());
            name(RUNNER_ENDED, "shell thread end".into());
            name(self.endpoint, "pipeline endpoint".into());
            name(self.exits, "program exits".into());
            name(self.watcher, "exit watcher thread".into());
            let right = |write: bool| if write { "write" } else { "read" };
            for m in &self.mounts {
                let (path, right) = (&m.path, right(m.write));
                name(m.dir.cap(), alloc::format!("granted /{path} ({right})"));
            }
            for ((base, dir, write), &slot) in &self.dir_caps {
                let mount = self.mounts.iter().find(|m| m.dir.cap() == *base);
                let top = match mount {
                    Some(m) => alloc::format!("/{}", m.path),
                    None => String::new(),
                };
                let path = match dir.is_empty() && !top.is_empty() {
                    true => top,
                    false => alloc::format!("{top}/{dir}"),
                };
                name(slot, alloc::format!("vstore {path} ({})", right(*write)));
            }
            names
        }
    }

    /// The capabilities a program's schema asks for (none if it has no schema).
    fn program_caps(image: &[u8]) -> Vec<String> {
        sh::embedded_schema(image)
            .map(|s| s.caps)
            .unwrap_or_default()
    }

    /// Whether an archive file is a program to run: not the `.uses` manifest, nor the shell
    /// itself, which is in the archive `authd` starts users' shells from.
    fn is_command(name: &str) -> bool {
        !name.starts_with('.') && name != "sh"
    }

    /// A program image from the archive ([`is_command`]).
    fn program<'a>(archive: &Initrd<'a>, name: &str) -> Option<&'a [u8]> {
        if !is_command(name) {
            return None;
        }
        archive.find(name).map(|f| f.data)
    }

    /// Sets up, then reads and runs lines forever.
    pub fn main() {
        console::set_console_cap(CONSOLE);
        let (len, session_len) = session::split_arg(runtime::start_arg());
        if len == 0 || len > init::INITRD_MAX_BYTES {
            println!("sh: no program archive (start me with programs=)");
            return;
        }
        // SAFETY: svcmgr mapped `len` bytes of the program archive read-only at INITRD_BASE in
        // this address space before starting us (`programs=`), and nothing unmaps or writes
        // them while we run; the range lies below the heap and above the program image, so no
        // Rust object aliases it.
        let bytes: &'static [u8] =
            unsafe { core::slice::from_raw_parts(init::INITRD_BASE as *const u8, len as usize) };
        let archive = match Initrd::parse(bytes) {
            Ok(a) => a,
            Err(e) => {
                println!("sh: bad program archive: {e}");
                return;
            }
        };
        if let Some(f) = archive.files().find(|f| !f.verify()) {
            println!("sh: {} fails its BLAKE3 check; stopping", f.name);
            return;
        }
        let session = if session_len == 0 {
            None
        } else {
            // SAFETY: `authd` mapped `session_len` bytes read-only at SESSION_VA before
            // starting us and nothing unmaps or writes them while we run; the range lies
            // between the archive and the heap, so no Rust object aliases it.
            let bytes = unsafe {
                core::slice::from_raw_parts(session::SESSION_VA as *const u8, session_len as usize)
            };
            let Some(s) = Session::decode(bytes) else {
                println!("sh: damaged session record");
                return;
            };
            Some(s)
        };
        // A user's shell holds what its session lists; the archive's manifest is authd's.
        let uses: Vec<String> = match &session {
            Some(s) => s.uses.clone(),
            None => archive
                .find(svcmgr::USES_FILE)
                .and_then(|f| core::str::from_utf8(f.data).ok())
                .map(|t| t.lines().map(ToString::to_string).collect())
                .unwrap_or_default(),
        };
        let mut slots = SlotAllocator::new(FIRST_OWN_SLOT, (SLOTS - FIRST_OWN_SLOT) as usize);
        let (Some(endpoint), Some(exits), Some(watcher)) = (
            create(&mut slots, ObjectType::Endpoint),
            create(&mut slots, ObjectType::Notification),
            create(&mut slots, ObjectType::Thread),
        ) else {
            return;
        };
        if let Err(e) = start_watcher(watcher, endpoint, exits) {
            println!("sh: cannot start its watcher thread: {e:?}");
            return;
        }
        if let Err(e) = console::set_raw(true) {
            println!("sh: cannot take console input: {e:?}");
            return;
        }
        let root = uses
            .iter()
            .position(|u| u == "vstore")
            .map(|i| Dir::new(svcmgr::USES_SLOT + i as u64, client::CWD_BUFFER));
        let shell = Shell {
            archive,
            uses,
            root,
            mounts: Vec::new(),
            buffers: 0,
            session,
            leaving: false,
            cwd: String::from("/"),
            dir_caps: BTreeMap::new(),
            editor: LineEditor::new(),
            slots,
            endpoint,
            exits,
            watcher,
            next_badge: 1,
            owed: None,
        };
        *SHELL.lock() = Some(shell);
        if let Err(e) = start_runner() {
            println!("sh: cannot start its shell thread: {e:?}");
            return;
        }
        // The runner holds the shell now; this thread waits for it to end, then ends too, so
        // `svcmgr` sees the shell stop and restarts it.
        let _ = sys::wait(RUNNER_ENDED);
    }

    /// The shell, handed from the start thread to the runner.
    static SHELL: carv_rt::sync::SpinLock<Option<Shell>> = carv_rt::sync::SpinLock::new(None);
    /// The runner thread's slot and the notification its end signals (fixed slots below
    /// [`FIRST_OWN_SLOT`], which `svcmgr` leaves empty).
    const RUNNER: u64 = init::FIRST_FREE + 14;
    const RUNNER_ENDED: u64 = init::FIRST_FREE + 15;

    /// Starts the thread that runs the shell, on a stack of [`SHELL_STACK_BYTES`].
    fn start_runner() -> carv_rt::Result<()> {
        sys::budget_create(init::ROOT_BUDGET, ObjectType::Thread, RUNNER, 0, 0)?;
        sys::budget_create(
            init::ROOT_BUDGET,
            ObjectType::Notification,
            RUNNER_ENDED,
            0,
            0,
        )?;
        sys::thread_bind_exit(RUNNER, RUNNER_ENDED)?;
        // The stack lives as long as the process: leak it.
        let stack = Box::leak(alloc::vec![0u8; SHELL_STACK_BYTES].into_boxed_slice());
        let top = (stack.as_ptr() as u64 + SHELL_STACK_BYTES as u64) & !15;
        sys::thread_start(
            RUNNER,
            runner as extern "C" fn(u64) -> ! as usize as u64,
            top - 8,
            0,
            None,
        )
    }

    /// Reads and runs lines forever.
    extern "C" fn runner(_: u64) -> ! {
        let Some(mut shell) = SHELL.lock().take() else {
            runtime::exit_thread(RUNNER);
        };
        println!(
            "sh: ready ({} programs; `help` lists commands)",
            shell.programs().len()
        );
        let mut ahead = VecDeque::new();
        loop {
            let _ = console::write_now(PROMPT.as_bytes());
            let line = read_line(&mut shell.editor, &mut ahead);
            shell.run(&line);
            if shell.leaving {
                // The start thread sees this one end and ends too, which ends the session.
                runtime::exit_thread(RUNNER);
            }
        }
    }

    /// Reads raw console input through the editor until a line is finished. Bytes typed after
    /// the line's end stay in `ahead` for the next line.
    fn read_line(editor: &mut LineEditor, ahead: &mut VecDeque<u8>) -> String {
        let mut buf = [0u8; console::MAX_CHUNK];
        loop {
            if ahead.is_empty() {
                match console::read_raw(&mut buf) {
                    Ok(n) => ahead.extend(&buf[..n]),
                    Err(_) => {
                        sys::yield_now();
                        continue;
                    }
                }
            }
            let mut echo = Vec::new();
            let mut done = None;
            while let Some(b) = ahead.pop_front() {
                if let Some(line) = editor.feed(b, &mut echo) {
                    done = Some(line);
                    break;
                }
            }
            let _ = console::write_now(&echo);
            if let Some(line) = done {
                return line;
            }
        }
    }

    fn create(slots: &mut SlotAllocator, ty: ObjectType) -> Option<u64> {
        let slot = slots.allocate()?;
        match sys::budget_create(init::ROOT_BUDGET, ty, slot, 0, 0) {
            Ok(_) => Some(slot),
            Err(e) => {
                println!("sh: cannot create its {ty:?}: {e:?}");
                slots.free(slot);
                None
            }
        }
    }

    /// The endpoint and notification the watcher thread uses, set before it starts.
    static WATCHED: carv_rt::sync::SpinLock<(u64, u64)> = carv_rt::sync::SpinLock::new((0, 0));

    /// Starts the thread that turns "a program ended" notifications into calls on the shell's
    /// endpoint, so one receive loop sees both stage requests and stage ends.
    fn start_watcher(thread: u64, endpoint: u64, exits: u64) -> carv_rt::Result<()> {
        *WATCHED.lock() = (endpoint, exits);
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
        let (endpoint, exits) = *WATCHED.lock();
        loop {
            if sys::wait(exits).is_err() {
                runtime::exit_thread(thread);
            }
            let mut m = Message::default();
            let _ = sys::call(endpoint, &mut m);
        }
    }

    impl Shell {
        /// Parses and runs one line, printing its result or what went wrong.
        fn run(&mut self, line: &str) {
            let pipeline = match sh::parse(line) {
                Ok(p) => p,
                Err(e) => {
                    println!("sh: {e}");
                    return;
                }
            };
            let mut values = Vec::new();
            for stage in &pipeline.stages {
                let input = core::mem::take(&mut values);
                let result = match Builtin::named(&stage.name) {
                    Some(b) => sh::run_builtin(b, &stage.args, input, self),
                    None => self.external(stage, input),
                };
                match result {
                    Ok(v) => values = v,
                    Err(e) => {
                        println!("{e}");
                        return;
                    }
                }
            }
            let text = sh::output(values, pipeline.json);
            for l in text.lines() {
                println!("{l}");
            }
        }

        /// Runs one program stage to its end; returns the values it wrote.
        fn external(&mut self, stage: &Stage, input: Vec<Value>) -> Result<Vec<Value>, String> {
            let name = &stage.name;
            let image = program(&self.archive, name)
                .ok_or_else(|| alloc::format!("sh: {name}: no such command"))?;
            let badge = self.next_badge;
            self.next_badge += 1;
            let mut grants = alloc::vec![
                Grant {
                    slot: self.endpoint,
                    to: pipe::PIPE_SLOT,
                    rights: Rights::WRITE,
                    badge,
                },
                Grant {
                    slot: CONSOLE,
                    to: svcmgr::CONSOLE_SLOT,
                    rights: Rights::WRITE,
                    badge: 0,
                },
            ];
            let caps = program_caps(image);
            let write = caps.iter().any(|c| c == CAP_WRITE);
            if write || caps.iter().any(|c| c == CAP_READ) {
                grants.push(Grant {
                    slot: self.cwd_cap(name, write)?,
                    to: CWD_SLOT,
                    rights: Rights::WRITE,
                    badge: 0,
                });
            }
            if self.session.is_some() && caps.iter().any(|c| c == request::CAP_NAMES) {
                grants.push(Grant {
                    slot: request::NAMES_SLOT,
                    to: request::NAMES_SLOT,
                    rights: Rights::WRITE,
                    badge: 0,
                });
            }
            for (j, cap) in stage.grants.iter().enumerate() {
                let i = self.uses.iter().position(|u| u == cap).ok_or_else(|| {
                    alloc::format!("sh: {name}: the shell holds no {cap} to grant")
                })?;
                if j >= svcmgr::MAX_USES {
                    return Err(alloc::format!("sh: {name}: too many --grant"));
                }
                grants.push(Grant {
                    slot: svcmgr::USES_SLOT + i as u64,
                    to: svcmgr::USES_SLOT + j as u64,
                    rights: Rights::WRITE,
                    badge: 0,
                });
            }
            let spec = Spec {
                grants: &grants,
                arg: 0,
                exit_notification: Some(self.exits),
                ..Spec::new(image, STAGE_CPU_NS, STAGE_MEMORY_BYTES)
            };
            let child = spawn::spawn(&mut SysKernel, init::ROOT_BUDGET, &mut self.slots, &spec)
                .map_err(|e| alloc::format!("sh: {name}: cannot start it: {e:?}"))?;
            let args = cbor::encode(&Value::List(stage.args.clone()));
            let result = self.serve(name, &child, badge, &args, &input);
            if child.reclaim(&mut SysKernel, &mut self.slots).is_err() {
                println!("sh: {name}: could not reclaim it");
            }
            result
        }

        /// A capability for the working directory, writable or read-only: the root itself for
        /// `/` with `write` (or a granted directory's own, in it), otherwise derived (once per directory and right,
        /// and again if `vstore` forgot it because the directory was removed or moved, or if it
        /// came from a grant that has expired and was renewed). It
        /// keeps the root's reach into history (`RIGHT_HISTORY`), so `log`, `undo` and `diff`
        /// see the working directory's whole history, as the shell itself can (P6.6).
        fn cwd_cap(&mut self, name: &str, write: bool) -> Result<u64, String> {
            let Shell {
                root,
                mounts,
                cwd,
                dir_caps,
                slots,
                ..
            } = self;
            let (base, rel) = reach(root.as_mut(), mounts, cwd).ok_or_else(|| {
                alloc::format!("sh: {name}: needs files, but the shell holds no vstore capability")
            })?;
            if rel.is_empty() && write {
                return Ok(base.cap());
            }
            let key = (base.cap(), rel, write);
            if let Some(&cap) = dir_caps.get(&key) {
                // INFO needs no buffer; it fails once vstore has forgotten the capability.
                if Dir::new(cap, 0).info().is_ok() {
                    return Ok(cap);
                }
                dir_caps.remove(&key);
            }
            let cap = base
                .derive(&key.1, write, true)
                .map_err(|e| carv_fs::failure(&alloc::format!("sh: {name}"), cwd, e))?;
            // It landed in our first empty slot; keep the allocator from handing that out.
            slots.reserve(cap);
            dir_caps.insert(key, cap);
            Ok(cap)
        }

        /// Serves a running stage's pipeline calls until its thread ends.
        fn serve(
            &mut self,
            name: &str,
            child: &Child,
            badge: u64,
            args: &[u8],
            input: &[Value],
        ) -> Result<Vec<Value>, String> {
            let mut output = Vec::new();
            let mut assembler = Assembler::new();
            // The input value the stage is reading, encoded, and how many it has taken.
            let mut current: Vec<u8> = Vec::new();
            let mut taken = 0usize;
            let mut failure: Option<String> = None;
            let mut m = Message::default();
            let mut received = match self.owed.take() {
                Some(reply) => {
                    m = reply;
                    sys::reply_recv(self.endpoint, &mut m)
                }
                None => sys::recv(self.endpoint, &mut m),
            };
            loop {
                let from = match received {
                    Ok(r) => r.badge,
                    Err(e) => return Err(alloc::format!("sh: lost its endpoint: {e:?}")),
                };
                let reply = if from == WATCHER {
                    let ended = match sys::thread_read(child.thread) {
                        Ok(s) => (s.state == thread_state::DEAD).then_some(s.exit),
                        Err(_) => Some(0),
                    };
                    if let Some(exit) = ended {
                        // Answer the watcher with the next receive (next stage or line).
                        self.owed = Some(Message::default());
                        if exit == carv_rt::carv_abi::thread_exit::FAULTED {
                            return Err(alloc::format!("sh: {name}: faulted"));
                        }
                        return match failure {
                            Some(e) => Err(e),
                            None => Ok(output),
                        };
                    }
                    Message::default()
                } else if from != badge {
                    // A stage of an earlier pipeline that is gone.
                    pipe::bare_reply(pipe::REFUSED)
                } else {
                    match Request::parse(&m) {
                        Some(Request::Args(offset)) => pipe::data_reply(args, offset),
                        Some(Request::Next) => match input.get(taken) {
                            Some(v) => {
                                current = cbor::encode(v);
                                taken += 1;
                                pipe::data_reply(&current, 0)
                            }
                            None => pipe::bare_reply(pipe::END),
                        },
                        Some(Request::Chunk(offset)) => pipe::data_reply(&current, offset),
                        Some(Request::Emit {
                            total,
                            offset,
                            bytes,
                        }) => match assembler.push(total, offset, &bytes) {
                            Ok(None) => pipe::bare_reply(pipe::DATA),
                            Ok(Some(encoded)) => match cbor::decode(&encoded) {
                                Ok(v) if output.len() < MAX_STAGE_VALUES => {
                                    output.push(v);
                                    pipe::bare_reply(pipe::DATA)
                                }
                                Ok(_) => {
                                    failure = Some(alloc::format!(
                                        "sh: {name}: wrote more than {MAX_STAGE_VALUES} values"
                                    ));
                                    pipe::bare_reply(pipe::REFUSED)
                                }
                                Err(e) => {
                                    failure =
                                        Some(alloc::format!("sh: {name}: wrote a bad value: {e}"));
                                    pipe::bare_reply(pipe::REFUSED)
                                }
                            },
                            Err(e) => {
                                failure = Some(alloc::format!("sh: {name}: bad output: {e:?}"));
                                pipe::bare_reply(pipe::REFUSED)
                            }
                        },
                        None => pipe::bare_reply(pipe::REFUSED),
                    }
                };
                m = reply;
                received = sys::reply_recv(self.endpoint, &mut m);
            }
        }
    }
}
