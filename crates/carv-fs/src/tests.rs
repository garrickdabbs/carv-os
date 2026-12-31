use alloc::string::String;
use alloc::vec;

use carv_value::Value;
use carv_vstore_core::EntryKind;

use super::*;

fn s(x: &str) -> Value {
    Value::from(x)
}

#[test]
fn path_args_lead_only_downwards() {
    assert_eq!(path_arg(&s("a/b")), Ok(String::from("a/b")));
    assert_eq!(path_arg(&s("./a//b/")), Ok(String::from("a/b")));
    assert_eq!(path_arg(&s(".")), Ok(String::new()));
    assert_eq!(path_arg(&Value::Int(2026)), Ok(String::from("2026")));
    assert_eq!(
        path_arg(&Value::Path(String::from("x"))),
        Ok(String::from("x"))
    );
    assert!(path_arg(&s("/home")).unwrap_err().contains("cd /"));
    assert!(path_arg(&s("a/../b")).unwrap_err().contains("upwards"));
    assert!(path_arg(&Value::Bool(true)).is_err());
}

#[test]
fn joins_and_names() {
    assert_eq!(join("", "x"), "x");
    assert_eq!(join("a/b", "x"), "a/b/x");
    assert_eq!(base_name("a/b/c"), "c");
    assert_eq!(base_name("c"), "c");
    assert_eq!(target("src/main.rs", "backup", true), "backup/main.rs");
    assert_eq!(target("src/main.rs", "copy.rs", false), "copy.rs");
    assert!(is_within("a/b", "a"));
    assert!(is_within("a", "a"));
    assert!(is_within("x", ""));
    assert!(!is_within("ab", "a"));
    assert!(!is_within("a", "a/b"));
}

#[test]
fn entries_are_typed_records() {
    let e = entry("notes", EntryKind::File, 12, 1_797_595_200);
    assert_eq!(e.field("name"), Some(&s("notes")));
    assert_eq!(e.field("kind"), Some(&s("file")));
    assert_eq!(e.field("size"), Some(&Value::Size(12)));
    assert_eq!(
        e.field("modified"),
        Some(&Value::Time(1_797_595_200_000_000_000))
    );
    let d = entry("src", EntryKind::Dir, 0, 0);
    assert_eq!(d.field("kind"), Some(&s("dir")));
}

#[test]
fn contents_and_file_bytes() {
    assert_eq!(content(b"hi".to_vec()), s("hi"));
    assert_eq!(content(vec![0xff, 0]), Value::Bytes(vec![0xff, 0]));
    assert_eq!(file_bytes(&[s("hello")]), b"hello");
    assert_eq!(
        file_bytes(&[s("a"), Value::Int(3), Value::Bytes(vec![1])]),
        b"a\n3\n\x01"
    );
    assert_eq!(file_bytes(&[]), b"");
}

#[test]
fn args_split_switches_from_paths() {
    let known = [("-r", "--recursive"), ("-a", "--all")];
    let a = Args::parse(
        "cp",
        &[s("-r"), s("src"), s("--all"), Value::Int(7)],
        &known,
    )
    .unwrap();
    assert!(a.has("--recursive") && a.has("--all"));
    assert_eq!(
        a.paths().unwrap(),
        vec![String::from("src"), String::from("7")]
    );
    let b = Args::parse("rm", &[s("--"), s("-r")], &known).unwrap();
    assert!(!b.has("--recursive"));
    assert_eq!(b.paths().unwrap(), vec![String::from("-r")]);
    assert_eq!(
        Args::parse("rm", &[s("-x")], &known),
        Err(String::from("rm: unknown switch -x"))
    );
    assert_eq!(
        Args::parse("cat", &[s("../x")], &known).unwrap().paths(),
        Err(String::from(
            "cat: ../x: a path cannot lead upwards (cd .. first)"
        ))
    );
    let n = Args::parse_with(
        "undo",
        &[s("f"), s("--before"), s("10m"), s("-r")],
        &known,
        &["--before", "--to"],
    )
    .unwrap();
    assert_eq!(n.option("--before"), Some(&s("10m")));
    assert_eq!(n.option("--to"), None);
    assert!(n.has("--recursive"));
    assert_eq!(n.paths().unwrap(), vec![String::from("f")]);
    assert_eq!(
        Args::parse_with("undo", &[s("--to")], &known, &["--to"]),
        Err(String::from("undo: --to needs a value"))
    );
    // A lone `-` is a name, not a switch.
    assert_eq!(
        Args::parse("cat", &[s("-")], &known).unwrap().paths(),
        Ok(vec![String::from("-")])
    );
}

#[test]
fn every_status_has_text() {
    for raw in 1..=18 {
        let st = Status::from_raw(raw).unwrap();
        assert!(!status_text(st).is_empty());
    }
}

mod history {
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use carv_value::Value;
    use vstore::{ListRecord, LogRecord, SnapshotRecord};

    use crate::EntryKind;
    use crate::history::*;

    fn s(x: &str) -> Value {
        Value::from(x)
    }

    #[test]
    fn before_takes_durations_ago_and_times() {
        assert_eq!(parse_before(&s("10m")), Ok(When::Ago(600)));
        assert_eq!(parse_before(&s("2h")), Ok(When::Ago(7200)));
        assert_eq!(parse_before(&s("1d")), Ok(When::Ago(86_400)));
        assert_eq!(
            parse_before(&Value::Duration(1_500_000_000)),
            Ok(When::Ago(2))
        );
        assert_eq!(parse_before(&s("1970-01-02")), Ok(When::Before(86_400)));
        assert_eq!(
            parse_before(&s("2026-12-18T12:00:00")),
            Ok(When::Before(1_797_595_200))
        );
        assert_eq!(
            parse_before(&Value::Time(1_797_595_200_000_000_000)),
            Ok(When::Before(1_797_595_200))
        );
        for bad in [
            "10",
            "10x",
            "2026-13-01",
            "yesterday",
            "2026-12-18T25:00:00",
        ] {
            assert!(parse_before(&s(bad)).is_err(), "{bad}");
        }
        assert!(parse_before(&Value::Duration(-1)).is_err());
    }

    #[test]
    fn to_takes_a_commit_prefix_and_finds_it() {
        assert_eq!(
            parse_to(&s("ABcd12")),
            Ok(When::Commit(String::from("abcd12")))
        );
        assert_eq!(
            parse_to(&Value::Int(1234)),
            Ok(When::Commit(String::from("1234")))
        );
        assert!(parse_to(&s("abc")).is_err());
        assert!(parse_to(&s("xyz123")).is_err());
        let a = [0xab; 32];
        let mut b = [0xab; 32];
        b[3] = 0;
        assert_eq!(find_commit("abababab", &[a, b]), Ok(a));
        assert_eq!(find_commit("ababab00", &[a, b]), Ok(b));
        assert!(
            find_commit("abab", &[a, b])
                .unwrap_err()
                .contains("several")
        );
        assert!(
            find_commit("ffff", &[a, b])
                .unwrap_err()
                .contains("no commit")
        );
        assert_eq!(hex(&[0x0f, 0xa0]), "0fa0");
    }

    #[test]
    fn log_and_snapshot_records() {
        let r = LogRecord {
            commit: [0x12; 32],
            program: [0xab; 32],
            time: 10,
            principal: 1000,
            budget: 3,
            new_bytes: 4096,
            kind: 0,
            size: 0,
        };
        let named = log_entry(&r, Some("alice"));
        assert_eq!(named.field("principal"), Some(&s("alice")));
        let v = log_entry(&r, None);
        assert_eq!(v.field("principal"), Some(&Value::Int(1000)));
        assert_eq!(v.field("commit"), Some(&s("1212121212121212")));
        assert_eq!(v.field("program"), Some(&s("abababababababab")));
        assert_eq!(v.field("kind"), Some(&s("removed")));
        assert_eq!(v.field("time"), Some(&Value::Time(10_000_000_000)));
        assert_eq!(v.field("new_bytes"), Some(&Value::Size(4096)));
        let snap = snapshot_entry(&SnapshotRecord {
            commit: [1; 32],
            time: 2,
            name: String::from("keep"),
        });
        assert_eq!(snap.field("name"), Some(&s("keep")));
    }

    fn render(changes: &[LineChange]) -> Vec<String> {
        changes
            .iter()
            .map(|c| alloc::format!("{}{} {}", c.op, c.line, c.text))
            .collect()
    }

    #[test]
    fn line_diffs_are_shortest_and_numbered() {
        assert_eq!(diff_lines("a\nb\n", "a\nb\n"), Some(vec![]));
        assert_eq!(
            render(&diff_lines("second draft", "first draft").unwrap()),
            ["-1 second draft", "+1 first draft"]
        );
        assert_eq!(
            render(&diff_lines("a\nb\nc\nd", "a\nc\nd\ne").unwrap()),
            ["-2 b", "+4 e"]
        );
        assert_eq!(render(&diff_lines("", "x\ny").unwrap()), ["+1 x", "+2 y"]);
        assert_eq!(render(&diff_lines("x\ny", "").unwrap()), ["-1 x", "-2 y"]);
        // Applying the script to the old lines gives the new ones.
        let old = "the\nquick\nbrown\nfox\njumps\nover\nthe\nlazy\ndog";
        let new = "a\nquick\nred\nfox\nleaps\nover\nthe\ndog\ntoday";
        let changes = diff_lines(old, new).unwrap();
        // Rebuild: keep the old lines not removed, then insert the added ones at their new
        // positions (in order, so each lands where the new version has it).
        let removed: Vec<usize> = changes
            .iter()
            .filter(|c| c.op == '-')
            .map(|c| c.line)
            .collect();
        let mut out: Vec<&str> = old
            .lines()
            .enumerate()
            .filter(|(n, _)| !removed.contains(&(n + 1)))
            .map(|(_, l)| l)
            .collect();
        for c in changes.iter().filter(|c| c.op == '+') {
            out.insert(c.line - 1, c.text.as_str());
        }
        assert_eq!(out, new.lines().collect::<Vec<_>>());
        assert_eq!(changes.len(), 8);
    }

    #[test]
    fn line_diffs_give_up_past_the_edit_limit() {
        let old: String = (0..400).map(|i| alloc::format!("a{i}\n")).collect();
        let new: String = (0..400).map(|i| alloc::format!("b{i}\n")).collect();
        assert_eq!(diff_lines(&old, &new), None);
    }

    #[test]
    fn listing_diffs_name_new_gone_and_changed_entries() {
        let r = |name: &str, kind, size, mtime| ListRecord {
            kind,
            size,
            mtime,
            name: String::from(name),
        };
        let old = [
            r("a", EntryKind::File, 1, 1),
            r("b", EntryKind::File, 2, 1),
            r("d", EntryKind::Dir, 0, 1),
        ];
        let new = [
            r("a", EntryKind::File, 1, 1),
            r("b", EntryKind::File, 3, 2),
            r("c", EntryKind::File, 5, 2),
        ];
        let changes: Vec<(char, String)> = diff_entries(&old, &new)
            .into_iter()
            .map(|c| (c.op, c.name))
            .collect();
        assert_eq!(
            changes,
            [
                ('~', String::from("b")),
                ('+', String::from("c")),
                ('-', String::from("d"))
            ]
        );
        assert_eq!(
            diff_entries(&old, &old[..1])[0].to_value().field("kind"),
            Some(&s("file"))
        );
    }
}
