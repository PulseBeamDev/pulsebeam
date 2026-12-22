fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure().compile_protos(
        &["proto/regional_control.proto", "proto/fabric.proto"],
        &["proto"],
    )?;
    Ok(())
}
