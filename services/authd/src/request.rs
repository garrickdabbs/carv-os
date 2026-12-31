//! What a session may ask `authd` for (P7.3): the account commands behind the shell's
//! `useradd`, `userdel`, `passwd` and `groups`, `grant` (P7.4), and the names behind the uids `log` prints.
//!
//! `authd` starts a shell with two capabilities to one endpoint of its own, told apart by badge:
//!
//! - `uses auth` ([`AUTH`]), badged with the user's uid: every [`Command`]. What a command may do
//!   depends on the account behind the badge, as stored at that moment ([`allowed`]).
//! - [`NAMES_SLOT`], badged [`NAMES_BADGE`]: only [`NAME`]. The shell passes it to programs whose
//!   schema asks for [`CAP_NAMES`], which so learn names but can change nothing.
//!
//! A command is a list of strings in `carv-value` CBOR, sent as `carv_rt::pipe` sends a value
//! (`EMIT` chunks). `authd` runs it when the last chunk arrives, answers that chunk when it is
//! done, and then hands out the answer (`CHUNK`): `{ok: value}` or `{error: text}`. Passwords are
//! never part of a request: `authd` asks for them on the console itself, so neither the shell nor
//! a program it starts sees one.
//!
//! | Label | Request words | Reply |
//! |---|---|---|
//! | [`NAME`] | 0: uid | [`NAME`]: 0: length, 1–4: the name; no words if nobody has that uid |

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use carv_abi::{Message, MessageInfo};
use carv_rt::pipe::{self, Assembler, Request};
use carv_value::{Value, cbor};

use crate::policy::{access_name, access_word, volume_path};
use crate::user::{MAX_NAME_BYTES, is_name};
use crate::{ADMIN, User};

/// The name of the command capability among a session's `uses`.
pub const AUTH: &str = "auth";
/// The badge of the capability that only looks up names. No uid comes near it.
pub const NAMES_BADGE: u64 = 1 << 63;
/// The slot of that capability, in the shell and in the programs it passes it to.
pub const NAMES_SLOT: u64 = carv_abi::init::FIRST_FREE + 12;
/// Schema capability: look up user names by uid.
pub const CAP_NAMES: &str = "auth:names";
/// Request: the name of the user with this uid.
pub const NAME: u64 = 0x6175_7401;
/// The name shown for uid 0, the services themselves; no user can have it.
pub const SYSTEM: &str = "system";
/// Longest encoded command.
pub const MAX_COMMAND_BYTES: usize = 1024;
/// Most groups one command names.
pub const MAX_GROUPS: usize = 8;

/// An account command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Add a user in these groups, asking for the password on the console.
    UserAdd {
        /// The new user.
        name: String,
        /// The groups it is in.
        groups: Vec<String>,
    },
    /// Delete a user.
    UserDel {
        /// The user.
        name: String,
        /// Also delete the home directory, which is otherwise renamed out of the way.
        remove_home: bool,
    },
    /// Change a password: the caller's own if no name is given.
    Passwd {
        /// The user, if not the caller.
        name: Option<String>,
    },
    /// List a user's groups: the caller's own if no name is given.
    Groups {
        /// The user, if not the caller.
        name: Option<String>,
    },
    /// Hand over a capability for a directory for a while, if the policy allows it
    /// ([`crate::policy`]). It comes with the reply to the request's last chunk, unless this
    /// session was given it before: then that one works again.
    Grant {
        /// The directory, below the volume's root.
        path: String,
        /// To change it, not only read it.
        write: bool,
        /// For how many seconds, if the caller says.
        secs: Option<u64>,
    },
    /// List what the policy lets the caller ask for.
    Offers,
}

impl Command {
    /// The command's name, as typed.
    pub const fn verb(&self) -> &'static str {
        match self {
            Command::UserAdd { .. } => "useradd",
            Command::UserDel { .. } => "userdel",
            Command::Passwd { .. } => "passwd",
            Command::Groups { .. } => "groups",
            Command::Grant { .. } | Command::Offers => "grant",
        }
    }

    /// Its bytes.
    pub fn encode(&self) -> Vec<u8> {
        let (full, time);
        let mut words = Vec::from([self.verb()]);
        match self {
            Command::UserAdd { name, groups } => {
                words.push(name);
                words.extend(groups.iter().map(String::as_str));
            }
            Command::UserDel { name, remove_home } => {
                words.push(name);
                if *remove_home {
                    words.push("-r");
                }
            }
            Command::Passwd { name } | Command::Groups { name } => words.extend(name.as_deref()),
            Command::Grant { path, write, secs } => {
                full = format!("/{path}");
                words.extend([full.as_str(), access_name(*write)]);
                if let Some(secs) = secs {
                    time = format!("{secs}");
                    words.push(&time);
                }
            }
            Command::Offers => {}
        }
        cbor::encode(&Value::List(words.into_iter().map(Value::from).collect()))
    }

    /// Reads a command back; `None` unless it is well formed and every name and path in it is
    /// one ([`is_name`], [`volume_path`]).
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let Value::List(values) = cbor::decode(bytes).ok()? else {
            return None;
        };
        let words = values
            .iter()
            .map(|v| match v {
                Value::Str(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let name = |n: &&str| is_name(n).then(|| String::from(*n));
        match words.as_slice() {
            ["useradd", user, groups @ ..] if groups.len() <= MAX_GROUPS => Some(Self::UserAdd {
                name: name(user)?,
                groups: groups.iter().map(name).collect::<Option<_>>()?,
            }),
            ["userdel", user, rest @ ..] => Some(Self::UserDel {
                name: name(user)?,
                remove_home: match rest {
                    [] => false,
                    ["-r"] => true,
                    _ => return None,
                },
            }),
            ["grant"] => Some(Self::Offers),
            ["grant", path, access, rest @ ..] => Some(Self::Grant {
                path: volume_path(path)?,
                write: access_word(access)?,
                secs: match rest {
                    [] => None,
                    [n] => Some(n.parse().ok()?),
                    _ => return None,
                },
            }),
            [verb @ ("passwd" | "groups"), rest @ ..] => {
                let name = match rest {
                    [] => None,
                    [n] => Some(name(n)?),
                    _ => return None,
                };
                Some(match *verb {
                    "passwd" => Self::Passwd { name },
                    _ => Self::Groups { name },
                })
            }
            _ => None,
        }
    }
}

/// Whether `caller` may run `command`, or why not. Members of the group [`ADMIN`] look after
/// accounts; everybody else only has their own. Nobody can delete themselves, so there is always
/// an administrator left. What `grant` gives out is up to the policy, not decided here.
pub fn allowed(caller: &User, command: &Command) -> Result<(), String> {
    let admin = caller.groups.iter().any(|g| g == ADMIN);
    let own = |name: &Option<String>| name.as_ref().is_none_or(|n| *n == caller.name);
    match command {
        Command::UserDel { name, .. } if admin && *name == caller.name => {
            Err(String::from("you cannot delete yourself"))
        }
        Command::UserAdd { .. } | Command::UserDel { .. } if !admin => {
            Err(format!("only members of the group {ADMIN} may do that"))
        }
        Command::Passwd { name } | Command::Groups { name } if !admin && !own(name) => Err(
            format!("only members of the group {ADMIN} may do that for someone else"),
        ),
        _ => Ok(()),
    }
}

/// An answer's bytes.
pub fn encode_answer(answer: Result<Value, String>) -> Vec<u8> {
    let (field, value) = match answer {
        Ok(v) => ("ok", v),
        Err(e) => ("error", Value::Str(e)),
    };
    cbor::encode(&Value::Record(Vec::from([(String::from(field), value)])))
}

/// Reads an answer back; `None` if it is damaged.
pub fn decode_answer(bytes: &[u8]) -> Option<Result<Value, String>> {
    let v = cbor::decode(bytes).ok()?;
    match (v.field("ok"), v.field("error")) {
        (Some(v), None) => Some(Ok(v.clone())),
        (None, Some(Value::Str(e))) => Some(Err(e.clone())),
        _ => None,
    }
}

/// The server's side of one session's commands.
#[derive(Debug, Default)]
pub struct Conversation {
    assembler: Assembler,
    answer: Vec<u8>,
}

impl Conversation {
    /// Nothing asked yet.
    pub const fn new() -> Self {
        Self {
            assembler: Assembler::new(),
            answer: Vec::new(),
        }
    }

    /// The reply to `m`; a complete command is run by `run`.
    pub fn reply(
        &mut self,
        m: &Message,
        run: impl FnOnce(Command) -> Result<Value, String>,
    ) -> Message {
        match Request::parse(m) {
            Some(Request::Emit {
                total,
                offset,
                bytes,
            }) if total <= MAX_COMMAND_BYTES => {
                let Ok(command) = self.assembler.push(total, offset, &bytes) else {
                    return pipe::bare_reply(pipe::REFUSED);
                };
                if let Some(bytes) = command {
                    let Some(command) = Command::decode(&bytes) else {
                        return pipe::bare_reply(pipe::REFUSED);
                    };
                    self.answer = encode_answer(run(command));
                }
                pipe::bare_reply(pipe::DATA)
            }
            Some(Request::Chunk(offset)) => pipe::data_reply(&self.answer, offset),
            _ => pipe::bare_reply(pipe::REFUSED),
        }
    }
}

/// Runs `command` through `call`, which sends a message to `authd` and puts the reply in its
/// place, or returns `None` if that fails. The outer `None`: `authd` could not be reached or did
/// not understand.
pub fn ask(
    command: &Command,
    mut call: impl FnMut(&mut Message) -> Option<()>,
) -> Option<Result<Value, String>> {
    for request in pipe::emit_requests(&command.encode()) {
        let mut m = request.message();
        call(&mut m)?;
        if m.label != pipe::DATA {
            return None;
        }
    }
    let mut answer = Vec::new();
    loop {
        let mut m = Request::Chunk(answer.len()).message();
        call(&mut m)?;
        let (total, chunk) = pipe::parse_data(&m, answer.len())?;
        let stuck = chunk.is_empty();
        answer.extend(chunk);
        if answer.len() >= total {
            return decode_answer(&answer);
        }
        if stuck {
            return None;
        }
    }
}

/// A [`NAME`] request for `uid`.
pub fn name_request(uid: u64) -> Message {
    let mut m = Message {
        label: NAME,
        info: MessageInfo::new(1, 0).unwrap_or_default(),
        ..Message::default()
    };
    m.words[0] = uid;
    m
}

/// The uid a [`NAME`] request asks about, or `None` if `m` is not one.
pub fn parse_name_request(m: &Message) -> Option<u64> {
    (m.label == NAME && m.info.words() == 1 && m.info.caps() == 0).then_some(m.words[0])
}

/// The reply to a [`NAME`] request.
pub fn name_reply(name: Option<&str>) -> Message {
    let mut m = Message {
        label: NAME,
        ..Message::default()
    };
    if let Some(name) = name.filter(|n| n.len() <= MAX_NAME_BYTES) {
        m.words[0] = name.len() as u64;
        for (word, chunk) in m.words[1..].iter_mut().zip(name.as_bytes().chunks(8)) {
            let mut bytes = [0; 8];
            bytes[..chunk.len()].copy_from_slice(chunk);
            *word = u64::from_le_bytes(bytes);
        }
        m.info = MessageInfo::new(1 + MAX_NAME_BYTES / 8, 0).unwrap_or_default();
    }
    m
}

/// The name a [`NAME`] reply carries, if any.
pub fn decode_name_reply(m: &Message) -> Option<String> {
    if m.label != NAME || m.info.words() != 1 + MAX_NAME_BYTES / 8 {
        return None;
    }
    let len = usize::try_from(m.words[0])
        .ok()
        .filter(|&n| n <= MAX_NAME_BYTES)?;
    let bytes: Vec<u8> = m.words[1..].iter().flat_map(|w| w.to_le_bytes()).collect();
    core::str::from_utf8(&bytes[..len])
        .ok()
        .filter(|n| is_name(n))
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::password::{Cost, PasswordHash};
    use crate::testing;

    fn user(name: &str, groups: &[&str]) -> User {
        let cost = Cost {
            memory_kib: 8,
            passes: 1,
            lanes: 1,
        };
        let hash = PasswordHash::new(&testing::password(), testing::salt(), cost).unwrap();
        User {
            name: name.into(),
            groups: groups.iter().map(|g| String::from(*g)).collect(),
            ..User::admin(hash)
        }
    }

    fn commands() -> Vec<Command> {
        let alice = || Some(String::from("alice"));
        Vec::from([
            Command::UserAdd {
                name: "alice".into(),
                groups: Vec::new(),
            },
            Command::UserAdd {
                name: "a-user-with-quite-a-long-name".into(),
                groups: Vec::from(["staff".into(), "admin".into()]),
            },
            Command::UserDel {
                name: "alice".into(),
                remove_home: false,
            },
            Command::UserDel {
                name: "alice".into(),
                remove_home: true,
            },
            Command::Passwd { name: None },
            Command::Passwd { name: alice() },
            Command::Groups { name: None },
            Command::Groups { name: alice() },
            Command::Grant {
                path: "system/policy".into(),
                write: true,
                secs: Some(60),
            },
            Command::Grant {
                path: "home/shared".into(),
                write: false,
                secs: None,
            },
            Command::Offers,
        ])
    }

    #[test]
    fn commands_round_trip_and_bad_ones_are_refused() {
        for c in commands() {
            assert_eq!(Command::decode(&c.encode()), Some(c));
        }
        let list = |words: &[&str]| {
            cbor::encode(&Value::List(
                words.iter().map(|w| Value::from(*w)).collect(),
            ))
        };
        for bad in [
            &[][..],
            &["useradd"],
            &["useradd", "../admin"],
            &["useradd", ".next-uid"],
            &["useradd", "alice", "Staff"],
            &[
                "useradd", "alice", "a", "b", "c", "d", "e", "f", "g", "h", "i",
            ],
            &["userdel"],
            &["userdel", "alice", "-f"],
            &["passwd", "alice", "bob"],
            &["groups", ""],
            &["reboot"],
            &["grant", "system/policy", "read"],
            &["grant", "/a/../b", "read"],
            &["grant", "/a"],
            &["grant", "/a", "all"],
            &["grant", "/a", "read", "soon"],
        ] {
            assert_eq!(Command::decode(&list(bad)), None, "{bad:?}");
        }
        assert_eq!(Command::decode(b"junk"), None);
    }

    #[test]
    fn only_admins_look_after_other_accounts() {
        let (admin, alice) = (user("root2", &["admin"]), user("alice", &["staff"]));
        for c in commands() {
            assert_eq!(allowed(&admin, &c), Ok(()), "{c:?}");
            let others = matches!(&c, Command::UserAdd { .. } | Command::UserDel { .. });
            assert_eq!(allowed(&alice, &c).is_ok(), !others, "{c:?}");
        }
        let bob = Some(String::from("bob"));
        for c in [
            Command::Passwd { name: bob.clone() },
            Command::Groups { name: bob },
        ] {
            assert!(allowed(&alice, &c).is_err());
            assert!(allowed(&admin, &c).is_ok());
        }
        let own = Command::UserDel {
            name: "root2".into(),
            remove_home: false,
        };
        assert!(allowed(&admin, &own).unwrap_err().contains("yourself"));
    }

    #[test]
    fn a_conversation_carries_commands_and_answers() {
        let mut c = Conversation::new();
        for (i, command) in commands().into_iter().enumerate() {
            let answer = match i % 2 {
                0 => Ok(Value::from(
                    "an answer that takes more than one chunk to send",
                )),
                _ => Err(String::from("no")),
            };
            let got = ask(&command, |m| {
                *m = c.reply(m, |asked| {
                    assert_eq!(asked, command);
                    answer.clone()
                });
                Some(())
            });
            assert_eq!(got, Some(answer));
        }
        // Not a command, too long, or not a request at all: refused, and nothing runs.
        let long = [0u8; MAX_COMMAND_BYTES + 1];
        for bytes in [&b"junk"[..], &long] {
            let first = pipe::emit_requests(bytes).next().unwrap().message();
            let reply = c.reply(&first, |_| panic!("ran"));
            assert_eq!(reply.label, pipe::REFUSED);
        }
        let reply = c.reply(&name_request(1), |_| panic!("ran"));
        assert_eq!(reply.label, pipe::REFUSED);
        assert_eq!(ask(&Command::Groups { name: None }, |_| None), None);
    }

    #[test]
    fn names_round_trip() {
        assert_eq!(parse_name_request(&name_request(1000)), Some(1000));
        assert_eq!(parse_name_request(&name_reply(None)), None);
        let longest = "a".repeat(MAX_NAME_BYTES);
        for name in ["alice", SYSTEM, &longest] {
            assert_eq!(decode_name_reply(&name_reply(Some(name))).unwrap(), name);
        }
        assert_eq!(decode_name_reply(&name_reply(None)), None);
        assert_eq!(decode_name_reply(&name_reply(Some("Not A Name"))), None);
    }
}
