fn main() {
    // VERIFY's reference list is made on the maintainer's PC (`launcher --make-reference`) and never
    // published; without it the build gets an empty one (every check then says "not supported").
    let reference = std::path::Path::new("reference.txt");
    if !reference.exists() {
        let _ = std::fs::write(reference, "");
    }
    println!("cargo:rerun-if-changed=reference.txt");
    // The icon is yours to add (assets/icon.ico): no game art is shipped.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") && std::path::Path::new("assets/icon.ico").exists() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon not embedded: {e}");
        }
    }
}
