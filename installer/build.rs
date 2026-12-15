// Embeds the manifest (asInvoker, DPI aware, modern dialogs) and checks that the
// release remote.exe this installer carries has been built.
fn main() {
    println!("cargo:rerun-if-changed=setup.rc");
    println!("cargo:rerun-if-changed=setup.exe.manifest");
    let exe = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release/remote.exe");
    println!("cargo:rerun-if-changed={}", exe.display());
    if !exe.exists() {
        panic!(
            "{} is missing: run build-installer.ps1 (or `cargo build -p app --release` first)",
            exe.display()
        );
    }
    embed_resource::compile("setup.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
