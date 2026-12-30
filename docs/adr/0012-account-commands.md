# ADR-0012: Account commands, served by authd to running sessions (P7.3)

**Status:** Proposed

## Context

P7.3 adds `useradd userdel passwd groups whoami logout`. Until now `authd` waited for a session to
end and did nothing else (ADR-0011). It is the only program that can reach `/system/users`, so a
session has to ask it. That raises three questions: who may ask for what, who sees the
passwords, and what happens to a deleted user's files. The acceptance criterion adds a fourth:
`log` must show `principal=alice`, while a commit stores only a uid.

## Decision

- **`authd` serves an endpoint while a session runs.** Every shell gets the capability `auth`,
  badged with its user's uid. A second thread turns "the shell ended" into a call on the same
  endpoint, as the shell does for its programs, so one loop sees both.
- **What a command may do depends on the account behind the badge**, read from `vstore` for each
  command. Members of `admin` add and delete users, set anyone's password and list anyone's
  groups. Everybody else may only do the last two for themselves. Nobody can delete themselves,
  so an administrator always remains.
- **`authd` asks for passwords itself**, on the console, while the shell waits for its answer. No
  shell and no program ever holds one. Changing your own password needs the current one, and wrong
  guesses count towards the same lockout as at the login.
- **`userdel` keeps the files** by renaming the home directory to `/home/<name>.<uid>`; `-r` deletes
  them. User names have no `.` and uids are not reused, so that name is always free, and a later
  user of the same name starts with an empty home. Either way `vstore` forgets the capabilities
  minted for the directory. `useradd` refuses a name whose home already exists.
- **Account changes are commits by the system**, one per command, whose message names the user who
  asked (`authd: admin added alice`).
- **Names come through a capability that can do nothing else.** The shell holds a second badged
  copy of the endpoint (`auth:names`) that only answers "what is the name of uid N?". It passes it
  to programs whose schema asks for it, which today is only `log`. A uid nobody has any more stays
  a number, and uid 0 is `system`, a name `useradd` refuses.
- The commands are **shell built-ins**, like `ps` and `kill`, because each acts with a capability
  the shell holds. They are encoded as `carv_rt::pipe` sends any value.
- `logout` ends the shell, and with it everything its budget paid for.

## Alternatives considered

- **The shell reads the password and sends it on.** Simpler for `authd`, but every program that can
  imitate the shell's prompt would then look legitimate, and the shell would hold passwords.
- **Passing `auth` to `log`.** It would work, and give `log` run by an admin the power to delete
  users.
- **Storing the name in each commit** changes the on-disk format, and a name can be given to
  somebody else later while a uid cannot.
- **Deleting the home directory by default** is what cannot be taken back from inside a session,
  since only `authd` can reach a deleted user's history.

## Consequences

- No kernel, ABI or on-disk format change.
- `principal` in `log`'s output is now a string in a session: `where principal == alice`. In a
  shell started without a login it is still the uid.
- Any user can turn a uid into a name. They can only see uids in history they can read.
- A session's default CPU share drops from 2 ms to 1.5 ms per 10 ms, so that `authd` can hash
  passwords while one runs. Accounts created earlier keep the share in their record.
- `authd` answers one request at a time: while it waits for a password, nothing else is served.
  With one session that is only the shell that asked. P7.5 has to change this.
- Nobody's session can read `/home/<name>.<uid>` yet. That needs P7.4's `grant`.
- There is no command to change the groups of an existing user.
