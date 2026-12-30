use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/tray.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("app.res");
    let status = Command::new("windres")
        .args(["-O", "coff", "-i", "assets/app.rc", "-o"])
        .arg(&out)
        .status()
        .expect("windres not found (Strawberry Perl / MinGW)");
    assert!(status.success(), "windres failed");
    println!("cargo:rustc-link-arg={}", out.display());
}
