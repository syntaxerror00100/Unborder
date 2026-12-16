fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.set("FileDescription", "Unborder");
        resource.set("ProductName", "Unborder");
        resource.compile().expect("embedding the icon and version");
    }
}
