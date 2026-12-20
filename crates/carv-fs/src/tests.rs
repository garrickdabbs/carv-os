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
    // A lone `-` is a name, not a switch.
    assert_eq!(
        Args::parse("cat", &[s("-")], &known).unwrap().paths(),
        Ok(vec![String::from("-")])
    );
}

#[test]
fn every_status_has_text() {
    for raw in 1..=17 {
        let st = Status::from_raw(raw).unwrap();
        assert!(!status_text(st).is_empty());
    }
}
