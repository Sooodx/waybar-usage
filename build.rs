use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=HOME");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");

    // Ensure ~/.local/bin/waybar-usage finds user-local libgtk4-layer-shell.so in ~/.local/lib
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib");

    if let Some(home) = env::var_os("HOME") {
        let local_lib = PathBuf::from(home).join(".local/lib");
        if local_lib.is_dir() {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", local_lib.display());
        }
    }

    // gtk4-layer-shell must be loaded before libwayland-client so its Wayland shims interpose cleanly.
    println!("cargo:rustc-link-arg=-Wl,--no-as-needed");
    println!("cargo:rustc-link-lib=gtk4-layer-shell");
}
