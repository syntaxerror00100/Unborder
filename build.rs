fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/unborder.manifest");
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.set_manifest_file("assets/unborder.manifest");
        resource.set("FileDescription", "Unborder");
        resource.set("ProductName", "Unborder");
        resource.set("CompanyName", "syntaxerror00100");
        resource.set("LegalCopyright", "Copyright (c) 2026 syntaxerror00100");
        resource.compile().expect("embedding the icon and version");
        leave_out_default_manifest();
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // See `_load_config_used` in src/platform/windows/mod.rs.
            println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
        }
    }
}

/// GCC adds a manifest of its own to every program, and there must not be two. It takes the first
/// one with this name that it finds, so this is an object file with nothing in it.
#[cfg(windows)]
fn leave_out_default_manifest() {
    let get = |name| std::env::var(name).expect("cargo sets it");
    if get("CARGO_CFG_TARGET_ENV") != "gnu" || get("CARGO_CFG_TARGET_ARCH") != "x86_64" {
        return;
    }
    let folder = get("OUT_DIR");
    let mut empty = [0; 20];
    empty[..2].copy_from_slice(&0x8664_u16.to_le_bytes()); // The processor it is for.
    let file = std::path::Path::new(&folder).join("default-manifest.o");
    std::fs::write(file, empty).expect("writing an empty object file");
    println!("cargo:rustc-link-arg=-B{folder}");
}
