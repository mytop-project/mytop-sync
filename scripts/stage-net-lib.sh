#!/usr/bin/env bash
# Builds libonii-net, the shared library mytop-net's shares are called in (mytop-project/tracker#1035, step 3), at the
# mytop-net commit Cargo.toml pins for onii-net-rs, and lays it out where onii-net-sys links and the tests run
# against it. libonii-sync calls it for its share methods (#1041, slice B), so everything here that links
# libonii-sync (its tests, the library itself, the Rust wrapper) needs it staged first, beside libonii-windowcast.
#
#   scripts/stage-net-lib.sh            the library for this machine (debug)
#   scripts/stage-net-lib.sh <target>   for a cross target, such as aarch64-linux-android (release)
#
# Prints the folder. In GitHub Actions it also sets ONII_NET_LIB_DIR for the steps after it, and for this machine's
# library makes programs find it: an rpath on Linux and macOS, the PATH on Windows. With a target, point
# ONII_NET_LIB_DIR at the printed folder yourself for that target's build.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
target="${1:-}"
rev="$(sed -n 's/^onii-net-rs = .*rev = "\([0-9a-f]\{40\}\)".*/\1/p' "$here/Cargo.toml")"
[ -n "$rev" ] || { echo "stage-net-lib.sh: no onii-net-rs rev in Cargo.toml" >&2; exit 1; }
src="${NET_SRC:-$here/target/net-src}"
if [ "$(git -C "$src" rev-parse HEAD 2>/dev/null || true)" != "$rev" ]; then
    rm -rf "$src"
    mkdir -p "$src"
    git -C "$src" init -q
    git -C "$src" fetch -q --depth 1 https://github.com/mytop-project/mytop-net "$rev"
    git -C "$src" -c advice.detachedHead=false checkout -q FETCH_HEAD
    # net-remote's SMB backend builds vendor/libsmb2 (not on Windows, where an SMB share is a \\server\share folder).
    git -C "$src" submodule update -q --init --depth 1
fi
# Its own target folder, never the one cargo was told to use for this workspace.
unset CARGO_TARGET_DIR
env_out() { [ -n "${GITHUB_ENV:-}" ] && echo "$1" >> "$GITHUB_ENV" || true; }

if [ -n "$target" ]; then
    (cd "$src" && cargo build --release --target "$target" -p onii-net --lib >&2)
    out="$src/target/$target/release"
    echo "$out"
    exit 0
fi

case "$(uname -s)" in
MINGW* | MSYS* | CYGWIN*)
    (cd "$src" && cargo build -p onii-net --lib >&2)
    out="$src/target/debug"
    test -f "$out/onii_net.dll" && test -f "$out/onii_net.dll.lib"
    win="$(cygpath -w "$out")"
    env_out "ONII_NET_LIB_DIR=$win"
    [ -n "${GITHUB_PATH:-}" ] && echo "$win" >> "$GITHUB_PATH"
    ;;
*)
    (cd "$src" && cargo build -p onii-net --lib >&2)
    out="$src/target/onii-lib"
    mkdir -p "$out"
    version=$(sed -n '/^\[workspace.package\]/,/^\[/{s/^version *= *"\(.*\)"/\1/p}' "$src/Cargo.toml" | head -n1)
    case $version in 0.*) abi=0.$(echo "$version" | cut -d. -f2) ;; *) abi=${version%%.*} ;; esac
    case "$(uname -s)" in
    Darwin)
        # rustc names the library @rpath/libonii_net.dylib; the binding links -lonii-net.
        cp "$src/target/debug/libonii_net.dylib" "$out/libonii_net.dylib"
        ln -sf libonii_net.dylib "$out/libonii-net.dylib"
        ;;
    *)
        cp "$src/target/debug/libonii_net.so" "$out/libonii-net.so.$abi"
        ln -sf "libonii-net.so.$abi" "$out/libonii-net.so"
        ;;
    esac
    env_out "ONII_NET_LIB_DIR=$out"
    env_out "RUSTFLAGS=${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-rpath,$out"
    ;;
esac
echo "$out"
