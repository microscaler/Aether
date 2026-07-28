//! Build script for aether-auth.
#![allow(missing_docs)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The proto contracts live outside this crate, so cargo will not rerun this
    // build script on proto edits unless we say so explicitly. Without these,
    // proto changes leave stale generated code (missing new messages/RPCs).
    println!("cargo:rerun-if-changed=../../proto/aether.proto");
    println!("cargo:rerun-if-changed=../../proto/csi.proto");
    println!("cargo:rerun-if-changed=../../proto/cylon.proto");
    println!("cargo:rerun-if-changed=build.rs");

    tonic_prost_build::configure().compile_protos(
        &["../../proto/aether.proto", "../../proto/csi.proto"],
        &["../../proto"],
    )?;
    tonic_prost_build::configure()
        .compile_protos(&["../../proto/cylon.proto"], &["../../proto"])?;
    Ok(())
}
