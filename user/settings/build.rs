use std::process::Command;

fn link_pkg(pkg: &str, fallback: &[&str]) {
    if let Ok(out) = Command::new("pkg-config").args(["--libs", pkg]).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            for tok in s.split_whitespace() {
                if let Some(lib) = tok.strip_prefix("-l") {
                    println!("cargo:rustc-link-lib={lib}");
                } else if let Some(dir) = tok.strip_prefix("-L") {
                    println!("cargo:rustc-link-search=native={dir}");
                }
            }
            return;
        }
    }
    for lib in fallback {
        println!("cargo:rustc-link-lib={lib}");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=../rootfs/theme/gtk-3.0/gtk.css");
    link_pkg("gtk+-3.0", &["gtk-3", "gdk-3", "cairo", "gobject-2.0", "glib-2.0"]);
    link_pkg("alsa", &["asound"]);
}
