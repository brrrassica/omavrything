#!/usr/bin/env bash
# Verify that a built release archive matches the digests pinned in the reviewed
# source (`scripts/daemon-checksums.txt`).
#
# This is the pre-tag gate. It is deliberately separate from the release
# workflow so the same check can run:
#
#   * locally, right after `scripts/package-release.sh`, before anything is
#     tagged (the mistake that broke the 0.2.3, 0.2.4 and 0.2.5 releases was
#     discovering a bad pin only after the tag made it irreversible);
#   * in `.github/workflows/prepare-release.yml`, on the exact release
#     container, so the pin is validated against the environment that will
#     actually build the published artifact.
#
# Usage:
#   scripts/verify-release-pin.sh [version]
#
# `version` defaults to the workspace version in `Cargo.toml`. The built
# artifacts are read from `dist/`; it does NOT build them.
#
# Exit codes:
#   0  every pinned digest matches the built artifact
#   1  a digest is missing from, or does not match, the pinned file
#   2  the built artifacts are missing (nothing to compare)
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$here"

version="${1:-}"
if [[ -z "$version" ]]; then
  version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
fi
if [[ -z "$version" ]]; then
  echo "error: could not determine version" >&2
  exit 1
fi

dist="$here/dist"
pinned="$here/scripts/daemon-checksums.txt"

if [[ ! -f "$pinned" ]]; then
  echo "error: $pinned is missing from the tree" >&2
  exit 1
fi

# The artifacts that must be pinned and verified: every
# omavrything-<version>-* entry the pin file carries (the host archive and any
# cross-built ones, e.g. aarch64 from #169), each archive plus its two
# binaries. Derived from the pin file rather than from `uname -m`, so a single
# run verifies everything the release publishes, and re-verifying an older
# release still checks exactly that release's artifacts.
# Escape dots for the awk regex without backslash escapes: awk -v would
# interpret `\.` (warning) as a plain `.`; `[.]` is a literal dot either way.
version_re="${version//./[.]}"
artifacts=()
while IFS= read -r art; do
  [[ -n "$art" ]] && artifacts+=("$art")
done < <(awk -v re="^omavrything-${version_re}(-[^/]*)?(/bin/(omavrythingd|omavry)|[.]zip)\$" \
  '$1 ~ /^[0-9a-f]{64}$/ && $2 ~ re { print $2 }' "$pinned" | sort -u)

if [[ "${#artifacts[@]}" -eq 0 ]]; then
  echo "error: scripts/daemon-checksums.txt pins nothing for version $version" >&2
  echo "       the version-bump PR must pin the release before tagging" >&2
  exit 2
fi

# Look a digest up in the committed pin file.
lookup_pin() {
  local file="$1"
  awk -v f="$file" '$2 == f { print $1; found = 1 } END { exit found ? 0 : 1 }' "$pinned"
}

# The digest of the built artifact.
built_digest() {
  sha256sum "$dist/$1" | awk '{print $1}'
}

fail=0
echo "Verifying omavrything $version against $pinned"
echo
for artifact in "${artifacts[@]}"; do
  expected="$(lookup_pin "$artifact" || true)"
  if [[ -z "$expected" ]]; then
    echo "FAIL  $artifact" >&2
    echo "      no pinned digest in scripts/daemon-checksums.txt" >&2
    echo "      the version-bump PR must pin the release before tagging" >&2
    fail=1
    continue
  fi
  if [[ ! -f "$dist/$artifact" ]]; then
    echo "FAIL  $artifact" >&2
    echo "      not built: dist/$artifact is missing" >&2
    echo "      run scripts/package-release.sh for that architecture first" >&2
    fail=1
    continue
  fi
  actual="$(built_digest "$artifact")"
  if [[ "$actual" != "$expected" ]]; then
    echo "FAIL  $artifact" >&2
    echo "      pinned $expected" >&2
    echo "      built  $actual" >&2
    fail=1
    continue
  fi
  echo "ok    $artifact  $expected"
done

echo
if [[ "$fail" -ne 0 ]]; then
  cat >&2 <<EOF
The committed pin does not describe this build. Nothing may be tagged or
published until it does.

The digests above are what the current tree produces. Re-pin by replacing the
${version} lines in scripts/daemon-checksums.txt with the 'built' values
and committing that in the release PR, then re-run this check.

Do NOT edit the pin after tagging and do NOT re-point an existing tag: that is
exactly what forced the 0.2.4 and 0.2.5 releases to be re-pinned out of band.
EOF
  exit 1
fi

echo "All ${version} artifacts match the committed pin."

# The INVERSE check (audit): the artifact list above is derived FROM the pin
# file, so a zip that was built but never pinned would be silently skipped —
# and the release workflow publishes every dist/*.zip. Every zip the build
# produced for this version must have a pin entry, or the release must not
# ship it.
if compgen -G "$dist/omavrything-${version_re}-*.zip" >/dev/null; then
  unpinned=0
  for zip_path in "$dist"/omavrything-${version_re}-*.zip; do
    zip_name="$(basename "$zip_path")"
    if [[ -z "$(lookup_pin "$zip_name" || true)" ]]; then
      echo "FAIL $zip_name" >&2
      echo "  built in dist/ but has no pin entry: it would be published unverified" >&2
      unpinned=1
      fail=1
    fi
  done
  if [[ "$unpinned" -eq 0 ]]; then
    echo "Every built zip has a pin entry."
  fi
fi

# The inverse check above only sets `fail`; the gate must actually fail on it.
[[ "$fail" -eq 0 ]] || exit 1
