#!/usr/bin/env bash
# Bootstrap the omavrything system install from the plugin, as a regular user.
#
# The shell plugin runs this on first start. It ensures the daemon binary is
# available, then escalates to root with pkexec to run scripts/install.sh
# --from-plugin. The user authenticates once in the Omarchy polkit dialog
# (the omarchy.polkit shell plugin); no terminal and no manual command is
# required.
#
# Usage: scripts/bootstrap.sh [--force] [--local]
#   --force   Prompt even if a previous attempt was dismissed.
#   --local   Developer install: use the local build in the plugin/repo tree
#             and skip the pinned-digest verification (--no-verify to the
#             privileged installer). Without this flag the normal setup path
#             always fetches the verified release asset, so binaries that
#             happen to sit next to the plugin are never installed as root
#             (marketplace finding, 2026-12-04).
#
# Exit codes:
#   0    the system daemon is installed (or the user previously declined)
#   1    the install did not complete
#   124  the privileged installer is not anchored for this version (re-anchor
#        needed: update the system package, or run 'sudo scripts/install.sh'
#        once from the updated tree)
#   125  the plugin's install.sh does not match the anchored digest (the tree
#        may be tampered; do not retry)
#   126  pkexec: authentication dismissed OR not authorized
#   127  pkexec: the program could not be executed
#
# (Codes per pkexec(1) and docs/troubleshooting.md: 126 = dismissed or not
# authorized, 127 = could not be executed; 124/125 are the #196 helper's.)
#
# Privileged installer (issue #196): install.sh used to be executed straight
# from this user-writable tree after the polkit dialog was accepted, so a
# user-level process could swap it in the authorization-to-exec window — and
# every snapshot/verification the installer performs lives inside the very
# file that can be swapped. When the system has the root-owned
# /usr/lib/omavrything/privileged-install helper (installed by a previous root
# moment: the AUR package or a manual 'sudo scripts/install.sh'), pkexec
# executes THAT: the helper digest-checks this tree's install.sh against the
# root-owned installer-digests pin, stages the tree root-owned, and runs the
# staged copy, so a swapped file is never executed and the checked bytes are
# the executed bytes. The first install on a system without a previous root
# moment still escalates directly to this tree's install.sh — a documented
# residual that only a previous root moment can remove.
# Exposure is further bounded by the rule that pkexec is only ever raised by
# an explicit user action, never automatically.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

SOCKET="/run/omavrything/omavrything.sock"
DAEMON="/usr/bin/omavrythingd"
CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/omavrything"
DISMISSED_MARKER="$CACHE_DIR/bootstrap-dismissed"

log() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m==>\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31m==>\033[0m %s\n' "$*" >&2; exit 1; }

force=0
allow_local=0
for arg in "$@"; do
  case "$arg" in
    "") ;; # tolerate an empty argument from the QML caller
    --force) force=1 ;;
    --local) allow_local=1 ;;
    -h | --help)
      echo "usage: scripts/bootstrap.sh [--force] [--local]"
      exit 0
      ;;
    *) die "unknown option: $arg" ;;
  esac
done

# The version this plugin ships. Read it from the manifest so the installed
# daemon can be compared against it.
manifest_version="$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
  "$here/manifest.json" 2>/dev/null | head -n1)"
[[ -n "$manifest_version" ]] ||
  warn "could not read the version from manifest.json; treating any install as outdated"

# Already installed? The binary is the install marker; the socket is the search
# path. An install only counts as up to date when its daemon reports the same
# version as this plugin: otherwise a security fix in the reviewed source would
# never reach an existing daemon, because the old binary alone would satisfy the
# marker. An outdated install falls through to the fetch + install below, which
# is idempotent and restarts the daemon on the new binary.
#
# The version string is a coarse identity: two different builds of the same
# version report the same number, so a rebuilt security fix can go undetected.
# `--force` therefore bypasses this shortcut (not just the dismissal marker) and
# reinstalls unconditionally, which is the recovery path for a same-version
# rebuild. The plugin still bumps its manifest version for ordinary upgrades.
installed_version=""
if [[ -x "$DAEMON" ]]; then
  installed_version="$("$DAEMON" --version 2>/dev/null | awk '{print $2}' | head -n1 || true)"
fi
if [[ -x "$DAEMON" ]] || [[ -S "$SOCKET" ]]; then
  if [[ "$force" == 0 && -n "$manifest_version" && "$installed_version" == "$manifest_version" ]]; then
    log "omavrythingd $installed_version is already installed (use --force to reinstall)"
    exit 0
  elif [[ -n "$manifest_version" && "$installed_version" == "$manifest_version" ]]; then
    # The documented update path runs --force right after a plugin update, so
    # the common case here is EQUAL versions — "differs" would read as an error.
    log "omavrythingd $installed_version matches the plugin; reinstalling (--force)"
  else
    log "omavrythingd ${installed_version:-unknown} differs from plugin ${manifest_version:-unknown}; updating"
  fi
fi

# A previous dismissal: do not nag on every shell restart. The marker records
# the version it dismissed, so a later plugin version (e.g. a security fix) can
# prompt once more while repeated restarts on the same version stay quiet. The
# user can always retry with `omarchy-shell tech.alatcerdas.omavrything setup`
# (which passes --force).
if [[ "$force" == 0 && "$manifest_version" != "" && -e "$DISMISSED_MARKER" ]] &&
  [[ "$(cat "$DISMISSED_MARKER" 2>/dev/null || true)" == "$manifest_version" ]]; then
  log "system setup for $manifest_version was previously dismissed; run 'omarchy-shell tech.alatcerdas.omavrything setup' to retry"
  exit 0
fi

# Locate the daemon binary. The normal setup path always fetches the verified
# release asset: a local build is not the pinned release binary and would be
# installed and executed as root without verification, so it is only used when
# explicitly requested with --local (a developer install). Two local locations
# are checked, in order:
#   shell/omavrything/bin/  the plugin tree (scripts/build.sh stages here too),
#                           so a plugin installed from a source checkout finds
#                           the binaries next to the QML;
#   bin/                    the canonical release layout (a source checkout
#                           after scripts/build.sh, or the release archive).
bindir=""
local_build=0
if [[ "$allow_local" == 1 ]]; then
  for candidate in "$here/shell/omavrything/bin" "$here/bin"; do
    if [[ -x "$candidate/omavrythingd" && -x "$candidate/omavry" ]]; then
      bindir="$candidate"
      local_build=1
      break
    fi
  done
  if [[ -n "$bindir" ]]; then
    log "using the local build in $bindir (developer install; unverified)"
  else
    die "--local was requested but no local build was found (run scripts/build.sh)"
  fi
else
  log "fetching the verified release asset"
fi
if [[ -z "$bindir" ]]; then
  bindir="$(mktemp -d "${TMPDIR:-/tmp}/omavrything-bootstrap.XXXXXX")"
  trap 'rm -rf "$bindir"' EXIT
  "$here/scripts/fetch-daemon.sh" "$bindir"
fi

# Escalate. pkexec runs the installer as root; the Omarchy polkit agent
# (omarchy.polkit) shows the authentication dialog. PKEXEC_UID is set by pkexec
# so the installer can resolve the invoking user. pkexec runs the program in
# root's home, so the installer must not rely on the current directory (it
# derives its own path from $BASH_SOURCE).
#
# Only an explicitly requested local build skips the pinned-digest check
# (--no-verify); a fetched build is verified by the installer against the
# digests pinned in the reviewed source. The installer snapshots every input,
# including the pin file, into a root-owned directory immediately after the
# pkexec authorization, so the user-writable checkout cannot race or substitute
# the bytes the privileged install reads afterwards. The normal setup path
# therefore never installs binaries it did not verify (marketplace finding,
# 2026-12-04).
install_args=(--from-plugin --bindir "$bindir")
if [[ "$local_build" == 1 ]]; then
  install_args+=(--no-verify)
fi
log "requesting administrator authentication to install the system daemon"
set +e
# Issue #196: prefer the root-owned launcher installed by a previous root
# moment; fall back to the direct pkexec of this tree's installer only when
# the helper does not exist yet (first install on the system). The helper
# re-checks the version anchor itself as root and exits 124/125 with guidance
# when it cannot vouch for this tree's installer.
if [[ -x "/usr/lib/omavrything/privileged-install" ]]; then
  pkexec /usr/lib/omavrything/privileged-install \
    --plugin-root "$here" \
    --bindir "$bindir" \
    --version "${manifest_version:-}" \
    ${local_build:+--no-verify}
  rc=$?
else
  pkexec "$here/scripts/install.sh" "${install_args[@]}"
  rc=$?
fi
set -e
case "$rc" in
  0)
    rm -f "$DISMISSED_MARKER"
    log "system daemon installed"
    ;;
  124)
    warn "the privileged installer is not anchored for version ${manifest_version:-?} on this system (issue #196);"
    warn "re-anchor by updating the system package, or run 'sudo scripts/install.sh' once from the updated tree"
    ;;
  125)
    warn "the plugin's install.sh does not match the anchored installer digest; the plugin tree may be tampered — refusing (docs/troubleshooting.md)"
    ;;
  126)
    mkdir -p "$CACHE_DIR"
    # Record which version was dismissed so a later version can prompt again.
    printf '%s\n' "$manifest_version" >"$DISMISSED_MARKER"
    warn "authentication was dismissed; run 'omarchy-shell tech.alatcerdas.omavrything setup' to retry"
    ;;
  127)
    warn "could not run the installer (pkexec 127)"
    ;;
  *)
    warn "the installer exited with status $rc"
    ;;
esac
exit "$rc"
