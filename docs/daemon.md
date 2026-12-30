# Daemon and protocol

`omavrythingd` is the index daemon. It scans mounted filesystems into an
in-memory index and serves queries over a Unix domain socket.

## Running

```sh
scripts/restart-all.sh                             # restart the daemon + reload the shell plugin
scripts/restart-all.sh --rebuild                   # rebuild the release daemon first (-r)
scripts/restart-all.sh --sudo                      # run the daemon as root for raw-device access in a dev checkout
scripts/restart-all.sh -- --auto                   # pass daemon args through
scripts/run-daemon.sh                              # indexes $HOME
scripts/run-daemon.sh --root /home/sam/Documents   # indexes a subtree
scripts/run-daemon.sh --auto                       # indexes all non-pseudo mounts
scripts/run-daemon.sh --root / --exclude '**/.git/**' --exclude '**/node_modules/**'
scripts/run-daemon.sh --no-watch                   # disable inotify live updates
scripts/run-daemon.sh --scan-interval 1800         # idle-gated rescan every 30 min
scripts/run-daemon.sh --snapshot /tmp/idx.snap     # custom snapshot path
scripts/run-daemon.sh --no-snapshot                # disable persistence
scripts/run-daemon.sh --no-ntfs                    # disable NTFS detection/indexing
scripts/run-daemon.sh --no-metadata                # names-only scan (skip per-file size/mtime stats)
```

Roots are either explicit (`--root`, repeatable) or discovered from the mount
table (`--auto`). With no arguments the daemon indexes `$HOME` as a development
convenience. Pseudo-filesystems (`proc`, `sysfs`, `tmpfs`, `cgroup2`, `overlay`,
…) and network filesystems (`nfs`, `cifs`, `9p`, `fuse.sshfs`, …) are skipped, as
are the pseudo mount points `/proc`, `/sys`, and `/dev`. Removable media under
`/run/media/<user>/<volume>` is **not** walked: the daemon indexes it through the
NTFS MFT path instead (ADR-018), which mounts the volume read-only first.
`--exclude` globs prune matching paths during
traversal. The scanner walks each root in parallel and does not cross into nested
mounts. Entry type comes from `readdir`'s `d_type` (no extra syscall); size and
mtime require one `stat` per file. `--no-metadata` skips that stat for files
(directories are still stat'd so nested mounts are not crossed), which is much
faster but leaves `size`/`mtime` at zero in results.

The socket defaults to `/run/omavrything/omavrything.sock` when running as root
and `$XDG_RUNTIME_DIR/omavrything.sock` otherwise. The system service fixes the
system path on its command line. The socket is created mode `0660`, group
`omavrything`. Every
connection is checked with `SO_PEERCRED`: root, the daemon's own uid, and
members of the `omavrything` group are allowed. A single
daemon per socket is enforced with an exclusive `flock` on `<socket>.lock`, so a
second instance refuses to start. Each request must complete within 30 seconds
and be at most 64 KiB, so a slow or oversized client cannot hold a connection
slot. The daemon logs the indexed entry count, the roots and their filesystem
kinds, and the socket path on startup.

## Configuration file

The daemon reads `/etc/omavrything/config.toml` when it exists (override with
`--config <path>`, skip with `--no-config`). Every key is optional: a missing key
falls back to the built-in default, and a command-line flag overrides the file.
Unknown keys are rejected so a typo is reported rather than silently ignored.

```toml
auto = true                                    # discover roots from the mount table
# roots = ["/home", "/mnt/data"]               # explicit roots (when auto = false)
excludes = ["**/.git/**", "**/node_modules/**"]
scan_interval = 900                            # idle-gated rescan, seconds (0 disables)
snapshot_interval = 300                        # snapshot write, seconds (0 disables)
evict_idle_secs = 0                            # optional idle eviction, seconds (0 disables; default 0)
watch = true                                   # inotify live updates
dbus = true                                    # D-Bus control interface
ntfs = true                                    # detect and index NTFS partitions
# ntfs_remount_readonly = ["0123456789ABCDEF"] # opt-in: remount these writable NTFS UUIDs read-only during discovery
metadata = true                                # collect per-file size/mtime
log_level = "error"                            # error | warn | info | debug | trace
background_opacity = 0.75                      # scratchpad tile opacity (UI setting)
# socket = "/run/omavrything/omavrything.sock"
# snapshot = "/var/lib/omavrything/index.snapshot"
```

Command-line `--exclude` globs extend the file's rather than replacing them. A
shipped default is installed to `/etc/omavrything/config.toml` (see
`data/config/config.toml`).

### Runtime settings and the state config

Changes made through the D-Bus `SetConfig` method (used by the shell plugin's
settings menu and by `omavry config set`) are applied to the running daemon and
persisted to a separate **state** config, so the shipped
`/etc/omavrything/config.toml` is never rewritten. The state path defaults to
`/var/lib/omavrything/config.toml` for the system service and
`$XDG_STATE_HOME/omavrything/config.toml` for a user-run daemon; override it with
`--state-config <path>`. On start the daemon loads the base file, then overlays
the state file, then applies command-line flags (CLI > state > base > defaults).

The settable keys are `excludes`, `scan_interval`, `snapshot_interval`,
`evict_idle_secs`, `ntfs`, `ntfs_remount_readonly`, `log_level`,
`background_opacity`, and `candidate_index`. `log_level` takes effect
immediately; `ntfs = true` triggers
NTFS detection and indexing; `candidate_index` enables or disables the derived
trigram index at runtime; `background_opacity` is a UI-only value the daemon
stores and serves but does not otherwise use. The `volumes` key is written by
the daemon itself when a volume is mounted through the settings UI; it is not a
`SetConfig` key.

SetConfig persists each key BEFORE applying it to the live state: a failed
save (disk full, read-only state dir) is returned as an error and the daemon
keeps the old value, so memory and disk never diverge.

`ntfs_remount_readonly` (a comma-separated list of NTFS volume UUIDs) is both a
config-file key and a `SetConfig` key. It is **empty by default**: automatic
NTFS discovery (startup and hotplug) never remounts a pre-existing writable
mount, because that would take write access away from a mount the daemon does
not own. Listing a UUID opts that specific volume in to being remounted
read-only so it can be indexed through the faster MFT path. An explicit
`MountNtfs`/`MountVolume` request does not need an entry: the user asked for
that volume to be indexed.

## Logging

The daemon logs structured events to stderr in a stable
`TIMESTAMP LEVEL target: message field=value` format, which journald captures
and `journalctl -o json` can parse. The precedence is (highest first):
`OMAVRYTHING_LOG` (which accepts `RUST_LOG` syntax, e.g.
`omavrythingd=debug,zbus=warn`), then `--log-level`, then the `log_level` config
key (its saved state over its base value), then the default. The default is
`error`, so a production daemon is quiet unless
something is wrong; raise it to `info` or `debug` when diagnosing.

At `info`, the daemon also logs NTFS mount activity: each mount attempt and
result (udisks2 or the private `ntfs3` fallback), whether a mount was reused or
daemon-created, the filesystem type and options from `/proc/mounts`, and the
`$Volume` dirty flag read from the MFT before indexing (a volume Windows did not
unmount cleanly is replayed by the kernel `ntfs3` driver on mount). On shutdown
it unmounts the private mounts it created and logs any it could not release.
Raise the level to `info` to see these.

## systemd service

`data/systemd/omavrythingd.service` runs the daemon as a hardened system service
under a dedicated `omavrything` user (created by
`data/sysusers/omavrything.conf`). It keeps only the minimal capability set it
needs (`CAP_DAC_READ_SEARCH` for the NTFS MFT and `CAP_SYS_ADMIN` for the
read-only `ntfs3` fallback mount), and applies `NoNewPrivileges`,
`MemoryDenyWriteExecute`, a `@system-service @mount` syscall filter, and memory,
CPU, task, and file-descriptor limits. The filesystem-view options
(`ProtectSystem=`, `ProtectHome=`, `PrivateTmp=`, `PrivateMounts=`) are
deliberately **not** set: they would give the service its own mount namespace
and hide its read-only NTFS mounts from the desktop. The socket and snapshot
paths are fixed on the command line so the service does not depend on the
invoking user's XDG directories.

```sh
sudo install -Dm644 data/systemd/omavrythingd.service /usr/lib/systemd/system/omavrythingd.service
sudo install -Dm644 data/sysusers/omavrything.conf /usr/lib/sysusers.d/omavrything.conf
sudo install -Dm644 data/config/config.toml /etc/omavrything/config.toml
sudo systemd-sysusers
sudo systemctl daemon-reload
sudo systemctl enable --now omavrythingd
sudo usermod -aG omavrything "$USER"   # so the shell plugin can reach the socket
```

`systemd-analyze security omavrythingd` reports the hardening profile.

## Protocol

Newline-delimited JSON over the Unix socket: one request per line, one response
per line.

Request:

```json
{"method":"search","q":"report 2024","limit":8,"offset":0}
```

- `method`: optional; defaults to `search`. The discriminator is present so
  control methods can be added without a breaking change.
- `q`: the query. Space-separated terms are ANDed (case-insensitive substring
  over the full path).
- `limit`: optional; defaults to 100, capped at 1000.
- `offset`: optional; number of leading matches to skip, for paging. Defaults
  to 0 and is clamped to the maximum result window (10,000); a larger offset
  returns an empty page.

Response:

```json
{"results":[{"name":"report-2024.pdf","path":"/home/sam/report-2024.pdf","size":245760,"mtime":1710000000,"is_dir":false}],"total":42,"took_ms":0}
```

Each result carries the basename (`name`), the full `path`, the `size` in bytes,
and the last-modified time (`mtime`, Unix seconds) so the UI can disambiguate
duplicates.

`total` is the number of **all** matching entries, not just the returned page, so
a client can report "showing X of Y" and page with `offset`.

On a malformed request the daemon replies with an `error` field instead of
results:

```json
{"results":[],"total":0,"took_ms":0,"error":"expected value at line 1 column 1"}
```

## D-Bus control interface

Control and status are exposed on the system bus as
`tech.alatcerdas.omavrything.Manager` at `/tech/alatcerdas/omavrything`:

| Method | Description |
| --- | --- |
| `GetStatus` | version, entries, roots, memory breakdown, scan state, errors, uptime; the failed-scan path sample is redacted outside the search group |
| `Rescan(root)` | rescan all roots (empty `root`) or one configured root; returns entries added |
| `GetConfig` | the current configuration |
| `SetConfig(key, value)` | set `excludes`, `scan_interval`, `snapshot_interval`, `evict_idle_secs`, `ntfs`, `ntfs_remount_readonly`, `log_level`, `background_opacity`, or `candidate_index`; changing `excludes` triggers a rescan |
| `ListRoots` | the indexed roots |
| `ListVolumes` | detected block volumes with UUID, label, fstype, mount point, and status. The `blkid` probe is coalesced into one shared, cached (2 s), bounded call: concurrent callers join it, and a burst beyond the waiter bound gets `org.freedesktop.DBus.Error.LimitsExceeded` |
| `MountNtfs(uuid)` | mount an NTFS partition and index it via the MFT; returns the mount point |
| `MountVolume(device)` | mount any volume and index it; returns the mount point |
| `UnmountVolume(device)` | unmount a volume and drop its index entries |

A rescan walks the filesystem outside the index lock and then reconciles the
index under a brief write lock, so socket searches keep serving during the
traversal without cloning the whole index (which doubled peak memory). A
non-empty `root` must be one of the configured roots.

Signals: `IndexChanged(entries)` and `ScanProgress(phase, entries, errors)`.

Access is not uniform across the read-only methods: `ListVolumes` (and the
unredacted parts of `GetStatus`) are open to all local users, but `GetConfig`
and `ListRoots` are restricted to root, the daemon's uid, and the
`omavrything` group (`may_read_private_state`). `Rescan`, `MountNtfs`,
`MountVolume`, `UnmountVolume`, and the privileged `SetConfig` keys
(`excludes`, `ntfs`, `scan_interval`, `snapshot_interval`, `evict_idle_secs`,
`log_level`, `candidate_index`, `ntfs_remount_readonly`), are gated by the
`tech.alatcerdas.omavrything.control` polkit action. The cosmetic
`background_opacity` key uses `tech.alatcerdas.omavrything.set-config`
(`allow_active=yes`), so the settings panel can save without a prompt. Both
actions carry the `org.freedesktop.policykit.owner` annotation for
`unix-user:omavrything`: polkit only lets trusted callers (root or an action
owner) check another identity, and the daemon runs as the unprivileged
`omavrything` user.

The daemon can only own the well-known name if the system-bus policy is
installed. Without it the daemon logs `Request to own name refused by policy`
and continues serving the socket search path. Install the policy and the polkit
action, then reload D-Bus:

```sh
sudo install -Dm644 data/dbus/tech.alatcerdas.omavrything.conf \
  /usr/share/dbus-1/system.d/tech.alatcerdas.omavrything.conf
sudo install -Dm644 data/polkit/tech.alatcerdas.omavrything.policy \
  /usr/share/polkit-1/actions/tech.alatcerdas.omavrything.policy
sudo systemctl reload dbus
```

If the system bus is unavailable the daemon logs and continues, leaving the
socket search path unaffected; `--no-dbus` disables the interface.

## Client library

`omavrything-client` is the shared Rust client used by the CLI and other
callers: `SocketClient` speaks the search protocol over the Unix socket, and
`DbusClient` calls the control interface. The QML shell plugin speaks the socket
protocol directly.

## CLI

```sh
omavry search "report 2024"        # Unix socket; prints matching paths
omavry search --json "report 2024" # the full JSON response, for scripting
omavry status                      # D-Bus; key: value lines
omavry status --json               # the status map as JSON
omavry rescan                      # rescan all roots (D-Bus, polkit)
omavry rescan --root /home/sam     # rescan one configured root
omavry volumes [--json]            # detected volumes and their status
omavry mount <uuid>                # mount + index an NTFS partition (D-Bus, polkit)
omavry mount-volume <device>       # mount + index any volume (D-Bus, polkit)
omavry unmount-volume <device>     # unmount a volume and drop its index (D-Bus, polkit)
omavry config get [--json]         # the current configuration
omavry config set <key> <value>    # set a value (D-Bus, polkit)
```

> **Note:** `omavry mount` remounts the volume READ-ONLY so the daemon can
> use the faster MFT path; the desktop then has no write access to that
> partition while the daemon runs. Unmount it (`omavry unmount-volume`) to
> return it to the desktop writable.

`search`, `status`, and `volumes` are read-only; `rescan`, `mount`,
`mount-volume`, `unmount-volume`, and `config set` for a privileged key are
gated by the `tech.alatcerdas.omavrything.control` polkit action and prompt for
authentication. `config set background_opacity` uses the
`tech.alatcerdas.omavrything.set-config` action and does not prompt. Every
subcommand exits non-zero on failure, so it composes with shell scripts.

## Live updates

The daemon watches each indexed root recursively with inotify and applies
create/delete/rename/modify events to the index immediately, so query results
reflect changes within a second. `IN_MOVED_FROM`/`IN_MOVED_TO` pairs are matched
by cookie so a rename is a single update; a `MOVED_FROM` with no matching
`MOVED_TO` (a move out of the watched tree) is applied as a removal once the
pairing window elapses. Deleted or moved watched directories are dropped from the
watch set. If `max_user_watches` is exhausted, the affected directories are
reported and the periodic rescan acts as the safety net.

A background scheduler re-walks the roots and reconciles the index (adding new
entries, dropping stale ones) only when the system is idle (measured from
`/proc/loadavg`, `/proc/stat`, and `/proc/diskstats`) and only every
`--scan-interval` seconds (default 900; 0 disables). The walk runs outside the
index lock and the reconcile holds it only briefly, so a rescan neither blocks
searches for the duration of the traversal nor clones the index. `--no-watch`
disables inotify entirely.

## Persistence

The index is snapshotted to disk so a restart warm-starts instead of rescanning
everything. The snapshot is written on a timer (`--snapshot-interval`, default
300 s; 0 disables) and on a clean `SIGTERM`/`SIGINT` shutdown. Writes are
serialized between the timer and the shutdown handler, and the index is compacted
before encoding so tombstones are not persisted and their memory is reclaimed.

The default path is `/var/lib/omavrything/index.snapshot` for the system service
and `$XDG_STATE_HOME/omavrything/index.snapshot` (falling back to
`$HOME/.local/state/...`) otherwise; override with `--snapshot <path>` or
disable with `--no-snapshot`.

The format is a versioned, directly mappable image (v6): a header, a section
table, and four 8-byte aligned sections (`ROOTS`, `RECORDS`, `PATHS`,
`ROOT_STRINGS`), with an FNV-1a checksum. The `RECORDS` section is cast directly
from the mapping, so loading is an `mmap` plus header validation. Writes are
atomic (temp file + `rename`) and the previous snapshot is kept as
`<path>.prev`, so a corrupt or truncated snapshot falls back to the last good
one and ultimately to a fresh scan.

On load, each root is validated against the mount table and its filesystem
identity (device, btrfs subvolume generation, and the root directory's mtime as
a non-btrfs staleness watermark). Roots whose identity or filesystem kind
changed, or that are new, are rescanned; roots that are no longer configured
are dropped. A snapshot that fails to load triggers a full cold scan.

## NTFS

NTFS partitions are detected with `blkid` (falling back to a boot-sector OEM
check) and indexed by reading the **MFT directly from the raw device** (no
mount is required for indexing). The reader is a pure-Rust implementation in
`omavrything-ntfs` (the alternative documented in
[ADR-006](decisions.md#adr-006-ntfs-access)): it parses the boot sector, reads the `$MFT`
record to obtain the MFT's run list, then walks every MFT record and
reconstructs paths from `$FILE_NAME` parent references.

Mounting prefers the **udisks2 D-Bus API**, falls back to
`udisksctl mount -o ro`, and finally to a private read-only **`ntfs3`** mount at
`/run/omavrything/ntfs/<uuid>`. The daemon records the mounts it created in a
`mounts.state` file and unmounts only those on shutdown.

The **auto-mount policy** remembers previously indexed partitions by UUID in a
state file (`/var/lib/omavrything/ntfs.state` as root, else
`$XDG_STATE_HOME/omavrything/ntfs.state`). At startup, a remembered partition is
auto-mounted and indexed; a newly seen one is only logged as an offer and is
indexed on demand via `MountNtfs`. `--no-ntfs` disables detection entirely.

## NTFS indexing and the index lock

NTFS volumes are indexed by reading the MFT directly from the raw device, which
requires raw-device read access (`CAP_DAC_READ_SEARCH`). The system service has
that capability; a user-run daemon needs root. The MFT read and parse is the
expensive half of NTFS indexing (seconds on a multi-million-record volume), so
it runs **outside** the index lock: [`enumerate_device`](../crates/omavrythingd/src/ntfs.rs)
reads the MFT, then [`apply_entries`](../crates/omavrythingd/src/ntfs.rs)
inserts the result under a brief write lock. This mirrors the
`plan_rescan`/`apply_rescan` split, so searches keep serving at full speed while
a volume is being indexed. For a dev checkout, `scripts/restart-all.sh --sudo`
runs the daemon as root.

## Profiling query performance

Search scans the index, narrowed by the candidate index when the query allows
it; a broad query that cannot be narrowed still scales with the index size.
Three tools measure it:

- **End-to-end benchmark**: [`scripts/benchmark.sh`](../scripts/benchmark.sh)
  drives a real daemon over the Unix socket and reports wall-clock latency
  distributions (p50/p95/p99/max) for selective, broad, and no-match queries,
  the cold-scan indexing throughput, and search latency *while the index is
  being rebuilt* (a rescan) and *while it is being updated live* (an inotify
  burst). It also benchmarks the live installed daemon when one is reachable:

  ```sh
  scripts/benchmark.sh                 # fast default (~10 s): hermetic + live
  scripts/benchmark.sh --full          # larger sizes + the rescan measurement
  scripts/benchmark.sh --all           # --full plus the Criterion bench + profiler
  scripts/benchmark.sh --json          # machine-readable summary on stdout
  ```

  It needs `python3` and the `omavrythingd` binary (`bin/` or `/usr/bin`).

- **Standalone profiler**: builds a synthetic index and times a query (or a
  simulated burst of typing) with a stage-by-stage breakdown:

  ```sh
  cargo run --release -p omavrything-core --example profile            # 1M records, typing simulation
  cargo run --release -p omavrything-core --example profile -- 3000000 report
  ```

  Always pass `--release`: a debug build is 10-50x slower and the example warns
  when it detects one. On a 1M-record index a broad query is ~6-18 ms; selective
  queries are narrowed by the candidate index and are much faster.

- **Daemon query profiler**: set `OMAVRYTHING_PROFILE=1` when starting the
  daemon and every search logs a breakdown to stderr:

  ```sh
  OMAVRYTHING_PROFILE=1 scripts/run-daemon.sh
  # search "report": total=0.87ms parse=0.00ms scan=0.85ms sort=0.01ms materialize=0.01ms scanned=50401 matched=50000 parallel
  ```

  The `scan` stage dominates; `parse`, `sort`, and `materialize` are negligible
  for a bounded page. If `total` is far above the standalone numbers, the daemon
  is likely a debug build or the index is much larger than expected.

The daemon must be built in **release** mode for interactive use. A debug build
is roughly 10x slower, which turns a sub-millisecond query into hundreds of
milliseconds and makes typing feel unusable. `scripts/run-daemon.sh` builds and
runs the release binary.

## Current limitations

- The D-Bus control interface is only reachable when the daemon owns the
  well-known name, which the bus policy permits for the `omavrything` user (or
  root); a user-run daemon therefore serves the socket search path but not D-Bus
  control.
- NTFS live updates use the periodic rescan; USN journal parsing is implemented
  but not yet wired into the index ([ADR-006](decisions.md#adr-006-ntfs-access)).
- An NTFS root is validated by its mount point's device identity, so if the
  partition is not mounted at startup its MFT-indexed entries are dropped and
  re-indexed when it is mounted again.
