use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("app.res");

    let rc_bin = find_rc_compiler();
    let status = if rc_bin.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase().contains("windres")) {
        let obj_path = out_dir.join("app_res.o");
        let st = Command::new(&rc_bin)
            .current_dir(&manifest_dir)
            .args(["assets/app.rc", "-O", "coff", "-o"])
            .arg(&obj_path)
            .status()
            .expect("failed to invoke windres");
        assert!(st.success(), "windres failed");
        println!("cargo:rustc-link-arg-bins={}", obj_path.display());
        return;
    } else {
        Command::new(&rc_bin)
            .current_dir(&manifest_dir)
            .args(["/no-preprocess", "/FO"])
            .arg(&res_path)
            .arg("assets/app.rc")
            .status()
            .expect("failed to invoke llvm-rc / rc.exe")
    };

    assert!(status.success(), "resource compiler {} failed", rc_bin.display());
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn find_rc_compiler() -> PathBuf {
    let candidates = [
        Path::new(r"C:\Program Files\LLVM\bin\llvm-rc.exe"),
        Path::new("llvm-rc.exe"),
        Path::new("rc.exe"),
        Path::new("windres.exe"),
    ];
    for c in candidates {
        if c.is_absolute() && c.exists() {
            return c.to_path_buf();
        }
        if !c.is_absolute()
            && Command::new(c).arg("/?").output().is_ok()
        {
            return c.to_path_buf();
        }
    }
    PathBuf::from("llvm-rc.exe")
}
