//! Windows: the launcher's icon and name in the .exe itself (Explorer,
//! the taskbar's pinned icon, Task Manager).

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("FileDescription", "Echo-RS");
        res.set("ProductName", "Echo-RS");
        if let Err(e) = res.compile() {
            println!("cargo:warning=no icon in the exe: {e}");
        }
    }
}
