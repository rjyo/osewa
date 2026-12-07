#!/usr/bin/env bash
# Builds the C API (crates/ffi) as a macOS dynamic library for this Mac's
# architecture, makes it loadable and proves it: ld 27106.1 can leave the
# string table 4 bytes off the 8 dyld requires (scripts/macho-align-strtab.py),
# so the link is padded, then dlopened. Prints the library's path.
#
#   scripts/build-darwin-ffi.sh      (macOS; needs make libghostty first)
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -s) == Darwin ]] || { echo "build-darwin-ffi: macOS only" >&2; exit 1; }
# The library cargo reports building, wherever CARGO_BUILD_TARGET or
# CARGO_TARGET_DIR put it, never a stale copy at a guessed path.
lib="$(cargo build --release -p osewa-ffi --message-format=json-render-diagnostics |
	python3 -I -c '
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m["target"]["name"] == "osewa_ffi":
        print(*(f for f in m["filenames"] if f.endswith(".dylib")))
')"
[[ -f "$lib" ]] || { echo "build-darwin-ffi: cargo reported no libosewa_ffi.dylib" >&2; exit 1; }
./scripts/macho-align-strtab.py --load "$lib"
echo "$lib"
