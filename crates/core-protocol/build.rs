//! Compiles the Protobuf protocol into Rust types.
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("../..");
    let protos = [
        root.join("proto/control/v1/control.proto"),
        root.join("proto/media/v1/media.proto"),
    ];
    for path in &protos {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let proto_root = root.join("proto").to_string_lossy().into_owned();
    let mut config = prost_build::Config::new();
    config.compile_protos(
        &protos
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        &[proto_root],
    )?;
    Ok(())
}
