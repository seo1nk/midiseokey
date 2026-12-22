//! Puts the icon into the Windows app.

fn main() -> Result<(), String> {
    println!("cargo:rerun-if-changed=../../packaging/windows/midiseokey.rc");
    println!("cargo:rerun-if-changed=../../packaging/icon/midiseokey.ico");
    embed_resource::compile(
        "../../packaging/windows/midiseokey.rc",
        embed_resource::NONE,
    )
    .manifest_required()
    .map_err(|err| err.to_string())
}
