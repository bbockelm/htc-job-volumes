use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rustc-link-lib=cephfs");
    bindgen::Builder::default()
        .header_contents("wrapper.h", "#include <cephfs/libcephfs.h>\n")
        .clang_arg("-D_FILE_OFFSET_BITS=64")
        .allowlist_function("ceph_.*")
        .allowlist_var("CEPH_(STATX|SETATTR)_.*")
        .layout_tests(false)
        .generate()
        .expect("cannot generate libcephfs bindings")
        .write_to_file(PathBuf::from(env::var("OUT_DIR").unwrap()).join("ceph.rs"))
        .expect("cannot write bindings");
}
