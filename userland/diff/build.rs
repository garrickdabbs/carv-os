use std::{env, fs, path::PathBuf};

use carv_value::schema::{Arg, Schema, Type};

/// `carv_fs::CAP_READ`: the shell grants a program asking for it a capability for the
/// working directory.
const CAP_READ: &str = "vstore:read";

/// The command schema `carv_rt::entry!` embeds in the `.carv_schema` section (P6.2).
fn schema() -> Schema {
    Schema::new(
        "diff",
        "Show how a file or directory changed since a commit or time (default: its last change)",
    )
    .with_arg(Arg::positional("path", Type::Path, "The file or directory").required())
    .with_arg(Arg::named(
        "to",
        Type::Str,
        "Compare with this commit (an ID or prefix from log)",
    ))
    .with_arg(Arg::named(
        "before",
        Type::Str,
        "Compare with how it was before a time (2026-12-20T10:30:00) or a duration ago (10m)",
    ))
    .with_output(Type::Any)
    .with_cap(CAP_READ)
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
