use std::{env, fs, path::PathBuf};

use carv_value::schema::{Arg, Schema, Type};

/// The capability names `carv_fs` defines (`CAP_READ`, `CAP_WRITE`): the shell grants a
/// program asking for one a capability for the working directory.
#[allow(dead_code)]
const CAP_READ: &str = "vstore:read";
#[allow(dead_code)]
const CAP_WRITE: &str = "vstore:write";

/// The command schema `carv_rt::entry!` embeds in the `.carv_schema` section (P6.2).
fn schema() -> Schema {
    Schema::new(
        "write",
        "Write the pipeline's values to a file (text as is, bytes raw, others as JSON)",
    )
    .with_arg(Arg::positional("path", Type::Path, "The file to write").required())
    .with_arg(Arg::switch(
        "append",
        "Add to the end of the file instead (also -a)",
    ))
    .with_input(Type::Any)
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
