//! Golden tests for the shell's pipeline operators (P6.4): every operator has a file in
//! `tests/golden/` holding lines run over a fixed directory listing and what the shell prints
//! for each (rendered, or JSON with `--json`). `UPDATE_GOLDEN=1 cargo test -p sh --test golden`
//! rewrites the files; review the diff before committing it.

use std::fs;
use std::path::PathBuf;

use carv_value::Value;
use carv_value::schema::Schema;
use sh::{Builtin, Context};

/// No programs: the golden lines use built-ins only.
struct NoPrograms;

impl Context for NoPrograms {
    fn program_schema(&self, _: &str) -> Option<Schema> {
        None
    }
    fn programs(&self) -> Vec<String> {
        Vec::new()
    }
    fn history(&self) -> Vec<String> {
        Vec::new()
    }
}

/// 2026-12-18 12:00:00 UTC, in nanoseconds.
const NOON: i64 = 1_797_595_200_000_000_000;
const HOUR: i64 = 3_600_000_000_000;

/// The stream every line starts with: what `ls /home/alice` might write.
fn listing() -> Vec<Value> {
    let entry = |name: &str, kind: &str, size: u64, hours_ago: i64, owner: &str, uid: i64| {
        Value::record([
            ("name", Value::from(name)),
            ("kind", Value::from(kind)),
            ("size", Value::Size(size)),
            ("modified", Value::Time(NOON - hours_ago * HOUR)),
            (
                "owner",
                Value::record([("name", Value::from(owner)), ("uid", Value::Int(uid))]).unwrap(),
            ),
        ])
        .unwrap()
    };
    vec![
        entry("notes.txt", "file", 1536, 2, "alice", 1000),
        entry("photos", "dir", 4096, 30, "alice", 1000),
        entry("todo", "file", 12, 1, "alice", 1000),
        entry("big.iso", "file", 5_000_000, 200, "root", 0),
        entry("readme.md", "file", 900, 5, "bob", 1001),
    ]
}

/// What the shell prints for `line` run over [`listing`] (no input if it starts with
/// `from-json`).
fn run(line: &str) -> String {
    let pipeline = match sh::parse(line) {
        Ok(p) => p,
        Err(e) => return format!("sh: {e}\n"),
    };
    let mut values = match pipeline.stages.first() {
        Some(s) if s.name == "from-json" => Vec::new(),
        _ => listing(),
    };
    for stage in &pipeline.stages {
        let Some(b) = Builtin::named(&stage.name) else {
            return format!("sh: {}: no such command\n", stage.name);
        };
        match sh::run_builtin(b, &stage.args, values, &mut NoPrograms) {
            Ok(v) => values = v,
            Err(e) => return format!("{e}\n"),
        }
    }
    sh::output(values, pipeline.json)
}

/// The lines each operator's golden file runs.
const CASES: &[(&str, &[&str])] = &[
    (
        "where",
        &[
            "where size > 1KB | get name",
            "where size <= 1.5KiB | get name",
            "where kind == dir | get name",
            "where kind != file | count",
            "where name =~ .txt | get name",
            "where owner.uid >= 1000 | get name,owner.name",
            "where modified > 2026-12-18T06:00:00 | get name",
            "where modified < 2026-12-17 | get name",
            "where nosuch == 1 | count",
            "where size > lots | count",
            "where size ~ 1",
            "where size >",
        ],
    ),
    (
        "get",
        &[
            "get name",
            "get name,size",
            "get name kind",
            "get owner.name",
            "get size --json",
            "get nosuch",
            "get",
        ],
    ),
    (
        "select",
        &[
            "select name size",
            "select name,owner.uid",
            "select name nosuch | first",
            "select",
        ],
    ),
    (
        "sort-by",
        &[
            "sort-by size | get name,size",
            "sort-by size -r | get name,size",
            "sort-by name | get name",
            "sort-by modified --reverse | get name,modified",
            "from-json '[3, 1.5, \"b\", null, true, 2]' | sort-by it --json",
            "sort-by",
            "sort-by a b",
        ],
    ),
    (
        "take",
        &[
            "take 2 | get name",
            "take 0",
            "sort-by size -r | take 1 | get name",
            "take 99 | count",
            "take",
            "take -1",
        ],
    ),
    (
        "first",
        &[
            "first",
            "first | get name",
            "first 3 | get name",
            "first 0 | count",
            "first x",
        ],
    ),
    (
        "count",
        &[
            "count",
            "where kind == file | count",
            "from-json '[]' | count",
            "count 3",
        ],
    ),
    (
        "each",
        &[
            "each get name",
            "each select name size",
            "take 2 | each to-json -c",
            "each where size > 1KB | get name",
            "each nosuch",
            "each",
        ],
    ),
    (
        "to-json",
        &[
            "first | to-json",
            "take 2 | get name | to-json --compact",
            "get size | to-json -c",
            "from-json '[]' | to-json",
            "to-json --pretty",
        ],
    ),
    (
        "from-json",
        &[
            "from-json '{\"a\": 1, \"b\": [true, null, 2.5]}'",
            "from-json '[1, 2, 3]' | count",
            "from-json '[{\"n\": \"x\", \"v\": 2}, {\"n\": \"y\", \"v\": 1}]' | sort-by v",
            "take 2 | to-json | from-json | get name",
            "from-json '{\"a\": 1, \"a\": 2}'",
            "from-json '[1,'",
            "first | from-json",
        ],
    ),
];

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn check(op: &str, lines: &[&str]) {
    let builtin = Builtin::named(op).expect("a built-in");
    let mut text = format!("# {op}: {}\n", builtin.schema().summary);
    for line in lines {
        text.push_str(&format!("\n> {line}\n{}", run(line)));
    }
    let path = golden_dir().join(format!("{op}.txt"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&path, &text).expect("writing a golden file");
        return;
    }
    let want = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (run with UPDATE_GOLDEN=1)", path.display()));
    assert_eq!(text, want, "{op}: output differs from {}", path.display());
}

#[test]
fn every_operator_has_a_golden_file() {
    for b in Builtin::ALL {
        let operator = !matches!(
            b,
            Builtin::Describe
                | Builtin::Help
                | Builtin::History
                | Builtin::Cd
                | Builtin::Pwd
                | Builtin::Caps
                | Builtin::Ps
                | Builtin::Kill
                | Builtin::Date
                | Builtin::Uptime
                | Builtin::Clear
                | Builtin::Whoami
                | Builtin::UserAdd
                | Builtin::UserDel
                | Builtin::Passwd
                | Builtin::Groups
                | Builtin::Grant
                | Builtin::Logout
        );
        assert_eq!(
            CASES.iter().any(|(op, _)| *op == b.name()),
            operator,
            "{}",
            b.name()
        );
    }
}

#[test]
fn operators_match_their_golden_files() {
    for (op, lines) in CASES {
        check(op, lines);
    }
}
