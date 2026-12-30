#!/usr/bin/env bash
# Restart the omavrything daemon and reload the omarchy-shell plugin.
#
# Use this after changing the daemon or the shell plugin: it restarts the
# release daemon, reinstalls the QML plugin, and asks the running shell to
# rescan plugins. It does NOT rebuild by default — pass --rebuild/-r to compile
# first. The daemon is always the release binary: a debug build is ~10x slower
# and makes typing feel unusable.
#
# Usage: scripts/restart-all.sh [--rebuild|-r] [--sudo] [-- <daemon args>...]
#
# Examples:
#   scripts/restart-all.sh                 # restart the existing binary, index $HOME
#   scripts/restart-all.sh --rebuild       # rebuild the release daemon, then restart
#   scripts/restart-all.sh -r              # same, short form
#   scripts/restart-all.sh --sudo          # run the daemon as root (to index NTFS)
#   scripts/restart-all.sh -- --auto       # pass --auto through to the daemon
#   scripts/restart-all.sh -- --root /data --no-watch
#
# --sudo makes sure sudo is usable up front (non-interactively when possible,
# otherwise with a visible foreground prompt). A backgrounded sudo cannot prompt
# (its stdin is /dev/null under nohup and it is not in the foreground process
# group), so without this the daemon silently comes up as the user and NTFS
# volumes are never scanned.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$here"

build=0
sudo_daemon=0
daemon_args=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --rebuild | -r)
      build=1
      shift
      ;;
    --sudo)
      sudo_daemon=1
      shift
      ;;
    --)
      shift
      daemon_args=("$@")
      break
      ;;
    *)
      daemon_args+=("$1")
      shift
      ;;
  esac
done

log() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m==>\033[0m %s\n' "$*" >&2; }
die() {
  printf '\033[1;31m==>\033[0m %s\n' "$*" >&2
  exit 1
}

# Make sure sudo is usable before any backgrounded use.
#
# `sudo` cannot prompt for a password when it is backgrounded: under `nohup` its
# stdin is /dev/null and it is not in the foreground process group, so it fails
# immediately when authentication is required. That is the "NTFS is not scanned"
# failure — the daemon comes up as the user and reading the raw NTFS device is
# denied. Check non-interactively first (NOPASSWD or a cached credential needs
# no prompt); only fall back to an interactive prompt when one is actually
# required, so a passwordless setup is never asked for a password.
sudo_ready=0
ensure_sudo() {
  [[ "$sudo_ready" == 1 ]] && return 0
  command -v sudo >/dev/null 2>&1 ||
    die "sudo is required to run the daemon as root but was not found"
  if sudo -n true 2>/dev/null; then
    sudo_ready=1
    return 0
  fi
  log "authenticating sudo (required to run the daemon as root)"
  sudo -v || die "sudo authentication failed; cannot run the daemon as root"
  sudo_ready=1
}

# 1. Build the release daemon into bin/ (only with --rebuild/-r).
if [[ "$build" == 1 ]]; then
  log "building release daemon"
  "$here/scripts/build.sh"
fi

# The daemon is read from bin/, the same layout the release archive ships. Build
# it into bin/ if it is not there yet (e.g. a fresh source checkout).
if [[ ! -x "$here/bin/omavrythingd" ]]; then
  log "building release daemon into bin/"
  "$here/scripts/build.sh"
fi

# 2. Stop any running dev daemon. SIGTERM lets it write a snapshot and exit
# cleanly.
#
# The systemd-managed system unit's daemon is deliberately left alone:
# `pkill -x omavrythingd` would SIGTERM it too, systemd would then restart it
# (Restart=on-failure), and the developer would end up with a system daemon
# they never intended to touch plus the new dev daemon — with the overlay's
# socket probe then racing between the two. Only dev daemons (any
# omavrythingd NOT owned by the system unit) are stopped.
system_pid="$(systemctl show -p MainPID --value omavrythingd 2>/dev/null || true)"
other_daemons() {
  local pid
  for pid in $(pgrep -x omavrythingd 2>/dev/null || true); do
    [[ "$pid" != "$system_pid" ]] && printf '%s\n' "$pid"
  done
}
if [[ -n "$(other_daemons)" ]]; then
  log "stopping running dev daemon(s)"
  # shellcheck disable=SC2046
  kill $(other_daemons) 2>/dev/null || true
  for _ in $(seq 1 50); do
    [[ -z "$(other_daemons)" ]] && break
    sleep 0.1
  done
  # A daemon started as root (e.g. to index NTFS volumes) needs sudo to stop.
  if [[ -n "$(other_daemons)" ]]; then
    log "daemon is root-owned; retrying with sudo"
    ensure_sudo
    # shellcheck disable=SC2046
    sudo kill $(other_daemons) || true
    for _ in $(seq 1 50); do
      [[ -z "$(other_daemons)" ]] && break
      sleep 0.1
    done
  fi
  if [[ -n "$(other_daemons)" ]]; then
    die "could not stop the running dev daemon(s)"
  fi
fi
if [[ -n "$system_pid" && "$system_pid" != "0" ]]; then
  log "system unit omavrythingd is running (pid $system_pid); left untouched (restart it with 'sudo systemctl restart omavrythingd')"
fi

# The socket path must be inside the invoking user's runtime directory. The
# path is predictable, and a socket in a world-writable /tmp can be squatted by
# another local user (the client cannot tell an impostor daemon from the real
# one), so the daemon itself refuses to bind there — requiring XDG_RUNTIME_DIR
# here fails before that, with the same guidance (marketplace finding,
# 2026-12-04).
if [[ -z "${XDG_RUNTIME_DIR:-}" ]]; then
  die "XDG_RUNTIME_DIR is not set; the daemon socket must live in a private runtime directory, not /tmp (marketplace finding, 2026-12-04)"
fi
sock="$XDG_RUNTIME_DIR/omavrything.sock"
# Remove a stale socket/lock left behind by a root-owned daemon: the lock file
# is opened for writing, so a root-owned one blocks a user-run daemon. The
# invoking user owns the runtime directory (0700), which grants unlink on
# everything inside it, so no privilege escalation is needed here -- and a
# user-controlled path must never reach a root rm (marketplace finding,
# 2026-12-04).
for f in "$sock" "$sock.lock"; do
  if [[ -e "$f" && ! -w "$f" ]]; then
    log "removing root-owned $f"
    rm -f "$f" || die "could not remove $f; remove it manually"
  fi
done

# 3. Start the daemon in the background.
log_file="${XDG_STATE_HOME:-$HOME/.local/state}/omavrything/daemon.log"
mkdir -p "$(dirname "$log_file")"
if [[ "$sudo_daemon" == 1 ]]; then
  # Run as root (needed to read NTFS devices) but index the user's home and
  # serve the user's socket, so the shell can still connect. Authenticate first
  # so the backgrounded sudo below does not need to prompt.
  ensure_sudo
  log "starting daemon as root (sudo)"
  # The binary is the local build in the repo tree, which is writable by the
  # invoking user and is not the digest-verified release artifact. sudo then
  # executes those bytes as root; anyone who can write to the tree can swap
  # them, so say so explicitly (marketplace finding, 2026-12-04 — accepted for
  # the developer workflow: the developer deliberately escalates, and the same
  # write access could edit this script anyway).
  warn "executing the unverified local build $here/bin/omavrythingd as root"
  daemon_args=(--root "$HOME" --socket "$sock" "${daemon_args[@]}")
  sudo nohup "$here/bin/omavrythingd" "${daemon_args[@]}" >"$log_file" 2>&1 &
else
  log "starting daemon"
  nohup "$here/bin/omavrythingd" "${daemon_args[@]}" >"$log_file" 2>&1 &
fi

# Wait for the daemon to appear: sudo authentication and startup can take a
# moment, so poll instead of a single fixed sleep.
#
# Exclude the system unit's daemon: this script deliberately leaves it running
# (see step 2), and pgrep lists pids ascending — with the unit active since
# boot, `head -n1` would deterministically pick the SYSTEM daemon's pid, the
# "daemon running (pid …)" line would lie about which process was started, and
# a --sudo run's uid verification would read the system daemon's /proc status
# and die after the dev daemon was already started.
daemon_pid=""
for _ in $(seq 1 50); do
  daemon_pid="$(pgrep -x omavrythingd 2>/dev/null | grep -v -x -F "${system_pid:-__none}" | head -n1 || true)"
  [[ -n "$daemon_pid" ]] && break
  sleep 0.1
done
if [[ -z "$daemon_pid" ]]; then
  log "daemon failed to start; last log lines:"
  tail -n 20 "$log_file" >&2 || true
  exit 1
fi

# When root was requested, verify the daemon really is root. A backgrounded
# sudo that could not authenticate would otherwise leave a user-owned daemon
# that cannot read NTFS devices, and the failure would go unnoticed.
if [[ "$sudo_daemon" == 1 ]]; then
  daemon_uid="$(awk '/^Uid:/{print $2}' "/proc/$daemon_pid/status" 2>/dev/null || true)"
  if [[ "$daemon_uid" != "0" ]]; then
    die "daemon is running as uid ${daemon_uid:-?}, not root; NTFS will not be scanned"
  fi
fi
log "daemon running (pid $daemon_pid, log: $log_file)"

# 4. Reinstall the shell plugin and restart the shell. A plugin rescan keeps the
# previously compiled component, so the shell process must restart for changed
# QML to take effect.
log "reinstalling shell plugin"
# Resolve the invoking user's home even under sudo: the raw $HOME of an
# elevated run may be unset, empty, or relative, and `install`/`mkdir -p`
# would then target the filesystem root or the CWD (#125).
plugin_home="${XDG_CONFIG_HOME:-}"
if [[ -z "$plugin_home" || "$plugin_home" != /* ]]; then
  plugin_home=""
  target_user="${SUDO_USER:-${USER:-}}"
  if [[ -n "$target_user" ]]; then
    plugin_home="$(getent passwd "$target_user" | cut -d: -f6 || true)"
  fi
  if [[ -z "$plugin_home" || "$plugin_home" != /* ]]; then
    die "could not resolve an absolute home directory for $target_user; not installing the plugin"
  fi
  plugin_home="$plugin_home/.config"
fi
plugin_dest="$plugin_home/omarchy/plugins/tech.alatcerdas.omavrything"
if [[ -z "$plugin_dest" || "$plugin_dest" != /* ]]; then
  die "plugin destination is not absolute: $plugin_dest"
fi
# Copy the plugin AS the invoking user (install.sh's as_user does the same):
# under sudo this directory must not gain root-owned files — they would break
# the user's next unprivileged restart and the shell's plugin updates (#125).
if [[ "$(id -u)" == "0" && -n "${SUDO_USER:-}" && "$plugin_dest" == "$plugin_home"/* ]]; then
  as_user() { runuser -u "$SUDO_USER" -- "$@"; }
else
  as_user() { "$@"; }
fi
# Refresh manifest + QML with install.sh's atomic-swap semantics (issues
# #130/#134): the per-file in-place install left a MIXED old/new QML tree
# behind a failed copy. The plugin dir itself is NOT swapped — the marketplace
# install clones the whole repo (scripts/, docs/) into it, and a dev restart
# refreshes only manifest + QML.
stage="$plugin_dest/.omavrything-stage-$$"
old_qml="$plugin_dest/shell/omavrything.pre-restart-$$"
old_man="$plugin_dest/manifest.json.pre-restart-$$"
had_qml=0
had_man=0
as_user rm -rf "$stage" "$old_qml" "$old_man"
as_user mkdir -p "$stage/shell/omavrything" "$plugin_dest/shell"
as_user install -m644 manifest.json "$stage/manifest.json"
as_user install -m644 shell/omavrything/*.qml "$stage/shell/omavrything/"
if [[ -e "$plugin_dest/shell/omavrything" ]]; then
  as_user mv "$plugin_dest/shell/omavrything" "$old_qml"
  had_qml=1
fi
if [[ -e "$plugin_dest/manifest.json" ]]; then
  as_user mv "$plugin_dest/manifest.json" "$old_man"
  had_man=1
fi
if ! as_user mv "$stage/shell/omavrything" "$plugin_dest/shell/omavrything" ||
  ! as_user mv "$stage/manifest.json" "$plugin_dest/manifest.json"; then
  # Roll EVERYTHING back: never leave a mixed or missing plugin tree.
  as_user rm -rf "$plugin_dest/shell/omavrything" "$plugin_dest/manifest.json"
  if [[ $had_qml -eq 1 ]]; then as_user mv "$old_qml" "$plugin_dest/shell/omavrything"; fi
  if [[ $had_man -eq 1 ]]; then as_user mv "$old_man" "$plugin_dest/manifest.json"; fi
  as_user rm -rf "$stage" "$old_qml" "$old_man"
  die "plugin update failed; the previous manifest and QML tree are intact"
fi
as_user rm -rf "$stage" "$old_qml" "$old_man"
if command -v omarchy >/dev/null 2>&1; then
  omarchy restart shell >/dev/null 2>&1 ||
    log "could not restart the shell; run 'omarchy restart shell'"
else
  log "omarchy not found; restart the shell manually"
fi

log "done"
