use super::*;
use carv_vstore_core::{MkfsOptions, RamDevice};
use std::vec;

const ALICE: u64 = 7;
const BOB: u64 = 9;
/// The service that logs users in.
const AUTHD: u64 = 11;

fn identity(badge: u64) -> Option<Identity> {
    match badge {
        ALICE => Some(Identity {
            badge,
            principal: 1000,
            budget: 3,
            login: false,
            storage_bytes: 0,
            program: [0xa1; 32],
        }),
        BOB => Some(Identity {
            badge,
            principal: 1001,
            budget: 4,
            login: false,
            storage_bytes: 64 << 10,
            program: [0xb0; 32],
        }),
        AUTHD => Some(Identity {
            badge,
            principal: 0,
            budget: 5,
            login: true,
            storage_bytes: 0,
            program: [0xad; 32],
        }),
        _ => None,
    }
}

struct Harness {
    v: Vstore<RamDevice>,
    buf: [u8; BUFFER_BYTES],
    now: i64,
}

impl Harness {
    fn new() -> Self {
        Self::with_blocks(2048)
    }

    fn with_blocks(blocks: u64) -> Self {
        let store = Store::mkfs(
            RamDevice::new(blocks),
            MkfsOptions {
                volume_id: [1; 16],
                time: 1_000,
            },
        )
        .unwrap();
        Self {
            v: Vstore::new(store, 1, 1_000).unwrap(),
            buf: [0; BUFFER_BYTES],
            now: 2_000,
        }
    }

    /// Sends `label` with `words` after putting `parts` in the buffer, one after another.
    fn call(&mut self, badge: u64, label: u64, parts: &[&[u8]], words: &[u64]) -> Outcome {
        let mut at = 0;
        for p in parts {
            self.buf[at..at + p.len()].copy_from_slice(p);
            at += p.len();
        }
        self.now += 1;
        let m = message(label, words);
        self.v.handle(badge, &identity, &m, &mut self.buf, self.now)
    }

    fn ok(&mut self, badge: u64, label: u64, parts: &[&[u8]], words: &[u64]) -> Message {
        match self.call(badge, label, parts, words) {
            Outcome::Reply(m) => {
                assert_eq!(reply(&m), Ok(()), "label {label}");
                m
            }
            other => panic!("label {label}: {other:?}"),
        }
    }

    fn status(&mut self, badge: u64, label: u64, parts: &[&[u8]], words: &[u64]) -> Status {
        match self.call(badge, label, parts, words) {
            Outcome::Reply(m) => reply(&m).unwrap_err(),
            other => panic!("label {label}: {other:?}"),
        }
    }

    fn write(&mut self, badge: u64, path: &str, data: &[u8], mode: u64) -> Result<(), Status> {
        let words = [path.len() as u64, data.len() as u64, mode];
        match self.call(badge, WRITE, &[path.as_bytes(), data], &words) {
            Outcome::Reply(m) => reply(&m),
            other => panic!("{other:?}"),
        }
    }

    fn mkdir(&mut self, badge: u64, path: &str) {
        self.ok(badge, MKDIR, &[path.as_bytes()], &[path.len() as u64]);
    }

    fn read(&mut self, badge: u64, path: &str) -> Result<Vec<u8>, Status> {
        let mut out = Vec::new();
        loop {
            let words = [path.len() as u64, out.len() as u64];
            let m = match self.call(badge, READ, &[path.as_bytes()], &words) {
                Outcome::Reply(m) => m,
                other => panic!("{other:?}"),
            };
            reply(&m)?;
            let (count, size) = (m.words[0] as usize, m.words[1] as usize);
            out.extend_from_slice(&self.buf[..count]);
            if out.len() >= size {
                return Ok(out);
            }
        }
    }

    fn log(&mut self, badge: u64, path: &str) -> Vec<LogRecord> {
        let m = self.ok(badge, LOG, &[path.as_bytes()], &[path.len() as u64, 0]);
        (0..m.words[0] as usize)
            .map(|i| {
                let b = &self.buf[i * LOG_RECORD_BYTES..(i + 1) * LOG_RECORD_BYTES];
                LogRecord::decode(b.try_into().unwrap())
            })
            .collect()
    }

    /// A small file's bytes as of an older commit.
    fn read_at(
        &mut self,
        badge: u64,
        path: &str,
        at: At,
        id: &[u8],
        time: u64,
    ) -> Result<Vec<u8>, Status> {
        let words = [path.len() as u64, 0, at as u64, time];
        match self.call(badge, READ_AT, &[path.as_bytes(), id], &words) {
            Outcome::Reply(m) => {
                reply(&m)?;
                Ok(self.buf[..m.words[0] as usize].to_vec())
            }
            other => panic!("{other:?}"),
        }
    }

    fn undo(&mut self, badge: u64, path: &str) -> Result<(), Status> {
        match self.call(badge, UNDO, &[path.as_bytes()], &[path.len() as u64]) {
            Outcome::Reply(m) => reply(&m),
            other => panic!("{other:?}"),
        }
    }

    /// Derives a capability; returns its badge.
    fn derive(&mut self, badge: u64, path: &str, rights: u64) -> Result<u64, Status> {
        match self.call(
            badge,
            DERIVE,
            &[path.as_bytes()],
            &[path.len() as u64, rights],
        ) {
            Outcome::Mint { badge, .. } => Ok(badge),
            Outcome::Reply(m) => Err(reply(&m).unwrap_err()),
            Outcome::Attach => panic!("attach"),
        }
    }
}

/// A logged-in user's capability: its commits carry the user and the shell's hash, it stays in
/// the home directory and under the user's storage limit, and only `login` may ask for one.
#[test]
fn a_login_service_derives_capabilities_that_act_for_a_user() {
    let mut h = Harness::new();
    h.mkdir(AUTHD, "home");
    h.mkdir(AUTHD, "home/carol");
    let ask = |h: &mut Harness, badge, uid| {
        let path = b"home/carol";
        let words = [
            path.len() as u64,
            RIGHT_WRITE | RIGHT_HISTORY,
            uid,
            32 << 10,
            0,
        ];
        h.call(badge, DERIVE_FOR, &[path, &[0x5e; 32]], &words)
    };
    let refused = |o: Outcome| match o {
        Outcome::Reply(m) => reply(&m).unwrap_err(),
        other => panic!("{other:?}"),
    };
    let o = ask(&mut h, ALICE, 1002);
    assert_eq!(refused(o), Status::NotPermitted);
    let o = ask(&mut h, AUTHD, 0);
    assert_eq!(refused(o), Status::BadRequest);
    // Not even through a capability derived from the login service's own.
    let own = h.derive(AUTHD, "", RIGHT_WRITE).unwrap();
    let o = ask(&mut h, own, 1002);
    assert_eq!(refused(o), Status::NotPermitted);

    let Outcome::Mint { badge: carol } = ask(&mut h, AUTHD, 1002) else {
        panic!("not minted")
    };
    let info = h.ok(carol, INFO, &[], &[]);
    assert_eq!((info.words[0], info.words[4]), (1002, 32 << 10));
    h.write(carol, "note", b"hello", REPLACE).unwrap();
    let log = h.log(carol, "note");
    assert_eq!((log[0].principal, log[0].program), (1002, [0x5e; 32]));
    assert_eq!(h.read(AUTHD, "home/carol/note").unwrap(), b"hello");
    assert_eq!(h.read(carol, "../x"), Err(Status::InvalidPath));
    let big = [7; 3000];
    h.ok(carol, BEGIN, &[], &[]);
    for i in 0..12u8 {
        let name = [b'a' + i];
        let mut data = big;
        data[0] = i;
        let path = core::str::from_utf8(&name).unwrap();
        h.write(carol, path, &data, REPLACE).unwrap();
    }
    assert_eq!(h.status(carol, COMMIT, &[], &[0]), Status::OverQuota);
    // Its own derived capabilities (the shell's programs) still act for the user.
    let sub = h.derive(carol, "", RIGHT_WRITE).unwrap();
    assert_eq!(h.ok(sub, INFO, &[], &[]).words[0], 1002);
    let o = ask(&mut h, carol, 1);
    assert_eq!(refused(o), Status::NotPermitted);
}

/// A capability granted for a while (P7.4): refused from its expiry on, with what was derived from
/// it and what it had staged, until the login service extends it.
#[test]
fn a_grant_expires_and_takes_what_was_derived_from_it_along() {
    let mut h = Harness::new();
    h.mkdir(AUTHD, "policy");
    let until = h.now as u64 + 10;
    let grant = |h: &mut Harness, until: u64| {
        let words = [6, RIGHT_WRITE | RIGHT_HISTORY, 1002, 0, until];
        match h.call(AUTHD, DERIVE_FOR, &[b"policy", &[0x5e; 32]], &words) {
            Outcome::Mint { badge } => badge,
            other => panic!("{other:?}"),
        }
    };
    let cap = grant(&mut h, until);
    assert!(h.v.expires(cap) && !h.v.expires(AUTHD));
    h.write(cap, "rules", b"one", REPLACE).unwrap();
    let sub = h.derive(cap, "", 0).unwrap();
    assert_eq!(h.read(sub, "rules").unwrap(), b"one");
    h.ok(cap, BEGIN, &[], &[]);
    h.write(cap, "rules", b"two", REPLACE).unwrap();

    h.now = until as i64 - 1; // The next request comes a second later.
    for badge in [cap, sub] {
        assert_eq!(h.status(badge, INFO, &[], &[]), Status::Expired);
        assert_eq!(h.read(badge, "rules"), Err(Status::Expired));
        assert_eq!(h.derive(badge, "", 0), Err(Status::Expired));
    }
    assert_eq!(h.status(cap, COMMIT, &[], &[0]), Status::Expired);
    assert_eq!(h.read(AUTHD, "policy/rules").unwrap(), b"one");

    // Only the login service moves the expiry, and only of a capability that has one.
    let later = h.now as u64 + 100;
    assert_eq!(
        h.status(ALICE, EXTEND, &[], &[cap, later]),
        Status::NotPermitted
    );
    h.ok(AUTHD, EXTEND, &[], &[cap, later]);
    h.write(cap, "rules", b"three", REPLACE).unwrap();
    // What was derived before keeps the old expiry, and the staged change is gone.
    assert_eq!(h.read(sub, "rules"), Err(Status::Expired));
    assert_eq!(h.status(cap, ABORT, &[], &[]), Status::NoTransaction);
    assert_eq!(
        h.status(cap, EXTEND, &[], &[cap, later + 1]),
        Status::NotPermitted
    );
    let lasting = grant(&mut h, 0);
    for (badge, status) in [
        (lasting, Status::BadRequest),
        (MINTED | 999, Status::UnknownCapability),
    ] {
        assert_eq!(h.status(AUTHD, EXTEND, &[], &[badge, later]), status);
    }
}

/// The P5.5 acceptance check: a file written by user A shows A's principal and the writing
/// program's hash in `log`, and a read-only capability refuses writes.
#[test]
fn commits_record_who_and_what_and_read_only_caps_refuse_writes() {
    let mut h = Harness::new();
    h.mkdir(ALICE, "home");
    h.mkdir(ALICE, "/home/a");
    h.write(ALICE, "home/a/note", b"hello", REPLACE).unwrap();
    let log = h.log(ALICE, "home/a/note");
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].principal, 1000);
    assert_eq!(log[0].program, [0xa1; 32]);
    assert_eq!(log[0].budget, 3);
    assert_eq!((log[0].kind, log[0].size), (1, 5));

    let ro = h.derive(ALICE, "home/a", 0).unwrap();
    assert_ne!(ro & MINTED, 0);
    assert_eq!(h.read(ro, "note").unwrap(), b"hello");
    assert_eq!(h.write(ro, "note", b"bye", REPLACE), Err(Status::ReadOnly));
    assert_eq!(h.status(ro, MKDIR, &[b"d"], &[1]), Status::ReadOnly);
    // Not even an empty commit: a read-only capability changes nothing in the history.
    assert_eq!(h.status(ro, BEGIN, &[], &[]), Status::ReadOnly);
    assert_eq!(h.status(ro, COMMIT, &[], &[0]), Status::ReadOnly);
    assert_eq!(
        h.derive(ro, "", RIGHT_WRITE),
        Err(Status::ReadOnly),
        "rights never grow"
    );
    assert_eq!(h.read(ALICE, "home/a/note").unwrap(), b"hello");
    let info = h.ok(ro, INFO, &[], &[]);
    assert_eq!(&info.words[..3], &[1000, 3, 0]);
}

#[test]
fn a_subtree_cap_reaches_only_below_its_directory() {
    let mut h = Harness::new();
    h.mkdir(ALICE, "a");
    h.mkdir(ALICE, "b");
    h.write(ALICE, "b/secret", b"s", REPLACE).unwrap();
    let a = h.derive(ALICE, "a", RIGHT_WRITE).unwrap();
    h.write(a, "/x", b"1", REPLACE).unwrap();
    assert_eq!(
        h.read(ALICE, "a/x").unwrap(),
        b"1",
        "/ is the capability's directory"
    );
    assert_eq!(h.read(a, "../b/secret"), Err(Status::InvalidPath));
    assert_eq!(h.read(a, "./x"), Err(Status::InvalidPath));
    assert_eq!(h.read(a, "b/secret"), Err(Status::NotFound));
    assert_eq!(
        h.status(a, REMOVE, &[b""], &[0]),
        Status::InvalidPath,
        "not its own root"
    );
    assert_eq!(h.status(a, MKDIR, &[b"/"], &[1]), Status::InvalidPath);
    assert_eq!(
        h.status(a, RENAME, &[b"", b"y"], &[0, 1]),
        Status::InvalidPath
    );
    assert_eq!(
        h.status(a, RENAME, &[b"x", b"/"], &[1, 1]),
        Status::InvalidPath
    );
    assert_eq!(h.write(a, "", b"f", REPLACE), Err(Status::InvalidPath));
    assert_eq!(h.write(a, "/", b"f", APPEND), Err(Status::InvalidPath));
    // A capability to a file, or to nothing, is refused.
    assert_eq!(h.derive(ALICE, "b/secret", 0), Err(Status::NotADirectory));
    assert_eq!(h.derive(ALICE, "c", 0), Err(Status::NotFound));
    // Deriving twice gives two capabilities, each with its own buffer and transaction.
    let again = h.derive(ALICE, "a", RIGHT_WRITE).unwrap();
    assert_ne!(again, a);
    h.ok(a, BEGIN, &[], &[]);
    assert_eq!(h.status(again, ABORT, &[], &[]), Status::NoTransaction);
    h.ok(a, ABORT, &[], &[]);
    // Writes through a derived capability keep the identity it came from.
    assert_eq!(h.log(ALICE, "a/x")[0].principal, 1000);
}

#[test]
fn unknown_badges_and_bad_requests_are_refused() {
    let mut h = Harness::new();
    assert_eq!(h.status(0, INFO, &[], &[]), Status::UnknownCapability);
    assert_eq!(h.status(8, INFO, &[], &[]), Status::UnknownCapability);
    assert_eq!(
        h.status(MINTED | 1, INFO, &[], &[]),
        Status::UnknownCapability
    );
    assert_eq!(h.status(ALICE, 99, &[], &[]), Status::BadRequest);
    assert_eq!(
        h.status(ALICE, STAT, &[], &[]),
        Status::BadRequest,
        "missing words"
    );
    assert_eq!(
        h.status(ALICE, STAT, &[], &[5000]),
        Status::BadRequest,
        "past the buffer"
    );
    assert_eq!(
        h.status(ALICE, STAT, &[&[0xff]], &[1]),
        Status::InvalidPath,
        "not UTF-8"
    );
    assert_eq!(
        h.status(ALICE, WRITE, &[b"f"], &[1, 0, 2]),
        Status::BadRequest,
        "mode"
    );
    assert_eq!(
        h.status(ALICE, DERIVE, &[], &[0, 4]),
        Status::BadRequest,
        "rights"
    );
    assert_eq!(h.call(ALICE, ATTACH, &[], &[]), Outcome::Attach);
    assert_eq!(
        h.status(MINTED, ATTACH, &[], &[]),
        Status::UnknownCapability
    );
}

#[test]
fn a_transaction_commits_everything_at_once_or_nothing() {
    let mut h = Harness::new();
    h.ok(ALICE, BEGIN, &[], &[]);
    assert_eq!(h.status(ALICE, BEGIN, &[], &[]), Status::TransactionOpen);
    h.mkdir(ALICE, "etc");
    h.write(ALICE, "etc/a", b"1", REPLACE).unwrap();
    h.write(ALICE, "etc/b", b"2", REPLACE).unwrap();
    assert_eq!(
        h.read(ALICE, "etc/a"),
        Err(Status::NotFound),
        "reads see the last commit"
    );
    let commits = h.log(ALICE, "").len();
    let m = h.ok(ALICE, COMMIT, &[b"setup"], &[5]);
    assert!(m.words[0] > 0, "new bytes");
    assert_eq!(
        h.log(ALICE, "").len(),
        commits + 1,
        "one commit for three changes"
    );
    assert_eq!(h.read(ALICE, "etc/b").unwrap(), b"2");
    assert_eq!(h.store_message(), "setup");

    // A transaction whose last change fails to apply leaves no trace.
    h.ok(ALICE, BEGIN, &[], &[]);
    h.write(ALICE, "etc/c", b"3", REPLACE).unwrap();
    h.ok(ALICE, REMOVE, &[b"nope"], &[4]);
    assert_eq!(h.status(ALICE, COMMIT, &[], &[0]), Status::NotFound);
    assert_eq!(h.read(ALICE, "etc/c"), Err(Status::NotFound));
    assert_eq!(h.status(ALICE, COMMIT, &[], &[0]), Status::NoTransaction);

    // Abort drops the staged changes.
    h.ok(ALICE, BEGIN, &[], &[]);
    h.write(ALICE, "etc/d", b"4", REPLACE).unwrap();
    h.ok(ALICE, ABORT, &[], &[]);
    assert_eq!(h.status(ALICE, ABORT, &[], &[]), Status::NoTransaction);
    assert_eq!(h.read(ALICE, "etc/d"), Err(Status::NotFound));
}

impl Harness {
    fn store_message(&mut self) -> String {
        self.v.store().head_commit().message.clone()
    }
}

#[test]
fn transactions_of_two_capabilities_do_not_see_each_other() {
    let mut h = Harness::new();
    h.ok(ALICE, BEGIN, &[], &[]);
    h.ok(BOB, BEGIN, &[], &[]);
    h.write(ALICE, "a", b"1", REPLACE).unwrap();
    h.write(BOB, "b", b"2", REPLACE).unwrap();
    h.ok(BOB, COMMIT, &[], &[0]);
    assert_eq!(h.read(BOB, "a"), Err(Status::NotFound));
    h.ok(ALICE, COMMIT, &[], &[0]);
    assert_eq!(
        h.read(BOB, "a").unwrap(),
        b"1",
        "applied on the newest head"
    );
    assert_eq!(h.read(ALICE, "b").unwrap(), b"2");
    for b in 0..MAX_TRANSACTIONS as u64 {
        let dir = std::format!("d{b}");
        h.mkdir(ALICE, &dir);
        let badge = h.derive(ALICE, &dir, RIGHT_WRITE).unwrap();
        h.ok(badge, BEGIN, &[], &[]);
    }
    assert_eq!(h.status(ALICE, BEGIN, &[], &[]), Status::Busy);
}

#[test]
fn appends_extend_the_file_as_the_transaction_left_it() {
    let mut h = Harness::new();
    h.write(ALICE, "f", b"ab", REPLACE).unwrap();
    h.write(ALICE, "f", b"cd", APPEND).unwrap();
    assert_eq!(
        h.read(ALICE, "f").unwrap(),
        b"abcd",
        "outside a transaction"
    );
    h.write(ALICE, "new", b"x", APPEND).unwrap();
    assert_eq!(h.read(ALICE, "new").unwrap(), b"x", "created if missing");

    h.ok(ALICE, BEGIN, &[], &[]);
    h.write(ALICE, "f", b"ef", APPEND).unwrap();
    h.write(ALICE, "g", b"1", REPLACE).unwrap();
    h.write(ALICE, "f", b"gh", APPEND).unwrap();
    h.ok(ALICE, RENAME, &[b"g", b"h"], &[1, 1]);
    h.write(ALICE, "h", b"2", APPEND).unwrap();
    h.write(ALICE, "g", b"3", APPEND).unwrap();
    h.ok(ALICE, COMMIT, &[], &[0]);
    assert_eq!(h.read(ALICE, "f").unwrap(), b"abcdefgh");
    assert_eq!(
        h.read(ALICE, "h").unwrap(),
        b"12",
        "appends follow the staged changes"
    );
    assert_eq!(h.read(ALICE, "g").unwrap(), b"3");

    // An append applies to the file as the newest commit left it: another capability's
    // append committed meanwhile is kept.
    h.ok(ALICE, BEGIN, &[], &[]);
    h.write(ALICE, "f", b"-alice", APPEND).unwrap();
    h.write(BOB, "f", b"-bob", APPEND).unwrap();
    h.ok(ALICE, COMMIT, &[], &[0]);
    assert_eq!(h.read(ALICE, "f").unwrap(), b"abcdefgh-bob-alice");

    // Large files go in pieces, staged within the transaction limit.
    h.ok(ALICE, BEGIN, &[], &[]);
    let chunk = [7u8; 4000];
    let mut expected = Vec::new();
    for _ in 0..20 {
        h.write(ALICE, "big", &chunk, APPEND).unwrap();
        expected.extend_from_slice(&chunk);
    }
    h.ok(ALICE, COMMIT, &[], &[0]);
    assert_eq!(h.read(ALICE, "big").unwrap(), expected);
}

#[test]
fn a_transaction_cannot_stage_more_changes_than_its_limit() {
    let mut h = Harness::new();
    h.ok(ALICE, BEGIN, &[], &[]);
    for _ in 0..MAX_STAGED_OPS {
        h.mkdir(ALICE, "d");
    }
    assert_eq!(h.status(ALICE, MKDIR, &[b"d"], &[1]), Status::TooLarge);
    h.ok(ALICE, ABORT, &[], &[]);
}

#[test]
fn a_transaction_cannot_stage_more_than_its_limit() {
    let mut h = Harness::new();
    h.ok(ALICE, BEGIN, &[], &[]);
    let chunk = [1u8; 4000];
    let mut result = Ok(());
    for _ in 0..(MAX_STAGED_BYTES / chunk.len() + 1) {
        result = h.write(ALICE, "f", &chunk, APPEND);
        if result.is_err() {
            break;
        }
    }
    assert_eq!(result, Err(Status::TooLarge));
}

#[test]
fn storage_is_charged_to_the_principal_and_limited() {
    let mut h = Harness::new();
    h.write(BOB, "small", &[1; 1000], REPLACE).unwrap();
    let after_small = h.v.charged(1001);
    assert!(after_small >= 1000, "{after_small}");
    assert_eq!(h.v.charged(1000), 0, "nothing charged to alice");
    let big = vec![2u8; 4000];
    let mut result = Ok(());
    for i in 0..40 {
        // Different contents each time, so nothing deduplicates.
        let mut data = big.clone();
        data[0] = i as u8;
        result = h.write(BOB, &std::format!("f{i}"), &data, REPLACE);
        if result.is_err() {
            break;
        }
    }
    assert_eq!(result, Err(Status::OverQuota));
    assert!(h.v.charged(1001) <= 64 << 10, "{}", h.v.charged(1001));
    // Alice has no limit.
    for i in 0..40 {
        let mut data = big.clone();
        data[0] = i as u8;
        h.write(ALICE, &std::format!("a{i}"), &data, REPLACE)
            .unwrap();
    }
    // Small payloads count as the blocks they take, not their length.
    h.ok(BOB, BEGIN, &[], &[]);
    for i in 0..128u8 {
        h.write(BOB, &std::format!("tiny{i}"), &[i], REPLACE)
            .unwrap();
    }
    assert_eq!(h.status(BOB, COMMIT, &[], &[0]), Status::OverQuota);
    let info = h.ok(BOB, INFO, &[], &[]);
    assert_eq!(info.words[3], h.v.charged(1001));
    assert_eq!(info.words[4], 64 << 10);
}

#[test]
fn charges_are_recounted_from_history_when_reopened() {
    let mut h = Harness::new();
    h.write(BOB, "f", &[3; 3000], REPLACE).unwrap();
    h.write(ALICE, "g", &[4; 3500], REPLACE).unwrap();
    let (bob, alice) = (h.v.charged(1001), h.v.charged(1000));
    let dev = Store::open(h.v.store.into_device()).unwrap();
    let v = Vstore::new(dev, 2, 3_000).unwrap();
    assert_eq!((v.charged(1001), v.charged(1000)), (bob, alice));
}

#[test]
fn minted_badges_carry_the_run_and_stay_apart_from_svcmgrs() {
    let mut h = Harness::new();
    let a = h.derive(ALICE, "", 0).unwrap();
    assert_eq!(a, MINTED | (1 << 32) | 1);
    h.v.forget(a);
    assert_eq!(h.status(a, INFO, &[], &[]), Status::UnknownCapability);
    let store = Store::open(h.v.store.into_device()).unwrap();
    let mut v = Vstore::new(store, 2, 3_000).unwrap();
    let mut buf = [0u8; BUFFER_BYTES];
    let m = message(DERIVE, &[0, 0]);
    let second = v.handle(ALICE, &identity, &m, &mut buf, 3_001);
    assert_eq!(
        second,
        Outcome::Mint {
            badge: MINTED | (2 << 32) | 1
        },
        "a later run never reuses an earlier run's badges"
    );
}

#[test]
fn listings_and_logs_come_in_buffer_sized_pages() {
    let mut h = Harness::new();
    h.mkdir(ALICE, "d");
    h.ok(ALICE, BEGIN, &[], &[]);
    let names: Vec<String> = (0..200).map(|i| std::format!("file-{i:03}")).collect();
    for n in &names {
        h.write(ALICE, &std::format!("d/{n}"), n.as_bytes(), REPLACE)
            .unwrap();
    }
    h.ok(ALICE, COMMIT, &[], &[0]);
    let mut seen = Vec::new();
    loop {
        let m = h.ok(ALICE, LIST, &[b"d"], &[1, seen.len() as u64]);
        assert_eq!(m.words[1], 200);
        let records = ListRecord::decode_all(&h.buf, m.words[0] as usize).unwrap();
        assert!(!records.is_empty());
        seen.extend(records);
        if seen.len() == 200 {
            break;
        }
    }
    assert!(seen.iter().map(|r| &r.name).eq(names.iter()));
    assert!(
        seen.iter()
            .all(|r| r.kind == EntryKind::File && r.size == 8)
    );

    for i in 0..50 {
        h.write(ALICE, "f", &[i], REPLACE).unwrap();
    }
    let first = h.ok(ALICE, LOG, &[b"f"], &[1, 0]);
    let per = (BUFFER_BYTES / LOG_RECORD_BYTES) as u64;
    assert_eq!((first.words[0], first.words[1]), (per, 1));
    let rest = h.ok(ALICE, LOG, &[b"f"], &[1, per]);
    assert_eq!((rest.words[0], rest.words[1]), (50 - per, 0));
    let stat = h.ok(ALICE, STAT, &[b"d"], &[1]);
    assert_eq!(stat.words[0], 2);
}

#[test]
fn reading_in_pieces_follows_new_commits() {
    let mut h = Harness::new();
    let data: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
    h.ok(ALICE, BEGIN, &[], &[]);
    h.write(ALICE, "f", &data[..4000], REPLACE).unwrap();
    h.write(ALICE, "f", &data[4000..8000], APPEND).unwrap();
    h.write(ALICE, "f", &data[8000..], APPEND).unwrap();
    h.ok(ALICE, COMMIT, &[], &[0]);
    assert_eq!(h.read(ALICE, "f").unwrap(), data);
    h.write(ALICE, "f", b"new", REPLACE).unwrap();
    assert_eq!(
        h.read(ALICE, "f").unwrap(),
        b"new",
        "the cache follows the head"
    );
    let past = h.ok(ALICE, READ, &[b"f"], &[1, 100]);
    assert_eq!(
        (past.words[0], past.words[1]),
        (0, 3),
        "past the end reads nothing"
    );
}

#[test]
fn removing_or_renaming_a_directory_revokes_its_capabilities() {
    let mut h = Harness::new();
    h.mkdir(ALICE, "public");
    h.mkdir(ALICE, "private");
    h.write(ALICE, "private/secret", b"s", REPLACE).unwrap();
    let public = h.derive(ALICE, "public", RIGHT_WRITE).unwrap();
    h.mkdir(public, "sub");
    let sub = h.derive(public, "sub", 0).unwrap();
    h.ok(public, BEGIN, &[], &[]);
    h.ok(ALICE, RENAME, &[b"public", b"old"], &[6, 3]);
    h.ok(ALICE, RENAME, &[b"private", b"public"], &[7, 6]);
    assert_eq!(h.read(public, "secret"), Err(Status::UnknownCapability));
    assert_eq!(
        h.status(sub, INFO, &[], &[]),
        Status::UnknownCapability,
        "below it too"
    );
    assert_eq!(
        h.status(public, COMMIT, &[], &[0]),
        Status::UnknownCapability
    );
    // A capability for the directory now at that path is a new grant, with a new badge.
    let again = h.derive(ALICE, "public", RIGHT_WRITE).unwrap();
    assert_ne!(again, public);
    assert_eq!(h.read(again, "secret").unwrap(), b"s");
    // Changes below a capability's directory leave it alone.
    h.ok(ALICE, REMOVE, &[b"public/secret"], &[13]);
    h.ok(again, INFO, &[], &[]);
    h.ok(ALICE, REMOVE, &[b"public"], &[6]);
    assert_eq!(h.status(again, INFO, &[], &[]), Status::UnknownCapability);
}

#[test]
fn transactions_of_ended_runs_give_their_places_up() {
    let mut h = Harness::new();
    let alive = std::cell::Cell::new(true);
    // Badge 100 + i is the run of service i, alive while `alive` holds for i > 0.
    let ids = |badge: u64| {
        let i = badge.checked_sub(100)?;
        (i < 20 && (i == 0 || alive.get())).then(|| Identity {
            badge,
            ..identity(ALICE).unwrap()
        })
    };
    let mut buf = [0u8; BUFFER_BYTES];
    let mut send = |badge: u64, label: u64| match h.v.handle(
        badge,
        &ids,
        &message(label, &[]),
        &mut buf,
        5_000,
    ) {
        Outcome::Reply(m) => reply(&m),
        other => panic!("{other:?}"),
    };
    for i in 1..=MAX_TRANSACTIONS as u64 {
        send(100 + i, BEGIN).unwrap();
    }
    assert_eq!(send(100, BEGIN), Err(Status::Busy));
    alive.set(false);
    send(100, BEGIN).unwrap();
}

#[test]
fn a_principal_at_its_limit_gets_room_back_once_old_versions_expire() {
    let mut h = Harness::new();
    let mut result = Ok(());
    for i in 0..40u8 {
        // One file rewritten: every old version is kept only by retention.
        result = h.write(BOB, "f", &[i; 4000], REPLACE);
        if result.is_err() {
            break;
        }
    }
    assert_eq!(result, Err(Status::OverQuota));
    let full = h.v.charged(1001);
    // Past retention, with no other writer to trigger a collection: the refused commit
    // collects first and then fits.
    h.now += 91 * 24 * 3600;
    h.write(BOB, "f", &[0xee; 4000], REPLACE).unwrap();
    assert!(h.v.charged(1001) < full, "{} vs {full}", h.v.charged(1001));
    assert_eq!(h.read(BOB, "f").unwrap(), [0xee; 4000]);
}

#[test]
fn a_capability_logs_nothing_from_before_it_was_minted() {
    let mut h = Harness::new();
    h.mkdir(ALICE, "public");
    h.write(ALICE, "public/secret", b"old contents", REPLACE)
        .unwrap();
    // The directory is renamed away and replaced (in one commit, so the path never lapses).
    h.ok(ALICE, BEGIN, &[], &[]);
    h.ok(ALICE, RENAME, &[b"public", b"old"], &[6, 3]);
    h.mkdir(ALICE, "public");
    h.ok(ALICE, COMMIT, &[], &[0]);
    let public = h.derive(ALICE, "public", RIGHT_WRITE).unwrap();
    assert!(h.log(public, "secret").is_empty());
    assert!(h.log(public, "").is_empty());
    // What happens after it was granted shows.
    h.write(public, "secret", b"new", REPLACE).unwrap();
    assert_eq!(h.log(public, "secret").len(), 1);
    // A capability derived from it starts no earlier.
    let sub = h.derive(public, "", 0).unwrap();
    assert!(h.log(sub, "secret").is_empty());
    // The volume's own capability still sees the whole history of the path.
    assert_eq!(h.log(ALICE, "public/secret").len(), 3);
}

#[test]
fn renaming_a_directory_to_itself_revokes_nothing() {
    let mut h = Harness::new();
    h.mkdir(ALICE, "a");
    let a = h.derive(ALICE, "a", RIGHT_WRITE).unwrap();
    h.ok(ALICE, RENAME, &[b"a", b"a"], &[1, 1]);
    h.ok(a, INFO, &[], &[]);
}

#[test]
fn revoked_capabilities_still_count_against_the_mint_limit() {
    // Room for the history of 1 500 commits.
    let mut h = Harness::with_blocks(16 * 1024);
    for _ in 0..MAX_MINTED {
        h.mkdir(ALICE, "d");
        h.derive(ALICE, "d", 0).unwrap();
        h.ok(ALICE, REMOVE, &[b"d"], &[1]);
    }
    h.mkdir(ALICE, "d");
    assert_eq!(h.derive(ALICE, "d", 0), Err(Status::Busy));
}

#[test]
fn the_storage_limit_is_held_exactly() {
    let mut h = Harness::new();
    // A transaction that fits under 64 KiB commits, whatever its shape.
    h.ok(BOB, BEGIN, &[], &[]);
    h.write(BOB, "f", &[1; 4000], REPLACE).unwrap();
    h.write(BOB, "f", &[2; 4000], APPEND).unwrap();
    h.ok(BOB, COMMIT, &[], &[0]);
    // Filling up stops just short of the limit, never past it.
    let mut i = 0u32;
    while h
        .write(BOB, &std::format!("g{i}"), &i.to_le_bytes(), REPLACE)
        .is_ok()
    {
        i += 1;
    }
    let charged = h.v.charged(1001);
    assert!(charged <= 64 << 10, "{charged}");
    assert!(
        charged > (64 << 10) - 4 * 4096,
        "{charged}: refused with room left"
    );
}

#[test]
fn the_startup_line_names_the_top_of_the_volume() {
    let names = |n: &[&str]| n.iter().map(|s| String::from(*s)).collect::<Vec<_>>();
    assert_eq!(describe_top(names(&[])), "nothing");
    assert_eq!(describe_top(names(&["system", "home"])), "home, system");
    let many: Vec<String> = (0..10).map(|i| std::format!("d{i}")).collect();
    assert_eq!(describe_top(many), "d0, d1, d2, d3, d4, d5, d6, d7, …");
}

/// The P6.6 acceptance check at the protocol level: write, overwrite, restore to before the
/// overwrite; the content comes back and `log` shows three commits.
#[test]
fn restore_before_a_time_brings_the_old_content_back_as_a_new_commit() {
    let mut h = Harness::new();
    h.write(ALICE, "notes", b"first", REPLACE).unwrap();
    let first = h.now;
    h.now += 100;
    h.write(ALICE, "notes", b"second", REPLACE).unwrap();
    let words = [5, At::Before as u64, first as u64];
    h.ok(ALICE, RESTORE, &[b"notes"], &words);
    assert_eq!(h.read(ALICE, "notes").unwrap(), b"first");
    let log = h.log(ALICE, "notes");
    assert_eq!(log.len(), 3);
    // Every version is still readable by its commit, and by time.
    assert_eq!(
        h.read_at(ALICE, "notes", At::Commit, &log[1].commit, 0)
            .unwrap(),
        b"second"
    );
    assert_eq!(
        h.read_at(ALICE, "notes", At::Before, &[], first as u64)
            .unwrap(),
        b"first"
    );
    // `At::Ago` counts back from the request's time (each call is a second later).
    let ago = (h.now + 1 - first) as u64;
    assert_eq!(
        h.read_at(ALICE, "notes", At::Ago, &[], ago).unwrap(),
        b"first"
    );
    let words = [5, At::Commit as u64];
    h.ok(
        ALICE,
        STAT_AT,
        &[b"notes", &log[1].commit],
        &words[..2].iter().copied().chain([0]).collect::<Vec<_>>(),
    );
    // Before the file existed there is nothing to read.
    assert_eq!(
        h.read_at(ALICE, "notes", At::Before, &[], 1_500),
        Err(Status::NotFound)
    );
    assert_eq!(
        h.status(ALICE, RESTORE, &[b"notes"], &[5, 9, 0]),
        Status::BadRequest
    );
}

#[test]
fn undo_reverts_the_newest_change_and_undoing_twice_puts_it_back() {
    let mut h = Harness::new();
    h.write(ALICE, "f", b"one", REPLACE).unwrap();
    h.write(ALICE, "f", b"two", REPLACE).unwrap();
    h.undo(ALICE, "f").unwrap();
    assert_eq!(h.read(ALICE, "f").unwrap(), b"one");
    h.undo(ALICE, "f").unwrap();
    assert_eq!(h.read(ALICE, "f").unwrap(), b"two");
    // Undoing a creation removes the file again.
    h.write(ALICE, "new", b"x", REPLACE).unwrap();
    h.undo(ALICE, "new").unwrap();
    assert_eq!(h.read(ALICE, "new"), Err(Status::NotFound));
    // A read-only capability may look back but not undo; nothing to undo is NotFound.
    let ro = h.derive(ALICE, "", RIGHT_HISTORY).unwrap();
    assert_eq!(h.undo(ro, "f"), Err(Status::ReadOnly));
    assert_eq!(h.undo(ALICE, "never"), Err(Status::NotFound));
    // In a transaction, the undo is staged like any change.
    h.ok(ALICE, BEGIN, &[], &[]);
    h.undo(ALICE, "f").unwrap();
    assert_eq!(h.read(ALICE, "f").unwrap(), b"two");
    h.ok(ALICE, COMMIT, &[], &[0]);
    assert_eq!(h.read(ALICE, "f").unwrap(), b"one");
}

#[test]
fn a_capability_reaches_history_only_from_when_it_was_granted() {
    let mut h = Harness::new();
    h.mkdir(ALICE, "d");
    h.write(ALICE, "d/f", b"old", REPLACE).unwrap();
    let old = h.log(ALICE, "d/f")[0].commit;
    h.now += 10;
    let d = h.derive(ALICE, "d", RIGHT_WRITE).unwrap();
    // The state when it was granted is in reach (it could read that then), older commits not.
    assert_eq!(h.read_at(d, "f", At::Commit, &old, 0).unwrap(), b"old");
    h.write(ALICE, "d/f", b"older still", REPLACE).unwrap();
    h.write(d, "f", b"new", REPLACE).unwrap();
    let words = [1, At::Before as u64, 1_000];
    assert_eq!(h.status(d, RESTORE, &[b"f"], &words), Status::NotFound);
    // Undo stops at the floor: undoing its own change is fine, the one before it is out of reach.
    h.undo(d, "f").unwrap();
    assert_eq!(h.read(d, "f").unwrap(), b"older still");
    // RIGHT_HISTORY keeps the parent's reach: the root's is the whole history.
    let full = h.derive(ALICE, "d", RIGHT_WRITE | RIGHT_HISTORY).unwrap();
    assert_eq!(h.log(full, "f").len(), 4);
    assert_eq!(h.log(d, "f").len(), 3);
    // ...but never more than the parent's.
    let sub = h.derive(d, "", RIGHT_HISTORY).unwrap();
    assert_eq!(h.log(sub, "f").len(), 3);
    // A capability cannot restore its own directory.
    assert_eq!(
        h.status(d, RESTORE, &[b""], &[0, At::Commit as u64, 0]),
        Status::InvalidPath
    );
}

#[test]
fn restoring_a_directory_revokes_capabilities_below_it() {
    let mut h = Harness::new();
    h.mkdir(ALICE, "d");
    h.mkdir(ALICE, "d/e");
    let e = h.derive(ALICE, "d/e", RIGHT_WRITE).unwrap();
    h.write(ALICE, "d/e/x", b"x", REPLACE).unwrap();
    h.undo(ALICE, "d").unwrap();
    assert_eq!(h.status(e, INFO, &[], &[]), Status::UnknownCapability);
}

#[test]
fn snapshots_need_the_whole_volume_and_list_in_pages() {
    let mut h = Harness::new();
    h.write(ALICE, "f", b"v1", REPLACE).unwrap();
    h.ok(ALICE, SNAPSHOT, &[b"keep"], &[4, SNAPSHOT_TAKE]);
    assert_eq!(
        h.status(ALICE, SNAPSHOT, &[b"keep"], &[4, SNAPSHOT_TAKE]),
        Status::AlreadyExists
    );
    let m = h.ok(ALICE, SNAPSHOTS, &[], &[0]);
    assert_eq!((m.words[0], m.words[1]), (1, 1));
    let list = SnapshotRecord::decode_all(&h.buf, 1).unwrap();
    assert_eq!(list[0].name, "keep");
    assert_eq!(list[0].commit, h.log(ALICE, "f")[0].commit);
    // The snapshot's commit can be read by its ID.
    let id = list[0].commit;
    h.write(ALICE, "f", b"v2", REPLACE).unwrap();
    assert_eq!(h.read_at(ALICE, "f", At::Commit, &id, 0).unwrap(), b"v1");
    // A subtree capability, or one without the whole history, may not take or list them.
    h.mkdir(ALICE, "d");
    let d = h.derive(ALICE, "d", RIGHT_WRITE | RIGHT_HISTORY).unwrap();
    assert_eq!(h.status(d, SNAPSHOTS, &[], &[0]), Status::NotPermitted);
    let floored = h.derive(ALICE, "", RIGHT_WRITE).unwrap();
    assert_eq!(
        h.status(floored, SNAPSHOT, &[b"x"], &[1, SNAPSHOT_TAKE]),
        Status::NotPermitted
    );
    let ro = h.derive(ALICE, "", RIGHT_HISTORY).unwrap();
    assert_eq!(
        h.status(ro, SNAPSHOT, &[b"x"], &[1, SNAPSHOT_TAKE]),
        Status::ReadOnly
    );
    h.ok(ALICE, SNAPSHOT, &[b"keep"], &[4, SNAPSHOT_DELETE]);
    assert_eq!(
        h.status(ALICE, SNAPSHOT, &[b"keep"], &[4, SNAPSHOT_DELETE]),
        Status::NotFound
    );
    assert_eq!(h.ok(ALICE, SNAPSHOTS, &[], &[0]).words[1], 0);
}

#[test]
fn snapshot_records_round_trip() {
    let a = SnapshotRecord {
        commit: [3; 32],
        time: -5,
        name: String::from("before-upgrade"),
    };
    let b = SnapshotRecord {
        commit: [4; 32],
        time: 9,
        name: String::from("x"),
    };
    let mut out = Vec::new();
    assert!(a.encode(&mut out, BUFFER_BYTES) && b.encode(&mut out, BUFFER_BYTES));
    assert_eq!(
        SnapshotRecord::decode_all(&out, 2),
        Some(vec![a.clone(), b])
    );
    let room = out.len() + 10;
    assert!(!a.encode(&mut out, room));
    assert_eq!(SnapshotRecord::decode_all(&out[..10], 1), None);
    assert_eq!(At::from_raw(2), Some(At::Ago));
    assert_eq!(At::from_raw(3), None);
    assert_eq!(Status::from_raw(18), Some(Status::NotPermitted));
}
