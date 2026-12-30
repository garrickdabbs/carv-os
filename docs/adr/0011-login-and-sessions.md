# ADR-0011: Login, user sessions and acting for a user in vstore (P7.2)

**Status:** Proposed

## Context

PLAN §3.3 A says that login is `authd` checking a password and then spawning the user's shell with
that user's bundle: home capability, console, budget slice, and a badge equal to the uid. P7.2 has
to say who owns the console, what exactly is in the bundle, how `vstore` learns which user a shell
acts for, and what happens after repeated failures. Four facts shape that:

1. `vstore` takes the principal of a commit from the table `svcmgr` writes at start (ADR-0009).
   A user's session starts later, and `svcmgr` knows nothing of it.
2. A service badge is minted by whoever holds an unbadged endpoint. `authd` holds badged ones.
3. ABI v1 has no method to delete a single capability from a CSpace.
4. `cons` gives input to whichever client reads, so two readers would share a line.

## Decision

- **`authd` owns the console between sessions.** It asks for a name (echoed) and a password (not
  echoed), starts the shell, and does not read again until the shell's thread is dead. Input typed
  ahead of the shell in the same read is dropped.
- **What a session gets**, and nothing else: the console, `time`, a `vstore` capability for the
  user's home directory, and `svc` if the user is in the group `admin`. The shell runs on a child
  budget with the memory and CPU limits of the user's record. The user's `/` is their home; not
  even an admin's shell can reach `/system/users`, because no capability for it is handed out.
- **The session record** (`name`, `groups`, the names of the capabilities passed) is one read-only
  page `authd` maps into the shell. It is a label for display. `whoami` takes the uid from
  `vstore`'s `INFO`, which is the identity that commits are recorded under.
- **`DERIVE_FOR` (vstore request 22)** is `DERIVE` with an identity: principal, storage limit and
  program hash. The capability it mints acts for that user, so commits name the uid and the BLAKE3
  hash of `sh`, and their bytes count against the user's storage limit. Only a service whose
  `svcmgr.conf` line has the new flag `login` may use it, only on the root capability `svcmgr` gave
  it (never on a minted one), and never for principal 0, the system. The flag travels in four
  bytes of the identity table that were unused.
- **Lockout:** five wrong passwords in a row lock a name for 60 seconds, counted on `timed`'s
  uptime so changing the date does not help. While locked, the password is not even checked,
  and after a lock each further failure locks the name again at once, until a login succeeds.
  Unknown names lock the same way and cost the same hashing work, so neither the answer nor the
  time taken says whether an account exists. At most 64 unknown names are remembered; accounts are
  never pushed out by them. Without `timed` there is no login.
- **Home capabilities are kept** per uid and storage limit for the next login, because of fact 3.
- **A password file and a shell cannot share an archive.** `authd` maps its archive into every
  session, so it refuses to run with both `admin-password` and `sh`.

## Alternatives considered

- **`login` as a program started by `cons`** would need the right to read password hashes and to
  start sessions, which is everything `authd` has, in a second process.
- **Letting `authd` mint `vstore` badges itself** needs the unbadged endpoint, and `vstore` would
  have to believe an identity table that `authd` writes: more trust for the same result.
- **`svcmgr` starting the shell** would keep one place that writes identities, but makes `svcmgr`
  a user manager with a request that starts programs for anyone who can call it.
- **Giving admins the volume root** is the "root bypass" PLAN rules out. P7.3 commands and P7.4
  `grant` ask `authd` instead.
- **A lockout stored on disk** survives a restart, but lets anyone at the console write to the
  volume, and turns a power cut into a longer lock. The 60 seconds are lost on a reboot.

## Consequences

- No kernel, ABI or on-disk format change. `svcmgr` may now use 224 MiB instead of 160 MiB, for a
  48 MiB session next to `authd`'s own copy of the programs and its hashing.
- `authd` is trusted to name any user to `vstore`. It could already rewrite every account.
- The `svc`, `time` and console capabilities still carry `authd`'s badge, so those services see
  `authd` rather than the user. Only `vstore` records who did something, so only it needs the uid.
- `log` in a session shows the user's own files; snapshots need the volume root and are not
  available there.
- `logout` and changing passwords are P7.3; until then a session ends when its shell does.
- Anyone at the console can lock a name for a minute at a time, `admin` included.
