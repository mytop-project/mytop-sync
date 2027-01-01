//! Links the shared library libonii-sync (mytop-project/tracker#1041), never a static copy.
//!
//! The library comes from the system (the libonii-sync package installs it with its development link
//! libonii-sync.so), or from the folder named by ONII_SYNC_LIB_DIR, laid out the same way. On Windows it is
//! onii_sync.dll with its import library, and on Android libonii_sync.so.
fn main() {
    println!("cargo:rerun-if-env-changed=ONII_SYNC_LIB_DIR");
    if let Ok(dir) = std::env::var("ONII_SYNC_LIB_DIR") {
        println!("cargo:rustc-link-search=native={dir}");
    }
    match std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default().as_str() {
        "windows" => println!("cargo:rustc-link-lib=dylib=onii_sync.dll"),
        "android" => println!("cargo:rustc-link-lib=dylib=onii_sync"),
        _ => println!("cargo:rustc-link-lib=dylib=onii-sync"),
    }
}
