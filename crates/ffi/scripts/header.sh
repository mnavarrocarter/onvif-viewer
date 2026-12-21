#!/usr/bin/env bash
# Regenerates or checks crates/ffi/include/viewer.h.
#
#   header.sh check    fail if the committed header differs from the source
#   header.sh update   rewrite the header from the source
#
# CI runs `check`. Both modes run the same cbindgen-based test, so no separate
# cbindgen install is needed.
set -euo pipefail

cd "$(dirname "$0")/../../.."

case "${1:-check}" in
  check)
    cargo test --package viewer-ffi --locked --test header
    ;;
  update)
    VIEWER_UPDATE_HEADER=1 cargo test --package viewer-ffi --locked --test header
    ;;
  *)
    echo "usage: $0 [check|update]" >&2
    exit 2
    ;;
esac
