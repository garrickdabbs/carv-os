use std::{env, fs, path::PathBuf};

use carv_value::schema::{Arg, Schema, Type};

/// `carv_fs::CAP_WRITE`: the shell grants a program asking for it a capability for the
/// working directory.
const CAP_WRITE: &str = "vstore:write";

/// The command schema `carv_rt::entry!` embeds in the `.carv_schema` section (P6.2).
fn schema() -> Schema {
    Schema::new(
        "snapshot",
        "List the volume's snapshots, or take or delete one (from the top: cd / first)",
    )
    .with_arg(Arg::positional(
        "name",
        Type::Str,
        "The snapshot to take (of the newest commit) or delete; none lists them",
    ))
    .with_arg(Arg::switch(
        "delete",
        "Delete the snapshot instead (also -d)",
    ))
    .with_output(Type::Table(vec![
        ("name".into(), Type::Str),
        ("commit".into(), Type::Str),
        ("time".into(), Type::Time),
    ]))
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
