use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=launcher/wispr_byte.rc");
    println!("cargo:rerun-if-changed=assets/sayit.ico");
    println!("cargo:rerun-if-changed=src/ui/dashboard.html");

    let out_dir = std::env::var("OUT_DIR").unwrap();
    let res_path = format!("{}/wispr_byte_res.o", out_dir);

    let status = Command::new("windres")
        .args(["launcher/wispr_byte.rc", "-O", "coff", "-o", &res_path])
        .status()
        .expect("Failed to invoke windres");
    if !status.success() {
        panic!("windres failed compiling resource file");
    }
    println!("cargo:rustc-link-arg={}", res_path);
    // Link as Windows GUI subsystem so no console flashes
    println!("cargo:rustc-link-arg=-mwindows");
}
