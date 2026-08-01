fn main() {
    println!("cargo:rerun-if-changed=resources/winghost-app.rc");
    println!("cargo:rerun-if-changed=resources/app.ico");
    println!("cargo:rerun-if-changed=resources/app.manifest");
    embed_resource::compile("resources/winghost-app.rc", embed_resource::NONE)
        .manifest_required()
        .expect("WinGhost requires its embedded application manifest");
}
