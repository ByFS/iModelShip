//! Embedded icheck binaries for the target machines.
//!
//! These are static-musl builds from the iCheck repo, copied into
//! `embedded/` at build time (they are gitignored — see `.gitignore`).
//! Rebuild with, in `/data/iCheck`:
//!   cargo build --release --target x86_64-unknown-linux-musl
//!   cargo build --release --target aarch64-unknown-linux-musl
//! and copy the outputs to `embedded/icheck-x86_64` / `embedded/icheck-aarch64`.
//!
//! `build.rs` copies whichever binaries are present into `OUT_DIR` and emits
//! an empty placeholder for the missing ones, so the crate builds even on a
//! fresh clone without the artifacts. The runner checks `is_empty()` and
//! reports a clear error when a required architecture is absent.

/// The x86_64 static icheck binary, or empty when not present at build time.
pub static ICHECK_X86_64: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icheck-x86_64"));

/// The aarch64 static icheck binary, or empty when not present at build time.
pub static ICHECK_AARCH64: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icheck-aarch64"));
