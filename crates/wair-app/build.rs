fn main() {
    // Rune's layout recurses deeply; a debug build overflows Windows' default 1 MB main-thread stack
    // as soon as the popup shows.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
}
