//! Stamp the build (CI build number, commit) for `vibed --version`.

include!("../../build-support/stamp.rs");

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    stamp_build();
}
