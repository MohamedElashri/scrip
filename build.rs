use std::{env, path::PathBuf, process::Command};

fn main() {
    let resource = "packaging/scrip.gresource.xml";
    println!("cargo:rerun-if-changed={resource}");
    println!("cargo:rerun-if-changed=packaging/icons");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo build directory"));
    let status = Command::new("glib-compile-resources")
        .args([resource, "--sourcedir=packaging", "--target"])
        .arg(output.join("scrip.gresource"))
        .status()
        .expect("glib-compile-resources is required to build Scrip");
    assert!(status.success(), "could not compile Scrip's icon resource");
}
