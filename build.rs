fn main() {
    #[cfg(windows)]
    {
        if std::path::Path::new("assets/icons/icon.ico").exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/icons/icon.ico");
            res.set("FileDescription", "Spearmint two-pane filer");
            res.set("ProductName", "Spearmint");
            if let Err(e) = res.compile() {
                println!("cargo:warning=failed to embed Windows resources: {e}");
            }
        }
    }
}
