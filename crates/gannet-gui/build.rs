//! On Windows, embed the app icon (resource 1, which GPUI shows as the
//! window and taskbar icon). Replace `assets/icon/gannet.ico` to change it.
//! The window also gets the 8 MB stack other systems give it: drawing a deep
//! view can need more than Windows' 1 MB.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon/gannet.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon/gannet.ico");
        if let Err(e) = res.compile() {
            // A build without the Windows SDK's resource compiler still
            // works; it only lacks the icon.
            println!("cargo:warning=app icon not embedded: {e}");
        }
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        }
    }
}
