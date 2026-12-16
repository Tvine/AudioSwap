use std::{env, process::Command};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "windows" {
        return;
    }
    println!("cargo:rerun-if-changed=windows/app.rc");
    println!("cargo:rerun-if-changed=windows/AudioSwap.ico");
    let file = format!("{}/icon.res", env::var("OUT_DIR").unwrap());
    let status = if env::var("CARGO_CFG_TARGET_ENV").unwrap() == "msvc" {
        Command::new("rc.exe")
            .args(["/nologo", "/fo", &file, "windows/app.rc"])
            .status()
    } else {
        Command::new(env::var("WINDRES").unwrap_or("x86_64-w64-mingw32-windres".into()))
            .args(["-i", "windows/app.rc", "-O", "coff", "-o", &file])
            .status()
    };
    assert!(status.expect("Windows resource compiler").success());
    println!("cargo:rustc-link-arg-bin=AudioSwap={file}");
}
