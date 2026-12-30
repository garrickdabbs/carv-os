use std::{env, fs, path::PathBuf};

use carv_value::schema::{Arg, Schema, Type};

/// `carv_fs::CAP_READ`: the shell grants a program asking for it a capability for the
/// working directory.
const CAP_READ: &str = "vstore:read";

/// `authd::request::CAP_NAMES`: the shell passes on its capability to look up user names.
const CAP_NAMES: &str = "auth:names";

/// The command schema `carv_rt::entry!` embeds in the `.carv_schema` section (P6.2).
fn schema() -> Schema {
    Schema::new(
        "log",
        "List the commits that changed a path, newest first: who, which program, when",
    )
    .with_arg(Arg::positional(
        "path",
        Type::Path,
        "The file or directory (default: the working directory)",
    ))
    .with_output(Type::Table(vec![
        ("commit".into(), Type::Str),
        ("time".into(), Type::Time),
        // The user's name, or the uid if nobody has it (any more).
        ("principal".into(), Type::Any),
        ("program".into(), Type::Str),
        ("kind".into(), Type::Str),
        ("size".into(), Type::Size),
        ("new_bytes".into(), Type::Size),
    ]))
    .with_cap(CAP_READ)
    .with_cap(CAP_NAMES)
}

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set"));
    fs::write(out.join("carv_schema.cbor"), schema().encode()).expect("writing the schema");

    let linker = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set"))
        .join("../../crates/carv-rt/linker.ld");
    println!("cargo:rerun-if-changed={}", linker.display());
    if env::var("TARGET").as_deref() == Ok("x86_64-unknown-none") {
        println!("cargo:rustc-link-arg-bins=-T{}", linker.display());
    }
}
