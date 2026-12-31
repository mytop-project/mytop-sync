#!/usr/bin/env bash
# Builds libonii-windowcast, the shared library windowcast's identity and pairing are called in
# (mytop-project/tracker#1035), at the windowcast commit Cargo.toml pins for onii-windowcast-rs, and lays it out
# where onii-windowcast-sys links and the tests run against it. Everything here that links (tests, programs, the
# consumers built against this checkout) needs it staged first.
#
#   scripts/stage-windowcast-lib.sh            the library for this machine (debug)
#   scripts/stage-windowcast-lib.sh <target>   for a cross target, such as aarch64-linux-android (release)
#
# Prints the folder. In GitHub Actions it also sets ONII_WINDOWCAST_LIB_DIR for the steps after it, and for this
# machine's library makes programs find it: an rpath on Linux and macOS, the PATH on Windows. With a target,
# point ONII_WINDOWCAST_LIB_DIR at the printed folder yourself for that target's build.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
target="${1:-}"
rev="$(sed -n 's/^onii-windowcast-rs = .*rev = "\([0-9a-f]\{40\}\)".*/\1/p' "$here/Cargo.toml")"
[ -n "$rev" ] || { echo "stage-windowcast-lib.sh: no onii-windowcast-rs rev in Cargo.toml" >&2; exit 1; }
src="${WINDOWCAST_SRC:-$here/target/windowcast-src}"
if [ "$(git -C "$src" rev-parse HEAD 2>/dev/null || true)" != "$rev" ]; then
    rm -rf "$src"
    mkdir -p "$src"
    git -C "$src" init -q
    git -C "$src" fetch -q --depth 1 https://github.com/mytop-project/windowcast "$rev"
    git -C "$src" -c advice.detachedHead=false checkout -q FETCH_HEAD
fi
# Its own target folder, never the one cargo was told to use for this workspace.
unset CARGO_TARGET_DIR
env_out() { [ -n "${GITHUB_ENV:-}" ] && echo "$1" >> "$GITHUB_ENV" || true; }

if [ -n "$target" ]; then
    (cd "$src" && cargo build --release --target "$target" -p onii-windowcast --lib >&2)
    out="$src/target/$target/release"
    echo "$out"
    exit 0
fi

case "$(uname -s)" in
MINGW* | MSYS* | CYGWIN*)
    (cd "$src" && cargo build -p onii-windowcast --lib >&2)
    out="$src/target/debug"
    test -f "$out/onii_windowcast.dll" && test -f "$out/onii_windowcast.dll.lib"
    win="$(cygpath -w "$out")"
    env_out "ONII_WINDOWCAST_LIB_DIR=$win"
    [ -n "${GITHUB_PATH:-}" ] && echo "$win" >> "$GITHUB_PATH"
    ;;
*)
    out="$(sh "$src/abi/stage-lib.sh" debug)"
    env_out "ONII_WINDOWCAST_LIB_DIR=$out"
    env_out "RUSTFLAGS=${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-rpath,$out"
    ;;
esac
echo "$out"
