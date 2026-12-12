use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=protocols/virtual-keyboard-unstable-v1.xml");
    println!("cargo:rerun-if-changed=src/vkb_shim.c");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let xml = PathBuf::from("protocols/virtual-keyboard-unstable-v1.xml");
    let hdr = out_dir.join("virtual-keyboard-unstable-v1-client-protocol.h");
    let code = out_dir.join("virtual-keyboard-unstable-v1-protocol.c");

    assert!(
        Command::new("wayland-scanner")
            .args(["client-header", xml.to_str().unwrap(), hdr.to_str().unwrap()])
            .status()
            .expect("run wayland-scanner client-header")
            .success(),
        "wayland-scanner client-header failed"
    );
    assert!(
        Command::new("wayland-scanner")
            .args(["private-code", xml.to_str().unwrap(), code.to_str().unwrap()])
            .status()
            .expect("run wayland-scanner private-code")
            .success(),
        "wayland-scanner private-code failed"
    );

    let proto_o = out_dir.join("vkb_proto.o");
    let shim_o = out_dir.join("vkb_shim.o");
    let lib_a = out_dir.join("libvkb_shim.a");

    assert!(
        Command::new("gcc")
            .args(["-O2", "-fPIC", "-c", code.to_str().unwrap(), "-o", proto_o.to_str().unwrap()])
            .status()
            .expect("compile protocol")
            .success()
    );
    assert!(
        Command::new("gcc")
            .args([
                "-O2",
                "-Wall",
                "-Wextra",
                "-fPIC",
                "-I",
                out_dir.to_str().unwrap(),
                "-c",
                "src/vkb_shim.c",
                "-o",
                shim_o.to_str().unwrap(),
            ])
            .status()
            .expect("compile vkb_shim.c")
            .success()
    );
    assert!(
        Command::new("ar")
            .args([
                "rcs",
                lib_a.to_str().unwrap(),
                proto_o.to_str().unwrap(),
                shim_o.to_str().unwrap(),
            ])
            .status()
            .expect("ar libvkb_shim.a")
            .success()
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=vkb_shim");
    for lib in ["wayland-client", "asound"] {
        println!("cargo:rustc-link-lib={lib}");
    }
}
