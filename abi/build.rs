//! The shared library's name (mytop-project/tracker#1035, 7.2; #1041 S7): on Linux the soname is libonii-sync.so.<ABI>, the
//! major version or in 0.x the minor, so a breaking release installs beside the old one. Android loads an APK's
//! libraries by their plain file name, so there it is libonii_sync.so. On Linux and macOS it finds the two libraries it
//! links (libonii-net, libonii-windowcast) in its own folder too.
fn main() {
    let version = std::env::var("CARGO_PKG_VERSION").expect("cargo sets the package version");
    let mut parts = version.split('.');
    let major = parts.next().unwrap_or("0");
    let minor = parts.next().unwrap_or("0");
    let abi = if major == "0" { format!("0.{minor}") } else { major.to_owned() };
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    println!("cargo:rerun-if-changed=build.rs");
    if target_os == "linux" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libonii-sync.so.{abi}");
        // libonii-net and libonii-windowcast beside it are found: a portable layout (a tarball's lib folder) has the
        // three side by side, and the system's library folder is where a package puts them.
        println!("cargo:rustc-cdylib-link-arg=-Wl,-rpath,$ORIGIN");
    } else if target_os == "macos" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-rpath,@loader_path");
    } else if target_os == "android" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libonii_sync.so");
    }
}
