#!/usr/bin/env bash
# Builds libonii-sync from this checkout and lays it out where onii-sync-sys links and programs run against it, so
# a program that calls the library (Droidtop Agent since its move, mytop-project/tracker#1041) is built and tested
# against this commit's library, not a released one. libonii-windowcast and libonii-net are staged first
# (scripts/stage-windowcast-lib.sh, scripts/stage-net-lib.sh), since libonii-sync links both.
#
#   scripts/stage-this-lib.sh     the library for this machine (debug), Linux or macOS
#
# Prints the folder. In GitHub Actions it also sets ONII_SYNC_LIB_DIR, an rpath for what is built after it, and
# LD_LIBRARY_PATH (DYLD_LIBRARY_PATH on macOS) with the three libraries' folders, because an rpath in a program does
# not reach the libraries libonii-sync itself needs.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
env_out() { [ -n "${GITHUB_ENV:-}" ] && echo "$1" >> "$GITHUB_ENV" || true; }
: "${ONII_WINDOWCAST_LIB_DIR:?stage libonii-windowcast first (scripts/stage-windowcast-lib.sh)}"
: "${ONII_NET_LIB_DIR:?stage libonii-net first (scripts/stage-net-lib.sh)}"
(cd "$here" && unset CARGO_TARGET_DIR && cargo build -p onii-sync --lib >&2)
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$here/Cargo.toml" | head -n1)
case $version in 0.*) abi=0.$(echo "$version" | cut -d. -f2) ;; *) abi=${version%%.*} ;; esac
out="$here/target/onii-lib-sync"
mkdir -p "$out"
dirs="$out:$ONII_WINDOWCAST_LIB_DIR:$ONII_NET_LIB_DIR"
case "$(uname -s)" in
Darwin)
    cp "$here/target/debug/libonii_sync.dylib" "$out/libonii_sync.dylib"
    ln -sf libonii_sync.dylib "$out/libonii-sync.dylib"
    env_out "DYLD_LIBRARY_PATH=$dirs${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}"
    ;;
*)
    cp "$here/target/debug/libonii_sync.so" "$out/libonii-sync.so.$abi"
    ln -sf "libonii-sync.so.$abi" "$out/libonii-sync.so"
    env_out "LD_LIBRARY_PATH=$dirs${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    ;;
esac
env_out "ONII_SYNC_LIB_DIR=$out"
env_out "RUSTFLAGS=${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-rpath,$out"
echo "$out"
