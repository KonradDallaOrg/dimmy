#!/usr/bin/env bash
# Download + extract a pinned onnxruntime native dylib into core/target.
#
# Mirrors scripts/download-onnxruntime.ps1 (Windows). Source is Microsoft's
# official Microsoft.ML.OnnxRuntime NuGet package, SHA-256 checked: the old
# source, github.com/microsoft/onnxruntime releases, started answering 404 on
# 2026-12-02 and broke every build.
#
# Pin version MUST match the ort crate's bundled-version constant. ort
# 2.0.0-rc.10 targets onnxruntime 1.22.0 — bumping ort = bumping this script
# and its hash.
#
# Idempotent: skips download + extract when the destination dylib
# already exists. Safe to call from local dev and from CI.
#
# Usage:
#   scripts/download-onnxruntime.sh           # arm64, pinned version
#   scripts/download-onnxruntime.sh -f        # force re-download
# -a and -v are still accepted (the Xcode build phase passes them) but must
# name the pinned arch and version.
set -euo pipefail

VERSION="1.22.0"
ARCH="arm64"
NUPKG_SHA256="d571e63a2329baacb713f441e65ad75284de354db6e1ac435fe4bebbb417986a"
FORCE=0

while getopts "fa:v:" opt; do
    case "$opt" in
        f) FORCE=1 ;;
        a) [[ "$OPTARG" == "$ARCH" ]] || { echo "[ort] only arch $ARCH is pinned, got $OPTARG" >&2; exit 2; } ;;
        v) [[ "$OPTARG" == "$VERSION" ]] || { echo "[ort] only version $VERSION is pinned, got $OPTARG" >&2; exit 2; } ;;
        *) echo "usage: $0 [-f] [-a $ARCH] [-v $VERSION]" >&2; exit 2 ;;
    esac
done

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
target_dir="$repo_root/core/target/onnxruntime-osx-$ARCH-$VERSION"
lib_dir="$target_dir/lib"
dylib_path="$lib_dir/libonnxruntime.${VERSION}.dylib"

if [[ -f "$dylib_path" && $FORCE -eq 0 ]]; then
    echo "[ort] cached: $dylib_path"
    exit 0
fi

cache_dir="${HOME}/Library/Caches/dimmy-onnxruntime"
mkdir -p "$cache_dir"
pkg_path="$cache_dir/microsoft.ml.onnxruntime.$VERSION.nupkg"

sha256_of() { shasum -a 256 "$1" | awk '{print $1}'; }

if [[ -f "$pkg_path" && "$(sha256_of "$pkg_path")" != "$NUPKG_SHA256" ]]; then
    echo "[ort] cached package has the wrong hash, downloading again"
    rm -f "$pkg_path"
fi

if [[ ! -f "$pkg_path" || $FORCE -eq 1 ]]; then
    url="https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/$VERSION/microsoft.ml.onnxruntime.$VERSION.nupkg"
    echo "[ort] downloading $url"
    curl -fL --retry 3 -o "$pkg_path.part" "$url"
    actual="$(sha256_of "$pkg_path.part")"
    if [[ "$actual" != "$NUPKG_SHA256" ]]; then
        rm -f "$pkg_path.part"
        echo "[ort] onnxruntime package hash mismatch: expected $NUPKG_SHA256, got $actual" >&2
        exit 1
    fi
    mv -f "$pkg_path.part" "$pkg_path"
fi

rm -rf "$target_dir"
mkdir -p "$lib_dir"
echo "[ort] extracting to $lib_dir"
# The package names the dylib without a version; every consumer (Xcode build
# phase, workflows) reads libonnxruntime.<ver>.dylib, the old tarball's name.
unzip -p "$pkg_path" "runtimes/osx-$ARCH/native/libonnxruntime.dylib" > "$dylib_path"

if [[ ! -s "$dylib_path" ]]; then
    echo "[ort] runtimes/osx-$ARCH/native/libonnxruntime.dylib missing from the package" >&2
    rm -f "$dylib_path"
    exit 1
fi

size_mb=$(( $(stat -f%z "$dylib_path") / 1024 / 1024 ))
echo "[ort] ready: $dylib_path (${size_mb} MB)"
