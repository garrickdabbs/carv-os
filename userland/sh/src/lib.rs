//! The pure parts of `sh`, the CarvOS typed shell (P6.3), unit-tested on the host. The program
//! itself is `main.rs`.
//!
//! - [`LineEditor`]: turns raw console bytes into lines: echo, backspace, `^U`, `^C`, and a
//!   history browsed with the up and down arrows.
//! - [`parse`]: a line into a [`Pipeline`] of [`Stage`]s split by `|`: words, `"double"` (with
//!   `\"`, `\\`, `\n`, `\t`) and `'single'` quoted strings, numbers, `--flags`, and
//!   `--grant <name>`, which passes the shell's capability called `name` to that stage.
//! - [`Builtin`]s that run inside the shell: the pipeline operators of [`ops`] (`where get
//!   select sort-by take first count each to-json from-json`, P6.4), `describe`, `help`,
//!   `history`, `cd`/`pwd` (P6.5), which keep the working directory ([`resolve_dir`]), and the
//!   process coreutils (P6.7): `caps` lists the shell's own capabilities ([`CapRow`]), `ps` and
//!   `kill` list and stop services through `svcmgr`'s `svc` endpoint, `date` and `uptime` ask
//!   `timed`, and `clear` clears the screen. They are built in because each acts with a
//!   capability the shell itself holds. So are the user commands: `whoami` (P7.2), and `useradd`,
//!   `userdel`, `passwd`, `groups` and `logout` (P7.3), and `grant` (P7.4), which ask `authd`
//!   (`authd::request::Command`); `authd` reads any password itself.
//! - [`output`]: what a pipeline's values look like at the end: rendered by
//!   `carv_value::render`, or JSON with `--json`.
//!
//! A pipeline runs one stage at a time. An external stage is a program from the shell's archive,
//! started with only a pipeline capability, the console, the capabilities its `--grant`s
//! name and, if its schema asks for `vstore:read` or `vstore:write`, a capability for the
//! working directory (read-only for `vstore:read`; see `carv_fs`); its arguments, input and output travel as `carv_value` values over the
//! `carv_rt::pipe` protocol.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::borrow::ToOwned;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use authd::policy::{access_word, volume_path};
use authd::request::{AUTH, Command, MAX_GROUPS};
use authd::user::is_name;
use carv_value::schema::{Arg, Schema, Type};
use carv_value::{Value, json, render};
use svcmgr::control::Row;

pub mod ops;

/// Longest line the editor takes.
pub const MAX_LINE: usize = 256;
/// Most lines the history keeps.
pub const MAX_HISTORY: usize = 64;
/// The prompt.
pub const PROMPT: &str = "sh> ";

const BELL: u8 = 0x07;
const CTRL_C: u8 = 0x03;
const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7f;
const KILL_LINE: u8 = 0x15;
const ESC: u8 = 0x1b;

/// Where the editor is in an escape sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    /// After `ESC`.
    Esc,
    /// After `ESC [` (a CSI sequence, ended by a byte in `@`..=`~`).
    Csi,
}

/// A line editor over raw console input.
#[derive(Debug, Default)]
pub struct LineEditor {
    line: String,
    history: Vec<String>,
    /// The history entry shown, while browsing.
    browsing: Option<usize>,
    /// The line being typed before browsing started.
    draft: String,
    escape: Escape,
    after_cr: bool,
}

impl LineEditor {
    /// An empty line and history.
    pub const fn new() -> Self {
        Self {
            line: String::new(),
            history: Vec::new(),
            browsing: None,
            draft: String::new(),
            escape: Escape::None,
            after_cr: false,
        }
    }

    /// Takes one typed byte; appends what to echo to `echo` and returns a finished line.
    /// `Enter` finishes the line (adding it to the history unless it is blank or repeats the
    /// last entry); `^C` drops it and finishes an empty one.
    pub fn feed(&mut self, byte: u8, echo: &mut Vec<u8>) -> Option<String> {
        let after_cr = core::mem::replace(&mut self.after_cr, byte == b'\r');
        match self.escape {
            Escape::Esc => {
                self.escape = if byte == b'[' {
                    Escape::Csi
                } else {
                    Escape::None
                };
                return None;
            }
            Escape::Csi => {
                if (0x40..=0x7e).contains(&byte) {
                    self.escape = Escape::None;
                    match byte {
                        b'A' => self.browse_back(echo),
                        b'B' => self.browse_forward(echo),
                        _ => {}
                    }
                }
                return None;
            }
            Escape::None => {}
        }
        match byte {
            b'\n' if after_cr => None,
            b'\r' | b'\n' => {
                echo.extend_from_slice(b"\r\n");
                let line = core::mem::take(&mut self.line);
                self.browsing = None;
                self.draft.clear();
                if !line.trim().is_empty() && self.history.last() != Some(&line) {
                    if self.history.len() == MAX_HISTORY {
                        self.history.remove(0);
                    }
                    self.history.push(line.clone());
                }
                Some(line)
            }
            CTRL_C => {
                echo.extend_from_slice(b"^C\r\n");
                self.line.clear();
                self.browsing = None;
                self.draft.clear();
                Some(String::new())
            }
            BACKSPACE | DELETE => {
                if self.line.pop().is_some() {
                    echo.extend_from_slice(b"\x08 \x08");
                }
                None
            }
            KILL_LINE => {
                self.replace("", echo);
                None
            }
            ESC => {
                self.escape = Escape::Esc;
                None
            }
            0x20..=0x7e => {
                if self.line.len() < MAX_LINE {
                    self.line.push(char::from(byte));
                    echo.push(byte);
                } else {
                    echo.push(BELL);
                }
                None
            }
            _ => None,
        }
    }

    /// The line being typed.
    pub fn line(&self) -> &str {
        &self.line
    }

    /// The history, oldest first.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    fn browse_back(&mut self, echo: &mut Vec<u8>) {
        let index = match self.browsing {
            None if self.history.is_empty() => return echo.push(BELL),
            None => {
                self.draft = self.line.clone();
                self.history.len() - 1
            }
            Some(0) => return echo.push(BELL),
            Some(i) => i - 1,
        };
        self.browsing = Some(index);
        let entry = self.history[index].clone();
        self.replace(&entry, echo);
    }

    fn browse_forward(&mut self, echo: &mut Vec<u8>) {
        let Some(i) = self.browsing else {
            return echo.push(BELL);
        };
        if i + 1 < self.history.len() {
            self.browsing = Some(i + 1);
            let entry = self.history[i + 1].clone();
            self.replace(&entry, echo);
        } else {
            self.browsing = None;
            let draft = core::mem::take(&mut self.draft);
            self.replace(&draft, echo);
        }
    }

    /// Erases the typed line on screen and shows `text` instead.
    fn replace(&mut self, text: &str, echo: &mut Vec<u8>) {
        for _ in 0..self.line.len() {
            echo.extend_from_slice(b"\x08 \x08");
        }
        self.line = text.to_owned();
        echo.extend_from_slice(text.as_bytes());
    }
}

/// One stage of a pipeline.
#[derive(Clone, Debug, PartialEq)]
pub struct Stage {
    /// The command: a built-in or a program.
    pub name: String,
    /// Its arguments, as values: quoted words are strings, bare ones numbers where they parse
    /// as one, `--flags` and other words strings.
    pub args: Vec<Value>,
    /// The shell capabilities passed to it (`--grant <name>`), in order.
    pub grants: Vec<String>,
}

/// A parsed line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pipeline {
    /// The stages, in order; empty for a blank line.
    pub stages: Vec<Stage>,
    /// Print the result as JSON (`--json` among the last stage's words).
    pub json: bool,
}

/// Why a line does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// A quote is not closed.
    UnclosedQuote,
    /// A `|` with no command before or after it.
    EmptyStage,
    /// `--grant` is not followed by a name.
    GrantWithoutName,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ParseError::UnclosedQuote => "a quote is not closed",
            ParseError::EmptyStage => "a | has no command on one side",
            ParseError::GrantWithoutName => "--grant needs the name of a capability",
        })
    }
}

/// A token of a line.
#[derive(Clone, Debug, PartialEq)]
enum Token {
    /// A word, and whether any of it was quoted.
    Word(String, bool),
    Pipe,
}

fn tokenize(line: &str) -> Result<Vec<Token>, ParseError> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '|' {
            chars.next();
            tokens.push(Token::Pipe);
            continue;
        }
        let mut word = String::new();
        let mut quoted = false;
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == '|' {
                break;
            }
            chars.next();
            match c {
                '"' => {
                    quoted = true;
                    loop {
                        match chars.next().ok_or(ParseError::UnclosedQuote)? {
                            '"' => break,
                            '\\' => match chars.next().ok_or(ParseError::UnclosedQuote)? {
                                'n' => word.push('\n'),
                                't' => word.push('\t'),
                                other => word.push(other),
                            },
                            other => word.push(other),
                        }
                    }
                }
                '\'' => {
                    quoted = true;
                    loop {
                        match chars.next().ok_or(ParseError::UnclosedQuote)? {
                            '\'' => break,
                            other => word.push(other),
                        }
                    }
                }
                other => word.push(other),
            }
        }
        tokens.push(Token::Word(word, quoted));
    }
    Ok(tokens)
}

/// The value a bare (unquoted) word stands for: an integer or a decimal number where it parses
/// as one, otherwise the word as a string.
pub fn literal(word: &str) -> Value {
    if let Ok(n) = word.parse::<i64>() {
        return Value::Int(n);
    }
    if word.contains('.')
        && word.bytes().any(|b| b.is_ascii_digit())
        && let Ok(f) = word.parse::<f64>()
        && f.is_finite()
    {
        return Value::Float(f);
    }
    Value::Str(word.to_string())
}

/// Parses a line.
pub fn parse(line: &str) -> Result<Pipeline, ParseError> {
    let tokens = tokenize(line)?;
    if tokens.is_empty() {
        return Ok(Pipeline::default());
    }
    let mut pipeline = Pipeline::default();
    for (index, part) in tokens.split(|t| *t == Token::Pipe).enumerate() {
        let last = index == tokens.iter().filter(|t| **t == Token::Pipe).count();
        let mut words = part.iter().map(|t| match t {
            Token::Word(w, q) => (w.as_str(), *q),
            Token::Pipe => unreachable!("split on pipes"),
        });
        let (name, _) = words.next().ok_or(ParseError::EmptyStage)?;
        let mut stage = Stage {
            name: name.to_string(),
            args: Vec::new(),
            grants: Vec::new(),
        };
        while let Some((word, quoted)) = words.next() {
            match (word, quoted) {
                ("--grant", false) => {
                    let (cap, _) = words.next().ok_or(ParseError::GrantWithoutName)?;
                    stage.grants.push(cap.to_string());
                }
                ("--json", false) if last => pipeline.json = true,
                (w, true) => stage.args.push(Value::Str(w.to_string())),
                (w, false) => stage.args.push(literal(w)),
            }
        }
        pipeline.stages.push(stage);
    }
    Ok(pipeline)
}

/// A command the shell runs itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    /// `where <field> <op> <value>` ([`ops::where_`]).
    Where,
    /// `get <fields>` ([`ops::get`]).
    Get,
    /// `select <fields>` ([`ops::select`]).
    Select,
    /// `sort-by <field> [-r]` ([`ops::sort_by`]).
    SortBy,
    /// `take <n>` ([`ops::take`]).
    Take,
    /// `first [<n>]` ([`ops::first`]).
    First,
    /// `count`: how many values came in.
    Count,
    /// `each <built-in> <args>`: the built-in run on each value by itself.
    Each,
    /// `to-json [--compact]` ([`ops::to_json`]).
    ToJson,
    /// `from-json [<text>]` ([`ops::from_json`]).
    FromJson,
    /// `describe <cmd>`: a command's schema, as a record.
    Describe,
    /// `help [<cmd>]`: a command's help text, or the list of commands.
    Help,
    /// `history`: the lines typed so far.
    History,
    /// `cd [<dir>]`: change the working directory (P6.5).
    Cd,
    /// `pwd`: the working directory (P6.5).
    Pwd,
    /// `caps`: the shell's own capabilities, as a table (P6.7).
    Caps,
    /// `ps`: the services `svcmgr` supervises (P6.7).
    Ps,
    /// `kill <service>…`: ask `svcmgr` to stop services (P6.7).
    Kill,
    /// `date`: the wall-clock time, from `timed` (P6.7).
    Date,
    /// `uptime`: how long the system has been up, from `timed` (P6.7).
    Uptime,
    /// `clear`: clear the screen (P6.7).
    Clear,
    /// `whoami`: the logged-in user (P7.2).
    Whoami,
    /// `useradd <name> [<group>…]`: add a user (P7.3).
    UserAdd,
    /// `userdel <name> [-r]`: delete a user (P7.3).
    UserDel,
    /// `passwd [<name>]`: change a password (P7.3).
    Passwd,
    /// `groups [<name>]`: a user's groups (P7.3).
    Groups,
    /// `grant [<dir> [read|write] [<time>]]`: ask for a directory for a while (P7.4).
    Grant,
    /// `logout`: end the session (P7.3).
    Logout,
}

impl Builtin {
    /// Every built-in.
    pub const ALL: [Builtin; 28] = [
        Builtin::Where,
        Builtin::Get,
        Builtin::Select,
        Builtin::SortBy,
        Builtin::Take,
        Builtin::First,
        Builtin::Count,
        Builtin::Each,
        Builtin::ToJson,
        Builtin::FromJson,
        Builtin::Describe,
        Builtin::Help,
        Builtin::History,
        Builtin::Cd,
        Builtin::Pwd,
        Builtin::Caps,
        Builtin::Ps,
        Builtin::Kill,
        Builtin::Date,
        Builtin::Uptime,
        Builtin::Clear,
        Builtin::Whoami,
        Builtin::UserAdd,
        Builtin::UserDel,
        Builtin::Passwd,
        Builtin::Groups,
        Builtin::Grant,
        Builtin::Logout,
    ];

    /// The built-in called `name`.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.name() == name)
    }

    /// Its name.
    pub const fn name(self) -> &'static str {
        match self {
            Builtin::Where => "where",
            Builtin::Get => "get",
            Builtin::Select => "select",
            Builtin::SortBy => "sort-by",
            Builtin::Take => "take",
            Builtin::First => "first",
            Builtin::Count => "count",
            Builtin::Each => "each",
            Builtin::ToJson => "to-json",
            Builtin::FromJson => "from-json",
            Builtin::Describe => "describe",
            Builtin::Help => "help",
            Builtin::History => "history",
            Builtin::Cd => "cd",
            Builtin::Pwd => "pwd",
            Builtin::Caps => "caps",
            Builtin::Ps => "ps",
            Builtin::Kill => "kill",
            Builtin::Date => "date",
            Builtin::Uptime => "uptime",
            Builtin::Clear => "clear",
            Builtin::Whoami => "whoami",
            Builtin::UserAdd => "useradd",
            Builtin::UserDel => "userdel",
            Builtin::Passwd => "passwd",
            Builtin::Groups => "groups",
            Builtin::Grant => "grant",
            Builtin::Logout => "logout",
        }
    }

    /// Its schema, as `describe` shows it.
    pub fn schema(self) -> Schema {
        match self {
            Builtin::Describe => Schema::new("describe", "Show a command's schema")
                .with_arg(Arg::positional("command", Type::Str, "The command").required())
                .with_output(Type::Record(Vec::new())),
            Builtin::Help => Schema::new("help", "Show a command's help, or list the commands")
                .with_arg(Arg::positional("command", Type::Str, "The command"))
                .with_output(Type::Str),
            Builtin::History => Schema::new("history", "List the lines typed so far")
                .with_output(Type::List(alloc::boxed::Box::new(Type::Str))),
            Builtin::Cd => {
                Schema::new("cd", "Change the working directory").with_arg(Arg::positional(
                    "dir",
                    Type::Path,
                    "Where to: below the working directory, `..`, or from the top with `/` \
                     (default: /)",
                ))
            }
            Builtin::Pwd => Schema::new("pwd", "Show the working directory").with_output(Type::Str),
            Builtin::Caps => {
                Schema::new("caps", "List the shell's own capabilities").with_output(table(&[
                    ("slot", Type::Int),
                    ("type", Type::Str),
                    ("rights", Type::Str),
                    ("name", Type::Str),
                ]))
            }
            Builtin::Ps => Schema::new("ps", "List the services svcmgr supervises")
                .with_cap(svcmgr::SVC)
                .with_output(table(&[
                    ("name", Type::Str),
                    ("run", Type::Int),
                    ("state", Type::Str),
                    ("cpu", Type::Duration),
                    ("memory", Type::Size),
                    ("limit", Type::Size),
                ])),
            Builtin::Kill => Schema::new(
                "kill",
                "Stop services; svcmgr restarts those configured to restart",
            )
            .with_arg(
                Arg::positional("service", Type::Str, "The service, as `ps` names it").required(),
            )
            .with_cap(svcmgr::SVC),
            Builtin::Date => Schema::new("date", "Show the wall-clock time (UTC)")
                .with_cap("time")
                .with_output(Type::Time),
            Builtin::Uptime => Schema::new("uptime", "Show how long the system has been up")
                .with_cap("time")
                .with_output(Type::Duration),
            Builtin::Clear => Schema::new("clear", "Clear the screen"),
            Builtin::Whoami => Schema::new("whoami", "Show who is logged in to this shell")
                .with_cap("vstore")
                .with_output(Type::Record(alloc::vec![
                    ("name".to_string(), Type::Str),
                    ("uid".to_string(), Type::Int),
                    (
                        "groups".to_string(),
                        Type::List(alloc::boxed::Box::new(Type::Str))
                    ),
                ])),
            Builtin::UserAdd => Schema::new(
                "useradd",
                "Add a user; authd asks for the password (admins only)",
            )
            .with_arg(Arg::positional("name", Type::Str, "The new user").required())
            .with_arg(Arg::positional(
                "groups",
                Type::Str,
                "Groups to put the user in (`admin` makes an administrator)",
            ))
            .with_cap(AUTH)
            .with_output(Type::Str),
            Builtin::UserDel => Schema::new(
                "userdel",
                "Delete a user, keeping the files as /home/<name>.<uid> (admins only)",
            )
            .with_arg(Arg::positional("name", Type::Str, "The user").required())
            .with_arg(Arg::switch("remove", "Delete the user's files too (or -r)"))
            .with_cap(AUTH)
            .with_output(Type::Str),
            Builtin::Passwd => Schema::new("passwd", "Change a password; authd asks for it")
                .with_arg(Arg::positional(
                    "name",
                    Type::Str,
                    "The user (default: you; others: admins only)",
                ))
                .with_cap(AUTH)
                .with_output(Type::Str),
            Builtin::Groups => Schema::new("groups", "List the groups a user is in")
                .with_arg(Arg::positional(
                    "name",
                    Type::Str,
                    "The user (default: you; others: admins only)",
                ))
                .with_cap(AUTH)
                .with_output(Type::List(alloc::boxed::Box::new(Type::Str))),
            Builtin::Grant => Schema::new(
                "grant",
                "Get a directory outside your home for a while, if the policy lets you; \
                 then `cd` there (alone: list what you may ask for)",
            )
            .with_arg(Arg::positional(
                "dir",
                Type::Path,
                "The directory, as a rule in /system/policy/rules names it",
            ))
            .with_arg(Arg::positional(
                "access",
                Type::Str,
                "`read` or `write` (default: read)",
            ))
            .with_arg(Arg::positional(
                "time",
                Type::Str,
                "For how long: 90s, 10m, 2h (default: 5m, or the rule's time if shorter)",
            ))
            .with_cap(AUTH)
            .with_output(Type::Record(alloc::vec![
                ("user".to_string(), Type::Str),
                ("uid".to_string(), Type::Int),
                ("path".to_string(), Type::Path),
                ("access".to_string(), Type::Str),
                ("until".to_string(), Type::Time),
            ])),
            Builtin::Logout => Schema::new("logout", "End this session"),
            op => ops::schema(op.name()).unwrap_or_else(|| Schema::new(op.name(), "")),
        }
    }
}

/// What a built-in may ask the shell about.
pub trait Context {
    /// The schema of the program called `name` in the shell's archive.
    fn program_schema(&self, name: &str) -> Option<Schema>;
    /// The names of the programs in the shell's archive.
    fn programs(&self) -> Vec<String>;
    /// The history, oldest first.
    fn history(&self) -> Vec<String>;
    /// The working directory, as an absolute path (`/home/alice`).
    fn cwd(&self) -> String {
        String::from("/")
    }
    /// Makes `dir` (absolute and normalized, as [`resolve_dir`] gives it) the working
    /// directory, or says why it cannot be.
    fn change_dir(&mut self, dir: &str) -> Result<(), String> {
        Err(alloc::format!("cd: {dir}: the shell has no file store"))
    }
    /// The capabilities in the shell's own CSpace, by slot.
    fn caps(&self) -> Vec<CapRow> {
        Vec::new()
    }
    /// The services `svcmgr` supervises, through the shell's `svc` capability.
    fn services(&mut self) -> Result<Vec<Row>, String> {
        Err(no_cap("ps", svcmgr::SVC))
    }
    /// Asks `svcmgr` to stop the service called `name`.
    fn kill(&mut self, name: &str) -> Result<(), String> {
        let _ = name;
        Err(no_cap("kill", svcmgr::SVC))
    }
    /// The wall-clock time in seconds since the Unix epoch, from `timed`.
    fn now(&mut self) -> Result<i64, String> {
        Err(no_cap("date", "time"))
    }
    /// Seconds since `timed` started, about the time since boot.
    fn uptime(&mut self) -> Result<i64, String> {
        Err(no_cap("uptime", "time"))
    }
    /// Clears the screen.
    fn clear(&mut self) {}
    /// The user logged in to this shell.
    fn whoami(&mut self) -> Result<User, String> {
        Err(String::from("whoami: nobody is logged in to this shell"))
    }
    /// Has `authd` run an account command.
    fn account(&mut self, command: &Command) -> Result<Value, String> {
        Err(no_cap(command.verb(), AUTH))
    }
    /// Ends the shell once this line is done.
    fn logout(&mut self) -> Result<(), String> {
        Err(String::from("logout: nobody is logged in to this shell"))
    }
}

/// Who a shell belongs to (`whoami`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    /// The login name.
    pub name: String,
    /// The uid `vstore` records in the shell's commits.
    pub uid: u64,
    /// The user's groups.
    pub groups: Vec<String>,
}

impl User {
    fn to_value(&self) -> Value {
        let groups = self.groups.iter().map(|g| Value::from(g.as_str()));
        Value::Record(alloc::vec![
            ("name".to_string(), Value::from(self.name.as_str())),
            ("uid".to_string(), Value::Int(self.uid as i64)),
            ("groups".to_string(), Value::List(groups.collect())),
        ])
    }
}

/// Why a built-in that needs the shell's capability `cap` cannot run.
pub fn no_cap(builtin: &str, cap: &str) -> String {
    alloc::format!("{builtin}: the shell holds no {cap} capability (start it with uses={cap})")
}

/// The record type of a table's rows, for schemas.
fn table(fields: &[(&str, Type)]) -> Type {
    Type::List(alloc::boxed::Box::new(Type::Record(
        fields
            .iter()
            .map(|(n, t)| ((*n).to_string(), t.clone()))
            .collect(),
    )))
}

/// One capability in the shell's CSpace, as `caps` lists it (P6.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapRow {
    /// Its slot.
    pub slot: u64,
    /// The kind of object it names (`Endpoint`, `Frame`, …).
    pub kind: String,
    /// Its rights, as `carv_abi::Rights` bits.
    pub rights: u8,
    /// What the shell holds it for (`console`, `uses vstore`, …), or empty if the shell
    /// does not know (a capability `vstore` sent it, say).
    pub name: String,
}

impl CapRow {
    /// The row as `caps` shows it: `slot`, `type`, `rights` ([`rights_text`]) and `name`.
    pub fn to_value(&self) -> Value {
        Value::Record(alloc::vec![
            ("slot".to_string(), Value::Int(self.slot as i64)),
            ("type".to_string(), Value::Str(self.kind.clone())),
            ("rights".to_string(), Value::Str(rights_text(self.rights))),
            ("name".to_string(), Value::Str(self.name.clone())),
        ])
    }
}

/// Rights bits as six letters, `-` where a right is missing: `r`ead, `w`rite, `g`rant,
/// e`x`ec, `d`erive and re`v`oke, in `carv_abi::Rights` bit order (`rw----` reads and writes).
pub fn rights_text(bits: u8) -> String {
    b"rwgxdv"
        .iter()
        .enumerate()
        .map(|(i, &c)| if bits & (1 << i) != 0 { c as char } else { '-' })
        .collect()
}

/// A service as `ps` shows it: `name`, `run`, `state`, `cpu` (per 10 ms period), `memory` in use
/// and its `limit`.
pub fn service_value(row: &Row) -> Value {
    Value::Record(alloc::vec![
        ("name".to_string(), Value::Str(row.name.clone())),
        ("run".to_string(), Value::Int(i64::from(row.run))),
        (
            "state".to_string(),
            Value::Str(row.state.name().to_string())
        ),
        ("cpu".to_string(), Value::Duration(row.cpu_ns as i64)),
        ("memory".to_string(), Value::Size(row.memory_used)),
        ("limit".to_string(), Value::Size(row.memory_limit)),
    ])
}

/// Nanoseconds in a second, for `date` and `uptime`.
const NS_PER_SEC: i64 = 1_000_000_000;

/// The absolute, normalized directory `cd <arg>` names from working directory `cwd`: `arg`
/// starting with `/` is from the top, otherwise from `cwd`; `.` and empty parts are dropped and
/// `..` goes up one (never above `/`). The shell holds the store's root, so it can go anywhere;
/// the programs it starts only get a capability for the result and what lies below it.
pub fn resolve_dir(cwd: &str, arg: &str) -> String {
    let mut parts: Vec<&str> = if arg.starts_with('/') {
        Vec::new()
    } else {
        cwd.split('/').filter(|p| !p.is_empty()).collect()
    };
    for part in arg.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    out
}

/// The schema of command `name`: a built-in's, or a program's from its `.carv_schema`.
pub fn schema_of(name: &str, ctx: &dyn Context) -> Option<Schema> {
    match Builtin::named(name) {
        Some(b) => Some(b.schema()),
        None => ctx.program_schema(name),
    }
}

/// Runs a built-in on `input`; returns its output values or an error message.
pub fn run_builtin(
    builtin: Builtin,
    args: &[Value],
    input: Vec<Value>,
    ctx: &mut dyn Context,
) -> Result<Vec<Value>, String> {
    let command = |args: &[Value]| match args {
        [Value::Str(name)] => Ok(Some(name.clone())),
        [] => Ok(None),
        _ => Err(alloc::format!("{}: give one command name", builtin.name())),
    };
    match builtin {
        Builtin::Where => ops::where_(args, input),
        Builtin::Get => ops::get(args, input),
        Builtin::Select => ops::select(args, input),
        Builtin::SortBy => ops::sort_by(args, input),
        Builtin::Take => ops::take(args, input),
        Builtin::First => ops::first(args, input),
        Builtin::Count => ops::count(args, input),
        Builtin::ToJson => ops::to_json(args, input),
        Builtin::FromJson => ops::from_json(args, input),
        Builtin::Each => {
            let Some((Value::Str(name), rest)) = args.split_first() else {
                return Err("each: give a built-in to run, e.g. `each get name`".to_string());
            };
            let inner = Builtin::named(name)
                .ok_or_else(|| alloc::format!("each: {name} is not a built-in"))?;
            let mut out = Vec::new();
            for v in ops::rows(input) {
                out.extend(run_builtin(inner, rest, alloc::vec![v], ctx)?);
            }
            Ok(out)
        }
        Builtin::Describe => {
            let name = command(args)?.ok_or("describe: which command?")?;
            let schema = schema_of(&name, &*ctx)
                .ok_or_else(|| alloc::format!("describe: no command called {name}"))?;
            Ok(alloc::vec![schema.to_value()])
        }
        Builtin::Help => match command(args)? {
            Some(name) => {
                let schema = schema_of(&name, &*ctx)
                    .ok_or_else(|| alloc::format!("help: no command called {name}"))?;
                Ok(alloc::vec![Value::Str(render::help(&schema))])
            }
            None => {
                let mut text = String::from("built-ins:");
                for b in Builtin::ALL {
                    text.push(' ');
                    text.push_str(b.name());
                }
                text.push_str("\nprograms:");
                for p in ctx.programs() {
                    text.push(' ');
                    text.push_str(&p);
                }
                text.push_str("\n`help <command>` shows one; `<pipeline> --json` prints JSON\n");
                Ok(alloc::vec![Value::Str(text)])
            }
        },
        Builtin::History => {
            if !args.is_empty() {
                return Err("history: takes no arguments".to_string());
            }
            Ok(ctx.history().into_iter().map(Value::Str).collect())
        }
        Builtin::Cd => {
            let dir = match args {
                [] => String::from("/"),
                [Value::Str(d) | Value::Path(d)] => resolve_dir(&ctx.cwd(), d),
                [Value::Int(n)] => resolve_dir(&ctx.cwd(), &n.to_string()),
                _ => return Err("cd: give one directory".to_string()),
            };
            ctx.change_dir(&dir)?;
            Ok(Vec::new())
        }
        Builtin::Pwd => {
            no_args(builtin, args)?;
            Ok(alloc::vec![Value::Str(ctx.cwd())])
        }
        Builtin::Caps => {
            no_args(builtin, args)?;
            Ok(ctx.caps().iter().map(CapRow::to_value).collect())
        }
        Builtin::Ps => {
            no_args(builtin, args)?;
            Ok(ctx.services()?.iter().map(service_value).collect())
        }
        Builtin::Kill => {
            if args.is_empty() {
                return Err("kill: which service? (`ps` lists them)".to_string());
            }
            for a in args {
                let Value::Str(name) = a else {
                    return Err(alloc::format!("kill: {a:?} is not a service name"));
                };
                ctx.kill(name)?;
            }
            Ok(Vec::new())
        }
        Builtin::Date => {
            no_args(builtin, args)?;
            let s = ctx.now()?;
            Ok(alloc::vec![Value::Time(s.saturating_mul(NS_PER_SEC))])
        }
        Builtin::Uptime => {
            no_args(builtin, args)?;
            let s = ctx.uptime()?;
            Ok(alloc::vec![Value::Duration(s.saturating_mul(NS_PER_SEC))])
        }
        Builtin::Clear => {
            no_args(builtin, args)?;
            ctx.clear();
            Ok(Vec::new())
        }
        Builtin::Whoami => {
            no_args(builtin, args)?;
            Ok(alloc::vec![ctx.whoami()?.to_value()])
        }
        Builtin::UserAdd | Builtin::UserDel | Builtin::Passwd | Builtin::Groups => {
            let command = account_command(builtin, args)?;
            match ctx.account(&command)? {
                Value::List(values) => Ok(values),
                v => Ok(alloc::vec![v]),
            }
        }
        Builtin::Grant => {
            let command = grant_command(&ctx.cwd(), args)?;
            match ctx.account(&command)? {
                Value::List(values) => Ok(values),
                v => Ok(alloc::vec![v]),
            }
        }
        Builtin::Logout => {
            no_args(builtin, args)?;
            ctx.logout()?;
            Ok(Vec::new())
        }
    }
}

/// What `grant <args>` asks for from the working directory `cwd`: the access and the time may
/// each be left out.
fn grant_command(cwd: &str, args: &[Value]) -> Result<Command, String> {
    let Some((dir, rest)) = args.split_first() else {
        return Ok(Command::Offers);
    };
    let (Value::Str(dir) | Value::Path(dir)) = dir else {
        return Err(String::from("grant: which directory?"));
    };
    let path = volume_path(&resolve_dir(cwd, dir))
        .ok_or_else(|| alloc::format!("grant: {dir}: not a directory you can ask for"))?;
    let words = rest
        .iter()
        .map(|a| match a {
            Value::Str(s) => Some(s.as_str()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    let usage = "grant: say `grant <dir> [read|write] [<time>]`, the time like 90s, 10m or 2h";
    let (write, time) = match words.as_deref() {
        Some([]) => (false, None),
        Some([one]) => match access_word(one) {
            Some(write) => (write, None),
            None => (false, Some(*one)),
        },
        Some([access, time]) => (access_word(access).ok_or(usage)?, Some(*time)),
        _ => return Err(String::from(usage)),
    };
    let secs = match time {
        Some(t) => Some(carv_value::duration_seconds(t).ok_or(usage)?),
        None => None,
    };
    Ok(Command::Grant { path, write, secs })
}

/// The account command a line asks for.
fn account_command(builtin: Builtin, args: &[Value]) -> Result<Command, String> {
    let verb = builtin.name();
    let mut names = Vec::new();
    let mut remove_home = false;
    for a in args {
        match a {
            Value::Str(s) if builtin == Builtin::UserDel && (s == "-r" || s == "--remove") => {
                remove_home = true;
            }
            Value::Str(s) if is_name(s) => names.push(s.clone()),
            other => {
                let shown = render::render(other);
                return Err(alloc::format!(
                    "{verb}: {}: not a name (lower-case letters, digits, - and _, a letter first)",
                    shown.trim_end()
                ));
            }
        }
    }
    let mut names = names.into_iter();
    let first = names.next();
    let rest: Vec<String> = names.collect();
    let most = if builtin == Builtin::UserAdd {
        MAX_GROUPS
    } else {
        0
    };
    if rest.len() > most {
        return Err(alloc::format!("{verb}: too many names"));
    }
    let which = || alloc::format!("{verb}: which user?");
    Ok(match builtin {
        Builtin::UserAdd => Command::UserAdd {
            name: first.ok_or_else(which)?,
            groups: rest,
        },
        Builtin::UserDel => Command::UserDel {
            name: first.ok_or_else(which)?,
            remove_home,
        },
        Builtin::Passwd => Command::Passwd { name: first },
        _ => Command::Groups { name: first },
    })
}

fn no_args(builtin: Builtin, args: &[Value]) -> Result<(), String> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(alloc::format!("{}: takes no arguments", builtin.name()))
    }
}

/// How a pipeline's result is shown: nothing for no values, one value as itself, several as a
/// list (a list of records is a table); rendered, or as JSON.
pub fn output(values: Vec<Value>, json: bool) -> String {
    let value = match values.len() {
        0 => return String::new(),
        1 => values.into_iter().next().unwrap_or(Value::Null),
        _ => Value::List(values),
    };
    if json {
        json::to_json_pretty(&value)
    } else {
        render::render(&value)
    }
}

/// Reads the schema a program embeds in its `.carv_schema` section.
pub fn embedded_schema(elf: &[u8]) -> Option<Schema> {
    let raw = carv_elf::section(elf, carv_elf::SCHEMA_SECTION).ok()??;
    Schema::decode(raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    fn s(x: &str) -> Value {
        Value::Str(x.to_string())
    }

    fn type_in(ed: &mut LineEditor, bytes: &[u8]) -> (Vec<u8>, Vec<String>) {
        let mut echo = Vec::new();
        let mut lines = Vec::new();
        for &b in bytes {
            if let Some(line) = ed.feed(b, &mut echo) {
                lines.push(line);
            }
        }
        (echo, lines)
    }

    #[test]
    fn editor_echoes_edits_and_finishes_lines() {
        let mut ed = LineEditor::new();
        let (echo, lines) = type_in(&mut ed, b"ecx\x7fho 1\r\nnext\x15ok\n");
        assert_eq!(lines, vec!["echo 1".to_string(), "ok".to_string()]);
        assert_eq!(
            echo,
            b"ecx\x08 \x08ho 1\r\nnext\x08 \x08\x08 \x08\x08 \x08\x08 \x08ok\r\n".to_vec()
        );
        // CR LF is one Enter; a lone LF is another.
        let (_, lines) = type_in(&mut ed, b"a\r\n\n");
        assert_eq!(lines, vec!["a".to_string(), String::new()]);
        assert_eq!(ed.history(), ["echo 1", "ok", "a"]);
    }

    #[test]
    fn editor_browses_history_with_the_arrows() {
        let mut ed = LineEditor::new();
        type_in(&mut ed, b"one\rtwo\rtwo\r   \r");
        assert_eq!(ed.history(), ["one", "two"]);
        // Up twice shows "one", up again rings, down shows "two", down again restores the
        // draft.
        let (echo, lines) = type_in(&mut ed, b"dr\x1b[A\x1b[A\x1b[A");
        assert!(lines.is_empty());
        assert_eq!(ed.line(), "one");
        assert_eq!(
            echo,
            b"dr\x08 \x08\x08 \x08two\x08 \x08\x08 \x08\x08 \x08one\x07".to_vec()
        );
        type_in(&mut ed, b"\x1b[B");
        assert_eq!(ed.line(), "two");
        type_in(&mut ed, b"\x1b[B");
        assert_eq!(ed.line(), "dr");
        let (echo, _) = type_in(&mut ed, b"\x1b[B");
        assert_eq!(echo, vec![BELL]);
        // Up then Enter runs the entry again; it is not added twice.
        let (_, lines) = type_in(&mut ed, b"\x15\x1b[A\r");
        assert_eq!(lines, vec!["two".to_string()]);
        assert_eq!(ed.history(), ["one", "two"]);
        // Other escape sequences (right arrow, F-keys) are ignored whole.
        let (echo, _) = type_in(&mut ed, b"\x1b[C\x1b[15~\x1bOx");
        assert_eq!(echo, b"x".to_vec());
    }

    #[test]
    fn editor_caps_lines_and_history_and_cancels() {
        let mut ed = LineEditor::new();
        let long = vec![b'a'; MAX_LINE + 3];
        let (echo, _) = type_in(&mut ed, &long);
        assert_eq!(ed.line().len(), MAX_LINE);
        assert_eq!(echo.iter().filter(|&&b| b == BELL).count(), 3);
        let (echo, lines) = type_in(&mut ed, b"\x03");
        assert_eq!(lines, vec![String::new()]);
        assert_eq!(echo, b"^C\r\n".to_vec());
        assert!(ed.history().is_empty());
        for i in 0..MAX_HISTORY + 5 {
            type_in(&mut ed, alloc::format!("cmd {i}\r").as_bytes());
        }
        assert_eq!(ed.history().len(), MAX_HISTORY);
        assert_eq!(ed.history()[0], "cmd 5");
    }

    #[test]
    fn parser_splits_stages_and_types_words() {
        let p = parse(r#"echo 1 -2 3.5 x "4" 'a b' "q\"\\\n" --all | count"#).unwrap();
        assert!(!p.json);
        assert_eq!(p.stages.len(), 2);
        assert_eq!(p.stages[0].name, "echo");
        assert_eq!(
            p.stages[0].args,
            vec![
                Value::Int(1),
                Value::Int(-2),
                Value::Float(3.5),
                s("x"),
                s("4"),
                s("a b"),
                s("q\"\\\n"),
                s("--all"),
            ]
        );
        assert_eq!(p.stages[1].name, "count");
        assert!(p.stages[1].args.is_empty());
        // No spaces needed around pipes; quotes join words.
        let p = parse(r#"echo a"b c"d|count"#).unwrap();
        assert_eq!(p.stages[0].args, vec![s("ab cd")]);
        assert_eq!(p.stages.len(), 2);
        assert_eq!(parse("   ").unwrap(), Pipeline::default());
        assert_eq!(literal("."), s("."));
        assert_eq!(literal("1.2.3"), s("1.2.3"));
        assert_eq!(literal("inf"), s("inf"));
    }

    #[test]
    fn parser_takes_grants_and_json() {
        let p = parse("date --grant time --grant vstore x | count --json").unwrap();
        assert_eq!(
            p.stages[0].grants,
            vec!["time".to_string(), "vstore".to_string()]
        );
        assert_eq!(p.stages[0].args, vec![s("x")]);
        assert!(p.json);
        assert!(p.stages[1].args.is_empty());
        // --json before the last stage, or quoted, is an ordinary argument.
        let p = parse("echo --json '--json' | count").unwrap();
        assert!(!p.json);
        assert_eq!(p.stages[0].args, vec![s("--json"), s("--json")]);
    }

    #[test]
    fn parser_rejects_bad_lines() {
        assert_eq!(parse("echo \"a"), Err(ParseError::UnclosedQuote));
        assert_eq!(parse("echo 'a"), Err(ParseError::UnclosedQuote));
        assert_eq!(parse("echo \"a\\"), Err(ParseError::UnclosedQuote));
        assert_eq!(parse("| count"), Err(ParseError::EmptyStage));
        assert_eq!(parse("echo 1 |"), Err(ParseError::EmptyStage));
        assert_eq!(parse("echo || count"), Err(ParseError::EmptyStage));
        assert_eq!(parse("date --grant"), Err(ParseError::GrantWithoutName));
    }

    struct Fake;

    impl Context for Fake {
        fn program_schema(&self, name: &str) -> Option<Schema> {
            (name == "echo").then(|| Schema::new("echo", "Write values"))
        }
        fn programs(&self) -> Vec<String> {
            vec!["echo".to_string()]
        }
        fn history(&self) -> Vec<String> {
            vec!["echo 1".to_string()]
        }
    }

    /// A shell with a console, a `svc` capability and a clock.
    #[derive(Default)]
    struct Machine {
        killed: Vec<String>,
        cleared: bool,
        asked: Vec<Command>,
        left: bool,
    }

    impl Context for Machine {
        fn program_schema(&self, _: &str) -> Option<Schema> {
            None
        }
        fn programs(&self) -> Vec<String> {
            Vec::new()
        }
        fn history(&self) -> Vec<String> {
            Vec::new()
        }
        fn caps(&self) -> Vec<CapRow> {
            vec![CapRow {
                slot: 5,
                kind: "Endpoint".into(),
                rights: 0b110,
                name: "console".into(),
            }]
        }
        fn services(&mut self) -> Result<Vec<Row>, String> {
            Ok(vec![Row {
                name: "cons".into(),
                run: 2,
                state: svcmgr::control::State::Running,
                cpu_ns: 1_000_000,
                memory_used: 4096,
                memory_limit: 4 << 20,
            }])
        }
        fn kill(&mut self, name: &str) -> Result<(), String> {
            if name == "nosuch" {
                return Err("kill: nosuch: no such service".into());
            }
            self.killed.push(name.into());
            Ok(())
        }
        fn now(&mut self) -> Result<i64, String> {
            Ok(1_797_425_107)
        }
        fn uptime(&mut self) -> Result<i64, String> {
            Ok(65)
        }
        fn clear(&mut self) {
            self.cleared = true;
        }
        fn account(&mut self, command: &Command) -> Result<Value, String> {
            self.asked.push(command.clone());
            Ok(match command {
                Command::Groups { .. } => Value::List(vec![s("staff"), s("ops")]),
                _ => s("done"),
            })
        }
        fn logout(&mut self) -> Result<(), String> {
            self.left = true;
            Ok(())
        }
        fn whoami(&mut self) -> Result<User, String> {
            Ok(User {
                name: "alice".into(),
                uid: 1000,
                groups: vec!["staff".into()],
            })
        }
    }

    #[test]
    fn process_builtins() {
        let mut m = Machine::default();
        let caps = run_builtin(Builtin::Caps, &[], vec![], &mut m).unwrap();
        let rec = |pairs: &[(&str, Value)]| {
            Value::Record(
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            )
        };
        assert_eq!(
            caps,
            vec![rec(&[
                ("slot", Value::Int(5)),
                ("type", s("Endpoint")),
                ("rights", s("-wg---")),
                ("name", s("console")),
            ])]
        );
        let ps = run_builtin(Builtin::Ps, &[], vec![], &mut m).unwrap();
        assert_eq!(
            ps,
            vec![rec(&[
                ("name", s("cons")),
                ("run", Value::Int(2)),
                ("state", s("running")),
                ("cpu", Value::Duration(1_000_000)),
                ("memory", Value::Size(4096)),
                ("limit", Value::Size(4 << 20)),
            ])]
        );
        assert_eq!(
            run_builtin(Builtin::Kill, &[s("cons"), s("blkd")], vec![], &mut m),
            Ok(vec![])
        );
        assert_eq!(m.killed, vec!["cons".to_string(), "blkd".to_string()]);
        assert!(run_builtin(Builtin::Kill, &[], vec![], &mut m).is_err());
        assert!(run_builtin(Builtin::Kill, &[s("nosuch")], vec![], &mut m).is_err());
        assert_eq!(
            run_builtin(Builtin::Date, &[], vec![], &mut m),
            Ok(vec![Value::Time(1_797_425_107_000_000_000)])
        );
        assert_eq!(
            run_builtin(Builtin::Uptime, &[], vec![], &mut m),
            Ok(vec![Value::Duration(65_000_000_000)])
        );
        assert!(run_builtin(Builtin::Uptime, &[s("x")], vec![], &mut m).is_err());
        assert_eq!(run_builtin(Builtin::Clear, &[], vec![], &mut m), Ok(vec![]));
        assert!(m.cleared);
        assert_eq!(
            run_builtin(Builtin::Whoami, &[], vec![], &mut m),
            Ok(vec![rec(&[
                ("name", s("alice")),
                ("uid", Value::Int(1000)),
                ("groups", Value::List(vec![s("staff")])),
            ])])
        );
        assert!(run_builtin(Builtin::Whoami, &[], vec![], &mut Fake).is_err());
    }

    #[test]
    fn process_builtins_need_the_shells_capabilities() {
        assert_eq!(
            run_builtin(Builtin::Caps, &[], vec![], &mut Fake),
            Ok(vec![])
        );
        for b in [Builtin::Ps, Builtin::Date, Builtin::Uptime] {
            let e = run_builtin(b, &[], vec![], &mut Fake).unwrap_err();
            assert!(e.contains("start it with uses="), "{e}");
        }
        assert!(run_builtin(Builtin::Kill, &[s("cons")], vec![], &mut Fake).is_err());
        assert_eq!(rights_text(0x3f), "rwgxdv");
        assert_eq!(rights_text(0), "------");
    }

    #[test]
    fn builtins_count_describe_help_and_history() {
        let three = vec![Value::Int(1), Value::Int(2), Value::Int(3)];
        assert_eq!(
            run_builtin(Builtin::Count, &[], three, &mut Fake),
            Ok(vec![Value::Int(3)])
        );
        assert!(run_builtin(Builtin::Count, &[Value::Int(1)], vec![], &mut Fake).is_err());
        let echo = run_builtin(Builtin::Describe, &[s("echo")], vec![], &mut Fake).unwrap();
        assert_eq!(echo, vec![Schema::new("echo", "Write values").to_value()]);
        let count = run_builtin(Builtin::Describe, &[s("count")], vec![], &mut Fake).unwrap();
        assert_eq!(count, vec![Builtin::Count.schema().to_value()]);
        assert!(run_builtin(Builtin::Describe, &[s("nope")], vec![], &mut Fake).is_err());
        assert!(run_builtin(Builtin::Describe, &[], vec![], &mut Fake).is_err());
        let Ok(help) = run_builtin(Builtin::Help, &[], vec![], &mut Fake) else {
            panic!("help failed");
        };
        assert_eq!(
            help,
            vec![s(
                "built-ins: where get select sort-by take first count each to-json from-json \
                 describe help history cd pwd caps ps kill date uptime clear whoami \
                 useradd userdel passwd groups grant logout\nprograms: echo\n\
                 `help <command>` shows one; `<pipeline> --json` prints JSON\n"
            )]
        );
        let help = run_builtin(Builtin::Help, &[s("count")], vec![], &mut Fake).unwrap();
        assert_eq!(help, vec![s(&render::help(&Builtin::Count.schema()))]);
        assert_eq!(
            run_builtin(Builtin::History, &[], vec![], &mut Fake),
            Ok(vec![s("echo 1")])
        );
        for b in Builtin::ALL {
            assert_eq!(Builtin::named(b.name()), Some(b));
            assert_eq!(b.schema().name, b.name());
        }
    }

    #[test]
    fn cd_resolves_and_pwd_shows_the_working_directory() {
        assert_eq!(resolve_dir("/", "home"), "/home");
        assert_eq!(resolve_dir("/home", "a/b/"), "/home/a/b");
        assert_eq!(resolve_dir("/home/a", ".."), "/home");
        assert_eq!(resolve_dir("/home/a", "../../.."), "/");
        assert_eq!(resolve_dir("/home/a", "/system/./x"), "/system/x");
        assert_eq!(resolve_dir("/home", "."), "/home");

        struct Dirs(String);
        impl Context for Dirs {
            fn program_schema(&self, _: &str) -> Option<Schema> {
                None
            }
            fn programs(&self) -> Vec<String> {
                Vec::new()
            }
            fn history(&self) -> Vec<String> {
                Vec::new()
            }
            fn cwd(&self) -> String {
                self.0.clone()
            }
            fn change_dir(&mut self, dir: &str) -> Result<(), String> {
                if dir == "/missing" {
                    return Err("cd: /missing: no such directory".to_string());
                }
                self.0 = dir.to_string();
                Ok(())
            }
        }
        let mut d = Dirs("/".to_string());
        assert_eq!(
            run_builtin(Builtin::Cd, &[s("home")], vec![], &mut d),
            Ok(vec![])
        );
        assert_eq!(
            run_builtin(Builtin::Pwd, &[], vec![], &mut d),
            Ok(vec![s("/home")])
        );
        assert!(run_builtin(Builtin::Cd, &[s("/missing")], vec![], &mut d).is_err());
        assert_eq!(d.0, "/home");
        run_builtin(Builtin::Cd, &[], vec![], &mut d).unwrap();
        assert_eq!(d.0, "/");
        assert!(run_builtin(Builtin::Cd, &[s("a"), s("b")], vec![], &mut d).is_err());
        assert!(run_builtin(Builtin::Pwd, &[s("x")], vec![], &mut d).is_err());
        // Without a store, cd says so.
        assert!(run_builtin(Builtin::Cd, &[s("x")], vec![], &mut Fake).is_err());
    }

    #[test]
    fn user_commands_become_requests_to_authd() {
        let mut m = Machine::default();
        let mut run = |line: &str| {
            let stage = parse(line).unwrap().stages.remove(0);
            let b = Builtin::named(&stage.name).unwrap();
            run_builtin(b, &stage.args, vec![], &mut m)
        };
        assert_eq!(run("useradd alice staff ops"), Ok(vec![s("done")]));
        assert_eq!(run("userdel -r alice"), Ok(vec![s("done")]));
        assert_eq!(run("passwd"), Ok(vec![s("done")]));
        // One value per group, so `groups | count` counts them.
        assert_eq!(run("groups alice"), Ok(vec![s("staff"), s("ops")]));
        for line in [
            "grant",
            "grant /system/policy",
            "grant system/policy write",
            "grant /system/x/../policy 2h",
            "grant /system/policy write 15s",
        ] {
            assert_eq!(run(line), Ok(vec![s("done")]), "{line}");
        }
        assert_eq!(run("logout"), Ok(vec![]));
        for bad in [
            "useradd",
            "useradd Alice",
            "useradd 7",
            "useradd alice -r",
            "userdel -r",
            "userdel alice bob",
            "passwd alice bob",
            "groups ../x",
            "grant /",
            "grant 7",
            "grant /x all 1m",
            "grant /x write 15",
            "grant /x write soon",
            "grant /x write 1m more",
            "logout now",
        ] {
            assert!(run(bad).is_err(), "{bad}");
        }
        let alice = || String::from("alice");
        let grant = |write, secs| Command::Grant {
            path: "system/policy".into(),
            write,
            secs,
        };
        let asked = m.asked.split_off(4);
        assert_eq!(
            asked,
            vec![
                Command::Offers,
                grant(false, None),
                grant(true, None),
                grant(false, Some(7200)),
                grant(true, Some(15)),
            ]
        );
        assert_eq!(
            m.asked,
            vec![
                Command::UserAdd {
                    name: alice(),
                    groups: vec!["staff".into(), "ops".into()]
                },
                Command::UserDel {
                    name: alice(),
                    remove_home: true
                },
                Command::Passwd { name: None },
                Command::Groups {
                    name: Some(alice())
                },
            ]
        );
        assert!(m.left);
        // Without a login there is nobody to ask.
        let no = run_builtin(Builtin::Groups, &[], vec![], &mut Fake);
        assert!(no.unwrap_err().contains("no auth capability"));
        assert!(run_builtin(Builtin::Logout, &[], vec![], &mut Fake).is_err());
    }

    #[test]
    fn output_renders_or_prints_json() {
        assert_eq!(output(vec![], false), "");
        assert_eq!(output(vec![Value::Int(3)], false), "3\n");
        assert_eq!(output(vec![Value::Int(3)], true), "3\n");
        assert_eq!(output(vec![Value::Int(1), Value::Int(2)], false), "1\n2\n");
        assert_eq!(
            output(vec![s("a"), Value::Int(2)], true),
            "[\n  \"a\",\n  2\n]\n"
        );
    }
}
