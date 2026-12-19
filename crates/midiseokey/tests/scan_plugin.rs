//! Regression coverage for the scanner subprocess used by the application.
use std::process::Command;

#[test]
fn vst3_scanner_rejects_a_manifest_without_writing_a_descriptor() -> std::io::Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_midiseokey"))
        .args(["--scan-plugin", "vst3", "Cargo.toml"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
    Ok(())
}
