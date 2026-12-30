# ADR-0010: User accounts in vstore, Argon2id hashes and first-boot setup (P7.1)

**Status:** Proposed

## Context

PLAN §3.3 A makes a user a principal: `{uid, name, argon2id hash, home, default budget, groups}`,
stored in `vstore` under `/system/users` and looked after by `authd`. P7.1 has to fix the record
format, the hash cost, how uids are given out, and where the first password comes from. Three
facts shape that:

1. A page mapped into a process costs its budget 16 KiB, four times its size, and all services
   share the 160 MiB `init` gives `svcmgr`. Argon2id is memory-hard on purpose.
2. Every commit names its principal by uid, for as long as history is kept.
3. PLAN says the password comes "from the kernel cmdline in test builds, prompt otherwise". ABI v1
   has no way for user space to read the kernel command line, and the kernel prints it on the
   console at boot.

## Decision

- **One file per user**, `/system/users/<name>`: a `carv-value` record `{name, uid, groups, home,
  memory, cpu, storage, password}` in its strict CBOR, where `password` is `{algorithm,
  memory_kib, passes, lanes, salt, hash}`. The name in the record must match the file's, so a
  record copied over another user's is refused. Names are 1 to 32 lower-case letters, digits, `-`
  and `_`, starting with a letter: always one plain path component.
- **One transaction per change.** First-boot setup commits the directory, the admin's record, the
  uid counter and `/home/admin` together, so there is never half an account, and
  `log system/users` is the audit trail.
- **Uids are never reused.** 0 is the system, 1 is `admin`, others count up from 1000 through
  `/system/users/.next-uid`. Taking the highest uid plus one would hand a deleted user's
  commits to the next user added.
- **Argon2id, 7 MiB, 5 passes, 1 lane**, 16 random bytes of salt from `randd`, 32 bytes of hash,
  through the RustCrypto `argon2` crate. It is the OWASP-recommended setting that uses the least
  memory (28 MiB of budget). The cost is stored with each hash, so it can be raised for new
  passwords without breaking old ones. A stored cost above 64 MiB, 16 passes or 4 lanes is refused
  as damage.
- **Passwords** need 8 characters and have at most 128 bytes, with no other rules (NIST
  SP 800-63B). They are read from raw console input, never echoed, and cleared from `authd`'s
  memory after use.
- **Setup runs only when `/system/users` does not exist.** An empty or damaged directory is an
  error, not a reason to offer a new admin password to whoever is at the console.
- **The test password is an initrd file**, not a kernel command line word: `authd` with
  `programs=admin-password` reads it from the archive `svcmgr` maps. `xtask` adds that file only
  to images whose `svcmgr.conf` names it, which only the `users` smoke scenario's does.

## Alternatives considered

- **PHC strings** (`$argon2id$v=19$…`) are the usual form, but would be a second format to parse
  beside the CBOR the rest of the record needs, and the shell could not show their fields.
- **A single users file** makes every change rewrite every account, and `log` could not show one
  user's history.
- **The kernel command line** would need an ABI addition to carry it to `authd`, and would print
  the password in every boot log.
- **19 MiB and 2 passes**, OWASP's other common setting, costs 76 MiB of budget, about half of
  what all services share.

## Consequences

- No kernel, ABI or `vstore` format change.
- Until login gives each user a capability for their own home only (P7.2), any service with
  `uses=vstore` can read `/system/users`, hashes included. In particular `run --shell` still gives
  its shell the whole volume.
- `authd` has nothing to serve yet, so it ends after setup, which gives its memory back. P7.2 keeps
  it running for login and puts it in the images people use.
- Anyone who can replace the disk or the image can reset the accounts: there is no disk
  encryption or secure boot.
