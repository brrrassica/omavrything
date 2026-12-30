# Troubleshooting

Common issues and how to diagnose them. Start with the logs: the daemon writes
structured events to stderr, which journald captures for the system service.

```sh
journalctl -u omavrythingd -f          # system service
tail -f "${XDG_STATE_HOME:-$HOME/.local/state}/omavrything/daemon.log"  # a daemon started by scripts/restart-all.sh
```

(A daemon run in the foreground by `scripts/run-daemon.sh` logs to the
terminal, not to that file.)

The default log level is `error`, so a healthy daemon is quiet. Raise the
verbosity with `--log-level info` (or `debug`), the `log_level` config key, or
`OMAVRYTHING_LOG=omavrythingd=debug`.

For a one-shot diagnosis of every component, run:

```sh
sudo scripts/doctor.sh
```

It checks the daemon, the systemd unit, the D-Bus and polkit policy, the socket,
the index snapshot, the inotify limits, and the shell plugin, and prints
remediation hints for anything that is broken.

## The shell plugin cannot reach the daemon

**Symptom:** the scratchpad opens but shows no results, or `omavry search` prints
`cannot connect to the daemon`.

The daemon and the client must agree on the socket path, and the client must be
allowed to connect.

1. **Is the daemon running?**

   ```sh
   pgrep -x omavrythingd
   systemctl status omavrythingd
   ```

2. **Which socket is it using?** The system service uses
   `/run/omavrything/omavrything.sock`; a user-run daemon uses
   `$XDG_RUNTIME_DIR/omavrything.sock` — and refuses to start without it (a
   world-writable directory like `/tmp` is rejected as a socket location, a
   2026-12-04 marketplace finding, so there is no `/tmp` fallback). A
   user-run daemon and the system service do **not** share a socket, so a
   client pointed at one will not see the other.

   ```sh
   ls -l /run/omavrything/omavrything.sock
   ls -l "${XDG_RUNTIME_DIR:?set XDG_RUNTIME_DIR}/omavrything.sock"
   ```

3. **Socket permissions.** The socket is created mode `0660`, group
   `omavrything`. Your user must be in that group to connect to the system
   service:

   ```sh
   id -nG | tr ' ' '\n' | grep omavrything
   sudo usermod -aG omavrything "$USER"
   ```

   Group membership only applies to **new** sessions: log out and back in. The
   installer also applies a socket ACL for the current session, so the widget
   works immediately after the install — but that ACL dies with the session
   and is **not** reapplied when the daemon restarts later (the panel's
   "Restart daemon", an installer re-run, or systemd reviving the service).
   If you are not in the `omavrything` group, every daemon restart leaves
   search dead for the rest of the session and the panel says
   "Installed — access restricted: log out and back in". The durable fix is
   the group membership above.

4. **A stale root-owned socket or lock.** If the daemon was once run as root, the
   socket and its `<socket>.lock` file are root-owned and a user-run daemon
   cannot replace them. `scripts/restart-all.sh` removes them with `sudo`; to do
   it by hand:

   ```sh
   sudo rm -f "${XDG_RUNTIME_DIR:-/tmp}/omavrything.sock" \
              "${XDG_RUNTIME_DIR:-/tmp}/omavrything.sock.lock"
   ```

5. **Only one daemon per socket.** The daemon takes an exclusive `flock` on
   `<socket>.lock`, so a second instance refuses to start. Stop the first one
   (`pkill -x omavrythingd`) before starting another.

## D-Bus control is unavailable

**Symptom:** `omavry status` or `omavry config` fails with
`ServiceUnknown: The name is not activatable`, or the log shows
`Request to own name refused by policy`.

The daemon can only own the well-known name `tech.alatcerdas.omavrything` if the
system-bus policy is installed **and the running bus has reloaded it**. A bus
that was already running before the install does not see a new policy until it
is reloaded:

```sh
sudo systemctl reload dbus
```

`scripts/install.sh` installs the policy and reloads the bus for you.
To do it by hand:

```sh
sudo install -Dm644 data/dbus/tech.alatcerdas.omavrything.conf \
  /usr/share/dbus-1/system.d/tech.alatcerdas.omavrything.conf
sudo install -Dm644 data/polkit/tech.alatcerdas.omavrything.policy \
  /usr/share/polkit-1/actions/tech.alatcerdas.omavrything.policy
sudo systemctl reload dbus
```

A **user-run** daemon cannot own the name at all (the policy only permits the
`omavrything` user and root), so it serves the socket search path but not D-Bus
control. Use the system service for `status`/`config`/`rescan`/`mount`.

`Rescan`, `MountNtfs`, `MountVolume`, `UnmountVolume`, and the privileged
`SetConfig` keys (`excludes`, `ntfs`, `scan_interval`, `snapshot_interval`,
`evict_idle_secs`, `log_level`, `candidate_index`), are gated by the
`tech.alatcerdas.omavrything.control` polkit action (`auth_admin_keep`) and
prompt for authentication. The cosmetic `background_opacity` key uses the
separate `tech.alatcerdas.omavrything.set-config` action (`allow_active=yes`), so
the settings panel can save the tile opacity without a prompt and without
granting `MountNtfs`. Both actions carry the
`org.freedesktop.policykit.owner` annotation for `unix-user:omavrything`, so the
daemon (which runs as that unprivileged user, not root) is allowed to query
polkit for the caller's authorization.

## inotify watch limits

**Symptom:** the log reports `max_user_watches` exhaustion, and new or renamed
files do not appear until the next rescan.

The daemon watches every indexed directory recursively. On a large tree the
default `fs.inotify.max_user_watches` can be exhausted.

```sh
sysctl fs.inotify.max_user_watches
cat /proc/sys/fs/inotify/max_user_watches
```

Raise it persistently:

```sh
echo 'fs.inotify.max_user_watches=524288' | sudo tee /etc/sysctl.d/99-omavrything.conf
sudo sysctl --system
```

When watches are exhausted the daemon logs the affected directories and keeps
serving; the periodic idle-gated rescan is the safety net, so results still
converge, just not instantly. You can also reduce the watched set with
`excludes` (for example `**/.cache/**`, `**/node_modules/**`) or disable live
updates entirely with `--no-watch`.

A separate case is kernel queue overflow (`IN_Q_OVERFLOW`: the events queue
itself filled, even with watches available). Since 0.3.0 the daemon reacts
with an immediate full rescan of the roots — not the next idle window — and
re-walks the roots into the watcher afterwards, so a directory created during
the dropped-events window is watched too. Overflow-triggered rescans back off
(30 s cooldown) so a large sync wave cannot turn into rescan → overflow →
rescan loops. If you see repeated "inotify queue overflow" warnings, raise
`fs.inotify.max_user_watches` (and check for a runaway directory churner).

## NTFS partitions are not indexed

**Symptom:** NTFS files never appear in results, or the log shows a permission
error reading the raw device.

Indexing NTFS reads the **MFT directly from the raw block device**, which
requires raw-device read access (or root). The system service has that
capability; a user-run daemon does not.

1. **Run with the right privileges.** For a user-run daemon:

   ```sh
   scripts/restart-all.sh --sudo
   ```

   The script authenticates `sudo` up front and verifies the daemon really is
   root, because a backgrounded `sudo` that cannot prompt would otherwise leave a
   user-owned daemon that silently cannot read NTFS devices.

2. **Is NTFS enabled?** Check `ntfs = true` in `/etc/omavrything/config.toml`
   (or that `--no-ntfs` is not set). `omavry config get` shows the live value.

3. **Is the partition detected?** The daemon detects NTFS with `blkid` (falling
   back to a boot-sector OEM check). Confirm the device is visible:

   ```sh
   lsblk -f
   sudo blkid | grep -i ntfs
   ```

4. **Mounting.** Mounting prefers **udisks2** (`udisksctl mount -o ro`) so the
   desktop sees the partition, and falls back to a private read-only **`ntfs3`**
   mount at `/run/omavrything/ntfs/<uuid>`. The daemon only indexes a
   **read-only** mount, so the MFT read cannot set the volume's dirty bit.

   A pre-existing mount that is writable (a udisks2 auto-mount at login) is
   **left untouched** by automatic discovery: startup and hotplug never remount
   a mount the desktop owns. Such a volume is indexed by the generic
   filesystem walker instead (read-only access, no dirty-bit risk). To have the
   daemon remount it read-only so it can use the faster MFT path, list its UUID
   in `ntfs_remount_readonly` in the config:

   ```toml
   # /etc/omavrything/config.toml
   ntfs_remount_readonly = ["0123456789ABCDEF"]
   ```

   An explicit `omavry mount <uuid>` also remounts read-only, because the user
   asked for that volume to be indexed (the desktop then has no write access to
   that partition while the daemon runs). If neither mount works, indexing
   still succeeds (the MFT is read from the raw device) but the files are not
   mounted for opening. Check that `udisks2` is installed and running, and that
   the `ntfs3` kernel module is available (`modprobe ntfs3`).

5. **Auto-mount policy.** Previously indexed partitions are remembered by UUID in
   a state file (`/var/lib/omavrything/ntfs.state` as root, else
   `$XDG_STATE_HOME/omavrything/ntfs.state`). A remembered partition is
   auto-mounted and indexed at startup; a newly seen one is only logged as an
   offer and is indexed on demand via `MountNtfs`:

   ```sh
   omavry mount <uuid>     # mounts and indexes the partition (D-Bus, polkit)
   ```

6. **A partition that is not mounted at startup** is validated by its mount
   point's device identity, so its MFT-indexed entries are dropped and re-indexed
   when it is mounted again. Mount it (or let the auto-mount policy do so) and
   rescan.

7. **Diagnostics.** At `info` the daemon logs each NTFS mount attempt and result,
   whether the mount was reused or daemon-created, and the `$Volume` dirty flag
   (a volume Windows did not unmount cleanly is replayed by the kernel `ntfs3`
   driver on mount). On shutdown it unmounts the private mounts it created and
   logs any it could not release, and `scripts/uninstall.sh` warns about any
   live mounts under `/run/omavrything/ntfs` before removing the runtime
   directory. Run with `--log-level info` (or
   `OMAVRYTHING_LOG=omavrythingd=info`) to see them.

## Search feels slow

**Symptom:** typing lags, or a query takes hundreds of milliseconds.

The daemon must be built in **release** mode. A debug build is roughly 10x
slower, which turns a sub-millisecond query into hundreds of milliseconds.

```sh
scripts/build.sh
```

`scripts/run-daemon.sh` and `scripts/restart-all.sh --rebuild` always build the
release binary into `bin/`. To see where the time goes, set `OMAVRYTHING_PROFILE=1` and every
search logs a stage-by-stage breakdown:

```sh
OMAVRYTHING_PROFILE=1 scripts/run-daemon.sh
# search "report": total=0.87ms parse=0.00ms scan=0.85ms sort=0.01ms materialize=0.01ms scanned=50401 matched=50000 parallel
```

The `scan` stage dominates. A broad query that cannot be narrowed scales with
the index size (1M records ≈ 6 ms, 2M ≈ 12 ms, 3M ≈ 18 ms); selective queries
are narrowed by the candidate index and are much faster. If `total` is far above
that, the daemon is likely a debug build or the index is much larger than
expected. See [`daemon.md`](daemon.md#profiling-query-performance) for the
standalone profiler.

## The index is stale or wrong

- **Live updates lag.** inotify events are applied within a second; if they are
  not, see [inotify watch limits](#inotify-watch-limits).
- **A rescan never runs.** The periodic rescan is **idle-gated**: it only runs
  when the system is idle, and only every `scan_interval` seconds (default 900;
  0 disables). Under sustained load it is deferred by design. Trigger one
  explicitly with the D-Bus `Rescan` method.
- **A corrupt snapshot.** The snapshot is written atomically and the previous one
  is kept as `<path>.prev`, so a corrupt or truncated snapshot falls back to the
  last good one and ultimately to a fresh scan. To force a cold scan, stop the
  daemon and remove the snapshot:

  ```sh
  sudo rm -f /var/lib/omavrything/index.snapshot \
             /var/lib/omavrything/index.snapshot.prev
  ```

## The search bar does not appear

The UI is an `omarchy-shell` plugin. The unified installer installs, validates,
enables, and loads it, and restarts the shell:

```sh
sudo scripts/install.sh
```

A plugin **rescan** is not enough: the QML engine keeps the previously compiled
component, so changed QML only takes effect after the shell process restarts.
`scripts/install.sh` restarts the shell for you.

If the hotkey does nothing, confirm the binding is present in
`~/.config/hypr/bindings.lua`:

```lua
hl.unbind("SUPER + ALT + SPACE")
o.bind("SUPER + ALT + SPACE", "Search files", "omarchy-shell tech.alatcerdas.omavrything focus")
```

and that the IPC target responds:

```sh
omarchy-shell tech.alatcerdas.omavrything ping
```

## The system-daemon setup prompt does not appear

**Symptom:** after `omarchy plugin add … --enable`, the widget shows "Search
daemon unavailable" and no authentication dialog appears.

Nothing is wrong yet: **the plugin never prompts on its own.** Installing the
system daemon is an explicit action — open the search overlay (click the bar
widget or press the hotkey), open the settings panel, and click the
**System daemon** row ("Not installed — click to set up"; or run
`omarchy-shell tech.alatcerdas.omavrything setup`). Only THAT raises the pkexec
prompt, which needs a **polkit
authentication agent** running in the session. Omarchy ships one as a shell
plugin (`omarchy.polkit`); it runs inside the `omarchy-shell` process, so it does
**not** appear as a separate process in `pgrep` — do not conclude "no agent" from
a process scan.

1. **Retry the prompt.** A dismissed prompt writes a marker so it does not recur
   on every shell restart. Retry explicitly:

   ```sh
   omarchy-shell tech.alatcerdas.omavrything setup
   ```

2. **Check `pkexec`.** It must be present and the agent must be able to show a
   dialog:

   ```sh
   command -v pkexec
   pkexec true        # should raise the GUI prompt
   ```

   `pkexec` exit codes: **126** = dismissed, **127** = not authorized or the
   program could not be run.

3. **No polkit agent (headless/offline).** If the session has no polkit agent, or
   the machine cannot reach the release assets, use the manual path. It does the
   same work from a local build or a release archive:

   ```sh
   scripts/build.sh
   sudo scripts/install.sh
   ```

   See [`install.md`](install.md) §6. The plugin's `Service.qml` is a no-op once
   the daemon is installed, so the manual install and the plugin path do not
   conflict.

## The setup completes but the daemon is still "unavailable"

**Symptom:** `omarchy plugin add … --enable` shows "Search daemon
unavailable" immediately, or the setup dialog appears and then the widget
never becomes available.

1. **Check the version you run against the published releases.** The plugin
   fetches the daemon archive for the version in its `manifest.json` from the
   GitHub release tagged `v<that version>`. If the plugin tree is newer than
   the latest published release (a checkout, or a marketplace plugin updated
   ahead of the release), the fetch 404s. Verify:

   ```sh
   grep '"version"' ~/.config/omarchy/plugins/tech.alatcerdas.omavrything/manifest.json
   gh release list -R brrrassica/omavrything --limit 3   # or check releases in the browser
   ```

   If the versions disagree, either wait for/publish the matching release, or
   install from a release archive directly:

   ```sh
   sudo scripts/install.sh    # from an extracted release archive
   ```

2. **Look at the setup error text.** The settings panel shows the bootstrap
   step's stderr (not just "Setup failed") — a network failure, a digest
   mismatch, and a refused installer all print their actual reason there.

3. **Run the doctor** — it checks the socket, its mode/owner, group
   membership, and whether the installed plugin version matches the daemon's:

   ```sh
   scripts/doctor.sh
   ```

## Re-anchoring the privileged installer (bootstrap exits 124/125)

The plugin bootstrap escalates through the root-owned
`/usr/lib/omavrything/privileged-install` launcher, which only runs an
installer whose SHA-256 is anchored for the plugin's version (see
[ADR-020](decisions.md#adr-020--the-plugin-escalation-runs-a-root-owned-digest-anchored-launcher)).
Two refusals are possible:

- **Exit 124 — "no anchored installer digest for version X".** The installed
  system package (or last manual install) predates the plugin tree, so the
  launcher has no digest pin for the version asking to run. Re-anchor by
  updating the system package (`pacman -Syu` for AUR installs), or run the
  manual installer once from the updated tree — a root moment, which installs
  the launcher and the fresh digest pin:

  ```sh
  sudo scripts/install.sh          # from the updated checkout or archive
  ```

  Afterwards the plugin flow works again for that version.

- **Exit 125 — "does not match the anchored digest".** The plugin tree's
  `install.sh` is not the reviewed source the anchor was recorded from. Do
  not retry; re-install the plugin from a trusted source, and investigate the
  tree (a plugin directory that changed underneath you is the threat this
  check exists for).

## The daemon will not start

- **`Address already in use` / lock held.** Another daemon owns the socket. Stop
  it first (`pkill -x omavrythingd`).
- **`Permission denied` on the socket or snapshot path.** A root-owned socket or
  lock is blocking a user-run daemon; remove it with `sudo` (see above). The
  system service uses `/run/omavrything` and `/var/lib/omavrything`, created by
  the installer and the tmpfiles.d drop-in (not `RuntimeDirectory=`/
  `StateDirectory=` — their stop-time cleanup must not interact with the live
  NTFS mounts under `/run/omavrything/ntfs`).
- **Config rejected.** Unknown keys in `/etc/omavrything/config.toml` are
  rejected so a typo is reported rather than silently ignored. The error names
  the offending key. See [`daemon.md`](daemon.md#configuration-file) for the
  valid keys.
- **`systemd-analyze security omavrythingd`** reports the hardening profile if
  the service fails to start under its sandbox; check `journalctl -u
  omavrythingd` for a syscall or path denial.

## Getting more help

- [`install.md`](install.md) — installation and setup.
- [`daemon.md`](daemon.md) — flags, configuration, protocol, and D-Bus.
- [`search-syntax.md`](search-syntax.md) — query syntax.
- [`omarchy-shell-integration.md`](omarchy-shell-integration.md) — the plugin and
  the focus constraint.
