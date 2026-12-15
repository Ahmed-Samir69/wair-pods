//! Compiles the vendored liblc3 (`liblc3/PROVENANCE.txt`) into a static library for `codec::lc3`.

fn main() {
    const FILES: [&str; 12] = ["attdet", "bits", "bwdet", "energy", "lc3", "ltpf", "mdct", "plc", "sns", "spec", "tables", "tns"];
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo")).join("liblc3");
    let no_export = dir.join("no_export.h");
    let mut build = cc::Build::new();
    build.include(dir.join("include")).warnings(false).opt_level(2);
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if msvc {
        build.flag("/std:c11").flag("/fp:fast").flag("/wd4244").flag("/wd4305").flag(format!("/FI{}", no_export.display()));
    } else {
        build.flag("-std=c11").flag("-ffast-math").flag("-include").flag(no_export.display().to_string());
    }
    for f in FILES {
        build.file(dir.join("src").join(format!("{f}.c")));
    }
    build.compile("lc3");
    println!("cargo:rerun-if-changed=liblc3");
}
