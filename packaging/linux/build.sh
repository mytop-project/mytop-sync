#!/bin/sh
# Packs libonii-sync, mytop-sync's shared library (mytop-project/tracker#1041), as a .deb and an .rpm named for its
# ABI (libonii-sync0.6), so a breaking release installs beside the old one until nothing needs it. It links
# libonii-windowcast, so the package depends on libonii-windowcast<ABI>; with the windowcast source at the commit
# Cargo.toml pins and that library built from it, this also packs libonii-windowcast<ABI> from windowcast's own
# package description, as release 0, which any package windowcast publishes of the same version replaces. It links
# libonii-net too (its share methods, #1041 slice B), and libonii-net<ABI> is packed the same way from mytop-net's own
# package description at the commit Cargo.toml pins.
#
#   sh packaging/linux/build.sh <x86_64|aarch64> <built libonii_sync.so> <windowcast source> <built libonii_windowcast.so> \
#       <output folder> <mytop-net source> <built libonii_net.so>
#
# Needs curl, sha256sum, readelf and tar. nfpm is fetched at the version and hash below.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
ARCH=$1 LIB=$2 WC_SRC=$3 WC_LIB=$4 OUT=$5 NET_SRC=$6 NET_LIB=$7
# libonii-sync's own package release, read before pack() sets PKG_RELEASE for the libonii-windowcast package.
SYNC_RELEASE=${PKG_RELEASE:-1}
die() { echo "build.sh: $*" >&2; exit 1; }
NFPM_VERSION=2.47.0
NFPM_SHA256_x86_64=0660ca602b2d2d2ae4781a06c692b3eeb9d437ffea05b831d76e41f4a3188783
NFPM_SHA256_aarch64=1c0f5f2999b9a974bfb04fdb0cc3306096de530ac5dbb25d739cc5f5219c919c
case $ARCH in
x86_64) NFPM_ARCH=amd64 NFPM_DL=x86_64 RPM_ARCH=x86_64 DEB_MULTIARCH=x86_64-linux-gnu ;;
aarch64) NFPM_ARCH=arm64 NFPM_DL=arm64 RPM_ARCH=aarch64 DEB_MULTIARCH=aarch64-linux-gnu ;;
*) die "x86_64 or aarch64, not $ARCH" ;;
esac
[ -f "$LIB" ] || die "$LIB is missing"
[ -f "$WC_LIB" ] || die "$WC_LIB is missing"
[ -f "$WC_SRC/packaging/linux/nfpm-libonii-windowcast.yaml" ] || die "$WC_SRC has no packaging/linux/nfpm-libonii-windowcast.yaml"
[ -f "$NET_LIB" ] || die "$NET_LIB is missing"
[ -f "$NET_SRC/packaging/linux/nfpm-libonii-net.yaml" ] || die "$NET_SRC has no packaging/linux/nfpm-libonii-net.yaml"

abi_of() { case $1 in 0.*) echo "0.$(echo "$1" | cut -d. -f2)" ;; *) echo "${1%%.*}" ;; esac; }
version_of() { sed -n '/^\[workspace.package\]/,/^\[/{s/^version *= *"\(.*\)"/\1/p}' "$1" | head -n1; }
glibc_of() {
    v=$(grep -aoE 'GLIBC_[0-9]+\.[0-9]+(\.[0-9]+)?' "$1" | sed 's/GLIBC_//' | sort -Vu | tail -n1)
    echo "${v:-2.17}"
}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$OUT" "$WORK/tools" "$WORK/pkgfiles"
eval "sum=\$NFPM_SHA256_$ARCH"
curl -fsSL -o "$WORK/tools/nfpm.tar.gz" "https://github.com/goreleaser/nfpm/releases/download/v$NFPM_VERSION/nfpm_${NFPM_VERSION}_Linux_$NFPM_DL.tar.gz"
echo "$sum  $WORK/tools/nfpm.tar.gz" | sha256sum -c - >/dev/null || die "nfpm does not match its pinned hash"
tar -xzf "$WORK/tools/nfpm.tar.gz" -C "$WORK/tools" nfpm
printf '#!/bin/sh\nldconfig 2>/dev/null || true\n' >"$WORK/pkgfiles/ldconfig.sh"
chmod 755 "$WORK/pkgfiles/ldconfig.sh"
PKGFILES=$WORK/pkgfiles

# pack <name> <nfpm config> <built library> <header> <licence> <version> <release>: stages the library under its
# soname, fills in the config and writes both packages.
pack() {
    name=$1 config=$2 built=$3 header=$4 licence=$5 PKG_VERSION=$6 PKG_RELEASE=$7
    ABI=$(abi_of "$PKG_VERSION")
    STAGE=$WORK/stage-$name
    mkdir -p "$STAGE/lib" "$STAGE/include"
    install -m 755 "$built" "$STAGE/lib/lib$name.so.$ABI"
    readelf -d "$STAGE/lib/lib$name.so.$ABI" | grep -qF "Library soname: [lib$name.so.$ABI]" ||
        die "$built does not carry the soname lib$name.so.$ABI"
    install -m 644 "$header" "$STAGE/include/"
    install -m 644 "$licence" "$STAGE/LICENSE"
    LIB_GLIBC_MIN=$(glibc_of "$STAGE/lib/lib$name.so.$ABI")
    export NFPM_ARCH PKG_VERSION PKG_RELEASE STAGE PKGFILES ABI DEB_MULTIARCH LIB_GLIBC_MIN WC_ABI WC_VERSION NET_ABI NET_VERSION
    # nfpm does not expand its environment in file paths, so fill the config in.
    cp "$config" "$WORK/nfpm-$name.yaml"
    for v in NFPM_ARCH PKG_VERSION PKG_RELEASE STAGE PKGFILES ABI DEB_MULTIARCH LIB_GLIBC_MIN WC_ABI WC_VERSION NET_ABI NET_VERSION; do
        sed -i "s|\${$v}|$(printenv "$v")|g" "$WORK/nfpm-$name.yaml"
    done
    # shellcheck disable=SC2016
    if grep -q '\${' "$WORK/nfpm-$name.yaml"; then die "$config has a variable build.sh does not fill"; fi
    full=$PKG_VERSION-$PKG_RELEASE
    "$WORK/tools/nfpm" package --config "$WORK/nfpm-$name.yaml" --packager deb --target "$OUT/lib$name${ABI}_${full}_$NFPM_ARCH.deb"
    "$WORK/tools/nfpm" package --config "$WORK/nfpm-$name.yaml" --packager rpm --target "$OUT/lib$name$ABI-$full.$RPM_ARCH.rpm"
}

WC_VERSION=$(version_of "$WC_SRC/Cargo.toml")
WC_ABI=$(abi_of "$WC_VERSION")
NET_VERSION=$(version_of "$NET_SRC/Cargo.toml")
NET_ABI=$(abi_of "$NET_VERSION")
pack onii-net "$NET_SRC/packaging/linux/nfpm-libonii-net.yaml" "$NET_LIB" "$NET_SRC/abi/onii-net.h" "$NET_SRC/LICENSE" "$NET_VERSION" 0
pack onii-windowcast "$WC_SRC/packaging/linux/nfpm-libonii-windowcast.yaml" "$WC_LIB" "$WC_SRC/abi/onii-windowcast.h" "$WC_SRC/LICENSE" "$WC_VERSION" 0
pack onii-sync "$here/nfpm-libonii-sync.yaml" "$LIB" "$root/abi/onii-sync.h" "$root/LICENSE" "$(version_of "$root/Cargo.toml")" "$SYNC_RELEASE"
ls -l "$OUT"
