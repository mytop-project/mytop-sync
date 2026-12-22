//! Android apps following the person between their paired devices
//! (mytop-project/tracker#1012, convergence step C2; docs/APPS.md).
//!
//! The protocol and the offer itself are `sync-core`'s `apps` module. This
//! crate is what a device keeps and does around it:
//!
//! - [`store`]: the offers other devices made to this one and those it made, on disk;
//! - [`data`]: an app's data as one archive, out and back in;
//! - [`apk`]: an APK's package, version, signers and ABIs, read without Android;
//! - [`atl`]: Android apps run by ATL on Linux (Lavender, Lilac): listing,
//!   offering and installing them.
//!
//! OniiDroid uses [`store`] and the protocol; Android itself installs there.

pub mod apk;
pub mod atl;
pub mod data;
pub mod store;

pub use droidtop_agent_core::apps::{AppFile, AppOffer, OfferState, Outcome};

/// Whether [`name`] looks like an Android ABI directory name (`arm64-v8a`).
pub fn is_abi_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 32 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Whether ATL is running [`package`] in this session: a process started
/// with `--gapplication-app-id <package>`, as ATL's menu entries start apps.
/// Always false where processes cannot be read this way (not Linux).
pub fn running(package: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(procs) = std::fs::read_dir("/proc") else { return false };
        for p in procs.flatten() {
            if !p.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(cmdline) = std::fs::read(p.path().join("cmdline")) else { continue };
            let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
            if args.windows(2).any(|w| w[0] == b"--gapplication-app-id" && w[1] == package.as_bytes()) {
                return true;
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = package;
        false
    }
}
