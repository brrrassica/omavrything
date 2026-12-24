#!/usr/bin/env bash
# Build the release binaries into bin/ and the plugin tree.
#
# This is the single build step for a source checkout. It compiles the workspace
# in release mode and copies the daemon and the CLI into two places:
#
#   bin/                       the canonical release layout. install.sh installs
#                              from here, run-daemon.sh and restart-all.sh run
#                              from here, and package-release.sh stages it into
#                              the archive.
#   shell/omavrything/bin/     the plugin tree, next to the QML. A plugin
#                              installed from a source checkout (or a release
#                              archive that carries it) finds the binaries here
#                              without a network fetch; scripts/bootstrap.sh
#                              prefers this location, then bin/, then fetches the
#                              release asset.
#
# Both locations are gitignored: the binaries are never committed. A bare clone
# has neither, so the plugin fetches the release asset on first run.
#
# Usage: scripts/build.sh [--target <triple>]
#
# With --target, the workspace is cross-compiled for that target instead and the
# binaries are installed into bin/<arch>/ (e.g. bin/aarch64/), leaving the host
# bin/ and the plugin tree untouched. The release tooling uses this to produce
# the aarch64 archive on the x86_64 build server (issue #169). The linker and
# the C compiler/ar for the target default to the Arch cross toolchain
# (aarch64-linux-gnu-gcc/-ar) and can be overridden per-env:
#   CARGO_TARGET_<TRIPLE_UPPER>_LINKER / _CC / _AR
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$here"

target=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --target) target="$2"; shift 2 ;;
    *) echo "error: unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$target" ]]; then
  # --locked keeps the build reproducible against the committed Cargo.lock.
  cargo build --release --locked --workspace

  mkdir -p bin shell/omavrything/bin
  install -m755 target/release/omavrythingd bin/omavrythingd
  install -m755 target/release/omavry bin/omavry
  install -m755 target/release/omavrythingd shell/omavrything/bin/omavrythingd
  install -m755 target/release/omavry shell/omavrything/bin/omavry

  echo "Wrote bin/omavrythingd, bin/omavry, and shell/omavrything/bin/"
  exit 0
fi

# Cross build. Map the target triple to the archive architecture name the way
# package-release.sh does (aarch64-unknown-linux-gnu -> aarch64).
case "$target" in
  aarch64-unknown-linux-gnu) arch=aarch64 ;;
  *) echo "error: no arch mapping for target '$target'" >&2; exit 2 ;;
esac
triple_env="$(printf '%s' "$target" | tr 'a-z-' 'A-Z_')"
linker_var="CARGO_TARGET_${triple_env}_LINKER"
cc_var="CARGO_TARGET_${triple_env}_CC"
ar_var="CARGO_TARGET_${triple_env}_AR"
# The distro cross toolchain drops the "unknown" vendor segment:
# aarch64-unknown-linux-gnu -> aarch64-linux-gnu-gcc. An explicit environment
# override (e.g. a musl toolchain) always wins.
toolchain_prefix="${target/-unknown-/-}"
: "${!linker_var:=$toolchain_prefix-gcc}"
: "${!cc_var:=$toolchain_prefix-gcc}"
: "${!ar_var:=$toolchain_prefix-ar}"

env \
  "CARGO_TARGET_${triple_env}_LINKER=${!linker_var}" \
  "CARGO_TARGET_${triple_env}_CC=${!cc_var}" \
  "CARGO_TARGET_${triple_env}_AR=${!ar_var}" \
  cargo build --release --locked --workspace --target "$target"

mkdir -p "bin/$arch"
install -m755 "target/$target/release/omavrythingd" "bin/$arch/omavrythingd"
install -m755 "target/$target/release/omavry" "bin/$arch/omavry"

echo "Wrote bin/$arch/omavrythingd and bin/$arch/omavry"
