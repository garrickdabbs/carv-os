# ADR-0013: Time-limited grants under a policy file (P7.4)

**Status:** Proposed

## Context

A session reaches the user's home and nothing else (ADR-0011), administrators included. P7.4 adds
`grant`, which gets a user another directory for a while if a policy in `/system/policy` allows
it, and leaves a record in history. This needs a way for access to end, a form for the policy, a
way to change the policy without a user who may do everything, and a way for the shell to use a
directory outside the home it calls `/`.

## Decision

- **`vstore` enforces the expiry.** `DERIVE_FOR`, which only `authd` may use, takes a time from which
  `vstore` refuses the capability with `Expired`. Whatever is derived from it inherits the time,
  so a copy passed to a program ends as well, and a transaction still open when the time comes is
  dropped. Nobody has to give anything back.
- **`authd` can move that time (`EXTEND`).** ABI v1 cannot delete a single capability, so a new one
  for each `grant` would use up slots for good. `authd` keeps one per user, directory and access and
  extends it. Only the login service may do this, only for a capability made with an expiry.
- **The policy is the file `rules` in the directory `/system/policy`**, because `vstore` capabilities
  name directories. Each line reads `allow <user|@group> <directory> <read|write> <time>`.
  `authd` reads the file and the user's groups anew for each request. One line it cannot
  read puts the whole file out of force, and `authd` says which line it is.
- **Two built-in rules always hold**: the group `admin` may ask for `/system/policy` (write, 10
  minutes) and `/system/grants` (read, 10 minutes). Without them nobody could write the first policy
  or repair a broken one. An administrator has to ask like anybody else, for a limited
  time, and it is recorded.
- **Some things no rule can allow**: `/system/users` and what is above or below it, and writing to
  `/system/grants` or above it.
- **A rule covers exactly the directory it names.** Asking for one above or below it is refused,
  although the capability reaches everything below. `write` includes `read`. The time
  asked for is cut to what the rule allows; without one it is 5 minutes or the rule's time if that is
  shorter.
- **A granted capability acts for the user**: commits through it name them, and count towards their
  storage limit.
- **The record comes first.** Before it hands anything over, `authd` commits
  `/system/grants/<user>`: who, what, which access and until when. If that fails, so does the grant.
  `log` on that file shows every earlier grant.
- **In the shell a grant takes its place at its own path.** After `grant /system/policy write`,
  `cd /system/policy` works, and programs started there get a capability derived from the grant.
  It hides a directory of the same path in the user's home. `authd` attaches the
  capability to its reply; the shell never names it.

## Alternatives considered

- **The shell or `authd` drops the capability when the time is up.** The holder would have to
  cooperate, or `authd` would have to revoke through a kernel call for every copy at the right moment.
  With `vstore` checking, there is nothing to miss.
- **A capability on the single file `/system/policy`** needs a new kind of `vstore` capability.
- **Letting administrators write the policy at any time** makes every program they run able to
  change it.
- **Skipping only the wrong line** of a policy leaves a file that means something other than what its
  author wrote.
- **Asking for the password again, as `sudo` does**, can be added to `authd` without changing any of
  this.

## Consequences

- No kernel, ABI or on-disk format change. The `vstore` protocol gains `EXTEND`, the status `Expired`,
  a fifth word in `DERIVE_FOR` and a word in its reply.
- **Whoever may write `/system/policy` can allow themselves anything a rule can allow.** Giving that to
  a user makes them an administrator in effect, except for the accounts.
- Removing a rule stops the next `grant`. One already given runs until its time is over.
- Expiry follows the wall clock. If the machine's clock is set back, a grant lasts longer.
- `authd` makes at most 64 such capabilities per run (user, directory and access together);
  extending one does not count. After that it refuses new ones until it restarts, so that logins
  still have room.
- Each `grant` is a commit by the system, so a user who may ask for something can add
  small commits as often as they like. They age out like all history.
- `/home/<name>.<uid>`, where `userdel` leaves a user's files, can now be read with a rule.
- A directory whose name has a space in it cannot be named in a rule.
