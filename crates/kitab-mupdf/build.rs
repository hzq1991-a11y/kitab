use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=src/writer_close.c");
    println!("cargo:rerun-if-changed=src/device_close.c");
    println!("cargo:rerun-if-env-changed=KITAB_MUPDF_INCLUDE");
    let include = env::var_os("KITAB_MUPDF_INCLUDE")
        .map(PathBuf::from)
        .or_else(|| {
            let home = env::var_os("CARGO_HOME")
                .map(PathBuf::from)
                .or_else(|| env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".cargo")))?;
            for registry in fs::read_dir(home.join("registry/src")).ok()?.flatten() {
                let path = registry.path().join("mupdf-sys-0.8.0/mupdf/include");
                if path.join("mupdf/fitz.h").is_file() {
                    return Some(path);
                }
            }
            None
        })
        .expect("MuPDF 0.8 headers unavailable; set KITAB_MUPDF_INCLUDE to mupdf/include");
    cc::Build::new()
        .file("src/writer_close.c")
        .file("src/device_close.c")
        .include(include)
        .compile("kitab_writer_close");
}
