//! `cargo xtask <command>`: build orchestration for CarvOS.
//!
//! Commands:
//! - `build [--release]`: build the kernel and root-task init, then check the kernel layout.
//! - `limine`: fetch and verify the pinned Limine bootloader files (done automatically by `image`).
//! - `image [--release]`: build a UEFI + BIOS bootable ISO (`target/carv-os.iso`) containing
//!   the kernel and root-task init, plus the virtio data disk (`target/data.img`), formatted as a
//!   vstore volume with `/system` and `/home` if it is missing.
//! - `mkfs [--out PATH] [--size MIB] [--force]`: format a vstore volume (format v1, with
//!   `/system` and `/home`) in a host file, by default `target/data.img` (P5.6).
//! - `run [--release] [--bios] [--debug] [--timeout SECS] [--cmdline STR]`: boot the image in QEMU
//!   with serial on stdio. Uses KVM when `/dev/kvm` is usable, TCG otherwise.
//!
//! - `smoke [--release] [--timeout SECS] [--only NAME[,NAME...]]`: boot the UEFI, BIOS, hello, restart, console, shell, files, history, process, users, setup, login, accounts, grant, blk
//!   (two boots on one fresh data disk), panic, double-fault, page-fault, stack-overflow and
//!   out-of-memory scenarios in QEMU and check the serial output.
//! - `docs-gate [--base REF] [--repo PATH]`: fail when code changed without matching documentation
//!   changes (content-checked CHANGELOG growth, new-ADR rule, reasoned skip marker).
//! - `perf [--runs N]`: measure kernel/ISO size and boot-to-banner time against budgets.
//! - `test [--host] [--kernel] [--integration] [--release] [--timeout SECS]`: the one command every
//!   PR must pass — host unit tests, the in-kernel test binary under QEMU (`isa-debug-exit`), and
//!   the boot smoke scenarios. With no selector, all three run.
//! - `release-check [--tag vX.Y.Z[-pre]]`: verify the tag matches the workspace version and the
//!   CHANGELOG has a section for it; prints `version=`/`prerelease=` (also to `$GITHUB_OUTPUT`).
//!
//! `run` and `smoke` accept `--iso PATH` to boot an existing image (e.g. a release artifact)
//! instead of building one. ISO assembly honours `SOURCE_DATE_EPOCH` (defaulting to the commit
//! time) and `--release` images carry debuginfo-stripped kernel and init copies; together with the
//! release profile's `trim-paths` this makes two builds of the same commit byte-identical on any
//! machine.

#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

const KERNEL_TARGET: &str = "x86_64-unknown-none";
const KERNEL_PACKAGE: &str = "chisel";
const INIT_PACKAGE: &str = "init";
const INIT_ISO_PATH: &str = "init";
const INITRD_ISO_PATH: &str = "initrd";
/// Ring-3 programs built separately from the kernel (`userland/*`, linked with `carv-rt`) that
/// can be the root task: `init`, or `hello`, the P3.1 hello-world, standing in for it (see the
/// `hello` smoke scenario).
const USERLAND_PACKAGES: &[&str] = &[INIT_PACKAGE, "hello"];
/// Programs packed into the initrd (P3.3): the services (`services/*`) and the test clients
/// `chatter` (console, `userland/chatter`, P3.4) and `blkcheck` (block device,
/// `userland/blkcheck`, P4.1), `randcheck` (random numbers, `userland/randcheck`, P4.3) and
/// `date` (wall-clock time, `userland/date`, P4.4), and the versioned object store `vstore`
/// with its test client `vstorecheck` (`userland/vstorecheck`, P5.5), and the typed shell `sh`
/// (`userland/sh`) with the programs it runs: `echo` (`userland/echo`, P6.3) and the file
/// coreutils [`FILE_PROGRAMS`] (P6.5) and the history coreutils `log undo snapshot diff` (P6.6),
/// and the user account service `authd` (P7.1).
/// `svcmgr` is started by `init` and starts the others as `svcmgr.conf` lists them.
const SERVICE_PACKAGES: &[&str] = &[
    "svcmgr",
    "cons",
    "chatter",
    "blkd",
    "blkcheck",
    "netd",
    "randd",
    "randcheck",
    "timed",
    "date",
    "vstore",
    "vstorecheck",
    "authd",
    "sh",
    "echo",
    "ls",
    "cat",
    "mkdir",
    "rm",
    "cp",
    "mv",
    "stat",
    "touch",
    "write",
    "log",
    "undo",
    "snapshot",
    "diff",
];
/// The file coreutils (`userland/<name>`, P6.5), which work below the shell's working directory.
const FILE_PROGRAMS: &[&str] = &[
    "ls", "cat", "mkdir", "rm", "cp", "mv", "stat", "touch", "write",
];
/// The history coreutils (`userland/<name>`, P6.6).
const HISTORY_PROGRAMS: &[&str] = &["log", "undo", "snapshot", "diff"];
/// The `svcmgr.conf` of every image except the smoke scenarios that need another: the console
/// service on COM1 (ports 0x3f8-0x3ff, interrupt 4), the block device service on the
/// virtio-blk data disk (P4.1), the network driver on virtio-net (P4.2) and the random number
/// service on virtio-rng (P4.3), the wall-clock time service on the CMOS RTC (ports
/// 0x70-0x71, P4.4) and the versioned object store on the data disk (P5.5), which mounts the
/// volume `mkfs` prepared (P5.6). Their CPU adds up to the 5 ms `svcmgr` can give.
const DEFAULT_SERVICES: &str = "# name  settings (see services/svcmgr/src/lib.rs)\n\
     cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     blkd    memory=8M cpu=1ms pci=1af4:1042 serves=blk console\n\
     netd    memory=8M cpu=1ms pci=1af4:1041 console\n\
     randd   memory=4M cpu=1ms pci=1af4:1044 serves=rand console\n\
     timed   memory=2M cpu=500us ports=0x70:2 serves=time console\n\
     vstore  memory=16M cpu=500us serves=vstore mint uses=blk,time console\n";
/// The `blk` smoke scenario's `svcmgr.conf`: the default services and `blkcheck`.
const BLK_SERVICES: &str = "cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     blkd    memory=8M cpu=1ms pci=1af4:1042 serves=blk console\n\
     blkcheck memory=1M cpu=500us uses=blk console restart=no\n";
/// The `rand` smoke scenario's `svcmgr.conf`: the console, `randd` and `randcheck`.
const RAND_SERVICES: &str = "cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     randd   memory=4M cpu=1ms pci=1af4:1044 serves=rand console\n\
     randcheck memory=1M cpu=500us uses=rand console restart=no\n";
/// The `date` smoke scenario's `svcmgr.conf`: the console, `timed` and `date`.
const DATE_SERVICES: &str = "cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     timed   memory=2M cpu=500us ports=0x70:2 serves=time console\n\
     date    memory=1M cpu=500us uses=time console restart=no\n";
/// The `vstore` smoke scenario's `svcmgr.conf`: the console, `blkd`, `timed`, `vstore` (minting
/// directory capabilities, P5.5) and `vstorecheck` acting for user 1000 with a 64 KiB storage
/// limit.
const VSTORE_SERVICES: &str = "cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     blkd    memory=8M cpu=1ms pci=1af4:1042 serves=blk console\n\
     timed   memory=2M cpu=500us ports=0x70:2 serves=time console\n\
     vstore  memory=16M cpu=1ms serves=vstore mint uses=blk,time console\n\
     vstorecheck memory=2M cpu=500us uses=vstore principal=1000 storage=256K console restart=no\n";
/// The `setup` smoke scenario's `svcmgr.conf`: `authd` with the object store and the random
/// numbers it needs. It asks for the admin's password on the console (P7.1).
const SETUP_SERVICES: &str = "cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     blkd    memory=8M cpu=500us pci=1af4:1042 serves=blk console\n\
     randd   memory=4M cpu=500us pci=1af4:1044 serves=rand console\n\
     timed   memory=2M cpu=500us ports=0x70:2 serves=time console\n\
     vstore  memory=16M cpu=500us serves=vstore mint uses=blk,time console\n\
     authd   memory=40M cpu=2ms uses=vstore,rand console restart=no\n";
/// The `users` smoke scenario's `svcmgr.conf`: like [`SETUP_SERVICES`], but the image carries
/// the admin's password ([`ADMIN_PASSWORD_FILE`]), so nothing is asked.
const USERS_SERVICES: &str = "cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     blkd    memory=8M cpu=500us pci=1af4:1042 serves=blk console\n\
     randd   memory=4M cpu=500us pci=1af4:1044 serves=rand console\n\
     timed   memory=2M cpu=500us ports=0x70:2 serves=time console\n\
     vstore  memory=16M cpu=500us serves=vstore mint uses=blk,time console\n\
     authd   memory=40M cpu=2ms uses=vstore,rand programs=admin-password console restart=no\n";
/// The services of the `login` smoke scenario and of `run --shell`: `authd` sets the admin up on
/// first boot, asks for a name and a password and starts `sh` for the user (P7.2). Its memory
/// covers its own copy of the programs, password hashing and one 48 MiB session, its CPU a
/// session's 2 ms.
const LOGIN_SERVICES: &str = "cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     blkd    memory=8M cpu=500us pci=1af4:1042 serves=blk console\n\
     randd   memory=4M cpu=250us pci=1af4:1044 serves=rand console\n\
     timed   memory=2M cpu=250us ports=0x70:2 serves=time console\n\
     vstore  memory=16M cpu=500us serves=vstore mint uses=blk,time console\n\
     authd   memory=112M cpu=2500us console delegate login uses=vstore,rand,time,svc control \
     programs=sh,echo,ls,cat,mkdir,rm,cp,mv,stat,touch,write,log,undo,snapshot,diff\n";
/// What the `login` scenario types (P7.2's acceptance criterion): the first-boot password, six
/// attempts as a user that does not exist (the fifth locks the name), a wrong password for
/// `admin`, the right one, then in the shell `whoami`, a file in the home directory with the
/// principal `log` names for it, and a path that would lead out of it.
const LOGIN_INPUT: &[Typing] = &[
    Typing {
        after: "New password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-a-test\rcarve-0ut-a-test\r",
    },
    Typing {
        after: "login: ",
        pause_secs: 0,
        bytes: b"mallory\rcarve-0ut-1\rmallory\rcarve-0ut-2\rmallory\rcarve-0ut-3\r\
            mallory\rcarve-0ut-4\rmallory\rcarve-0ut-5\rmallory\rcarve-0ut-6\r\
            admin\rcarve-0ut-wrong\radmim\x7fn\rcarve-0ut-a-test\r",
    },
    Typing {
        after: "sh: ready (14 programs",
        pause_secs: 0,
        bytes: b"whoami | to-json -c\recho hello | write note\rls | get name | to-json -c\r\
            log note | where principal == admin | count\rcat ../../system/users/admin\r\
            caps | where name == \"uses svc\" | count\rps | where name == authd | get state\r\
            echo \"login\" \"done\" | to-json -c\r",
    },
];
/// What the `accounts` scenario types (P7.3's acceptance criterion): the admin writes a file, adds
/// `alice` and `bob` and deletes `bob`; `alice` cannot reach that file or run the admin's
/// commands, `log` names her for a file she writes, and she changes her password, which the next
/// `passwd` accepts (then `^C`) while the login refuses the old one. Two sessions only: starting
/// one takes 16 s when QEMU emulates the CPU.
const ACCOUNTS_INPUT: &[Typing] = &[
    Typing {
        after: "New password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-a-test\rcarve-0ut-a-test\r",
    },
    Typing {
        after: "login: ",
        pause_secs: 0,
        bytes: b"admin\rcarve-0ut-a-test\r",
    },
    Typing {
        after: "sh: ready",
        pause_secs: 0,
        bytes: b"echo private | write note\ruseradd alice staff\r",
    },
    Typing {
        after: "New password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-alice\rcarve-0ut-alice\r",
    },
    Typing {
        after: "added alice (uid 1000)",
        pause_secs: 0,
        bytes: b"useradd bob\r",
    },
    Typing {
        after: "New password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-bob\rcarve-0ut-bob\r",
    },
    Typing {
        after: "added bob (uid 1001)",
        pause_secs: 0,
        bytes: b"userdel admin\ruserdel bob\rgroups bob\rgroups alice | to-json -c\rlogout\r",
    },
    Typing {
        after: "login: ",
        pause_secs: 0,
        bytes: b"alice\rcarve-0ut-alice\r",
    },
    Typing {
        after: "sh: ready",
        pause_secs: 0,
        bytes: b"whoami | to-json -c\recho mine | write diary\rls | get name | to-json -c\r\
            log diary | get principal | to-json -c\rcat /home/admin/note\rcd /home/admin\r\
            useradd eve\rgroups admin\rgroups | to-json -c\rps\rpasswd\r",
    },
    Typing {
        after: "Current password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-alice\rcarve-0ut-new-1\rcarve-0ut-new-1\r",
    },
    Typing {
        after: "changed the password of alice",
        pause_secs: 0,
        bytes: b"passwd\r",
    },
    Typing {
        after: "Current password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-new-1\r\x03",
    },
    Typing {
        after: "passwd: cancelled",
        pause_secs: 0,
        bytes: b"logout\r",
    },
    Typing {
        after: "login: ",
        pause_secs: 0,
        bytes: b"alice\rcarve-0ut-alice\r",
    },
];
/// What the `grant` scenario types on its first boot (P7.4's acceptance criterion): without a rule
/// `alice` is refused the policy directory. Two boots, because starting a session takes 16 s
/// when QEMU emulates the CPU.
const GRANT_REFUSED_INPUT: &[Typing] = &[
    Typing {
        after: "New password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-a-test\rcarve-0ut-a-test\r",
    },
    Typing {
        after: "login: ",
        pause_secs: 0,
        bytes: b"admin\rcarve-0ut-a-test\r",
    },
    Typing {
        after: "sh: ready",
        pause_secs: 0,
        bytes: b"useradd alice\r",
    },
    Typing {
        after: "New password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-alice\rcarve-0ut-alice\r",
    },
    Typing {
        after: "added alice (uid 1000)",
        pause_secs: 0,
        bytes: b"logout\r",
    },
    Typing {
        after: "login: ",
        pause_secs: 0,
        bytes: b"alice\rcarve-0ut-alice\r",
    },
    Typing {
        after: "sh: ready",
        pause_secs: 0,
        bytes: b"cd /system/policy\rgrant | count\rgrant /system/policy write\r",
    },
];
/// What it types on the second: the admin gets the policy directory, adds a rule for `alice` and
/// reads the record of grants; `alice` gets 20 s, writes a file, is refused 20 s later, and
/// can read the file once she has asked again.
const GRANT_INPUT: &[Typing] = &[
    Typing {
        after: "login: ",
        pause_secs: 0,
        bytes: b"admin\rcarve-0ut-a-test\r",
    },
    Typing {
        after: "sh: ready",
        pause_secs: 0,
        bytes: b"cd /system/policy\rgrant /system/policy write\rcd /system/policy\r\
            echo \"allow alice /system/policy write 1m\" | write rules\r\
            grant /system/users\rgrant /system/grants\rcd /system/grants\r\
            log admin | count\rcat admin\rlogout\r",
    },
    Typing {
        after: "login: ",
        pause_secs: 0,
        bytes: b"alice\rcarve-0ut-alice\r",
    },
    Typing {
        after: "sh: ready",
        pause_secs: 0,
        bytes: b"grant /home/admin\rgrant /system/policy write 20s | get access | to-json -c\r\
            cd /system/policy\recho early | write note\recho \"in\" \"time\" | to-json -c\r",
    },
    Typing {
        after: "[\"in\",\"time\"]",
        pause_secs: 20,
        bytes: b"echo late | write note\rls\rcd /system/policy\rgrant /system/policy write\r\
            cat note | to-json -c\rlog note | get principal | to-json -c\r\
            echo \"all\" \"done\" | to-json -c\r",
    },
];
/// The initrd file `authd` takes the first-boot admin password from (`authd::PASSWORD_FILE`).
/// [`build_initrd`] adds it, holding [`TEST_ADMIN_PASSWORD`], only to images whose services
/// name it: never to the default or a release image.
const ADMIN_PASSWORD_FILE: &str = "admin-password";
/// The admin's password in the `users` and `setup` scenarios.
const TEST_ADMIN_PASSWORD: &str = "carve-0ut-a-test";
/// What the `setup` scenario types at `authd`'s prompts: a password that is too short, two that
/// differ, then the same one twice (with a corrected typo).
const SETUP_INPUT: &[Typing] = &[
    Typing {
        after: "New password: ",
        pause_secs: 0,
        bytes: b"short\r",
    },
    Typing {
        after: "New password: ",
        pause_secs: 0,
        bytes: b"carve-0ut-a-test\rcarve-0ut-a-tent\r",
    },
    Typing {
        after: "authd: the two passwords differ",
        pause_secs: 0,
        bytes: b"carve-0ut-a-test\rcarve-0ut-a-tex\x7fst\r",
    },
];
/// The `console` smoke scenario's `svcmgr.conf`: the console and two `chatter` clients.
const CONSOLE_SERVICES: &str = "cons memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     chat1 binary=chatter arg=1 console restart=no\n\
     chat2 binary=chatter arg=2 console restart=no\n";
/// The `svcmgr.conf` of the smoke scenarios that need a shell but no login (`shell`, `files`,
/// `history`, `process`): the console,
/// the object store `vstore` with `blkd` and `timed` under it, and `sh`, which may start `echo`
/// (P6.3), the file coreutils (P6.5) and the history coreutils (P6.6) and pass on its console and capabilities derived from
/// its `vstore` root. `sh` also holds `time` for `date` and `uptime`, and `svcmgr`'s own `svc`
/// with `control` for `ps` and `kill` (P6.7). Their CPU adds up to the 5 ms `svcmgr` can give.
const SHELL_SERVICES: &str = "cons    memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4\n\
     blkd    memory=8M cpu=1ms pci=1af4:1042 serves=blk console\n\
     timed   memory=2M cpu=500us ports=0x70:2 serves=time console\n\
     vstore  memory=16M cpu=500us serves=vstore mint uses=blk,time console\n\
     sh      memory=48M cpu=2ms console delegate uses=vstore,time,svc control \
     programs=echo,ls,cat,mkdir,rm,cp,mv,stat,touch,write,log,undo,snapshot,diff\n";
/// What the `shell` scenario types once `sh` is ready: a pipeline, the same line again from the
/// history (up arrow), typed values, a schema as JSON, a command that does not exist, an
/// edited line (backspace), a program's help and a pipeline of operators (P6.4).
const SHELL_INPUT: &[u8] = b"echo 1 2 3 | count\r\x1b[A\recho hi \"two words\" 4.5\r\
    describe echo --json\rnosuch\recho 1 2 | count | countx\x7f\rhelp echo\r\
    echo 5 3 9 | sort-by it -r | take 2 | to-json -c\r";
/// What the `files` scenario types once `sh` is ready (P6.5's acceptance criterion): it builds
/// a tree under `/home`, lists it with filters, copies a directory, moves and removes things,
/// and checks that a path cannot lead out of the working directory.
const FILES_INPUT: &[u8] = b"cd home\rmkdir -p proj/src proj/docs\r\
    echo \"fn main() {}\" | write proj/src/main.rs\recho \"# notes\" | write proj/docs/notes.md\r\
    touch proj/empty\rls proj | where kind == dir | get name | to-json -c\r\
    ls proj/src proj/docs | where size > 10 | get name | to-json -c\r\
    cp -r proj/src proj/backup\rcat proj/backup/main.rs\rcd proj\rpwd\rmv docs notes\r\
    rm -r backup\rrm empty\rls | get name | to-json -c\r\
    stat notes/notes.md | get kind | to-json -c\rcat ../x\rcd /\rls | get name | to-json -c\r";
/// What the `history` scenario types (P6.6's acceptance criterion): a file written under
/// `/home`; then, 12 s later so the two versions lie seconds apart, an overwrite, `undo
/// --before 6s` (the newest commit at least 6 s old is the first version's), the content read
/// back, `log` counting 3 commits, `diff` showing the undo, a snapshot taken from `/`, and an
/// undo of the undo.
const HISTORY_INPUT: &[Typing] = &[
    Typing {
        after: "sh: ready (14 programs",
        pause_secs: 0,
        bytes: b"cd home\recho \"first draft\" | write notes.txt\r\
            echo \"step\" \"one\" | to-json -c\r",
    },
    Typing {
        after: "[\"step\",\"one\"]",
        pause_secs: 12,
        bytes: b"echo \"second draft\" | write notes.txt\rundo notes.txt --before 6s\r\
            cat notes.txt\rlog notes.txt | count\rdiff notes.txt | to-json -c\r\
            log notes.txt | first | get principal\rcd /\rsnapshot keep\r\
            snapshot | get name | to-json -c\rundo home/notes.txt\rcat home/notes.txt\r\
            echo \"history\" \"done\" | to-json -c\r",
    },
];
/// What the `process` scenario types once `sh` is ready (P6.7): the shell's own capabilities
/// (the acceptance criterion: `caps` is a table), the services, the time and uptime, then it
/// stops `timed`, which `svcmgr` restarts, and checks the run went up.
const PROCESS_INPUT: &[Typing] = &[
    Typing {
        after: "sh: ready (14 programs",
        // `timed` counts whole seconds: on a fast host `uptime` is still 0 without this.
        pause_secs: 2,
        bytes: b"caps
caps | where name == console | get rights | to-json -c
\
            caps | where type == Endpoint | count
ps | get name | to-json -c
\
            ps | where name == vstore | get state | to-json -c
date | to-json -c
\
            uptime | to-json -c
kill timed
",
    },
    Typing {
        after: "timed: rtc up (run 2)",
        pause_secs: 0,
        bytes: b"ps | where name == timed | get run | to-json -c
kill nosuch
\
            echo \"process\" \"done\" | to-json -c
",
    },
];
/// What the `console` scenario types once `chatter 2` waits for a line.
const CONSOLE_INPUT: &[u8] = b"hello cons\r";
/// Start of the top 2 GiB of the address space, where `kernel/linker.ld` places the kernel.
const HIGHER_HALF_BASE: u64 = 0xffff_ffff_8000_0000;
const ISO_NAME: &str = "carv-os.iso";
const DATA_IMG_NAME: &str = "data.img";
const DATA_IMG_BYTES: u64 = 64 * 1024 * 1024;

/// Limine release pinned by the commit on its `v11.x-binary` branch ("Binary release v11.4.1").
/// Every file is verified against its SHA-256 before use; bump all of these together.
const LIMINE_VERSION: &str = "11.4.1";
const LIMINE_COMMIT: &str = "5be26a73d7b7b4d4477d18be94e1d16e615adf56";
const LIMINE_FILES: &[(&str, &str)] = &[
    (
        "BOOTX64.EFI",
        "333f7a69379b1f47e019be215885cdc078b9edd6e9255cbe2f706d6c5ec0ef06",
    ),
    (
        "limine-bios-cd.bin",
        "18f7823c631e92797e00c320395ed4151e9dcd36ca4c69c51de8da6a473bb3b2",
    ),
    (
        "limine-bios.sys",
        "13108feb6399758085ec09de073da5fc74d6b3b7d0df4034e307a28ec37b82a2",
    ),
    (
        "limine-uefi-cd.bin",
        "0c7a1daf60d2140d124bf020ea99fff95788963afc55ed9acdb9bbfe603a7b20",
    ),
    (
        "limine.c",
        "d448f0f1a3138c12858232b901a06e1d35e3223a7ee458af999217a916bde92e",
    ),
    (
        "limine-bios-hdd.h",
        "ddaa1af5a644b438634b8c83c056f12022903d67623807fd318048cf41d92927",
    ),
    (
        "LICENSE",
        "f174b8ff78f6f8982a1fc992668f8486eb8cf598f6938923c22e9bb50f8338a8",
    ),
];

/// Candidate OVMF (UEFI firmware) code/vars pairs, in probe order. Code and vars must match
/// in flavour (2M with 2M, 4M with 4M). Override with `CARV_OVMF_CODE` / `CARV_OVMF_VARS`.
const OVMF_CANDIDATES: &[(&str, &str)] = &[
    // Fedora / RHEL (edk2-ovmf)
    (
        "/usr/share/edk2/ovmf/OVMF_CODE.fd",
        "/usr/share/edk2/ovmf/OVMF_VARS.fd",
    ),
    // Debian / Ubuntu (ovmf)
    (
        "/usr/share/OVMF/OVMF_CODE_4M.fd",
        "/usr/share/OVMF/OVMF_VARS_4M.fd",
    ),
    (
        "/usr/share/OVMF/OVMF_CODE.fd",
        "/usr/share/OVMF/OVMF_VARS.fd",
    ),
    // Arch (edk2-ovmf)
    (
        "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
        "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
    ),
    (
        "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
        "/usr/share/edk2-ovmf/x64/OVMF_VARS.fd",
    ),
];

/// Exit status used when `run --timeout` fires, mirroring coreutils `timeout`.
const EXIT_TIMEOUT: u8 = 124;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("build") => build(&args[1..]).map(|_| ()),
        Some("limine") => ensure_limine().map(|_| ()),
        Some("image") => image(&args[1..]).map(|_| ()),
        Some("mkfs") => mkfs(&args[1..]),
        Some("describe") => describe(&args[1..]),
        Some("run") => run(&args[1..]),
        Some("smoke") => smoke(&args[1..]),
        Some("docs-gate") => docs_gate(&args[1..]),
        Some("perf") => perf(&args[1..]),
        Some("test") => test(&args[1..]),
        Some("release-check") => release_check(&args[1..]),
        Some("help") | None => {
            print_help();
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown command `{other}` (try `cargo xtask help`)"
        )),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) if msg == "timeout" => ExitCode::from(EXIT_TIMEOUT),
        Err(msg) => {
            eprintln!("xtask: error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn print_help() {
    println!("Usage: cargo xtask <command>\n");
    println!("Commands:");
    println!("  build [--release]                Build the kernel, init and verify kernel layout");
    println!(
        "  limine                           Fetch + verify the pinned Limine {LIMINE_VERSION} files"
    );
    println!(
        "  image [--release]                Build target/{ISO_NAME} (UEFI + BIOS) and target/{DATA_IMG_NAME}"
    );
    println!("  mkfs [--out PATH] [--size MIB] [--force]");
    println!(
        "                                   Format a vstore volume with /system and /home (default: target/{DATA_IMG_NAME}, {} MiB)",
        DATA_IMG_BYTES >> 20
    );
    println!("    --force     replace an existing file (it may hold data)");
    println!("  describe PROGRAM [--json] [--release]");
    println!(
        "                                   Build a ring-3 program and print the command schema it embeds"
    );
    println!("    --json      print the schema as JSON");
    println!("  run [--release] [--bios] [--debug] [--shell] [--timeout SECS] [--cmdline STR]");
    println!("                                   Boot the image in QEMU, serial on stdio");
    println!("    --bios      boot with SeaBIOS instead of OVMF (UEFI)");
    println!("    --debug     log interrupts and CPU resets to target/qemu.log");
    println!(
        "    --shell     boot the console, vstore and the typed shell `sh` with its coreutils"
    );
    println!("    --timeout   kill QEMU after SECS seconds and exit {EXIT_TIMEOUT}");
    println!("    --cmdline   kernel command line passed through Limine (e.g. panic-test)");
    println!("  smoke [--release] [--timeout SECS] [--iso PATH] [--only NAME[,NAME...]]");
    println!(
        "                                   Boot UEFI, BIOS and panic scenarios; check serial output"
    );
    println!("  docs-gate [--base REF] [--repo PATH]");
    println!(
        "                                   Fail if code changed without documentation (default base: main)"
    );
    println!(
        "  perf [--runs N]                  Kernel/ISO size and boot timings vs budgets (report in target/perf/)"
    );
    println!("  test [--host] [--kernel] [--integration] [--release] [--timeout SECS]");
    println!(
        "                                   Host unit tests + in-kernel tests in QEMU + boot smoke (default: all)"
    );
    println!(
        "  release-check [--tag vX.Y.Z]      Tag ↔ Cargo version ↔ CHANGELOG consistency (release workflow gate)"
    );
    println!("    run/smoke --iso PATH           boot an existing image instead of building one");
}

// ---------------------------------------------------------------- build

/// Builds the kernel and returns the path to its ELF file.
fn build(args: &[String]) -> Result<PathBuf, String> {
    let release = match args {
        [] => false,
        [flag] if flag == "--release" => true,
        _ => return Err(format!("unexpected arguments to build: {args:?}")),
    };
    let kernel = build_kernel(release)?;
    for package in USERLAND_PACKAGES.iter().chain(SERVICE_PACKAGES) {
        build_userland(package, release)?;
    }
    Ok(kernel)
}

fn build_kernel(release: bool) -> Result<PathBuf, String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(workspace_root()).args([
        "build",
        "--package",
        KERNEL_PACKAGE,
        "--target",
        KERNEL_TARGET,
    ]);
    if release {
        cmd.arg("--release");
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !status.success() {
        return Err("kernel build failed".into());
    }

    let profile = if release { "release" } else { "debug" };
    let kernel = target_dir()
        .join(KERNEL_TARGET)
        .join(profile)
        .join(KERNEL_PACKAGE);
    let bytes = fs::read(&kernel).map_err(|e| format!("reading {}: {e}", kernel.display()))?;
    let entry = elf64_entry(&bytes)?;
    if entry < HIGHER_HALF_BASE {
        return Err(format!(
            "kernel entry point {entry:#x} is below the higher half ({HIGHER_HALF_BASE:#x}); check kernel/linker.ld"
        ));
    }
    println!("kernel: {} (entry {entry:#x})", kernel.display());
    Ok(kernel)
}

/// Builds the ring-3 program `package` for the kernel target into `target/userland`, checks the
/// command schema it embeds ([`program_schema`]) and prints its path.
fn build_userland(package: &str, release: bool) -> Result<PathBuf, String> {
    let program = compile_userland(package, release)?;
    println!("{package}: {}", program.display());
    Ok(program)
}

/// [`build_userland`] without printing anything on stdout (cargo's own output goes to stderr).
fn compile_userland(package: &str, release: bool) -> Result<PathBuf, String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let userland_target = target_dir().join("userland");
    let mut cmd = Command::new(cargo);
    cmd.current_dir(workspace_root())
        .env(
            "RUSTFLAGS",
            "-C relocation-model=static -C code-model=small",
        )
        .arg("build")
        .arg("--package")
        // Named with the version: crates.io's `log` (under virtio-drivers) shares a name
        // with the `log` coreutil, and every workspace package has the workspace version.
        .arg(format!("{package}@{}", env!("CARGO_PKG_VERSION")))
        .arg("--target")
        .arg(KERNEL_TARGET)
        .arg("--target-dir")
        .arg(&userland_target);
    if release {
        cmd.arg("--release");
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !status.success() {
        return Err(format!("{package} build failed"));
    }

    let profile = if release { "release" } else { "debug" };
    let program = userland_target
        .join(KERNEL_TARGET)
        .join(profile)
        .join(package);
    let bytes = fs::read(&program).map_err(|e| format!("reading {}: {e}", program.display()))?;
    program_schema(package, &bytes)?;
    Ok(program)
}

/// The command schema the program `package` embeds in its `.carv_schema` section (P6.2,
/// `carv_rt::entry!`): present, decodable and naming the program itself.
fn program_schema(package: &str, bytes: &[u8]) -> Result<carv_value::schema::Schema, String> {
    let section = carv_elf::SCHEMA_SECTION;
    let raw = carv_elf::section(bytes, section)
        .map_err(|e| format!("{package}: cannot read its section headers: {e:?}"))?
        .ok_or_else(|| {
            format!("{package} has no {section} section (programs start with carv_rt::entry!)")
        })?;
    let schema = carv_value::schema::Schema::decode(raw)
        .map_err(|e| format!("{package}: its {section} section is not a schema: {e}"))?;
    if schema.name != package {
        return Err(format!(
            "{package}: its schema is named `{}`; it must be named after the program",
            schema.name
        ));
    }
    Ok(schema)
}

// ---------------------------------------------------------------- describe

/// `cargo xtask describe PROGRAM [--json] [--release]`: builds a ring-3 program (a
/// [`USERLAND_PACKAGES`] or [`SERVICE_PACKAGES`] entry) and prints its embedded schema, as help
/// text or, with `--json`, as JSON (P6.2; the shell's `describe` reads the same section).
fn describe(args: &[String]) -> Result<(), String> {
    let mut program = None;
    let mut json = false;
    let mut release = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "--release" => release = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown describe option `{flag}`"));
            }
            name if program.is_none() => program = Some(name),
            extra => return Err(format!("describe takes one program, not also `{extra}`")),
        }
    }
    let program = program.ok_or("describe needs a program name, e.g. `describe date`")?;
    if !USERLAND_PACKAGES.contains(&program) && !SERVICE_PACKAGES.contains(&program) {
        let mut known: Vec<&str> = USERLAND_PACKAGES
            .iter()
            .chain(SERVICE_PACKAGES)
            .copied()
            .collect();
        known.sort_unstable();
        return Err(format!(
            "unknown program `{program}` (one of: {})",
            known.join(", ")
        ));
    }
    let path = compile_userland(program, release)?;
    let bytes = fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let schema = program_schema(program, &bytes)?;
    if json {
        print!("{}", carv_value::json::to_json_pretty(&schema.to_value()));
    } else {
        print!("{}", carv_value::render::help(&schema));
    }
    Ok(())
}

// ---------------------------------------------------------------- limine

/// Downloads (once) and verifies the pinned Limine files, and compiles the `limine` host tool
/// used for `bios-install`. Returns the directory holding them.
fn ensure_limine() -> Result<PathBuf, String> {
    let dir = target_dir().join("limine").join(LIMINE_COMMIT);
    fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;

    for (name, expected) in LIMINE_FILES {
        let path = dir.join(name);
        if path.is_file() && sha256_hex(&path)? == *expected {
            continue;
        }
        let url = format!(
            "https://raw.githubusercontent.com/limine-bootloader/limine/{LIMINE_COMMIT}/{name}"
        );
        println!("limine: fetching {name}");
        let status = Command::new("curl")
            .args(["-sSfL", "--retry", "3", "-o"])
            .arg(&path)
            .arg(&url)
            .status()
            .map_err(|e| format!("failed to run curl (is it installed?): {e}"))?;
        if !status.success() {
            return Err(format!("download of {url} failed"));
        }
        let actual = sha256_hex(&path)?;
        if actual != *expected {
            let _ = fs::remove_file(&path);
            return Err(format!(
                "SHA-256 mismatch for {name}: expected {expected}, got {actual}"
            ));
        }
    }

    // The BIOS installer is a single C file; skip it (UEFI-only ISO) when no C compiler exists.
    let tool = dir.join("limine");
    if !tool.is_file() {
        let cc = env::var("CC").unwrap_or_else(|_| "cc".into());
        let compiled = Command::new(&cc)
            .args(["-O2", "-std=c99", "-o"])
            .arg(&tool)
            .arg(dir.join("limine.c"))
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !compiled {
            eprintln!(
                "limine: warning: could not compile limine.c with `{cc}`; the ISO will boot on UEFI only"
            );
        }
    }
    println!("limine: {LIMINE_VERSION} ready in {}", dir.display());
    Ok(dir)
}

fn sha256_hex(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

// ---------------------------------------------------------------- image

/// Builds the kernel, assembles the ISO tree, and produces `target/carv-os.iso` plus
/// `target/data.img` (formatted if missing). Returns the ISO path.
fn image(args: &[String]) -> Result<PathBuf, String> {
    let release = match args {
        [] => false,
        [flag] if flag == "--release" => true,
        _ => return Err(format!("unexpected arguments to image: {args:?}")),
    };
    build_image(release, "")
}

fn build_image(release: bool, cmdline: &str) -> Result<PathBuf, String> {
    build_image_with(release, cmdline, INIT_PACKAGE, DEFAULT_SERVICES)
}

/// Like [`build_image`], but boots `root_task` (a [`USERLAND_PACKAGES`] entry) as `boot/init`,
/// with `services` as the initrd's `svcmgr.conf`.
fn build_image_with(
    release: bool,
    cmdline: &str,
    root_task: &str,
    services: &str,
) -> Result<PathBuf, String> {
    let kernel = build_kernel(release)?;
    let iso = assemble_iso(
        &kernel,
        cmdline,
        &target_dir(),
        ISO_NAME,
        release,
        root_task,
        services,
    )?;
    ensure_data_disk()?;
    println!("image: {}", iso.display());
    Ok(iso)
}

/// Creates the virtio data disk, formatted ([`mkfs_image`]), if it is missing; an existing one
/// is left alone, since it holds the volume's data. Called from every QEMU launch path, so a
/// fresh checkout that goes straight to `xtask test --kernel` still has the drive to attach.
fn ensure_data_disk() -> Result<PathBuf, String> {
    let data = target_dir().join(DATA_IMG_NAME);
    if !data.is_file() {
        mkfs_image(&data, DATA_IMG_BYTES)?;
        println!(
            "data disk: {} ({} MiB, vstore volume with {})",
            data.display(),
            DATA_IMG_BYTES >> 20,
            volume_dirs_list()
        );
    }
    Ok(data)
}

// ---------------------------------------------------------------- mkfs

/// The directories every fresh volume holds (P5.6): `/system` for system state (user records
/// from P7.1, the policy file from P7.4) and `/home` for users' directories.
const VOLUME_DIRS: &[&str] = &["system", "home"];
/// Smallest volume `mkfs` makes: the format's minimum, 512 blocks (2 MiB).
const MKFS_MIN_BYTES: u64 =
    carv_vstore_core::format::MIN_BLOCKS * carv_vstore_core::BLOCK_SIZE as u64;

/// `cargo xtask mkfs [--out PATH] [--size MIB] [--force]`: formats a volume in a host file.
fn mkfs(args: &[String]) -> Result<(), String> {
    let mut out = target_dir().join(DATA_IMG_NAME);
    let mut bytes = DATA_IMG_BYTES;
    let mut force = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--out" => out = PathBuf::from(it.next().ok_or("--out needs a path")?),
            "--size" => {
                let mib: u64 = it
                    .next()
                    .ok_or("--size needs a value in MiB")?
                    .parse()
                    .map_err(|e| format!("bad --size value: {e}"))?;
                bytes = mib
                    .checked_mul(1 << 20)
                    .filter(|&b| b >= MKFS_MIN_BYTES)
                    .ok_or_else(|| {
                        format!(
                            "--size must be at least {} MiB and fit in 64 bits",
                            MKFS_MIN_BYTES >> 20
                        )
                    })?;
            }
            "--force" => force = true,
            other => return Err(format!("unknown mkfs option `{other}`")),
        }
    }
    if out.exists() && !force {
        return Err(format!(
            "{} exists and may hold data; pass --force to replace it",
            out.display()
        ));
    }
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    mkfs_image(&out, bytes)?;
    println!(
        "mkfs: {} ({} MiB, vstore format v1 with {})",
        out.display(),
        bytes >> 20,
        volume_dirs_list()
    );
    Ok(())
}

/// `/system, /home`, for messages.
fn volume_dirs_list() -> String {
    VOLUME_DIRS
        .iter()
        .map(|d| format!("/{d}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Writes a fresh volume of `bytes` (a whole number of 4 KiB blocks) to `path`, replacing
/// whatever was there: `carv-vstore-core`'s mkfs, then one commit creating [`VOLUME_DIRS`],
/// made by the system (principal 0). The `vstore` service opens it as it is.
fn mkfs_image(path: &Path, bytes: u64) -> Result<(), String> {
    use carv_vstore_core::{CommitMeta, FileDevice, MkfsOptions, Store};
    use std::hash::{BuildHasher, Hasher};

    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| format!("creating {}: {e}", path.display()))?;
    file.set_len(bytes)
        .map_err(|e| format!("sizing {}: {e}", path.display()))?;
    let dev = FileDevice::new(file).map_err(|e| format!("{}: {e}", path.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("the host clock is before 1970: {e}"))?
        .as_secs() as i64;
    // Only needs to differ between volumes: std's randomly keyed hasher gives 64 random bits.
    let mut volume_id = [0u8; 16];
    for half in volume_id.chunks_mut(8) {
        let random = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        half.copy_from_slice(&random.to_le_bytes());
    }
    let fail = |e: carv_vstore_core::Error| format!("mkfs {}: {e}", path.display());
    let mut store = Store::mkfs(
        dev,
        MkfsOptions {
            volume_id,
            time: now,
        },
    )
    .map_err(fail)?;
    let mut tx = store.begin(now).map_err(fail)?;
    for dir in VOLUME_DIRS {
        tx.mkdir(dir).map_err(fail)?;
    }
    tx.commit(&CommitMeta {
        message: format!("mkfs: {}", volume_dirs_list()),
        ..CommitMeta::default()
    })
    .map_err(fail)?;
    Ok(())
}

/// Builds the initrd (`carv-initrd` format): every [`SERVICE_PACKAGES`] binary, with its
/// debuginfo stripped (it is never read in the guest and would only cost memory), plus
/// `services` as `svcmgr.conf` and, if that names it, [`ADMIN_PASSWORD_FILE`]. Written to
/// `out_dir/initrd`.
fn build_initrd(release: bool, services: &str, out_dir: &Path) -> Result<PathBuf, String> {
    let stage = out_dir.join("initrd.d");
    fs::create_dir_all(&stage).map_err(|e| format!("creating {}: {e}", stage.display()))?;
    let objcopy = llvm_objcopy()?;
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for package in SERVICE_PACKAGES {
        let built = build_userland(package, release)?;
        let staged = stage.join(package);
        copy(&built, &staged)?;
        let mut strip = Command::new(&objcopy);
        strip.arg("--strip-debug").arg(&staged);
        run_tool(&mut strip, &format!("llvm-objcopy --strip-debug {package}"))?;
        let bytes = fs::read(&staged).map_err(|e| format!("reading {}: {e}", staged.display()))?;
        // Stripping keeps the schema; check the copy that ships.
        program_schema(package, &bytes)?;
        files.push(((*package).to_string(), bytes));
    }
    files.push(("svcmgr.conf".to_string(), services.as_bytes().to_vec()));
    if services.contains(ADMIN_PASSWORD_FILE) {
        files.push((
            ADMIN_PASSWORD_FILE.to_string(),
            TEST_ADMIN_PASSWORD.as_bytes().to_vec(),
        ));
    }
    let table: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let archive = carv_initrd::build(&table).map_err(|e| format!("building the initrd: {e:?}"))?;
    let path = out_dir.join(INITRD_ISO_PATH);
    fs::write(&path, &archive).map_err(|e| format!("writing {}: {e}", path.display()))?;
    for (name, bytes) in &files {
        println!(
            "initrd: {name} ({} bytes, blake3 {})",
            bytes.len(),
            carv_initrd::Hex(&carv_initrd::hash(bytes))
        );
    }
    Ok(path)
}

/// Assembles a bootable ISO around `kernel` (any ELF built for the kernel target — the normal
/// kernel or a test kernel), the root-task module (`root_task`, installed as `boot/init`) and the
/// initrd ([`build_initrd`] with `services`, installed as `boot/initrd`) in
/// `out_dir/iso_root`, writing
/// `out_dir/iso_name`. Release images get debuginfo-stripped copies of the kernel and init (#29);
/// the unstripped kernel ELF stays in `target/` and ships separately as `chisel-vX.Y.Z.elf`.
fn assemble_iso(
    kernel: &Path,
    cmdline: &str,
    out_dir: &Path,
    iso_name: &str,
    release: bool,
    root_task: &str,
    services: &str,
) -> Result<PathBuf, String> {
    let limine = ensure_limine()?;
    let init = build_userland(root_task, release)?;
    let initrd = build_initrd(release, services, out_dir)?;

    let root = out_dir.join("iso_root");
    if root.exists() {
        fs::remove_dir_all(&root).map_err(|e| format!("cleaning {}: {e}", root.display()))?;
    }
    let boot = root.join("boot");
    let boot_limine = boot.join("limine");
    let efi_boot = root.join("EFI").join("BOOT");
    for d in [&boot_limine, &efi_boot] {
        fs::create_dir_all(d).map_err(|e| format!("creating {}: {e}", d.display()))?;
    }

    let kernel_iso = boot.join(KERNEL_PACKAGE);
    copy(kernel, &kernel_iso)?;
    let init_iso = boot.join(INIT_ISO_PATH);
    copy(&init, &init_iso)?;
    copy(&initrd, &boot.join(INITRD_ISO_PATH))?;
    if release {
        // Smaller image, and immune to any DWARF detail that could still differ between machines.
        let objcopy = llvm_objcopy()?;
        let mut strip_kernel = Command::new(&objcopy);
        strip_kernel.arg("--strip-debug").arg(&kernel_iso);
        run_tool(&mut strip_kernel, "llvm-objcopy --strip-debug kernel")?;
        let mut strip_init = Command::new(objcopy);
        strip_init.arg("--strip-debug").arg(&init_iso);
        run_tool(&mut strip_init, "llvm-objcopy --strip-debug init")?;
    }
    fs::write(boot_limine.join("limine.conf"), limine_conf(cmdline))
        .map_err(|e| format!("writing limine.conf: {e}"))?;
    for name in [
        "limine-bios.sys",
        "limine-bios-cd.bin",
        "limine-uefi-cd.bin",
    ] {
        copy(&limine.join(name), &boot_limine.join(name))?;
    }
    copy(&limine.join("BOOTX64.EFI"), &efi_boot.join("BOOTX64.EFI"))?;

    let iso = out_dir.join(iso_name);
    let mut xorriso = Command::new("xorriso");
    // Reproducibility: pin every timestamp in the image to SOURCE_DATE_EPOCH (the commit time).
    // The env var alone leaves file dates and the GPT/MBR ids derived from the source mtimes and
    // "now"; --modification-date and --set_all_file_dates make them a function of the epoch.
    let epoch = source_date_epoch();
    let stamp = iso_timestamp(epoch);
    xorriso.env("SOURCE_DATE_EPOCH", epoch.to_string());
    // Without -V/-A/-p, xorriso writes its own version string into the volume descriptors (the
    // preparer field), which was the only difference (16 bytes) between a Fedora build and the
    // GitHub runner's `v0.1.1-rc.1`.
    xorriso
        .args([
            "-as",
            "mkisofs",
            "-quiet",
            "-V",
            "CARVOS",
            "-A",
            "CarvOS",
            "-p",
            "cargo xtask image",
            "-R",
            "-r",
            "-J",
            "-b",
            "boot/limine/limine-bios-cd.bin",
            "-no-emul-boot",
            "-boot-load-size",
            "4",
            "-boot-info-table",
            "-hfsplus",
            "-apm-block-size",
            "2048",
            "--efi-boot",
            "boot/limine/limine-uefi-cd.bin",
            "-efi-boot-part",
            "--efi-boot-image",
            "--protective-msdos-label",
        ])
        .arg(format!("--modification-date={stamp}00"))
        .arg("--set_all_file_dates")
        .arg(format!("@{epoch}"))
        .arg(&root)
        .arg("-o")
        .arg(&iso);
    run_tool(&mut xorriso, "xorriso (is it installed?)")?;

    let installer = limine.join("limine");
    if installer.is_file() {
        let mut bios_install = Command::new(&installer);
        bios_install.arg("bios-install").arg(&iso);
        run_tool(&mut bios_install, "limine bios-install")?;
        // bios-install writes a pseudorandom MBR disk id (limine.c: srand(time(NULL))). It is only
        // an identifier, so overwrite it with the epoch to keep the image reproducible.
        write_mbr_disk_id(&iso, epoch as u32)?;
    }
    Ok(iso)
}

/// Offset of the 4-byte MBR disk identifier (a.k.a. NT disk signature) inside sector 0.
const MBR_DISK_ID_OFFSET: u64 = 0x1B8;

fn write_mbr_disk_id(image: &Path, id: u32) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = fs::OpenOptions::new()
        .write(true)
        .open(image)
        .map_err(|e| format!("opening {}: {e}", image.display()))?;
    f.seek(SeekFrom::Start(MBR_DISK_ID_OFFSET))
        .and_then(|_| f.write_all(&id.to_le_bytes()))
        .map_err(|e| format!("writing MBR disk id to {}: {e}", image.display()))
}

/// `YYYYMMDDhhmmss` (UTC) for a Unix timestamp; the format xorriso's date options take.
fn iso_timestamp(epoch: u64) -> String {
    let (y, m, d, hh, mm, ss) = utc_civil(epoch);
    format!("{y:04}{m:02}{d:02}{hh:02}{mm:02}{ss:02}")
}

/// Unix time → proleptic Gregorian UTC (Howard Hinnant's days-to-civil algorithm).
fn utc_civil(epoch: u64) -> (u64, u64, u64, u64, u64, u64) {
    let days = epoch / 86_400;
    let rem = epoch % 86_400;
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u64;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u64;
    let y = if m <= 2 { y + 1 } else { y } as u64;
    (y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// `SOURCE_DATE_EPOCH` from the environment, else the HEAD commit's timestamp, else 0.
fn source_date_epoch() -> u64 {
    if let Some(v) = env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|v| v.trim().parse().ok())
    {
        return v;
    }
    git(&workspace_root(), &["log", "-1", "--format=%ct"])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Runs an external tool with its output captured. Output is shown when the tool fails (so
/// diagnostics are never lost) or when `CARV_XTASK_VERBOSE` is set; otherwise it stays quiet.
fn run_tool(cmd: &mut Command, what: &str) -> Result<(), String> {
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {what}: {e}"))?;
    let verbose = env::var_os("CARV_XTASK_VERBOSE").is_some();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        let detail = join_tool_output(&stdout, &stderr);
        return Err(format!("{what} failed ({}):\n{detail}", out.status));
    }
    if verbose && !(stdout.trim().is_empty() && stderr.trim().is_empty()) {
        eprintln!("--- {what} ---\n{}{}", stdout, stderr);
    }
    Ok(())
}

/// Limine configuration. `serial: yes` mirrors the boot menu to COM1 so the handoff is
/// visible (and testable) on `-serial stdio`. `cmdline` is passed to the kernel verbatim.
fn limine_conf(cmdline: &str) -> String {
    let mut conf = format!(
        "timeout: 1\nserial: yes\n\n/CarvOS\n    protocol: limine\n    path: boot():/boot/{KERNEL_PACKAGE}\n    module_path: boot():/boot/{INIT_ISO_PATH}\n    module_path: boot():/boot/{INITRD_ISO_PATH}\n    kaslr: no\n"
    );
    if !cmdline.is_empty() {
        assert!(
            !cmdline.contains('\n'),
            "kernel cmdline must be a single line"
        );
        conf.push_str(&format!("    cmdline: {cmdline}\n"));
    }
    conf
}

/// The toolchain's own `llvm-objcopy` (component `llvm-tools-preview`, pinned in
/// `rust-toolchain.toml`), so stripping never depends on a system binutils.
fn llvm_objcopy() -> Result<PathBuf, String> {
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let print = |args: &[&str]| -> Result<String, String> {
        let out = Command::new(&rustc)
            .args(args)
            .output()
            .map_err(|e| format!("failed to run rustc: {e}"))?;
        if !out.status.success() {
            return Err(format!("rustc {} failed", args.join(" ")));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let sysroot = print(&["--print", "sysroot"])?;
    let host = print(&["-vV"])?
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .ok_or("rustc -vV did not report a host triple")?
        .to_string();
    let path = Path::new(&sysroot)
        .join("lib/rustlib")
        .join(host)
        .join("bin/llvm-objcopy");
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!(
            "{} not found: is the llvm-tools-preview component installed? (rust-toolchain.toml lists it)",
            path.display()
        ))
    }
}

fn copy(from: &Path, to: &Path) -> Result<(), String> {
    fs::copy(from, to)
        .map(|_| ())
        .map_err(|e| format!("copying {} -> {}: {e}", from.display(), to.display()))
}

// ---------------------------------------------------------------- run

struct RunOpts {
    release: bool,
    bios: bool,
    debug: bool,
    timeout: Option<Duration>,
    cmdline: String,
    /// Boot this image instead of building one.
    iso: Option<PathBuf>,
    /// Attach this data disk instead of `target/data.img`.
    disk: Option<PathBuf>,
    /// Boot with [`LOGIN_SERVICES`]: a login on the console, then the shell.
    shell: bool,
}

fn parse_run_opts(args: &[String]) -> Result<RunOpts, String> {
    let mut opts = RunOpts {
        release: false,
        bios: false,
        debug: false,
        timeout: None,
        cmdline: String::new(),
        iso: None,
        disk: None,
        shell: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--release" => opts.release = true,
            "--bios" => opts.bios = true,
            "--debug" => opts.debug = true,
            "--shell" => opts.shell = true,
            "--iso" => opts.iso = Some(PathBuf::from(it.next().ok_or("--iso needs a path")?)),
            "--cmdline" => {
                opts.cmdline = it.next().ok_or("--cmdline needs a value")?.clone();
            }
            "--timeout" => {
                let secs = it
                    .next()
                    .ok_or("--timeout needs a value in seconds")?
                    .parse::<u64>()
                    .map_err(|e| format!("bad --timeout value: {e}"))?;
                opts.timeout = Some(Duration::from_secs(secs));
            }
            other => return Err(format!("unknown run option `{other}`")),
        }
    }
    Ok(opts)
}

fn run(args: &[String]) -> Result<(), String> {
    let opts = parse_run_opts(args)?;
    let iso = match &opts.iso {
        Some(p) => {
            if opts.shell {
                return Err(
                    "--shell cannot be combined with --iso (the services are baked into the image)"
                        .into(),
                );
            }
            if !opts.cmdline.is_empty() {
                return Err("--cmdline cannot be combined with --iso (the command line is baked into the image)".into());
            }
            ensure_data_disk()?;
            p.clone()
        }
        None if opts.shell => {
            build_image_with(opts.release, &opts.cmdline, INIT_PACKAGE, LOGIN_SERVICES)?
        }
        None => build_image(opts.release, &opts.cmdline)?,
    };
    let mut qemu = qemu_command(&iso, &opts)?;

    println!("qemu: {}", shell_words(&qemu));
    let mut child = qemu
        .spawn()
        .map_err(|e| format!("failed to start qemu-system-x86_64 (is it installed?): {e}"))?;

    let status = match opts.timeout {
        None => child.wait().map_err(|e| format!("waiting for qemu: {e}"))?,
        Some(limit) => {
            let start = Instant::now();
            loop {
                if let Some(s) = child
                    .try_wait()
                    .map_err(|e| format!("waiting for qemu: {e}"))?
                {
                    break s;
                }
                if start.elapsed() >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    eprintln!("\nxtask: qemu killed after {}s timeout", limit.as_secs());
                    return Err("timeout".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    if status.success() {
        Ok(())
    } else {
        Err(format!("qemu exited with {status}"))
    }
}

fn qemu_command(iso: &Path, opts: &RunOpts) -> Result<Command, String> {
    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args(["-machine", "q35", "-cpu", "max", "-m", "512M"]);

    if kvm_usable() {
        cmd.args(["-accel", "kvm"]);
    } else {
        eprintln!("xtask: /dev/kvm not usable, falling back to TCG (slow)");
        cmd.args(["-accel", "tcg"]);
    }

    if !opts.bios {
        let (code, vars) = find_ovmf()?;
        // OVMF wants a writable vars image; give it a private copy so runs don't share state.
        let stem = iso.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
        let vars_copy = target_dir().join(format!("OVMF_VARS-{stem}.fd"));
        copy(&vars, &vars_copy)?;
        cmd.arg("-drive").arg(format!(
            "if=pflash,unit=0,format=raw,readonly=on,file={}",
            code.display()
        ));
        cmd.arg("-drive").arg(format!(
            "if=pflash,unit=1,format=raw,file={}",
            vars_copy.display()
        ));
    }

    cmd.arg("-cdrom").arg(iso).args(["-boot", "d"]);
    let data = match &opts.disk {
        Some(d) => d.clone(),
        None => ensure_data_disk()?,
    };
    cmd.arg("-drive")
        .arg(format!("file={},if=none,id=d0,format=raw", data.display()));
    cmd.args(["-device", "virtio-blk-pci,drive=d0,disable-legacy=on"]);
    cmd.args(["-netdev", "user,id=n0,hostfwd=tcp::5555-:23"]);
    cmd.args(["-device", "virtio-net-pci,netdev=n0,disable-legacy=on"]);
    cmd.args(["-object", "rng-random,id=rng0,filename=/dev/urandom"]);
    cmd.args(["-device", "virtio-rng-pci,rng=rng0,disable-legacy=on"]);
    cmd.args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
    cmd.args(["-serial", "stdio", "-display", "none", "-no-reboot"]);

    if opts.debug {
        let log = target_dir().join("qemu.log");
        cmd.args(["-d", "int,cpu_reset,guest_errors", "-D"])
            .arg(log);
    }
    Ok(cmd)
}

fn kvm_usable() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

fn find_ovmf() -> Result<(PathBuf, PathBuf), String> {
    if let (Ok(code), Ok(vars)) = (env::var("CARV_OVMF_CODE"), env::var("CARV_OVMF_VARS")) {
        return Ok((code.into(), vars.into()));
    }
    for (code, vars) in OVMF_CANDIDATES {
        if Path::new(code).is_file() && Path::new(vars).is_file() {
            return Ok((code.into(), vars.into()));
        }
    }
    Err("OVMF firmware not found; install edk2-ovmf (Fedora) / ovmf (Debian), or set CARV_OVMF_CODE and CARV_OVMF_VARS, or use --bios".into())
}

/// Renders a command line for display only (no escaping guarantees).
fn shell_words(cmd: &Command) -> String {
    let mut s = cmd.get_program().to_string_lossy().into_owned();
    for a in cmd.get_args() {
        let a = a.to_string_lossy();
        s.push(' ');
        if a.contains(' ') {
            s.push_str(&format!("'{a}'"));
        } else {
            s.push_str(&a);
        }
    }
    s
}

// ---------------------------------------------------------------- smoke

/// A check of a smoke scenario's whole serial log; `Err` says what is wrong.
type LogCheck = fn(&str) -> Result<(), String>;

/// One boot scenario checked by `smoke`.
struct Scenario {
    name: &'static str,
    bios: bool,
    cmdline: &'static str,
    /// The `userland/*` program booted as the root task.
    root_task: &'static str,
    /// The initrd's `svcmgr.conf`.
    services: &'static str,
    /// Every entry must appear on the serial console for the scenario to pass.
    expect: &'static [&'static str],
    /// What to type on the serial console, step by step.
    input: &'static [Typing],
    /// A further check of the whole serial log, once every `expect` entry has appeared.
    check: Option<LogCheck>,
    /// Boot a second time, on the same fresh data disk, and expect these there. The log of a
    /// rebooting scenario is both boots' output, separated by [`REBOOT_MARK`].
    reboot: Option<Reboot>,
}

/// The second boot of a rebooting [`Scenario`].
struct Reboot {
    /// As [`Scenario::expect`].
    expect: &'static [&'static str],
    /// As [`Scenario::input`].
    input: &'static [Typing],
}

/// One step of what a scenario types: `bytes`, once `after` has appeared on the console since
/// the previous step was typed and `pause_secs` more have passed (a gap a test of times needs).
struct Typing {
    after: &'static str,
    pause_secs: u64,
    bytes: &'static [u8],
}

/// Types `bytes` as soon as `after` appears.
const fn type_after(after: &'static str, bytes: &'static [u8]) -> [Typing; 1] {
    [Typing {
        after,
        pause_secs: 0,
        bytes,
    }]
}

/// Separates the two boots in the log of a rebooting scenario.
const REBOOT_MARK: &str = "\n=== xtask: reboot on the same data disk ===\n";

const SMOKE_SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "uefi",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: DEFAULT_SERVICES,
        expect: &[
            "CarvOS chisel v",
            "bootloader: Limine",
            "LAPIC timer ticking at 1 kHz",
            "acpi: HPET at 0x",
            "virtio-blk",
            "virtio-net",
            "init: hello from ring 3",
            "init: created an endpoint via invoke",
            "init: starting svcmgr (blake3 ",
            "init: idle",
            "svcmgr: initrd holds 29 files",
            "svcmgr: cons: ",
            "svcmgr: starting cons (run 1, blake3 ",
            "cons: console up (run 1)",
            "svcmgr: blkd: pci 1af4:1042@0 at ",
            "blkd: virtio-blk up (run 1): 131072 sectors (64 MiB)",
            "netd: virtio-net up (run 1): mac 52:54:00:12:34:56",
            "netd: tx ARP who-has 10.0.2.2 tell 10.0.2.15",
            "netd: rx ARP reply 10.0.2.2 is at 52:55:0a:00:02:02",
            "svcmgr: randd: pci 1af4:1044@0 at ",
            "randd: virtio-rng up (run 1)",
            "timed: rtc up (run 1): ",
            "vstore: volume up (run 1): ",
            "vstore: / holds home, system",
        ],
        input: &[],
        check: Some(check_mounted),
        reboot: None,
    },
    Scenario {
        name: "bios",
        bios: true,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: DEFAULT_SERVICES,
        expect: &[
            "CarvOS chisel v",
            "bootloader: Limine",
            "LAPIC timer ticking at 1 kHz",
            "acpi: HPET at 0x",
            "virtio-blk",
            "virtio-net",
            "init: hello from ring 3",
            "init: created an endpoint via invoke",
            "init: starting svcmgr (blake3 ",
            "init: idle",
            "svcmgr: initrd holds 29 files",
            "svcmgr: cons: ",
            "svcmgr: starting cons (run 1, blake3 ",
            "cons: console up (run 1)",
        ],
        input: &[],
        check: None,
        reboot: None,
    },
    Scenario {
        name: "hello",
        bios: false,
        cmdline: "",
        root_task: "hello",
        services: DEFAULT_SERVICES,
        expect: &[
            "hello: hello, world from carv-rt",
            "hello: sum of the first ten squares is 385",
            "hello: grew the heap, 1 MiB checksum 179306496",
            "hello: done",
        ],
        input: &[],
        check: None,
        reboot: None,
    },
    Scenario {
        name: "restart",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: "cons memory=4M cpu=1ms console-server ports=0x3f8:8 irq=4 kill-once\n",
        expect: &[
            "svcmgr: starting cons (run 1, blake3 ",
            "cons: console up (run 1)",
            "svcmgr: killing cons (kill-once test)",
            "svcmgr: cons was destroyed (run 1)",
            "svcmgr: restarting cons (1 of 3)",
            "svcmgr: starting cons (run 2, blake3 ",
            "cons: console up (run 2)",
        ],
        input: &[],
        check: None,
        reboot: None,
    },
    Scenario {
        name: "console",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: CONSOLE_SERVICES,
        expect: &[
            "svcmgr: starting chat2 (run 1, blake3 ",
            "cons: console up (run 1)",
            "chatter 2: waiting for a line",
            "the lazy dog (1/30)",
            "the lazy dog (2/30)",
            "chatter 2: read \"hello cons\"",
        ],
        input: &type_after("chatter 2: waiting for a line", CONSOLE_INPUT),
        check: Some(check_console_lines),
        reboot: None,
    },
    Scenario {
        name: "shell",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: SHELL_SERVICES,
        expect: &[
            "sh: ready (14 programs",
            "two words",
            "\"summary\": \"Write each argument to the pipeline as a value\"",
            "sh: nosuch: no such command",
            "sh> echo 1 2 | count | countx\x08 \x08\r\n",
            "usage: echo [<values>]",
            "[9,5]",
        ],
        input: &type_after("sh: ready (14 programs", SHELL_INPUT),
        check: Some(check_shell),
        reboot: None,
    },
    Scenario {
        name: "files",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: SHELL_SERVICES,
        expect: &[
            "sh: ready (14 programs",
            "[\"docs\",\"src\"]",
            "\"proj/src/main.rs\"",
            "fn main() {}",
            "/home/proj",
            "[\"notes\",\"src\"]",
            "\"file\"",
            "cat: ../x: a path cannot lead upwards (cd .. first)",
            "[\"home\",\"system\"]",
        ],
        input: &type_after("sh: ready (14 programs", FILES_INPUT),
        check: Some(check_files),
        reboot: None,
    },
    Scenario {
        name: "history",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: SHELL_SERVICES,
        expect: &[
            "sh: ready (14 programs",
            "[{\"op\":\"-\",\"line\":1,\"text\":\"second draft\"},{\"op\":\"+\",\"line\":1,\"text\":\"first draft\"}]",
            "\"keep\"",
            "[\"history\",\"done\"]",
        ],
        input: HISTORY_INPUT,
        check: Some(check_history),
        reboot: None,
    },
    Scenario {
        name: "process",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: SHELL_SERVICES,
        expect: &[
            "sh: ready (14 programs",
            "\"-wg---\"",
            "[\"cons\",\"blkd\",\"timed\",\"vstore\",\"sh\"]",
            "\"running\"",
            // Not `svcmgr`'s own lines: it writes straight to the UART, so under KVM they can
            // interleave with `cons` output. These come whole through `cons`.
            "timed: rtc up (run 2)",
            "kill: nosuch: no such service",
            "[\"process\",\"done\"]",
        ],
        input: PROCESS_INPUT,
        check: Some(check_process),
        reboot: None,
    },
    Scenario {
        name: "blk",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: BLK_SERVICES,
        expect: &[
            "blkd: virtio-blk up (run 1)",
            "blkcheck: disk has 131072 sectors",
            "blkcheck: sector 2048 holds no pattern",
            "blkcheck: wrote pattern 1 to sector 2048",
        ],
        input: &[],
        check: None,
        reboot: Some(Reboot {
            expect: &[
                "blkcheck: read back pattern 1 from sector 2048",
                "blkcheck: wrote pattern 2 to sector 2048",
            ],
            input: &[],
        }),
    },
    Scenario {
        name: "rand",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: RAND_SERVICES,
        expect: &[
            "randd: virtio-rng up (run 1)",
            "randcheck: 1024 bytes from rand: ",
            "randcheck: sample looks random",
        ],
        input: &[],
        check: Some(check_rand_samples),
        reboot: Some(Reboot {
            expect: &[
                "randcheck: 1024 bytes from rand: ",
                "randcheck: sample looks random",
            ],
            input: &[],
        }),
    },
    Scenario {
        name: "date",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: DATE_SERVICES,
        // `date: done` follows the time line, so the whole line is in the log once it appears.
        expect: &["timed: rtc up (run 1): ", " UTC (unix ", "date: done"],
        input: &[],
        check: Some(check_date),
        reboot: None,
    },
    Scenario {
        name: "vstore",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: VSTORE_SERVICES,
        expect: &[
            "vstore: formatted a blank disk",
            "vstore: volume up (run 1)",
            "vstorecheck: principal 1000 budget 5 storage limit 262144",
            "vstorecheck: no note yet",
            "vstorecheck: committed generation 1",
            "vstorecheck: log home/a/note: 1 commits, newest principal=1000 program=",
            "vstorecheck: read-only capability refused a write",
            "vstorecheck: a path cannot lead upwards",
            "vstorecheck: storage limit refused ",
            "vstorecheck: done",
        ],
        input: &[],
        check: Some(check_vstore_provenance),
        reboot: Some(Reboot {
            expect: &[
                "vstore: volume up (run 1)",
                "vstorecheck: read back generation 1",
                "vstorecheck: committed generation 2",
                "vstorecheck: log home/a/note: 2 commits, newest principal=1000 program=",
                "vstorecheck: done",
            ],
            input: &[],
        }),
    },
    Scenario {
        name: "users",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: USERS_SERVICES,
        expect: &[
            "authd: created admin (uid 1)",
            "authd: the stored admin password verifies",
            "authd: accounts up: 1 (next uid 1000)",
            "authd: done",
        ],
        input: &[],
        check: Some(check_users),
        reboot: Some(Reboot {
            expect: &[
                "authd: the stored admin password verifies",
                "authd: accounts up: 1 (next uid 1000)",
                "authd: done",
            ],
            input: &[],
        }),
    },
    Scenario {
        name: "setup",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: SETUP_SERVICES,
        expect: &[
            "authd: first boot: choose a password for the user admin",
            "authd: a password needs at least 8 characters",
            "authd: the two passwords differ",
            "authd: created admin (uid 1)",
            "authd: the stored admin password verifies",
            "authd: done",
        ],
        input: SETUP_INPUT,
        check: Some(check_no_password),
        reboot: None,
    },
    Scenario {
        name: "login",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: LOGIN_SERVICES,
        expect: &[
            "authd: created admin (uid 1)",
            "authd: too many failed logins: wait ",
            "authd: admin logged in (uid 1)",
            "sh: ready (14 programs",
            "{\"name\":\"admin\",\"uid\":1,\"groups\":[\"admin\"]}",
            "[\"login\",\"done\"]",
        ],
        input: LOGIN_INPUT,
        check: Some(check_login),
        reboot: None,
    },
    Scenario {
        name: "accounts",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: LOGIN_SERVICES,
        expect: &[
            "added alice (uid 1000)",
            "authd: alice logged in (uid 1000)",
            "changed the password of alice",
            "authd: alice logged out",
            "Login incorrect",
        ],
        input: ACCOUNTS_INPUT,
        check: Some(check_accounts),
        reboot: None,
    },
    Scenario {
        name: "grant",
        bios: false,
        cmdline: "",
        root_task: INIT_PACKAGE,
        services: LOGIN_SERVICES,
        expect: &[
            "added alice (uid 1000)",
            "authd: alice logged in (uid 1000)",
            "grant: the policy does not let you write /system/policy",
        ],
        input: GRANT_REFUSED_INPUT,
        check: Some(check_grant),
        reboot: Some(Reboot {
            expect: &[
                "authd: alice logged in (uid 1000)",
                "[\"in\",\"time\"]",
                "write: note: the grant has expired",
                "[\"all\",\"done\"]",
            ],
            input: GRANT_INPUT,
        }),
    },
    Scenario {
        name: "panic",
        bios: false,
        cmdline: "panic-test",
        root_task: INIT_PACKAGE,
        services: DEFAULT_SERVICES,
        expect: &["CarvOS chisel v", "chisel: PANIC at "],
        input: &[],
        check: None,
        reboot: None,
    },
    Scenario {
        name: "dfault",
        bios: false,
        cmdline: "double-fault-test",
        root_task: INIT_PACKAGE,
        services: DEFAULT_SERVICES,
        expect: &["CarvOS chisel v", "chisel: DOUBLE FAULT"],
        input: &[],
        check: None,
        reboot: None,
    },
    Scenario {
        name: "pfault",
        bios: false,
        cmdline: "page-fault-test",
        root_task: INIT_PACKAGE,
        services: DEFAULT_SERVICES,
        expect: &[
            "touching unmapped page",
            "PAGE FAULT accessing 0xffff900000100000",
        ],
        input: &[],
        check: None,
        reboot: None,
    },
    Scenario {
        name: "sovflw",
        bios: false,
        cmdline: "stack-overflow-test",
        root_task: INIT_PACKAGE,
        services: DEFAULT_SERVICES,
        expect: &["recursing on a 16 KiB stack", "chisel: DOUBLE FAULT"],
        input: &[],
        check: None,
        reboot: None,
    },
    Scenario {
        name: "oom",
        bios: false,
        cmdline: "oom-test",
        root_task: INIT_PACKAGE,
        services: DEFAULT_SERVICES,
        expect: &[
            "allocating 2 MiB from a 1024 KiB heap on purpose",
            "kernel heap exhausted: allocation of 2097152 bytes",
            "chisel: PANIC at ",
        ],
        input: &[],
        check: None,
        reboot: None,
    },
];

/// The `uefi` scenario's check (P5.6's acceptance criterion, with its expected lines): `vstore`
/// mounted the volume `mkfs` made instead of formatting the disk itself.
fn check_mounted(log: &str) -> Result<(), String> {
    if log.contains("vstore: formatted a blank disk") {
        return Err("vstore formatted the disk instead of mounting the mkfs volume".into());
    }
    Ok(())
}

/// Creates (or truncates to blank) a data disk at `path`.
fn fresh_disk(path: &Path) -> Result<PathBuf, String> {
    let f = fs::File::create(path).map_err(|e| format!("creating {}: {e}", path.display()))?;
    f.set_len(DATA_IMG_BYTES)
        .map_err(|e| format!("sizing {}: {e}", path.display()))?;
    Ok(path.to_path_buf())
}

/// The `date` scenario's check (P4.4's acceptance criterion): the time `date` printed is
/// within a minute of the host's clock. QEMU's RTC starts at the host's UTC time
/// (`-rtc base=utc`, the default), and the log is checked within seconds of the boot.
fn check_date(log: &str) -> Result<(), String> {
    let line = log
        .lines()
        .find(|l| l.starts_with("date: ") && l.contains(" (unix "))
        .ok_or("no `date: ... (unix N)` line")?;
    let unix: i64 = line
        .rsplit_once("(unix ")
        .and_then(|(_, rest)| rest.trim_end().strip_suffix(')'))
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("cannot parse the time in {line:?}"))?;
    let host = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    if (host - unix).abs() <= 60 {
        Ok(())
    } else {
        Err(format!(
            "`date` said unix {unix}, the host says {host} ({}s apart)",
            host - unix
        ))
    }
}

/// The `process` scenario's check (P6.7): `caps` printed a table with the console in it, the
/// shell's `date` is within a minute of the host's clock, `uptime` is positive and under the
/// scenario's length, `timed` came back as run 2 after `kill`, and no built-in failed on the way
/// except the `kill nosuch` that must.
fn check_process(log: &str) -> Result<(), String> {
    let lines: Vec<&str> = log.lines().map(str::trim_end).collect();
    // A line typed while a service logs can lose its prompt to the line above.
    let after = |typed: &str| {
        lines
            .iter()
            .position(|l| l.strip_prefix("sh> ").unwrap_or(l) == typed)
            .and_then(|i| lines.get(i + 1).copied())
            .ok_or(format!("`{typed}` was not run"))
    };
    let start = lines
        .iter()
        .position(|l| *l == "sh> caps")
        .ok_or("`caps` was not run")?;
    let table: Vec<&str> = lines[start + 1..]
        .iter()
        .take_while(|l| !l.starts_with("sh> "))
        .copied()
        .collect();
    let header = table.first().copied().unwrap_or("");
    if !["slot", "type", "rights", "name"]
        .iter()
        .all(|c| header.contains(c))
    {
        return Err(format!("`caps` printed no table header: {header:?}"));
    }
    if !table
        .iter()
        .any(|l| l.contains("console") && l.contains("Endpoint"))
    {
        return Err(format!("`caps` lists no console endpoint: {table:?}"));
    }
    let date = after("date | to-json -c")?;
    let unix = parse_rfc3339(date.trim_matches('"'))
        .ok_or_else(|| format!("cannot parse the time in {date:?}"))?;
    let host = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    if (host - unix).abs() > 120 {
        return Err(format!(
            "`date` said {date}, {}s from the host",
            host - unix
        ));
    }
    let up: i64 = after("uptime | to-json -c")?
        .parse()
        .map_err(|e| format!("`uptime` printed no number: {e}"))?;
    if !(1..=600_000_000_000).contains(&up) {
        return Err(format!("`uptime` said {up} ns"));
    }
    let run = after("ps | where name == timed | get run | to-json -c")?;
    if run != "2" {
        return Err(format!(
            "`timed` should be on run 2 after `kill`, ps said {run:?}"
        ));
    }
    for line in &lines {
        let failed = ["caps", "ps", "kill", "date", "uptime", "sh"]
            .iter()
            .any(|p| line.starts_with(&format!("{p}: ")) && !line.starts_with("sh: ready"));
        if failed && *line != "kill: nosuch: no such service" {
            return Err(format!("unexpected failure: {line}"));
        }
    }
    Ok(())
}

/// Seconds since the Unix epoch of an RFC 3339 UTC time as `carv_value::json` writes it
/// (`2026-12-20T14:03:09Z`, or with a fraction of a second, which is dropped).
fn parse_rfc3339(t: &str) -> Option<i64> {
    let t = t.strip_suffix('Z')?;
    let (date, time) = t.split_once('T')?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time = time.split('.').next()?;
    let mut c = time.splitn(3, ':').map(|p| p.parse::<i64>().ok());
    let (h, min, sec) = (c.next()??, c.next()??, c.next()??);
    // Days from 1970-01-01 to y-m-day (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3_600 + min * 60 + sec)
}

/// The `rand` scenario's check: each boot's 1 KiB sample has a digest, and the two differ (a
/// source that repeats across boots is no source of seeds).
fn check_rand_samples(log: &str) -> Result<(), String> {
    let digests: Vec<&str> = log
        .split(REBOOT_MARK)
        .map(|boot| {
            boot.lines()
                .find_map(|l| l.split_once("randcheck: 1024 bytes from rand: "))
                .and_then(|(_, rest)| rest.rsplit_once("digest "))
                .map(|(_, d)| d.trim())
                .unwrap_or("")
        })
        .collect();
    match digests.as_slice() {
        [first, second] if !first.is_empty() && !second.is_empty() => {
            if first == second {
                Err(format!("both boots read the same sample (digest {first})"))
            } else {
                Ok(())
            }
        }
        _ => Err(format!(
            "expected one sample digest per boot, found {digests:?}"
        )),
    }
}

/// The `vstore` scenario's check: on each boot the program hash `log` shows for the newest
/// commit to the note is the BLAKE3 `svcmgr` recorded for `vstorecheck`'s binary.
fn check_vstore_provenance(log: &str) -> Result<(), String> {
    for (i, boot) in log.split(REBOOT_MARK).enumerate() {
        let recorded = boot
            .lines()
            .find_map(|l| l.split_once("svcmgr: vstorecheck: "))
            .and_then(|(_, rest)| rest.split_once("blake3 "))
            .map(|(_, h)| h.trim())
            .ok_or(format!(
                "boot {}: svcmgr recorded no hash for vstorecheck",
                i + 1
            ))?;
        let logged = boot
            .lines()
            .find_map(|l| l.split_once("newest principal=1000 program="))
            .map(|(_, h)| h.trim())
            .ok_or(format!("boot {}: vstorecheck printed no log entry", i + 1))?;
        if recorded != logged {
            return Err(format!(
                "boot {}: log names program {logged}, svcmgr ran {recorded}",
                i + 1
            ));
        }
    }
    Ok(())
}

/// The `users` scenario's further check: the second boot finds the account the first created
/// instead of setting up again, and the password is never on the console.
fn check_users(log: &str) -> Result<(), String> {
    check_no_password(log)?;
    let (_, second) = log.split_once(REBOOT_MARK).ok_or("no second boot")?;
    if second.contains("authd: created") {
        return Err("the second boot set the accounts up again".into());
    }
    Ok(())
}

/// The `login` scenario's further check: six wrong passwords refused before one is accepted, the
/// name locked after five of them, and a session that acts for its user in its home only.
fn check_login(log: &str) -> Result<(), String> {
    check_no_password(log)?;
    let (before, session) = log
        .split_once("authd: admin logged in")
        .ok_or("nobody logged in")?;
    let refused = before.matches("Login incorrect").count();
    let locked = before.matches("authd: too many failed logins").count();
    // Five wrong for mallory (the fifth locks), the sixth not even checked, one for admin.
    if (refused, locked) != (6, 2) {
        return Err(format!(
            "{refused} logins refused and {locked} lock messages, not 6 and 2"
        ));
    }
    let lines: Vec<&str> = session.lines().map(str::trim).collect();
    let printed = |want: &str| lines.iter().filter(|l| **l == want).count();
    // `ls` shows the user's own home and nothing else.
    if printed("[\"note\"]") + printed("\"note\"") == 0 {
        return Err("`ls` did not list exactly the home directory".into());
    }
    // `log note` has one commit by admin, and the admin's shell holds `svc` once.
    if printed("1") != 2 {
        return Err("`log` did not name admin, or the shell has no `svc`".into());
    }
    if printed("cat: ../../system/users/admin: a path cannot lead upwards (cd .. first)") != 1 {
        return Err("a path out of the home directory was not refused".into());
    }
    if printed("running") != 1 {
        return Err("`ps` did not show authd running".into());
    }
    Ok(())
}

/// The `accounts` scenario's further check: what the admin did, and what `alice` saw and was
/// refused.
fn check_accounts(log: &str) -> Result<(), String> {
    check_no_password(log)?;
    let mut sessions = log.split(" logged in (uid ").skip(1);
    let (Some(admin), Some(alice)) = (sessions.next(), sessions.next()) else {
        return Err("not two sessions".into());
    };
    if !alice.contains("logged out\nlogin: alice\nPassword: \nLogin incorrect") {
        return Err("alice's old password was not refused after she changed it".into());
    }
    for (text, wants) in [
        (
            alice,
            &[
                "{\"name\":\"alice\",\"uid\":1000,\"groups\":[\"staff\"]}",
                "\"diary\"",
                // The acceptance criterion: her writes show principal=alice.
                "\"alice\"",
                "cat: /home/admin/note: ",
                "cd: /home/admin: no such file or directory",
                "useradd: only members of the group admin may do that",
                "groups: only members of the group admin may do that for someone else",
                "\"staff\"",
                "ps: the shell holds no svc capability",
                "passwd: cancelled",
            ][..],
        ),
        (
            admin,
            &[
                "userdel: you cannot delete yourself",
                "deleted bob; the files are in /home/bob.1001",
                "groups: no user called bob",
                "\"staff\"",
            ],
        ),
    ] {
        for want in wants {
            if !text.lines().any(|l| l.starts_with(want)) {
                return Err(format!("a session never printed {want:?}"));
            }
        }
    }
    match log.contains("private\"") {
        true => Err("the admin's file was shown".into()),
        false => Ok(()),
    }
}

/// The `grant` scenario's further check, over both boots: who got what, that it ended and that
/// it was recorded.
fn check_grant(log: &str) -> Result<(), String> {
    check_no_password(log)?;
    let sessions: Vec<&str> = log.split(" logged in (uid ").skip(1).collect();
    let [_, before, admin, alice] = sessions.as_slice() else {
        return Err(format!("{} sessions instead of four", sessions.len()));
    };
    for (text, wants) in [
        (
            before,
            &["cd: /system/policy: no such file or directory", "0"][..],
        ),
        (
            admin,
            &[
                "cd: /system/policy: no such file or directory",
                "grant: the policy does not let you read /system/users",
                // Both grants are in the record's history, the later one in the file.
                "2",
                "{\"user\":\"admin\",\"uid\":1,\"path\":\"/system/grants\",\"access\":\"read\",",
            ],
        ),
        (
            alice,
            &[
                "grant: the policy does not let you read /home/admin",
                "\"write\"",
                "sh: ls: /system/policy: the grant has expired",
                "cd: /system/policy: the grant has expired",
                // Written in time, not overwritten later.
                "\"early\"",
                "\"alice\"",
            ],
        ),
    ] {
        for want in wants {
            if !text.lines().any(|l| l.starts_with(want)) {
                return Err(format!("a session never printed {want:?}"));
            }
        }
    }
    Ok(())
}

/// `authd` must never show a password, typed or supplied.
fn check_no_password(log: &str) -> Result<(), String> {
    match log.contains("carve-0ut") {
        true => Err("a password appears on the console".into()),
        false => Ok(()),
    }
}

/// The `shell` scenario's check (P6.3): `echo 1 2 3 | count` printed `3` twice (typed, then
/// again from the history), the typed values came out one per line with their types kept,
/// and the last pipeline (`… | count | count`, after a backspace) printed `1`.
fn check_shell(log: &str) -> Result<(), String> {
    let lines: Vec<&str> = log.lines().map(str::trim_end).collect();
    let threes = lines.iter().filter(|l| **l == "3").count();
    if threes < 2 {
        return Err(format!(
            "`echo 1 2 3 | count` should print 3 twice (typed and from history), saw {threes}"
        ));
    }
    for want in [["hi", "two words", "4.5"].as_slice(), &["1"]] {
        if !lines.windows(want.len()).any(|w| w == want) {
            return Err(format!("expected the lines {want:?} in the shell's output"));
        }
    }
    Ok(())
}

/// The `files` scenario's check (P6.5): no coreutil or `cd` reported a failure on the way, and
/// the listing after the copy, move and removals came out after the one before them.
fn check_files(log: &str) -> Result<(), String> {
    for (i, line) in log.lines().enumerate() {
        let line = line.trim_end();
        let failed = FILE_PROGRAMS
            .iter()
            .chain(&["cd", "sh"])
            .any(|p| line.starts_with(&format!("{p}: ")) && !line.starts_with("sh: ready"));
        if failed && !line.starts_with("cat: ../x: ") {
            return Err(format!("line {}: unexpected failure: {line}", i + 1));
        }
    }
    let at = |s: &str| log.find(s).ok_or(format!("missing {s:?}"));
    if at("[\"docs\",\"src\"]")? > at("[\"notes\",\"src\"]")? {
        return Err("the listings came out of order".into());
    }
    Ok(())
}

/// The `history` scenario's check (P6.6): after `undo --before` the file reads `first draft`
/// again, `log` counts 3 commits, the undo of the undo brings `second draft` back, and no
/// command reported a failure.
fn check_history(log: &str) -> Result<(), String> {
    let lines: Vec<&str> = log.lines().map(str::trim_end).collect();
    let after = |typed: &str| {
        lines
            .iter()
            .position(|l| *l == format!("sh> {typed}"))
            .and_then(|i| lines.get(i + 1).copied())
            .ok_or(format!("`{typed}` was not run"))
    };
    for (typed, want) in [
        ("cat notes.txt", "first draft"),
        ("log notes.txt | count", "3"),
        ("cat home/notes.txt", "second draft"),
    ] {
        let got = after(typed)?;
        if got != want {
            return Err(format!("`{typed}` printed {got:?}, expected {want:?}"));
        }
    }
    for line in &lines {
        let failed = HISTORY_PROGRAMS
            .iter()
            .chain(FILE_PROGRAMS)
            .chain(&["cd", "sh"])
            .any(|p| line.starts_with(&format!("{p}: ")) && !line.starts_with("sh: ready"));
        if failed {
            return Err(format!("unexpected failure: {line}"));
        }
    }
    Ok(())
}

/// The `console` scenario's check: every line each `chatter` wrote arrived whole, although the
/// two copies wrote them at the same time and in pieces (`userland/chatter`).
fn check_console_lines(log: &str) -> Result<(), String> {
    const LINES: u32 = 30;
    let lines: std::collections::HashSet<&str> =
        log.lines().map(|l| l.trim_end_matches('\r')).collect();
    let missing: Vec<String> = (1..=2)
        .flat_map(|me| {
            (1..=LINES).map(move |n| {
                format!(
                    "chatter {me}: line {n:02} of {LINES}: the quick brown fox jumps over the lazy dog ({me}/{n})"
                )
            })
        })
        .filter(|line| !lines.contains(line.as_str()))
        .collect();
    match missing.first() {
        None => Ok(()),
        Some(first) => Err(format!(
            "{} chatter lines missing or garbled, first: {first:?}",
            missing.len()
        )),
    }
}

/// Boots every [`SMOKE_SCENARIOS`] entry in QEMU and checks the serial output. Each run stops as
/// soon as all expected strings have appeared, so a passing suite takes seconds. Serial logs are
/// written to `target/smoke/<name>.log` for CI to upload.
fn smoke(args: &[String]) -> Result<(), String> {
    let mut release = false;
    let mut timeout = Duration::from_secs(60);
    let mut it = args.iter();
    let mut iso: Option<PathBuf> = None;
    let mut only = Vec::new();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--release" => release = true,
            "--iso" => iso = Some(PathBuf::from(it.next().ok_or("--iso needs a path")?)),
            "--only" => {
                let names = it.next().ok_or("--only needs scenario names")?;
                only = parse_only(names)?;
            }
            "--timeout" => {
                let secs = it
                    .next()
                    .ok_or("--timeout needs a value in seconds")?
                    .parse::<u64>()
                    .map_err(|e| format!("bad --timeout value: {e}"))?;
                timeout = Duration::from_secs(secs);
            }
            other => return Err(format!("unknown smoke option `{other}`")),
        }
    }

    run_smoke(release, timeout, iso.as_deref(), &only)
}

/// The scenarios `--only` names, comma-separated; a name no scenario has is an error, so a typo
/// cannot pass by running nothing.
fn parse_only(names: &str) -> Result<Vec<String>, String> {
    names
        .split(',')
        .map(|n| match SMOKE_SCENARIOS.iter().any(|sc| sc.name == n) {
            true => Ok(n.to_string()),
            false => Err(format!("no smoke scenario is called `{n}`")),
        })
        .collect()
}

/// Runs every smoke scenario; used by both `smoke` and `test --integration`. With `iso`, boots
/// that image instead of building one and skips scenarios that need their own kernel command line.
/// A nonempty `only` names the scenarios to run.
fn run_smoke(
    release: bool,
    timeout: Duration,
    iso: Option<&Path>,
    only: &[String],
) -> Result<(), String> {
    let log_dir = target_dir().join("smoke");
    fs::create_dir_all(&log_dir).map_err(|e| format!("creating {}: {e}", log_dir.display()))?;

    let mut failures = Vec::new();
    let mut skipped = 0usize;
    let selected: Vec<&Scenario> = SMOKE_SCENARIOS
        .iter()
        .filter(|sc| only.is_empty() || only.iter().any(|n| n == sc.name))
        .collect();
    for sc in &selected {
        let iso = match iso {
            Some(p)
                if sc.cmdline.is_empty()
                    && sc.root_task == INIT_PACKAGE
                    && sc.services == DEFAULT_SERVICES =>
            {
                p.to_path_buf()
            }
            Some(_) => {
                println!(
                    "smoke: {:<6} SKIP  (needs its own cmdline, root task or services; not applicable to --iso)",
                    sc.name
                );
                skipped += 1;
                continue;
            }
            None => build_image_with(release, sc.cmdline, sc.root_task, sc.services)?,
        };
        // Every scenario gets a disk of its own, so no run sees another's writes (or the
        // developer's target/data.img): a rebooting scenario a blank one, so what the first boot
        // writes is all the second can find; the others a fresh volume, as `image` makes.
        let disk = log_dir.join(format!("{}-data.img", sc.name));
        let disk = match sc.reboot {
            Some(_) => Some(fresh_disk(&disk)?),
            None => {
                mkfs_image(&disk, DATA_IMG_BYTES)?;
                Some(disk)
            }
        };
        let opts = RunOpts {
            release,
            bios: sc.bios,
            debug: false,
            timeout: Some(timeout),
            cmdline: sc.cmdline.to_string(),
            iso: None,
            disk,
            shell: false,
        };
        let started = Instant::now();
        let mut cmd = qemu_command(&iso, &opts)?;
        let (mut output, mut satisfied) = run_qemu_capture(&mut cmd, timeout, sc.expect, sc.input)?;
        let mut missing: Vec<&str> = sc
            .expect
            .iter()
            .copied()
            .filter(|e| !output.contains(e))
            .collect();
        if let (true, Some(again)) = (satisfied, &sc.reboot) {
            let mut cmd = qemu_command(&iso, &opts)?;
            let (second, ok) = run_qemu_capture(&mut cmd, timeout, again.expect, again.input)?;
            missing = again
                .expect
                .iter()
                .copied()
                .filter(|e| !second.contains(e))
                .collect();
            output.push_str(REBOOT_MARK);
            output.push_str(&second);
            satisfied = ok;
        }
        let log = log_dir.join(format!("{}.log", sc.name));
        fs::write(&log, &output).map_err(|e| format!("writing {}: {e}", log.display()))?;
        let checked = match (satisfied, sc.check) {
            (true, Some(check)) => check(&output),
            _ => Ok(()),
        };
        if let Err(why) = &checked {
            eprintln!("smoke: {:<6} FAIL  {why} (log: {})", sc.name, log.display());
            failures.push(sc.name);
        } else if satisfied {
            println!(
                "smoke: {:<6} PASS  ({:.1}s, log: {})",
                sc.name,
                started.elapsed().as_secs_f32(),
                log.display()
            );
        } else {
            eprintln!(
                "smoke: {:<6} FAIL  missing {:?} after {:.1}s (log: {})",
                sc.name,
                missing,
                started.elapsed().as_secs_f32(),
                log.display()
            );
            failures.push(sc.name);
        }
    }
    if failures.is_empty() {
        let ran = selected.len() - skipped;
        if !only.is_empty() {
            println!("smoke: {ran} selected scenarios passed ({skipped} skipped)");
        } else if skipped == 0 {
            println!("smoke: all {ran} scenarios passed");
        } else {
            println!("smoke: {ran} scenarios passed, {skipped} skipped");
        }
        Ok(())
    } else {
        Err(format!(
            "smoke: {} of {} scenarios failed: {:?}",
            failures.len(),
            selected.len(),
            failures
        ))
    }
}

/// Runs QEMU with its stdout (the serial console) captured. Returns once every expected string
/// has appeared, QEMU exits, or `timeout` elapses; QEMU is killed in every case. With `input`
/// (`(trigger, bytes)`), types `bytes` on the serial console once `trigger` has appeared. Yields
/// the captured text and whether all expectations were met.
fn run_qemu_capture(
    cmd: &mut Command,
    timeout: Duration,
    expect: &[&str],
    input: &[Typing],
) -> Result<(String, bool), String> {
    use std::io::{Read, Write};
    use std::sync::mpsc;

    let stdin = if !input.is_empty() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    cmd.stdin(stdin).stdout(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start qemu-system-x86_64 (is it installed?): {e}"))?;
    let mut stdout = child.stdout.take().expect("stdout was requested as piped");
    let mut keyboard = child.stdin.take();
    // The step to type next, when its trigger appeared, and where in `out` to look for it.
    let mut step = 0;
    let mut seen_at: Option<Instant> = None;
    let mut from = 0;

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let start = Instant::now();
    let mut out: Vec<u8> = Vec::new();
    let all_seen = |bytes: &[u8]| {
        let text = String::from_utf8_lossy(bytes);
        expect.iter().all(|e| text.contains(e))
    };
    loop {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        let received = rx.recv_timeout(remaining.min(Duration::from_millis(200)));
        if let Ok(chunk) = &received {
            out.extend_from_slice(chunk);
        }
        if let Some(t) = input.get(step) {
            if seen_at.is_none() && String::from_utf8_lossy(&out[from..]).contains(t.after) {
                seen_at = Some(Instant::now());
            }
            if let Some(at) = seen_at
                && at.elapsed() >= Duration::from_secs(t.pause_secs)
                && let Some(stdin) = keyboard.as_mut()
            {
                // The pipe stays open until QEMU is killed: QEMU may treat end of input as a
                // hangup.
                stdin
                    .write_all(t.bytes)
                    .and_then(|()| stdin.flush())
                    .map_err(|e| format!("typing on the serial console: {e}"))?;
                step += 1;
                seen_at = None;
                from = out.len();
            }
        }
        match received {
            Ok(_) => {
                if all_seen(&out) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break; // QEMU exited on its own (e.g. isa-debug-exit, from P0.4 on)
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    drop(keyboard);
    while let Ok(chunk) = rx.try_recv() {
        out.extend_from_slice(&chunk);
    }
    let satisfied = all_seen(&out);
    Ok((String::from_utf8_lossy(&out).into_owned(), satisfied))
}

// ---------------------------------------------------------------- docs-gate

/// Exit status when the gate finds violations (Claude Code treats hook exit 2 as "block").
const EXIT_DOCS_GATE: i32 = 2;

/// Compares a checkout against the merge-base with `--base` (default `main`) and fails if code
/// changed without the documentation that must travel with it. Runs in CI on every PR (from the
/// *base branch's* copy of this tool, so a PR cannot weaken the gate it is judged by); developers
/// run it locally before opening a PR (optionally from an uncommitted Claude Code Stop hook).
///
/// Options: `--base REF`, `--repo PATH` (checkout to inspect; default: this workspace).
/// The PR body may be supplied in `DOCS_GATE_PR_BODY`; a line `docs-gate: skip — <reason>` with a
/// reason of at least 20 characters skips the gate, and a bare marker is itself a violation.
fn docs_gate(args: &[String]) -> Result<(), String> {
    let mut base = String::from("main");
    let mut repo = workspace_root();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--base" => base = it.next().ok_or("--base needs a git ref")?.clone(),
            "--repo" => repo = PathBuf::from(it.next().ok_or("--repo needs a path")?),
            other => return Err(format!("unknown docs-gate option `{other}`")),
        }
    }

    if let Ok(body) = env::var("DOCS_GATE_PR_BODY") {
        match skip_reason(&body) {
            Ok(Some(reason)) => {
                println!("docs-gate: skipped by PR body — {reason}");
                return Ok(());
            }
            Ok(None) => {}
            Err(msg) => {
                eprintln!("docs-gate: {msg}");
                std::process::exit(EXIT_DOCS_GATE);
            }
        }
    }

    let merge_base = git(&repo, &["merge-base", &base, "HEAD"])?;
    let merge_base = merge_base.trim();
    // Committed and uncommitted changes since the merge-base (with status), plus untracked files.
    let mut changed: Vec<Change> = git(&repo, &["diff", "--name-status", merge_base])?
        .lines()
        .filter_map(Change::parse)
        .collect();
    changed.extend(
        git(&repo, &["ls-files", "--others", "--exclude-standard"])?
            .lines()
            .map(|p| Change {
                status: 'A',
                path: p.to_string(),
            }),
    );
    changed.sort_by(|a, b| a.path.cmp(&b.path));
    changed.dedup_by(|a, b| a.path == b.path);

    // The changelog rule inspects content, not just paths: something must have been added under
    // the Unreleased heading — or, for a release PR, a new version heading must have appeared
    // (that is where the Unreleased entries went).
    let changelog_grew = {
        let before =
            git(&repo, &["show", &format!("{merge_base}:CHANGELOG.md")]).unwrap_or_default();
        let after = fs::read_to_string(repo.join("CHANGELOG.md")).unwrap_or_default();
        unreleased_grew(&before, &after) || version_section_added(&before, &after)
    };

    let violations = docs_gate_violations(&changed, changelog_grew);
    if violations.is_empty() {
        println!(
            "docs-gate: OK ({} changed file(s) since merge-base with {base})",
            changed.len()
        );
        return Ok(());
    }
    for v in &violations {
        eprintln!("docs-gate: {v}");
    }
    eprintln!(
        "docs-gate: documentation must travel with code. Add the missing docs; if a change truly needs none, put `docs-gate: skip — <reason>` in the PR body."
    );
    std::process::exit(EXIT_DOCS_GATE);
}

/// One changed path with its git status letter (`A`dded, `M`odified, `D`eleted, `R`enamed…).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Change {
    status: char,
    path: String,
}

impl Change {
    /// Parses one `git diff --name-status` line (renames report the new path).
    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split('\t');
        let status = parts.next()?.chars().next()?;
        let path = parts.next_back()?.to_string();
        Some(Change { status, path })
    }

    #[cfg(test)]
    fn m(path: &str) -> Self {
        Change {
            status: 'M',
            path: path.to_string(),
        }
    }
}

/// Finds a `docs-gate: skip` directive in a PR body. `Ok(Some(reason))` when a reason of at least
/// 20 characters follows the marker (after `—`, `-` or `:`), `Err` when the marker appears without
/// one, `Ok(None)` when absent.
fn skip_reason(body: &str) -> Result<Option<String>, String> {
    const MARKER: &str = "docs-gate: skip";
    const SEPARATORS: [char; 5] = [' ', '—', '-', ':', '–'];
    // A directive is a line that *starts* with the marker (after optional list/quote punctuation)
    // and continues with a separator or nothing — never a mention inside prose or code.
    for line in body.lines() {
        let l = line
            .trim()
            .trim_start_matches(['-', '*', '>', ' '])
            .trim_start();
        let Some(rest) = l.strip_prefix(MARKER) else {
            continue;
        };
        if !(rest.is_empty() || rest.starts_with(SEPARATORS)) {
            continue; // e.g. "docs-gate: skipfoo …" is not the directive
        }
        let reason = rest.trim_start_matches(SEPARATORS).trim();
        return if reason.chars().count() >= 20 {
            Ok(Some(reason.to_string()))
        } else {
            Err(format!(
                "`{MARKER}` directive found without a reason (need at least 20 characters after the marker on the same line)"
            ))
        };
    }
    Ok(None)
}

/// Text of the `## [Unreleased]` section: from that heading up to the next `## [` heading.
fn unreleased_section(changelog: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in changelog.lines() {
        if line.starts_with("## [") {
            if inside {
                break;
            }
            inside = line.starts_with("## [Unreleased]");
            continue;
        }
        if inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Whether `after`'s Unreleased section contains at least one non-empty line absent from `before`'s.
fn unreleased_grew(before: &str, after: &str) -> bool {
    let old_text = unreleased_section(before);
    let old: Vec<&str> = old_text.lines().map(str::trim).collect();
    let new_text = unreleased_section(after);
    new_text
        .lines()
        .map(str::trim)
        .any(|l| !l.is_empty() && !l.starts_with("###") && !old.contains(&l))
}

/// Whether `after` has a `## [x.y.z]` version heading that `before` lacks: the signature of a
/// release PR, which empties Unreleased rather than growing it. Only a real SemVer label counts
/// (`## [0.1.1]`, `## [0.2.0-rc.1] - 2026-…`), so `## [not-a-release]` cannot satisfy the gate.
fn version_section_added(before: &str, after: &str) -> bool {
    fn headings(s: &str) -> Vec<&str> {
        s.lines()
            .map(str::trim)
            .filter(|l| is_version_heading(l))
            .collect()
    }
    let old = headings(before);
    headings(after).iter().any(|h| !old.contains(h))
}

/// `## [MAJOR.MINOR.PATCH]` or `## [MAJOR.MINOR.PATCH-pre.N]`, optionally followed by ` - date`.
fn is_version_heading(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("## [") else {
        return false;
    };
    let Some(end) = rest.find(']') else {
        return false;
    };
    let (label, tail) = rest.split_at(end);
    if !(tail == "]" || tail.starts_with("] ")) {
        return false;
    }
    let (core, pre) = label.split_once('-').unwrap_or((label, ""));
    let numeric = core.split('.').collect::<Vec<_>>();
    numeric.len() == 3
        && numeric
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && (label.find('-').is_none()
            || (!pre.is_empty() && pre.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')))
}

/// Paths whose change means "code changed" for the documentation gate.
const CODE_PREFIXES: &[&str] = &["kernel/", "crates/", "services/", "userland/", "xtask/"];

/// The gate's rules, kept pure so they are unit-testable. Returns one message per violation.
fn docs_gate_violations(changed: &[Change], changelog_grew: bool) -> Vec<String> {
    let has = |p: &str| changed.iter().any(|c| c.path == p);
    let any_under = |prefixes: &[&str]| {
        changed
            .iter()
            .any(|c| prefixes.iter().any(|p| c.path.starts_with(p)))
    };
    let added_under = |prefix: &str| {
        changed
            .iter()
            .any(|c| c.status == 'A' && c.path.starts_with(prefix))
    };
    let mut v = Vec::new();

    if (any_under(CODE_PREFIXES) || has("Cargo.toml")) && !changelog_grew {
        v.push(
            "code changed (kernel/, crates/, services/, userland/, xtask/ or Cargo.toml) but nothing was added under `## [Unreleased]` in CHANGELOG.md".to_string(),
        );
    }
    if any_under(&["xtask/src/"]) && !(has("README.md") || has("CLAUDE.md") || has("docs/PLAN.md"))
    {
        v.push(
            "xtask/src/ changed but none of README.md, CLAUDE.md or docs/PLAN.md changed; at least one must describe the new behaviour".to_string(),
        );
    }
    if any_under(&[".github/workflows/"]) && !(has("docs/PLAN.md") || has("README.md")) {
        v.push(
            ".github/workflows/ changed but neither docs/PLAN.md (section 7) nor README.md was updated".to_string(),
        );
    }
    if has("docs/abi.md") && !added_under("docs/adr/") {
        v.push("docs/abi.md changed without a *new* ADR file under docs/adr/ (editing an old one does not count)".to_string());
    }
    v
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// ---------------------------------------------------------------- perf

/// Size budget for the release kernel's loaded segments (text + rodata + data + bss).
/// Generous today (the kernel is ~20 KiB); tighten as the design settles.
const KERNEL_LOAD_BYTES_MAX: u64 = 1024 * 1024;
/// Size budget for the bootable ISO (Limine + kernel + config).
const ISO_BYTES_MAX: u64 = 16 * 1024 * 1024;
/// Boot-to-banner budget (QEMU spawn to `CarvOS chisel v` on serial), enforced only under KVM
/// because TCG timings say more about the host than the kernel. OVMF alone costs ~2 s.
const BOOT_TO_BANNER_MAX: Duration = Duration::from_secs(8);
/// Kernel work between the banner and `init` reporting idle, enforced under KVM.
const BANNER_TO_HALT_MAX: Duration = Duration::from_secs(2);
/// Serial line that marks the end of boot: the ring-3 `init` task has started and gone idle.
const BOOT_DONE_MARKER: &str = "init: idle";

/// Loaded-segment sizes from an ELF64 file's program headers.
struct LoadSizes {
    text: u64,
    rodata: u64,
    data: u64,
    bss: u64,
}

impl LoadSizes {
    fn total(&self) -> u64 {
        self.text + self.rodata + self.data + self.bss
    }
}

/// Sums PT_LOAD segments by permission: RX → text, R → rodata, RW file bytes → data, RW
/// memsz beyond filesz → bss.
fn elf64_load_sizes(bytes: &[u8]) -> Result<LoadSizes, String> {
    const PT_LOAD: u32 = 1;
    const PF_X: u32 = 1;
    const PF_W: u32 = 2;
    elf64_entry(bytes)?; // validates the header
    let u16_at = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]);
    let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
    let phoff = u64_at(32) as usize;
    let phentsize = u16_at(54) as usize;
    let phnum = u16_at(56) as usize;
    if phentsize < 56 || phoff + phnum * phentsize > bytes.len() {
        return Err("kernel ELF program headers are out of bounds".into());
    }
    let mut sizes = LoadSizes {
        text: 0,
        rodata: 0,
        data: 0,
        bss: 0,
    };
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        if u32_at(ph) != PT_LOAD {
            continue;
        }
        let flags = u32_at(ph + 4);
        let filesz = u64_at(ph + 32);
        let memsz = u64_at(ph + 40);
        if flags & PF_X != 0 {
            sizes.text += memsz;
        } else if flags & PF_W != 0 {
            sizes.data += filesz;
            sizes.bss += memsz.saturating_sub(filesz);
        } else {
            sizes.rodata += memsz;
        }
    }
    Ok(sizes)
}

/// Boot timing of one QEMU run: when the banner appeared and when `init` reported idle.
struct BootTiming {
    banner_after: Duration,
    halt_after_banner: Option<Duration>,
}

/// Measures release-kernel and ISO size plus boot timings (median of `--runs`, default 3) and
/// checks them against the budgets above. Writes `target/perf/report.md`, appends it to
/// `$GITHUB_STEP_SUMMARY` when set, and fails if any enforced budget is exceeded.
fn perf(args: &[String]) -> Result<(), String> {
    let mut runs = 3usize;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--runs" => {
                runs = it
                    .next()
                    .ok_or("--runs needs a number")?
                    .parse()
                    .map_err(|e| format!("bad --runs value: {e}"))?;
                if runs == 0 {
                    return Err("--runs must be at least 1".into());
                }
            }
            other => return Err(format!("unknown perf option `{other}`")),
        }
    }

    let iso = build_image(true, "")?;
    let kernel = target_dir()
        .join(KERNEL_TARGET)
        .join("release")
        .join(KERNEL_PACKAGE);
    let kernel_bytes =
        fs::read(&kernel).map_err(|e| format!("reading {}: {e}", kernel.display()))?;
    let sizes = elf64_load_sizes(&kernel_bytes)?;
    let iso_bytes = fs::metadata(&iso)
        .map_err(|e| format!("stat {}: {e}", iso.display()))?
        .len();
    let kvm = kvm_usable();

    let mut boot_ms: Vec<u128> = Vec::new();
    let mut work_ms: Vec<u128> = Vec::new();
    for _ in 0..runs {
        let opts = RunOpts {
            release: true,
            bios: false,
            debug: false,
            timeout: Some(BOOT_TO_BANNER_MAX * 4),
            cmdline: String::new(),
            iso: None,
            disk: None,
            shell: false,
        };
        let mut cmd = qemu_command(&iso, &opts)?;
        let (out, timing) = boot_timing(
            &mut cmd,
            BOOT_TO_BANNER_MAX * 4,
            "CarvOS chisel v",
            BOOT_DONE_MARKER,
        )?;
        let Some(t) = timing else {
            return Err(format!(
                "perf: banner never appeared within {:?}; serial:\n{out}",
                BOOT_TO_BANNER_MAX * 4
            ));
        };
        boot_ms.push(t.banner_after.as_millis());
        if let Some(w) = t.halt_after_banner {
            work_ms.push(w.as_millis());
        }
    }
    boot_ms.sort_unstable();
    work_ms.sort_unstable();
    let boot_med = boot_ms[boot_ms.len() / 2];
    let work_med = work_ms.get(work_ms.len() / 2).copied();

    let kib = |b: u64| format!("{:.1} KiB", b as f64 / 1024.0);
    let accel = if kvm { "KVM" } else { "TCG, not enforced" };
    // (metric, value, budget, within budget)
    let rows: Vec<(String, String, String, bool)> = vec![
        (
            "kernel loaded size (release)".into(),
            format!(
                "{} (text {}, rodata {}, data {}, bss {})",
                kib(sizes.total()),
                kib(sizes.text),
                kib(sizes.rodata),
                kib(sizes.data),
                kib(sizes.bss)
            ),
            format!("≤ {}", kib(KERNEL_LOAD_BYTES_MAX)),
            sizes.total() <= KERNEL_LOAD_BYTES_MAX,
        ),
        (
            "ISO size".into(),
            format!("{:.2} MiB", iso_bytes as f64 / (1024.0 * 1024.0)),
            format!("≤ {} MiB", ISO_BYTES_MAX >> 20),
            iso_bytes <= ISO_BYTES_MAX,
        ),
        (
            format!("boot to banner, median of {runs} ({accel})"),
            format!("{boot_med} ms"),
            format!("≤ {} ms", BOOT_TO_BANNER_MAX.as_millis()),
            !kvm || boot_med <= BOOT_TO_BANNER_MAX.as_millis(),
        ),
        (
            format!("banner to halt ({accel})"),
            work_med
                .map(|w| format!("{w} ms"))
                .unwrap_or_else(|| "n/a".into()),
            format!("≤ {} ms", BANNER_TO_HALT_MAX.as_millis()),
            !kvm || work_med.is_none_or(|w| w <= BANNER_TO_HALT_MAX.as_millis()),
        ),
    ];

    let mut md = String::from(
        "### CarvOS performance check\n\n| Metric | Value | Budget | |\n|---|---|---|---|\n",
    );
    for (m, v, b, ok) in &rows {
        let mark = if *ok { "✅" } else { "❌ over budget" };
        md.push_str(&format!("| {m} | {v} | {b} | {mark} |\n"));
    }
    let dir = target_dir().join("perf");
    fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    fs::write(dir.join("report.md"), &md).map_err(|e| format!("writing report: {e}"))?;
    print!("{md}");
    if let Ok(summary) = env::var("GITHUB_STEP_SUMMARY") {
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(summary)
        {
            let _ = f.write_all(md.as_bytes());
        }
    }

    let over: Vec<&str> = rows.iter().filter(|r| !r.3).map(|r| r.0.as_str()).collect();
    if over.is_empty() {
        println!("perf: all budgets met");
        Ok(())
    } else {
        Err(format!("perf: over budget: {over:?}"))
    }
}

/// Runs QEMU with the serial console captured and records when `banner` and then `halt`
/// appear. Returns the serial text and the timing (None if the banner never appeared).
fn boot_timing(
    cmd: &mut Command,
    timeout: Duration,
    banner: &str,
    halt: &str,
) -> Result<(String, Option<BootTiming>), String> {
    use std::io::Read;
    use std::sync::mpsc;

    cmd.stdin(Stdio::null()).stdout(Stdio::piped());
    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start qemu-system-x86_64: {e}"))?;
    let mut stdout = child.stdout.take().expect("stdout was requested as piped");
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut out: Vec<u8> = Vec::new();
    let mut banner_at: Option<Instant> = None;
    let mut halt_at: Option<Instant> = None;
    loop {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(chunk) => {
                out.extend_from_slice(&chunk);
                let text = String::from_utf8_lossy(&out);
                if banner_at.is_none() && text.contains(banner) {
                    banner_at = Some(Instant::now());
                }
                if banner_at.is_some() && text.contains(halt) {
                    halt_at = Some(Instant::now());
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let text = String::from_utf8_lossy(&out).into_owned();
    let timing = banner_at.map(|b| BootTiming {
        banner_after: b.duration_since(start),
        halt_after_banner: halt_at.map(|h| h.duration_since(b)),
    });
    Ok((text, timing))
}

// ---------------------------------------------------------------- test

/// `isa-debug-exit` turns a written byte `v` into QEMU exit status `(v << 1) | 1`; these match
/// `QemuExitCode` in `kernel/src/test.rs`.
const QEMU_EXIT_TESTS_PASSED: i32 = (0x10 << 1) | 1;
const QEMU_EXIT_TESTS_FAILED: i32 = (0x11 << 1) | 1;

struct TestOpts {
    host: bool,
    kernel: bool,
    integration: bool,
    release: bool,
    timeout: Duration,
}

fn parse_test_opts(args: &[String]) -> Result<TestOpts, String> {
    let mut o = TestOpts {
        host: false,
        kernel: false,
        integration: false,
        release: false,
        timeout: Duration::from_secs(120),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--host" => o.host = true,
            "--kernel" => o.kernel = true,
            "--integration" => o.integration = true,
            "--release" => o.release = true,
            "--timeout" => {
                let secs = it
                    .next()
                    .ok_or("--timeout needs a value in seconds")?
                    .parse::<u64>()
                    .map_err(|e| format!("bad --timeout value: {e}"))?;
                o.timeout = Duration::from_secs(secs);
            }
            other => return Err(format!("unknown test option `{other}`")),
        }
    }
    if !(o.host || o.kernel || o.integration) {
        o.host = true;
        o.kernel = true;
        o.integration = true;
    }
    Ok(o)
}

/// The one command every PR must pass. Layers (docs/PLAN.md §6): 1 host unit tests,
/// 2 in-kernel tests booted in QEMU, 3 boot smoke scenarios. Prints a summary and fails if any
/// selected layer failed.
fn test(args: &[String]) -> Result<(), String> {
    let opts = parse_test_opts(args)?;
    let mut results: Vec<(&str, Result<String, String>)> = Vec::new();

    if opts.host {
        results.push(("host unit tests", host_tests()));
    }
    if opts.kernel {
        results.push(("in-kernel tests (QEMU)", kernel_tests(&opts)));
    }
    if opts.integration {
        results.push((
            "boot smoke (UEFI, BIOS, hello, restart, console, shell, files, history, process, blk, rand, date, vstore, users, setup, login, accounts, grant, panic, double fault, page fault, stack overflow, OOM)",
            run_smoke(opts.release, opts.timeout, None, &[])
                .map(|()| format!("{} scenarios passed", SMOKE_SCENARIOS.len())),
        ));
    }

    println!("\ntest summary:");
    let mut failed = 0;
    for (name, r) in &results {
        match r {
            Ok(msg) => println!("  PASS  {name}: {msg}"),
            Err(msg) => {
                failed += 1;
                println!("  FAIL  {name}: {msg}");
            }
        }
    }
    if failed == 0 {
        Ok(())
    } else {
        Err(format!(
            "{failed} of {} test layer(s) failed",
            results.len()
        ))
    }
}

/// Layer 1: `cargo test` for every workspace crate except the kernel (which has no host target).
fn host_tests() -> Result<String, String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(cargo)
        .current_dir(workspace_root())
        .args([
            "test",
            "--workspace",
            "--exclude",
            KERNEL_PACKAGE,
            "--locked",
        ])
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if status.success() {
        Ok("passed".into())
    } else {
        Err("cargo test failed".into())
    }
}

/// Layer 2: build the kernel's test binary, boot it in QEMU, and read the `isa-debug-exit` code.
fn kernel_tests(opts: &TestOpts) -> Result<String, String> {
    let exe = kernel_test_executable(opts.release)?;
    let out_dir = target_dir().join("test");
    fs::create_dir_all(&out_dir).map_err(|e| format!("creating {}: {e}", out_dir.display()))?;
    let iso = assemble_iso(
        &exe,
        "",
        &out_dir,
        "carv-os-test.iso",
        opts.release,
        INIT_PACKAGE,
        DEFAULT_SERVICES,
    )?;
    let run_opts = RunOpts {
        release: opts.release,
        bios: false,
        debug: false,
        timeout: Some(opts.timeout),
        cmdline: String::new(),
        iso: None,
        disk: None,
        shell: false,
    };
    let mut cmd = qemu_command(&iso, &run_opts)?;
    let (output, status) = run_qemu_until_exit(&mut cmd, opts.timeout)?;
    let log = out_dir.join("kernel-tests.log");
    fs::write(&log, &output).map_err(|e| format!("writing {}: {e}", log.display()))?;

    let summary = output
        .lines()
        .rev()
        .find(|l| l.starts_with("chisel-test:"))
        .unwrap_or("")
        .trim()
        .to_string();
    match status.and_then(|s| s.code()) {
        Some(QEMU_EXIT_TESTS_PASSED) => Ok(format!("{summary} (log: {})", log.display())),
        Some(QEMU_EXIT_TESTS_FAILED) => Err(format!(
            "a kernel test failed (log: {}):\n{}",
            log.display(),
            tail(&output, 12)
        )),
        Some(code) => Err(format!(
            "QEMU exited with unexpected status {code} (log: {}):\n{}",
            log.display(),
            tail(&output, 12)
        )),
        None => Err(format!(
            "kernel tests did not finish within {:?} (log: {}):\n{}",
            opts.timeout,
            log.display(),
            tail(&output, 12)
        )),
    }
}

/// Builds the kernel test binary with `cargo test --no-run` and returns its path from cargo's
/// JSON messages.
fn kernel_test_executable(release: bool) -> Result<PathBuf, String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(workspace_root()).args([
        "test",
        "--package",
        KERNEL_PACKAGE,
        "--target",
        KERNEL_TARGET,
        "--locked",
        "--no-run",
        "--message-format=json",
    ]);
    if release {
        cmd.arg("--release");
    }
    let out = cmd
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !out.status.success() {
        return Err("building the kernel test binary failed".into());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    test_executable_from_messages(&stdout, KERNEL_PACKAGE)
        .ok_or_else(|| "cargo did not report a test executable for the kernel".to_string())
}

/// Finds the test executable for `package` in cargo's `--message-format=json` output (one JSON
/// object per line). Uses a real JSON parser, so paths containing quotes or backslashes (Windows)
/// come back exactly as cargo wrote them.
fn test_executable_from_messages(messages: &str, package: &str) -> Option<PathBuf> {
    messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|m| m["reason"] == "compiler-artifact")
        .filter(|m| m["target"]["name"] == package)
        .filter(|m| m["profile"]["test"] == true)
        .filter_map(|m| m["executable"].as_str().map(PathBuf::from))
        .next()
}

/// Joins a tool's captured stdout and stderr for an error message: both trimmed of surrounding
/// whitespace, separated by exactly one newline when both are non-empty.
fn join_tool_output(stdout: &str, stderr: &str) -> String {
    let (out, err) = (stdout.trim(), stderr.trim());
    match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out.to_string(),
        (true, false) => err.to_string(),
        (false, false) => format!("{out}\n{err}"),
    }
}

fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(lines);
    all[start..].join("\n")
}

/// Runs QEMU with the serial console captured until it exits on its own or `timeout` elapses
/// (then it is killed). Returns the serial text and the exit status (None on timeout).
fn run_qemu_until_exit(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<(String, Option<std::process::ExitStatus>), String> {
    use std::io::Read;
    use std::sync::mpsc;

    cmd.stdin(Stdio::null()).stdout(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start qemu-system-x86_64: {e}"))?;
    let mut stdout = child.stdout.take().expect("stdout was requested as piped");
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let start = Instant::now();
    let mut out: Vec<u8> = Vec::new();
    let status = loop {
        if let Some(s) = child
            .try_wait()
            .map_err(|e| format!("waiting for qemu: {e}"))?
        {
            break Some(s);
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => out.extend_from_slice(&chunk),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Some(child.wait().map_err(|e| format!("waiting for qemu: {e}"))?);
            }
        }
    };
    while let Ok(chunk) = rx.try_recv() {
        out.extend_from_slice(&chunk);
    }
    Ok((String::from_utf8_lossy(&out).into_owned(), status))
}

// ---------------------------------------------------------------- release-check

/// Verifies release consistency: the tag is `v<version>` (optionally `-<pre-release>`), where
/// `<version>` is `[workspace.package] version`, and `CHANGELOG.md` has a `## [<version>]`
/// section. Prints `version=` and `prerelease=`, also appending them to `$GITHUB_OUTPUT`.
fn release_check(args: &[String]) -> Result<(), String> {
    let mut tag: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--tag" => tag = Some(it.next().ok_or("--tag needs a value")?.clone()),
            other => return Err(format!("unknown release-check option `{other}`")),
        }
    }
    let tag = tag
        .or_else(|| env::var("GITHUB_REF_NAME").ok())
        .ok_or("release-check needs --tag vX.Y.Z (or GITHUB_REF_NAME)")?;

    let manifest = fs::read_to_string(workspace_root().join("Cargo.toml"))
        .map_err(|e| format!("reading Cargo.toml: {e}"))?;
    let version =
        workspace_version(&manifest).ok_or("no [workspace.package] version in Cargo.toml")?;
    let changelog = fs::read_to_string(workspace_root().join("CHANGELOG.md"))
        .map_err(|e| format!("reading CHANGELOG.md: {e}"))?;

    let info = check_release(&tag, &version, &changelog)?;
    let out = format!("version={version}\nprerelease={}\n", info.prerelease);
    print!("{out}");
    // The workflow decides --prerelease from this output, so failing to write it is an error,
    // not a warning (#26).
    if let Ok(path) = env::var("GITHUB_OUTPUT") {
        append_github_output(Path::new(&path), &out)?;
    }
    println!("release-check: OK ({tag} ↔ {version}, changelog section present)");
    Ok(())
}

struct ReleaseInfo {
    prerelease: bool,
}

/// Pure rule check behind `release_check`, unit-tested.
fn check_release(tag: &str, version: &str, changelog: &str) -> Result<ReleaseInfo, String> {
    let rest = tag
        .strip_prefix('v')
        .ok_or_else(|| format!("tag `{tag}` must start with `v`"))?;
    let (base, pre) = match rest.split_once('-') {
        Some((b, p)) => (b, Some(p)),
        None => (rest, None),
    };
    if base != version {
        return Err(format!(
            "tag `{tag}` does not match [workspace.package] version {version}; bump Cargo.toml in the release PR"
        ));
    }
    if let Some(p) = pre
        && (p.is_empty() || !p.chars().all(|c| c.is_ascii_alphanumeric() || c == '.'))
    {
        return Err(format!(
            "pre-release suffix `{p}` must be alphanumeric/dots (e.g. rc.1)"
        ));
    }
    let heading = format!("## [{version}]");
    if !changelog.lines().any(|l| l.starts_with(&heading)) {
        return Err(format!(
            "CHANGELOG.md has no `{heading} - YYYY-MM-DD` section; move the Unreleased entries under it"
        ));
    }
    // 0.y.z is pre-1.0 and always published as a GitHub pre-release; so is any -suffix tag.
    let prerelease = pre.is_some() || version.starts_with("0.");
    Ok(ReleaseInfo { prerelease })
}

/// Removes one matching pair of basic (`"`) or literal (`'`) string delimiters, nothing more, so
/// a quote character inside the value survives.
fn strip_toml_quotes(v: &str) -> &str {
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            return &v[1..v.len() - 1];
        }
    }
    v
}

/// Appends `text` to the `GITHUB_OUTPUT` file at `path`, failing loudly: the release workflow
/// decides `--prerelease` from this output, so a silent write failure must not pass (#26).
fn append_github_output(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .map_err(|e| format!("opening GITHUB_OUTPUT ({}): {e}", path.display()))?;
    f.write_all(text.as_bytes())
        .map_err(|e| format!("writing GITHUB_OUTPUT ({}): {e}", path.display()))
}

/// Extracts `version = "..."` from the `[workspace.package]` table of a Cargo.toml. Trailing
/// `# comments` on the table header or the value are ignored (#27).
fn workspace_version(manifest: &str) -> Option<String> {
    /// Cuts a trailing `# comment`, but not a `#` inside a basic or literal string (#31).
    fn strip_comment(l: &str) -> &str {
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for (i, c) in l.char_indices() {
            match quote {
                Some('"') if escaped => escaped = false,
                Some('"') if c == '\\' => escaped = true,
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None if c == '"' || c == '\'' => quote = Some(c),
                None if c == '#' => return l[..i].trim(),
                None => {}
            }
        }
        l.trim()
    }
    let mut in_table = false;
    for line in manifest.lines() {
        let t = strip_comment(line);
        if t.starts_with('[') {
            in_table = t == "[workspace.package]";
            continue;
        }
        if in_table && let Some(rest) = t.strip_prefix("version") {
            let rest = rest.trim_start();
            if let Some(v) = rest.strip_prefix('=') {
                // Basic ("...") or literal ('...') string; strip either kind of quote.
                return Some(strip_toml_quotes(v.trim()).to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------- shared

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives one level below the workspace root")
        .to_path_buf()
}

fn target_dir() -> PathBuf {
    workspace_root().join("target")
}

/// Reads the entry point from a little-endian x86_64 ELF64 file header.
fn elf64_entry(bytes: &[u8]) -> Result<u64, String> {
    const EM_X86_64: u16 = 62;
    if bytes.len() < 64 || &bytes[..4] != b"\x7fELF" {
        return Err("kernel is not an ELF file".into());
    }
    if bytes[4] != 2 || bytes[5] != 1 {
        return Err("kernel is not a little-endian ELF64 file".into());
    }
    let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    if machine != EM_X86_64 {
        return Err(format!(
            "kernel is built for ELF machine {machine}, not x86_64"
        ));
    }
    Ok(u64::from_le_bytes(bytes[24..32].try_into().unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_test_images_carry_an_admin_password() {
        assert!(USERS_SERVICES.contains(ADMIN_PASSWORD_FILE));
        for services in [
            DEFAULT_SERVICES,
            SHELL_SERVICES,
            SETUP_SERVICES,
            LOGIN_SERVICES,
        ] {
            assert!(!services.contains(ADMIN_PASSWORD_FILE));
        }
        let shown = format!("authd: {TEST_ADMIN_PASSWORD}");
        assert!(check_no_password(&shown).is_err());
        assert!(check_no_password("authd: done").is_ok());
    }

    #[test]
    fn smoke_only_takes_known_scenarios() {
        assert_eq!(parse_only("users,setup").unwrap(), ["users", "setup"]);
        assert!(parse_only("users,setpu").is_err());
        assert!(parse_only("").is_err());
    }

    #[test]
    fn rfc3339_times_parse_to_unix_seconds() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(
            parse_rfc3339("2026-12-20T14:03:09.25Z"),
            Some(1_797_775_389)
        );
        assert_eq!(parse_rfc3339("2026-12-20 14:03:09"), None);
    }

    #[test]
    fn mkfs_makes_a_volume_vstore_can_open_with_system_and_home() {
        use carv_vstore_core::{EntryKind, FileDevice, Store};
        let path = env::temp_dir().join(format!("carv-xtask-mkfs-{}.img", std::process::id()));
        mkfs_image(&path, 4 << 20).unwrap();
        let file = fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert_eq!(file.metadata().unwrap().len(), 4 << 20);
        let mut store = Store::open(FileDevice::new(file).unwrap()).unwrap();
        let mut root = store.list("").unwrap();
        root.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<&str> = root.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["home", "system"]);
        assert!(root.iter().all(|e| e.meta.kind == EntryKind::Dir));
        let log = store.log("system", 10).unwrap();
        assert_eq!(log[0].info.principal, 0);
        assert_eq!(log[0].info.message, "mkfs: /system, /home");
        // A second volume gets another ID.
        let first = store.superblock().volume_id;
        drop(store);
        mkfs_image(&path, 4 << 20).unwrap();
        let file = fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let store = Store::open(FileDevice::new(file).unwrap()).unwrap();
        assert_ne!(store.superblock().volume_id, first);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn mkfs_refuses_to_replace_a_file_without_force() {
        let path = env::temp_dir().join(format!("carv-xtask-keep-{}.img", std::process::id()));
        fs::write(&path, b"precious").unwrap();
        let out = path.to_str().unwrap().to_string();
        let err = mkfs(&["--out".into(), out.clone(), "--size".into(), "2".into()]).unwrap_err();
        assert!(err.contains("--force"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"precious");
        assert!(
            mkfs(&[
                "--out".into(),
                out.clone(),
                "--size".into(),
                "1".into(),
                "--force".into()
            ])
            .is_err()
        );
        mkfs(&[
            "--out".into(),
            out,
            "--size".into(),
            "2".into(),
            "--force".into(),
        ])
        .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 2 << 20);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_mounted_check_refuses_a_disk_vstore_formatted() {
        assert_eq!(check_mounted("vstore: volume up (run 1)"), Ok(()));
        assert!(check_mounted("vstore: formatted a blank disk\n").is_err());
    }

    #[test]
    fn vstore_check_compares_the_logged_program_with_svcmgrs_hash() {
        let boot = |hash: &str| {
            format!(
                "svcmgr: vstorecheck: 9 bytes, blake3 abcd\nvstorecheck: log home/a/note: 1 commits, newest principal=1000 program={hash}\n"
            )
        };
        let good = format!("{}{REBOOT_MARK}{}", boot("abcd"), boot("abcd"));
        assert_eq!(check_vstore_provenance(&good), Ok(()));
        let bad = format!("{}{REBOOT_MARK}{}", boot("abcd"), boot("abce"));
        assert!(
            check_vstore_provenance(&bad)
                .unwrap_err()
                .contains("boot 2")
        );
        assert!(check_vstore_provenance("nothing").is_err());
    }

    fn header(entry: u64) -> Vec<u8> {
        let mut h = vec![0u8; 64];
        h[..4].copy_from_slice(b"\x7fELF");
        h[4] = 2; // ELFCLASS64
        h[5] = 1; // little-endian
        h[18..20].copy_from_slice(&62u16.to_le_bytes());
        h[24..32].copy_from_slice(&entry.to_le_bytes());
        h
    }

    #[test]
    fn reads_entry_point() {
        assert_eq!(elf64_entry(&header(HIGHER_HALF_BASE)), Ok(HIGHER_HALF_BASE));
    }

    #[test]
    fn rejects_non_elf() {
        assert!(elf64_entry(b"not an elf file at all, definitely not").is_err());
        assert!(elf64_entry(&[0x7f, b'E', b'L', b'F']).is_err());
    }

    #[test]
    fn rejects_wrong_machine() {
        let mut h = header(HIGHER_HALF_BASE);
        h[18..20].copy_from_slice(&3u16.to_le_bytes()); // EM_386
        assert!(elf64_entry(&h).is_err());
    }

    #[test]
    fn limine_pins_are_well_formed() {
        assert_eq!(LIMINE_COMMIT.len(), 40);
        for (name, sha) in LIMINE_FILES {
            assert!(!name.is_empty());
            assert_eq!(sha.len(), 64, "{name}: sha256 must be 64 hex chars");
            assert!(sha.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
        }
    }

    #[test]
    fn limine_conf_points_at_kernel() {
        let conf = limine_conf("");
        assert!(conf.contains("protocol: limine"));
        assert!(conf.contains(&format!("path: boot():/boot/{KERNEL_PACKAGE}")));
        assert!(conf.contains(&format!("module_path: boot():/boot/{INIT_ISO_PATH}")));
        assert!(conf.contains(&format!("module_path: boot():/boot/{INITRD_ISO_PATH}")));
        assert!(conf.contains("serial: yes"));
        assert!(!conf.contains("cmdline:"));
        assert!(limine_conf("panic-test").contains("    cmdline: panic-test\n"));
    }

    #[test]
    fn elf_load_sizes_by_permission() {
        // Header + two program headers: RX text (memsz 0x1000) and RW data (filesz 0x100, memsz 0x300).
        let mut h = header(HIGHER_HALF_BASE);
        h[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        h[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        h[56..58].copy_from_slice(&2u16.to_le_bytes()); // e_phnum
        let ph = |ptype: u32, flags: u32, filesz: u64, memsz: u64| {
            let mut p = vec![0u8; 56];
            p[0..4].copy_from_slice(&ptype.to_le_bytes());
            p[4..8].copy_from_slice(&flags.to_le_bytes());
            p[32..40].copy_from_slice(&filesz.to_le_bytes());
            p[40..48].copy_from_slice(&memsz.to_le_bytes());
            p
        };
        h.extend(ph(1, 5, 0x1000, 0x1000));
        h.extend(ph(1, 6, 0x100, 0x300));
        let s = elf64_load_sizes(&h).unwrap();
        assert_eq!((s.text, s.rodata, s.data, s.bss), (0x1000, 0, 0x100, 0x200));
        assert_eq!(s.total(), 0x1300);
    }

    #[test]
    fn docs_gate_rules() {
        let v = |files: &[&str], grew: bool| {
            docs_gate_violations(
                &files.iter().map(|f| Change::m(f)).collect::<Vec<_>>(),
                grew,
            )
        };
        assert_eq!(
            v(&["kernel/src/main.rs", "CHANGELOG.md"], false).len(),
            1,
            "changelog touched but Unreleased did not grow"
        );
        assert!(v(&["kernel/src/main.rs", "CHANGELOG.md"], true).is_empty());
        assert_eq!(v(&["Cargo.toml"], false).len(), 1);
        assert_eq!(
            v(&["xtask/src/main.rs", "CHANGELOG.md"], true).len(),
            1,
            "xtask without README/CLAUDE/PLAN"
        );
        assert!(v(&["xtask/src/main.rs", "CHANGELOG.md", "README.md"], true).is_empty());
        assert_eq!(v(&[".github/workflows/ci.yml"], true).len(), 1);
        assert!(v(&[".github/workflows/ci.yml", "docs/PLAN.md"], true).is_empty());
        assert_eq!(
            v(&["docs/abi.md", "docs/adr/0001-old.md"], true).len(),
            1,
            "modified ADR does not count"
        );
        let added_adr = vec![
            Change::m("docs/abi.md"),
            Change {
                status: 'A',
                path: "docs/adr/0002-abi-v1.md".into(),
            },
        ];
        assert!(docs_gate_violations(&added_adr, true).is_empty());
        assert!(
            v(&["README.md", "docs/PLAN.md"], false).is_empty(),
            "docs-only change"
        );
        assert!(v(&[], false).is_empty());
    }

    #[test]
    fn changelog_unreleased_growth_is_content_based() {
        let before = "# C\n\n## [Unreleased]\n\n### Added\n- old line\n\n## [0.1.0] - 2026-09-27\n- released\n";
        let grown = "# C\n\n## [Unreleased]\n\n### Added\n- old line\n- new line\n\n## [0.1.0] - 2026-09-27\n- released\n";
        let only_history = "# C\n\n## [Unreleased]\n\n### Added\n- old line\n\n## [0.1.0] - 2026-09-27\n- released\n- edited history\n";
        assert!(!unreleased_grew(before, before));
        assert!(unreleased_grew(before, grown));
        assert!(
            !unreleased_grew(before, only_history),
            "touching a released section must not count"
        );
        assert!(unreleased_grew("", "## [Unreleased]\n- first\n"));
    }

    #[test]
    fn release_pr_counts_as_changelog_growth() {
        let before =
            "# C\n\n## [Unreleased]\n\n### Added\n- thing\n\n## [0.1.0] - 2026-09-27\n- released\n";
        let released = "# C\n\n## [Unreleased]\n\n## [0.1.1] - 2026-09-28\n\n### Added\n- thing\n\n## [0.1.0] - 2026-09-27\n- released\n";
        assert!(!unreleased_grew(before, released), "entries only moved");
        assert!(version_section_added(before, released));
        assert!(!version_section_added(before, before));
        assert!(
            !version_section_added(released, before),
            "removing a heading is not a release"
        );
        let fake =
            "# C\n\n## [Unreleased]\n\n## [not-a-release]\n- sneaky\n\n## [0.1.0] - 2026-09-27\n";
        assert!(
            !version_section_added(before, fake),
            "a non-version heading must not satisfy the gate"
        );
        assert!(is_version_heading("## [0.1.1] - 2026-09-27"));
        assert!(is_version_heading("## [1.2.3]"));
        assert!(is_version_heading("## [0.2.0-rc.1] - 2026-10-01"));
        assert!(!is_version_heading("## [Unreleased]"));
        assert!(!is_version_heading("## [1.2]"));
        assert!(!is_version_heading("## [1.2.x]"));
        assert!(!is_version_heading("## [1.2.3-]"));
        assert!(!is_version_heading("## [1.2.3]x"));
    }

    #[test]
    fn skip_marker_requires_a_reason() {
        assert_eq!(skip_reason("normal PR body").unwrap(), None);
        assert!(skip_reason("docs-gate: skip").is_err(), "bare directive");
        assert_eq!(
            skip_reason("please docs-gate: skip").unwrap(),
            None,
            "mid-line mention is not a directive"
        );
        assert!(
            skip_reason("docs-gate: skip — short").is_err(),
            "reason too short"
        );
        assert_eq!(
            skip_reason(
                "x\ndocs-gate: skip — internal refactor of a helper, no behaviour change\ny"
            )
            .unwrap()
            .as_deref(),
            Some("internal refactor of a helper, no behaviour change")
        );
        assert!(
            skip_reason("docs-gate: skip - hyphen separator also works fine here")
                .unwrap()
                .is_some()
        );
        // Not directives: a mention inside prose, or the marker glued to other text.
        assert_eq!(
            skip_reason("write `docs-gate: skip — reason` in the PR body if truly needed").unwrap(),
            None
        );
        assert_eq!(
            skip_reason("docs-gate: skipfoo this is a long sentence that is not it").unwrap(),
            None
        );
        assert!(
            skip_reason("- docs-gate: skip — list-item directive with a proper reason")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn name_status_lines_parse() {
        assert_eq!(Change::parse("M\tsrc/a.rs"), Some(Change::m("src/a.rs")));
        assert_eq!(
            Change::parse("A\tdocs/adr/0002.md"),
            Some(Change {
                status: 'A',
                path: "docs/adr/0002.md".into()
            })
        );
        assert_eq!(
            Change::parse("R100\told.rs\tnew.rs"),
            Some(Change {
                status: 'R',
                path: "new.rs".into()
            })
        );
        assert_eq!(Change::parse(""), None);
    }

    #[test]
    fn github_output_write_failures_are_errors() {
        let dir = std::env::temp_dir().join(format!("carv-xtask-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A directory is not writable as a file: must fail, not silently succeed (#26).
        assert!(append_github_output(&dir, "version=1\n").is_err());
        let file = dir.join("out");
        append_github_output(&file, "a=1\n").unwrap();
        append_github_output(&file, "b=2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a=1\nb=2\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toml_quote_stripping_keeps_inner_quotes() {
        assert_eq!(strip_toml_quotes("\"0.1.0\""), "0.1.0");
        assert_eq!(strip_toml_quotes("'0.1.0\"'"), "0.1.0\"");
        assert_eq!(strip_toml_quotes("\"a'b\""), "a'b");
        assert_eq!(strip_toml_quotes("plain"), "plain");
        assert_eq!(strip_toml_quotes("\""), "\"");
    }

    #[test]
    fn test_executable_parsed_from_cargo_json() {
        let msgs = concat!(
            r#"{"reason":"compiler-artifact","target":{"name":"limine","kind":["lib"]},"profile":{"test":false},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"chisel","kind":["bin"]},"profile":{"test":false},"executable":"/t/debug/chisel"}"#,
            "\n",
            r#"not json at all"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"chisel","kind":["bin"]},"profile":{"test":true},"executable":"C:\\tar\"get\\deps\\chisel-ab12"}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );
        let exe = test_executable_from_messages(msgs, "chisel").unwrap();
        // Escaped backslashes and the escaped quote survive intact (issues #13, #14).
        assert_eq!(exe.to_str().unwrap(), r#"C:\tar"get\deps\chisel-ab12"#);
        assert!(test_executable_from_messages(msgs, "xtask").is_none());
        assert!(test_executable_from_messages("", "chisel").is_none());
    }

    #[test]
    fn test_opts_default_to_all_layers() {
        let o = parse_test_opts(&[]).unwrap();
        assert!(o.host && o.kernel && o.integration && !o.release);
        let k = parse_test_opts(&["--kernel".into(), "--timeout".into(), "9".into()]).unwrap();
        assert!(k.kernel && !k.host && !k.integration);
        assert_eq!(k.timeout, Duration::from_secs(9));
        assert!(parse_test_opts(&["--nope".into()]).is_err());
    }

    #[test]
    fn qemu_exit_codes_match_kernel() {
        assert_eq!(QEMU_EXIT_TESTS_PASSED, 33);
        assert_eq!(QEMU_EXIT_TESTS_FAILED, 35);
    }

    #[test]
    fn release_rules() {
        let cl = "# Changelog\n\n## [Unreleased]\n\n## [0.1.0] - 2026-09-27\n### Added\n- stuff\n";
        // 0.y.z is pre-1.0, so it is always published as a pre-release.
        assert!(check_release("v0.1.0", "0.1.0", cl).unwrap().prerelease);
        assert!(
            check_release("v0.1.0-rc.1", "0.1.0", cl)
                .unwrap()
                .prerelease
        );
        assert!(
            check_release("v0.2.0", "0.1.0", cl).is_err(),
            "tag/version mismatch"
        );
        assert!(check_release("0.1.0", "0.1.0", cl).is_err(), "missing v");
        assert!(
            check_release("v0.1.0", "0.1.0", "## [Unreleased]\n").is_err(),
            "no changelog section"
        );
        assert!(
            check_release("v0.1.0-", "0.1.0", cl).is_err(),
            "empty suffix"
        );
        assert!(
            check_release("v0.1.0-rc 1", "0.1.0", cl).is_err(),
            "bad suffix"
        );
        assert!(
            !check_release("v1.2.3", "1.2.3", "## [1.2.3] - 2027-01-01\n")
                .unwrap()
                .prerelease
        );
    }

    #[test]
    fn workspace_version_parsed() {
        let m = "[workspace]\nmembers = [\"a\"]\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[profile.dev]\npanic = \"abort\"\n";
        assert_eq!(workspace_version(m).as_deref(), Some("0.1.0"));
        assert_eq!(workspace_version("[package]\nversion = \"9.9.9\"\n"), None);
        // Comments after the header or the value are idiomatic TOML (#27).
        let c = "[workspace.package]  # shared metadata\nversion = \"0.2.0\" # bump per release\n";
        assert_eq!(workspace_version(c).as_deref(), Some("0.2.0"));
        assert_eq!(
            workspace_version("# [workspace.package]\nversion = \"1\"\n"),
            None
        );
        // `#` inside a quoted value is part of the value, not a comment (#31).
        let q = "[workspace.package]\nversion = \"0.1.0#build\" # trailing\n";
        assert_eq!(workspace_version(q).as_deref(), Some("0.1.0#build"));
        let lit = "[workspace.package]\nversion = '0.1.0#x'\n";
        assert_eq!(workspace_version(lit).as_deref(), Some("0.1.0#x"));
    }

    #[test]
    fn iso_timestamps_are_utc_civil() {
        assert_eq!(utc_civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_civil(951_782_400), (2000, 2, 29, 0, 0, 0)); // leap day
        assert_eq!(iso_timestamp(1_790_493_059), "20260927071059");
        assert_eq!(iso_timestamp(4_102_444_799), "20991231235959");
    }

    #[test]
    fn tool_output_joined_with_single_separator() {
        assert_eq!(join_tool_output("hello\n", "\nerror\n"), "hello\nerror");
        assert_eq!(join_tool_output("a\nb\n", ""), "a\nb");
        assert_eq!(join_tool_output("  \n", "err"), "err");
        assert_eq!(join_tool_output("", "\n\n"), "");
    }

    #[test]
    fn run_opts_parse() {
        let o = parse_run_opts(&["--bios".into(), "--timeout".into(), "7".into()]).unwrap();
        assert!(o.bios && !o.release && !o.debug);
        assert!(o.cmdline.is_empty());
        let c = parse_run_opts(&["--cmdline".into(), "a b".into()]).unwrap();
        assert_eq!(c.cmdline, "a b");
        assert_eq!(o.timeout, Some(Duration::from_secs(7)));
        assert!(parse_run_opts(&["--timeout".into()]).is_err());
        assert!(parse_run_opts(&["--bogus".into()]).is_err());
    }
}
