//! Make the embedded icheck binaries optional at build time.
//!
//! `embedded/icheck-x86_64` and `embedded/icheck-aarch64` are gitignored
//! build artifacts (see `.gitignore`). A missing binary becomes an empty
//! `&[u8]` constant instead of failing the build, and the runner reports a
//! clear error at verify time when the required architecture is absent.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    for file in ["icheck-x86_64", "icheck-aarch64"] {
        let src = manifest.join("embedded").join(file);
        let dst = out_dir.join(file);
        if src.is_file() {
            fs::copy(&src, &dst).expect("copy embedded icheck binary");
        } else {
            fs::write(&dst, b"").expect("write empty icheck placeholder");
        }
        println!("cargo:rerun-if-changed=embedded/{file}");
    }
}
