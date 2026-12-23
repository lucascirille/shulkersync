fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.png");

    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/icon.ico");
            res.set("ProductName", "ShulkerSync");
            res.set(
                "FileDescription",
                "ShulkerSync — Universal Minecraft Modpack Synchronizer",
            );
            if let Err(err) = res.compile() {
                println!("cargo:warning=failed to embed Windows icon resource: {err}");
            }
        }
    }
}
