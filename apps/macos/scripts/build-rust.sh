#!/bin/bash
# Xcode build phase: build crates/ffi as a static library for every
# architecture in $ARCHS and join them into $DERIVED_FILE_DIR/rust/libviewer_ffi.a.
# Debug builds use cargo's dev profile, everything else the release profile.
set -euo pipefail

repo_root="$(cd "$SRCROOT/../.." && pwd)"
out_dir="$DERIVED_FILE_DIR/rust"

# Xcode runs build phases with a minimal PATH.
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
if ! command -v cargo >/dev/null; then
  echo "error: cargo not found; install Rust from https://rustup.rs" >&2
  exit 1
fi

# Build the C dependencies (SQLite, ring) against the macOS SDK whatever the
# Xcode destination says, and follow this project's deployment target.
unset IPHONEOS_DEPLOYMENT_TARGET TVOS_DEPLOYMENT_TARGET
export SDKROOT="$(xcrun --sdk macosx --show-sdk-path)"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.0}"

case "$CONFIGURATION" in
  Debug) profile=debug; profile_flag=() ;;
  *)     profile=release; profile_flag=(--release) ;;
esac

libraries=()
for arch in $ARCHS; do
  case "$arch" in
    arm64)  triple=aarch64-apple-darwin ;;
    x86_64) triple=x86_64-apple-darwin ;;
    *) echo "error: unsupported architecture $arch" >&2; exit 1 ;;
  esac
  if command -v rustup >/dev/null \
    && ! rustup target list --installed | grep -qx "$triple"; then
    echo "error: Rust target $triple is missing; run: rustup target add $triple" >&2
    exit 1
  fi
  (cd "$repo_root" && cargo build --package viewer-ffi --locked --target "$triple" ${profile_flag[@]+"${profile_flag[@]}"})
  libraries+=("$repo_root/target/$triple/$profile/libviewer_ffi.a")
done

mkdir -p "$out_dir"
# lipo with a single input just copies it, so one code path serves both cases.
lipo -create "${libraries[@]}" -output "$out_dir/libviewer_ffi.a.tmp"
# Keep the old file when nothing changed so Xcode does not relink.
if cmp -s "$out_dir/libviewer_ffi.a.tmp" "$out_dir/libviewer_ffi.a"; then
  rm "$out_dir/libviewer_ffi.a.tmp"
else
  mv "$out_dir/libviewer_ffi.a.tmp" "$out_dir/libviewer_ffi.a"
fi
