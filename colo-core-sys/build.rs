//! Build `colo-core` with CMake and link it into Rust.
//!
//! This is the bridge the plan calls `colo-ffi`: the C core stays the
//! implementation, Rust only gets a thin ABI. No extra crate is needed; the
//! build script shells out to CMake and pkg-config.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn run(command: &mut Command, what: &str) {
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("failed to run {what}: {error}"));
    assert!(status.success(), "{what} failed with {status}");
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let core = manifest.parent().unwrap().join("colo-core");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let build = out.join("colo-core-build");
    println!("cargo:rerun-if-changed={}", core.join("src").display());
    println!("cargo:rerun-if-changed={}", core.join("include").display());
    println!(
        "cargo:rerun-if-changed={}",
        core.join("CMakeLists.txt").display()
    );

    run(
        Command::new("cmake")
            .arg("-S")
            .arg(&core)
            .arg("-B")
            .arg(&build)
            .arg("-DCMAKE_BUILD_TYPE=Release"),
        "cmake configure",
    );
    run(
        Command::new("cmake")
            .arg("--build")
            .arg(&build)
            .arg("--parallel"),
        "cmake build",
    );

    println!("cargo:rustc-link-search=native={}", build.display());
    println!("cargo:rustc-link-lib=static=colo_core");

    // Static C library: pull in its C dependencies from pkg-config.
    for package in ["glib-2.0", "sqlite3", "json-glib-1.0", "libcurl", "luajit"] {
        let output = Command::new("pkg-config")
            .args(["--libs", package])
            .output()
            .unwrap_or_else(|error| panic!("pkg-config {package} failed: {error}"));
        assert!(output.status.success(), "pkg-config {package} failed");
        for flag in String::from_utf8_lossy(&output.stdout).split_whitespace() {
            if let Some(path) = flag.strip_prefix("-L") {
                println!("cargo:rustc-link-search=native={path}");
            } else if let Some(lib) = flag.strip_prefix("-l") {
                println!("cargo:rustc-link-lib={lib}");
            }
        }
    }
    // GLib and SQLite need the C runtime pieces even in a static link.
    for lib in ["pthread", "m", "dl"] {
        println!("cargo:rustc-link-lib={lib}");
    }
}
