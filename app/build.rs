// Embeds the application manifest (per-monitor DPI aware v2) so SendInput's
// virtual-desktop coordinates match DXGI's physical pixels.
fn main() {
    println!("cargo:rerun-if-changed=remote.rc");
    println!("cargo:rerun-if-changed=remote.exe.manifest");
    println!("cargo:rerun-if-changed=assets/remote.ico");
    embed_resource::compile("remote.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
