#!/usr/bin/env bash
# Build a distributable release archive for omavrything.
#
# Produces dist/omavrything-<version>-<arch>.zip containing:
#   bin/            the omavrythingd daemon and the omavry CLI
#   data/           systemd unit, sysuser, D-Bus policy, polkit action, config
#   shell/          the omarchy-shell plugin
#   scripts/        install and helper scripts
#   docs/           user documentation
#   README.md, LICENSE
#
# Usage: scripts/package-release.sh [--no-build] [--target <triple>] [version]
# The version defaults to the workspace version in Cargo.toml. The archive is
# what the GitHub release workflow uploads; running it locally verifies the
# release can be assembled before a tag is pushed. --no-build reuses the
# existing bin/ binaries instead of rebuilding.
#
# --target cross-compiles for that target (scripts/build.sh --target) and
# packages dist/omavrything-<version>-<arch>.zip for it, staging the binaries
# from bin/<arch>/. The host archive is untouched. dist/daemon-checksums.txt
# ACCUMULATES across runs of this script in the same dist/ directory: each run
# only rewrites its own version+arch entries, so building the host archive and
# then an aarch64 archive leaves pins for both in the generated file.
set -euo pipefail
# A fixed umask keeps the staged directory/file modes identical across runs, so
# the modes recorded in the archive do not depend on the builder's environment.
umask 022

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$here"

build=1
version=""
target=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-build) build=0; shift ;;
    --target) target="$2"; shift 2 ;;
    *) version="$1"; shift ;;
  esac
done
if [[ -z "$version" ]]; then
  version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
fi
if [[ -z "$version" ]]; then
  echo "error: could not determine version" >&2
  exit 1
fi

# The archive architecture name. Host builds use the machine's own arch; a
# --target build maps the triple to the short name used in the asset
# (aarch64-unknown-linux-gnu -> aarch64), matching what fetch-daemon.sh looks
# up via `uname -m` on the target machine.
if [[ -n "$target" ]]; then
  case "$target" in
    aarch64-unknown-linux-gnu) arch=aarch64 ;;
    *) echo "error: no arch mapping for target '$target'" >&2; exit 2 ;;
  esac
else
  arch="$(uname -m)"
fi
name="omavrything-${version}-${arch}"
dist="$here/dist"
stage="$dist/$name"
archive="$dist/$name.zip"

echo "Packaging $name"

# Build the release binaries into bin/. --no-build reuses the existing bin/
# binaries instead of rebuilding.
if [[ "$build" == 1 ]]; then
  if [[ -n "$target" ]]; then
    "$here/scripts/build.sh" --target "$target"
  else
    "$here/scripts/build.sh"
  fi
fi

rm -rf "$stage"
mkdir -p "$stage"/{bin,data,shell,scripts,docs}

# Cross builds stage the binaries from bin/<arch>/ (build.sh --target output);
# host builds from bin/. Everything else is arch-independent tree content.
if [[ -n "$target" ]]; then
  bindir="$here/bin/$arch"
else
  bindir="$here/bin"
fi

# Executables, read from bin/ (the canonical release binary path).
install -m755 "$bindir/omavrythingd" "$stage/bin/omavrythingd"
install -m755 "$bindir/omavry" "$stage/bin/omavry"

# The pinned digests for this release, written to dist/daemon-checksums.txt.
# The per-binary digests are computed from the staged binaries (they do not
# depend on the archive, so they can be pinned before it is zipped); the archive
# digest is appended after zipping. The release workflow commits this file to
# scripts/daemon-checksums.txt on the default branch. install.sh verifies the
# binaries it installs as root against the per-binary entries; fetch-daemon.sh
# verifies the download against the archive entry.
checksums="$dist/daemon-checksums.txt"
base_checksums="$here/scripts/daemon-checksums.txt"
# The committed pin file is the trust anchor (fetch-daemon.sh and install.sh
# fail closed when it is missing). Silently creating it empty here would turn
# that fail-closed condition into a pin file rebuilt from scratch by accident
# (e.g. a sparse checkout) — so a missing file is an error, not a blank slate.
[[ -f "$base_checksums" ]] ||
  { echo "error: $base_checksums is missing; the trust anchor must not be created by a packaging run" >&2; exit 1; }
# The generated file has two consumers with different needs: the copy staged
# INTO the archive (per-binary pins for the current version), and the outer
# dist/daemon-checksums.txt that checksums-add.sh merges (which must also
# carry the other arch's freshly built entries, including its zip digest, so
# one release pins every artifact).
#
# Start from the committed file with EVERY entry of the CURRENT version
# dropped — all arches, binaries and zip:
#   * the other arch's committed ZIP digest must never land inside this
#     archive: each archive containing the other's committed digest is a
#     cross-reference that can never converge (gate #2: aarch64.zip pinned
#     d089faa…, built f39166ae…),
#   * older releases' pins must survive so the committed file stays a
#     superset,
#   * no current-version pin may appear twice.
# A previous run of this script in the same dist/ directory (the host
# archive built before this --target run) contributes exactly its
# CURRENT-version entries for OTHER arches — its fresh binary pins and its
# archive digest. Its older-release lines are already in the base, and its
# own-arch entries are regenerated below, so both are excluded; taking the
# base as the single source of older lines also keeps every line exactly
# once (a plain union would duplicate them, and the duplication would leak
# into the archive bytes).
# Read the previous generated file into a temp first: writing $checksums and
# reading it in the same pipeline would truncate before the read. The temp's
# cleanup is chained onto the archive-temps trap set later (a plain `trap`
# here would be REPLACED by that one, leaking the file on every run).
prev_tmp="$(mktemp "$dist/.daemon-checksums-prev.XXXXXX")"
cleanup_prev_tmp() { rm -f "$prev_tmp"; }
cp "$checksums" "$prev_tmp" 2>/dev/null || : > "$prev_tmp"
current_re="^[0-9a-f]{64}[[:space:]]+omavrything-${version//./[.]}(-[^/]*)?(/bin/(omavrythingd|omavry)|\.zip)$"
grep -v -E "$current_re" "$base_checksums" > "$checksums" || true
grep -E "$current_re" "$prev_tmp" \
  | grep -v -E "^[0-9a-f]{64}[[:space:]]+${name}(/bin/(omavrythingd|omavry)|\.zip)$" \
  >> "$checksums" || true
for bin in omavrythingd omavry; do
  printf '%s  %s\n' \
    "$(sha256sum "$stage/bin/$bin" | awk '{print $1}')" \
    "${name}/bin/${bin}" >> "$checksums"
done

# System integration data, preserving the source layout so the installer and the
# PKGBUILD can share it.
install -Dm644 data/systemd/omavrythingd.service "$stage/data/systemd/omavrythingd.service"
install -Dm644 data/sysusers/omavrything.conf "$stage/data/sysusers/omavrything.conf"
install -Dm644 data/tmpfiles/omavrything.conf "$stage/data/tmpfiles/omavrything.conf"
install -Dm644 data/dbus/tech.alatcerdas.omavrything.conf "$stage/data/dbus/tech.alatcerdas.omavrything.conf"
install -Dm644 data/polkit/tech.alatcerdas.omavrything.policy "$stage/data/polkit/tech.alatcerdas.omavrything.policy"
install -Dm644 data/config/config.toml "$stage/data/config/config.toml"
install -Dm644 data/man/omavrythingd.8 "$stage/data/man/omavrythingd.8"

# The omarchy-shell plugin. The manifest sits at the archive root, exactly where
# the marketplace and `omarchy plugin validate` expect it, so the extracted
# archive is itself a valid plugin folder.
install -Dm644 manifest.json "$stage/manifest.json"
install -Dm644 shell/omavrything/SearchBar.qml "$stage/shell/omavrything/SearchBar.qml"
install -Dm644 shell/omavrything/SearchOverlay.qml "$stage/shell/omavrything/SearchOverlay.qml"
install -Dm644 shell/omavrything/Service.qml "$stage/shell/omavrything/Service.qml"

# Install and helper scripts. bootstrap.sh and fetch-daemon.sh are the
# plugin-driven escalation path: the shell plugin runs bootstrap.sh, which
# fetches the release binaries and escalates with pkexec to install.sh.
install -m755 scripts/install.sh "$stage/scripts/install.sh"
install -m755 scripts/uninstall.sh "$stage/scripts/uninstall.sh"
install -m755 scripts/bootstrap.sh "$stage/scripts/bootstrap.sh"
install -m755 scripts/fetch-daemon.sh "$stage/scripts/fetch-daemon.sh"
# The pinned digests install.sh verifies the binaries against. Staged so the
# archive's own install.sh can verify a local install instead of failing closed.
# (The archive digest cannot be inside the archive itself.)
#
# FILTERED, not copied: the outer $checksums is built for checksums-add.sh and
# legitimately carries the other arch's fresh entries — including its ZIP
# digest — so one release pins every artifact. The embedded copy's only
# consumer is this archive's install.sh, which matches entries of the form
# `omavrything-<version>-<this arch>/bin/<bin>`. Staging the whole file leaked
# the other arch's entries (its zip digest included) into the archive, making
# the aarch64 archive's bytes depend on the host run having happened first in
# the same dist/: a clean-tree rebuild could never match the pin. The published
# v0.3.0 aarch64 zip ships the x86_64.zip line for exactly this reason.
grep -E "^[0-9a-f]{64}[[:space:]]+${name}/bin/(omavrythingd|omavry)$" \
  "$checksums" > "$stage/scripts/daemon-checksums.txt"
[[ -s "$stage/scripts/daemon-checksums.txt" ]] ||
  { echo "error: no per-binary pins generated for ${name}" >&2; exit 1; }
install -m755 scripts/run-daemon.sh "$stage/scripts/run-daemon.sh"
install -m755 scripts/restart-all.sh "$stage/scripts/restart-all.sh"
install -m755 scripts/doctor.sh "$stage/scripts/doctor.sh"
install -m755 scripts/benchmark.sh "$stage/scripts/benchmark.sh"
# The #196 privileged-install launcher and its installer digest pin: shipped
# so a manual archive install (sudo scripts/install.sh) arms the root-owned
# launcher for the next plugin-driven flow, and so the launcher ships wherever
# install.sh does.
install -m755 scripts/privileged-install "$stage/scripts/privileged-install"
install -m644 scripts/installer-digests.txt "$stage/scripts/installer-digests.txt"

# Documentation and license.
install -m644 README.md "$stage/README.md"
install -m644 LICENSE "$stage/LICENSE"
install -m644 docs/*.md "$stage/docs/"

# A short pointer for someone who unzips the archive.
cat > "$stage/INSTALL.txt" <<'EOF'
omavrything release archive
===========================

Quick start (one command, requires root):

    sudo ./scripts/install.sh

This installs the daemon, CLI, systemd unit, D-Bus policy, polkit action, man
page, default config, and the omarchy-shell plugin; creates the omavrything
user; adds you to the omavrything group; reloads D-Bus; enables and starts the
daemon; and installs, enables, and loads the shell plugin for your user.

The widget works immediately: the installer grants your session access to the
daemon socket with an ACL, so no re-login is needed now. The group change takes
effect on your next login.

To remove everything again (one command, requires root):

    sudo ./scripts/uninstall.sh

This removes the daemon, CLI, systemd unit, D-Bus/polkit policy, dedicated
user, and the per-user shell plugin for your user.

See docs/install.md for the full setup, including the optional D-Bus control
interface and the hardened systemd service.
EOF

# Zip the staging directory into a temporary sibling first. The previous
# archive stays untouched until the new one has been built twice identically,
# so a missing `zip`, an interrupted run, or a non-reproducible tree can never
# destroy the last good artifact for this version+arch.
#
# The archive contains a single top-level directory named after the release so
# it extracts cleanly.
#
# The archive is built deterministically, so the digest pinned in
# scripts/daemon-checksums.txt can be reproduced by rebuilding the same tree.
# Without this, `zip` records each file's staging mtime (which is "now") and the
# traversal order of the filesystem, so two builds of identical sources produce
# different archives and a digest pinned from one build is meaningless for the
# other. Deterministic means:
#
#   * a fixed timestamp (the earliest the ZIP format can represent) for every
#     entry, set with TZ=UTC so the DOS time conversion is stable;
#   * a fixed umask (above) for the staged modes;
#   * entries fed to zip in LC_ALL=C sorted order via `-@`, instead of whatever
#     order readdir() returns;
#   * `-X` to drop the extra fields that carry uid/gid, device numbers, and
#     sub-second timestamps.
#
# This makes the archive reproducible on a given toolchain. The release workflow
# still publishes the exact file it built and pins that file's digest, so the
# pin and the downloaded asset can never diverge.
# Fail before any destructive step: a missing zip binary must not cost the
# previous archive.
if ! command -v zip >/dev/null 2>&1; then
  echo "error: 'zip' is required to build the release archive" >&2
  exit 1
fi

new_archive="$dist/$name.zip.new-$$"
repro="$dist/$name.zip.repro-$$"
sha_tmp="$dist/$name.zip.sha256.new-$$"
sha_file="$dist/$name.zip.sha256"
# A crash between runs can leave a temp file with the same PID behind; `zip`
# would UPDATE it instead of starting fresh, so clear stale paths first.
rm -f "$new_archive" "$repro" "$sha_tmp"
cleanup_archive_temps() {
  rm -f "$new_archive" "$repro" "$sha_tmp" || true
  # Chain the pin-temp cleanup: a later `trap` assignment REPLACES the EXIT
  # trap, so the prev-run temp would otherwise leak on every run.
  cleanup_prev_tmp || true
}
trap cleanup_archive_temps EXIT

find "$stage" -exec touch -h -d '1980-01-01 00:00:00 UTC' {} +
( cd "$dist" && find "$name" -print | LC_ALL=C sort | TZ=UTC zip -X -q "$(basename "$new_archive")" -@ )

# Fail loudly if the archive is not reproducible: rebuilding the same staging
# tree must produce the same bytes. This catches a non-deterministic input
# (e.g. a generated file carrying a timestamp) before the digest is published
# or the previous archive is replaced.
( cd "$dist" && find "$name" -print | LC_ALL=C sort | TZ=UTC zip -X -q "$(basename "$repro")" -@ )
if ! cmp -s "$new_archive" "$repro"; then
  echo "error: release archive is not reproducible" >&2
  echo "       two builds of the same staging tree produced different zip files" >&2
  echo "       $archive was NOT modified" >&2
  exit 1
fi

# The .sha256 asset published alongside the archive, for manual verification.
# The plugin bootstrap does NOT trust it: it verifies against the digest pinned
# in scripts/daemon-checksums.txt (see scripts/fetch-daemon.sh), because the
# archive and this asset live in the same mutable release. Write it under a temp
# name too, with the FINAL archive name in the checksum line, then publish both.
digest="$(sha256sum "$new_archive" | awk '{print $1}')"
printf '%s  %s\n' "$digest" "$name.zip" > "$sha_tmp"

# Only now replace the published artifacts. Each `mv` is atomic on the same
# filesystem, so a reader never sees a half-written zip or checksum file; the
# PAIR is not swapped atomically (a reader between the two `mv`s sees the new
# zip with the old checksum) — acceptable by design: nothing trusts the
# published .sha256 (fetch-daemon.sh verifies against the pin), and the next
# reader sees the consistent pair.
mv -f "$new_archive" "$archive"
mv -f "$sha_tmp" "$sha_file"

# Append the archive digest to the pinned file. This entry cannot be inside the
# archive (it would be circular), so it is added after zipping; the archive's
# own copy carries only the per-binary entries. The release workflow commits
# dist/daemon-checksums.txt to scripts/daemon-checksums.txt on the default
# branch; a missing entry makes fetch-daemon.sh fail closed rather than trust
# the release's own checksum.
printf '%s  %s\n' "$digest" "$name.zip" >> "$checksums"

echo "Wrote $archive"
echo "Wrote $dist/$name.zip.sha256"
echo "Wrote $checksums"
echo "Pinned $digest  $name.zip"
