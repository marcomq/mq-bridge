//! Compiles proto/benchmark.proto into a FileDescriptorSet embedded by main.rs.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=proto/benchmark.proto");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("benchmark.bin");
    let protoc = protoc_bin_vendored::protoc_bin_path().expect("vendored protoc");
    let status = Command::new(protoc)
        .args(["--include_imports", "-I", "proto", "--descriptor_set_out"])
        .arg(&out)
        .arg("proto/benchmark.proto")
        .status()
        .expect("run protoc");
    assert!(status.success(), "protoc failed");
}
