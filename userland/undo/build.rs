use std::{env, fs, path::PathBuf};

use carv_value::schema::{Arg, Schema, Type};

/// `carv_fs::CAP_WRITE`: the shell grants a program asking for it a capability for the
/// working directory.
const CAP_WRITE: &str = "vstore:write";

/// The command schema `carv_rt::entry!` embeds in the `.carv_schema` section (P6.2).
fn schema() -> Schema {
    Schema::new(
        "undo",
        "Undo the last change to a path, or put it back to a commit or time",
    )
    .with_arg(Arg::positional("paths", Type::Path, "What to put back").required())
    .with_arg(Arg::named(
        "to",
        Type::Str,
        "Put it back to this commit (an ID or prefix from log)",
    ))
    .with_arg(Arg::named(
        "before",
        Type::Str,
        "Put it back to how it was before a time (2026-12-20T10:30:00) or a duration ago (10m)",
    ))
    .with_cap(CAP_WRITE)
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
