# Changelog

Notable changes to `omavrything`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.1] — 2026-12-30

### Fixed

The first full self-audit cycle (three passes: component review, diff/security
review, and a dedicated D-Bus/cross-system/authorization pass), plus the seven
findings it left open as issues (#196, #199–204) — all fixed in this release.
Unlike the earlier audit commits, several of these change behavior or the
D-Bus protocol where the fix requires it (typed error names, re-authorization,
mount-root exclusion); each is listed below.

- **Installer trust path** (#196-class): `install.sh`'s upgrade anchor no
  longer refuses every archive-to-archive upgrade (the filtered embedded pin
  file carries only the current release's entries; an absent name is normal
  rotation, a changed digest still dies); the installer's documented flow and
  its first-install residual risk (including the append-a-new-pin route) are
  now in `docs/install.md`.
- **Packaging gate**: `verify-release-pin.sh`'s inverse check (a zip built but
  never pinned) now actually fails the gate; `restart-all.sh`'s staged-swap
  refresh no longer aborts on every run (missing `mkdir`); `bootstrap.sh`
  logs "reinstalling (--force)" instead of "differs" on the documented update
  path.
- **Shell plugin**: the version footer no longer permanently read "Daemon
  unavailable" while the daemon was up (`exited` fires before
  `runningChanged`; the fix stops `daemonVersionProc` from wiping a successful
  fetch — version-drift detection works again); crash-revive probing now
  outlasts systemd's `RestartSec=5s` window (~21 s chain); the reconnect
  bounce no longer resurrects a just-dismissed overlay and refocuses the
  input; pasted queries are clamped by their **wire** size (JSON escapes +
  UTF-8), so a large CJK/JSON paste can no longer get the connection dropped
  and misreported as "daemon unavailable"; stale spawn banners clear on
  success; retry-budget exhaustion says "type to retry".
- **Daemon concurrency**: the scheduler's targeted rescan of unwatched
  subtrees walks OUTSIDE the index write lock (plan/apply split) — it used to
  stall every search for the whole traversal and could lose the shutdown
  snapshot to `TimeoutStopSec`; the scan-generation/scanning-flag protocol is
  atomic under one mutex (no stranded `scanning=true`); rescan applies
  re-check supersession under the index lock, so a stale plan can never
  tombstone a newer scan's entries.
- **Protocol/client**: the client's response bound is its own 4 MiB (was the
  64 KiB request-line cap, which a legitimate page of long paths crossed);
  an empty response (clean EOF) gets its own truthful error; `omavry rescan
  --root=` / `--root ""` are usage errors instead of a silent full rescan;
  every CLI stderr write is EPIPE-guarded, and the guard no longer exits 0 on
  a broken stderr pipe — the caller's intended failure code (1/2) now stands
  in piped runs instead of a masked success (#204).
- **D-Bus**: `GetConfig`/`ListRoots` are now permitted to root at the bus
  layer (the policy only allowed the group, so `sudo omavry config get` died
  with AccessDenied while the code and docs both accepted root);
  `Introspectable`/`Peer` are allowed (busctl introspect works); a failed
  excludes-reconcile rescan is logged instead of dropped; two sync file reads
  in async methods moved under `spawn_blocking`; the service retries
  connect/register/request_name every 10 s instead of going permanently
  bus-less after a dbus-broker restart, and the unit orders itself
  `After=dbus.service`.
- **Cross-system**: the unit's memory limits are sized to measurements
  (`MemoryHigh` 3G→4G, `MemoryMax` 4G→5G; the stale comment claimed a test
  size ~10× below the observed 2.9 G peak — docs corrected too); the login1
  idle hint is only queried when the local monitor already reports idle (it
  opened a fresh system-bus connection every 5 s poll); `unmount()` keys
  success on the mount point it was given (a same-device double mount made
  success read as failure); `SetConfig("log_level")` no longer discards
  `OMAVRYTHING_LOG`'s per-target directives; the `RuntimeDirectory=`
  rationale in the unit, installer and troubleshooting is now factually
  correct.
- **Authorization hardening**: the no-group dev fallback socket is 0600
  (owner-only) instead of 0660 to the invoker's primary group; device strings
  reach `blkid` behind `--`; `ExecStopPost` sweeps from the kernel mount
  table (`findmnt`) instead of glob-expanding a service-account-writable
  directory as root.
- **Watcher**: failed watches stay truthful on non-ENOSPC errors; the poll
  loop retries `EINTR` instead of ending the watch thread.
- **Docs**: the install flow is explicit-action-only everywhere (no
  self-provisioning claims); update and removal paths documented end-to-end
  (marketplace users included); socket-access/ACL and log-precedence
  corrections; the site's nav gained the benchmarks and arm64-ci pages.

### Fixed — the open audit issues (#196, #199–204)

- **#196 — the pkexec installer can no longer be swapped after
  authorization.** The plugin bootstrap now escalates through the root-owned
  `/usr/lib/omavrything/privileged-install` launcher (installed by the AUR
  package or a manual `sudo scripts/install.sh`): it digest-checks the
  plugin's `install.sh` against the root-owned installer digest pin
  (`scripts/installer-digests.txt`, one append-only line per release),
  stages the inputs root-owned, and runs the staged copy — checked bytes are
  executed bytes. Missing anchor exits 124 with re-anchor guidance; a digest
  mismatch exits 125. `install.sh --from-plugin` never writes
  `/usr/lib/omavrything`; the manual/archive path installs the launcher and
  re-records the anchors; `install.sh` self-checks against the anchored
  digest for its version when one exists. First installs without a previous
  root moment keep the documented direct-pkexec residual
  ([ADR-020](docs/decisions.md), docs/troubleshooting.md).
- **#199 — the scan supersession outcome is a typed D-Bus error.** `Rescan`
  (and the daemon's internal callers) report
  `tech.alatcerdas.omavrything.Superseded` / `ShuttingDown` / `UnknownRoot` /
  `Panicked` instead of a generic `Failed` whose message was matched with
  `contains("superseded")` — a reworded message would have silently broken
  MountVolume's bounded retry. The client recognizes the zbus reply-timeout
  shape and `omavry mount-volume` explains what a 600 s method timeout means
  while the inline indexing walk is still running.
- **#200 — socket authorization is re-checked on live connections.** A user
  removed from the `omavrything` group (or whose socket ACL was cleared) used
  to keep search access for as long as their connection stayed up. Each
  connection re-runs the authorization check at most every 5 s; a revoked
  peer gets an error response and the connection is dropped. Root and the
  daemon's own uid short-circuit, so the common case pays no NSS cost.
- **#201 — the private-mount root is covered by its own lock.** The per-socket
  singleton did not exclude a daemon started with a custom `--socket`; its
  startup reconciliation or shutdown sweep could lazy-unmount the RUNNING
  instance's live read-only NTFS mounts. A second flock on
  `/run/omavrything/ntfs/.daemon-lock` (same creation rigor as the socket
  singleton) excludes every instance that can touch the root; an instance
  without write access to the root keeps starting, without private NTFS
  mounts, as before. The lock is taken only by instances that operate the
  root (`ntfs` enabled): an NTFS-disabled daemon never reconciles, sweeps, or
  watches the root, so it has nothing to exclude — taking the lock
  unconditionally made two concurrent NTFS-disabled instances (integration
  tests, a developer's second daemon) fatal to each other for no protective
  gain.
- **#202 — the login1 idle hint reuses a cached system-bus connection**
  instead of performing a full D-Bus handshake per 5 s poll while the machine
  is idle; a broker restart invalidates the cache and reconnects on the next
  poll.
- **#203 — same-device double-mount edges.** The daemon now prefers its own
  private read-only mount when a device is mounted both by the desktop and
  privately (the B12 writable-mount decision used to hinge on whichever
  `/proc/mounts` entry came first), and a pre-existing mount that vanishes
  between mount-table reads falls through to a fresh private mount instead of
  indexing a root that no longer exists.

### Security

- **zbus 6.9.0 → 6.10.0** ([RUSTSEC-2026-0740](https://github.com/z-galaxy/zbus/pull/2272),
  CVSS 7.1 AV:L/A:H): on a bus, a single crafted message from any peer could
  make a service use up to 3 GiB of memory or end its connection to the bus —
  and the daemon is a root service on the system bus, where any local user may
  send it messages. The patched zbus ignores such messages and bounds the
  memory a message and a handshake may take. The lock also drops the yanked
  `pin-project-lite 0.2.17` (→ 0.2.19).

## [0.3.0] — 2026-12-29

### Added

- **aarch64 support** (#169). The release pipeline cross-compiles the workspace
  for `aarch64-unknown-linux-gnu` on the x86_64 build server and publishes
  `omavrything-<version>-aarch64.zip` alongside the x86_64 archive; the whole
  cross toolchain (binutils, gcc, glibc, linux-api-headers) and the rustup
  toolchain are version-pinned like the host toolchain so the digests
  reproduce. `fetch-daemon.sh`/`install.sh` already select by `uname -m`, so a
  bootstrap on an ARM host just works. CI gains a hosted `cross-check aarch64`
  job on every push and PR, plus a native arm64 job (fmt/clippy/test/release
  test) ready for a Raspberry Pi 4 runner, gated behind the `ARM64_RUNNER`
  repository variable until it registers (`docs/arm64-ci.md`).

- **A "Restart daemon" action in the settings menu.** Shown while the system
  daemon's socket is the connected one; runs
  `pkexec systemctl restart omavrythingd.service` (the polkit dialog is only
  ever raised by this explicit click). Exit 126 is reported as
  "Authentication dismissed"; success re-probes the socket and reloads the
  panel, and the row holds "Restarting…" (bounded by a 20 s watchdog) until
  the daemon is reachable again.

- **Ctrl+V paste in the search input.** An explicit, bounded clipboard read
  (`timeout 1`, 8 KiB cap, plain text only, control characters stripped) that
  preserves the custom input's security property: no ambient clipboard
  connection. IME composition remains unsupported by the custom field (now
  documented as such).

### Changed

- Version-dependent dependency bumps from Dependabot: zbus 6.8.0 → **6.9.0**
  (RUSTSEC-2026-0724), tokio, tracing, tracing-subscriber, libc, serde.
  `zbus 6.9.0` also resolves the `cargo audit` failure main carried.

- The settings panel applies config/volume responses in order (epoch guards),
  surfaces the CLI's real error text for mount/unmount/config failures, and
  rolls back an optimistic settings update the daemon rejected.

- The socket probe distinguishes "installed but not reachable" ("Installed —
  daemon starting…") from "Not installed", so a transient outage or systemd
  restart backoff no longer invites a re-install; a successful setup now
  re-probes the socket immediately instead of waiting for the overlay to be
  reopened.

- Inotify queue-overflow recovery (0.2.11's fix) now also re-walks the roots
  into the watcher (a directory created during the dropped-events window is
  indexed once and never watched otherwise), backs off 30 s between
  overflow-triggered rescans, and joins the A3 scan-supersession protocol
  (no two concurrent full walks; a superseded walk no longer clears the
  scanning flag or the newer scan's error sample).

### Fixed

- **A path shadowed by a pending change is served exactly once** (#190).
  Searching an evicted base image with a live delta served a path twice when
  the delta inserted a new version of an existing path without an explicit
  remove — the merged owned index serves it once. The image+delta search now
  skips base records whose full path a live delta insert shadows.

- The search count and the volume-probe admission slot are released on panic
  (RAII guards): a leaked count would have permanently disabled event-path
  compaction; a leaked probe slot would have wedged ListVolumes at Busy until
  restart.

- `omavry search` no longer prints "0 of 0 result(s)" while the index is
  still materializing after an eviction — it now says the index is reloading
  and exits non-zero.

- Config writes persist before applying (the issue-146 rule): a failed save
  no longer leaves the daemon behaving by a value a restart would undo.

- `omavrythingd` overflow recovery, CLI, config, and ranking coordinate
  hardening; `uninstall.sh` removes the recorded install pins (a stray copy
  silently blocked later reinstalls after a deliberate re-pin); `doctor.sh`
  asserts the socket mode/owner and compares plugin vs daemon versions;
  `restart-all.sh` stops only dev daemons (never the systemd unit) and
  copies the plugin as the invoking user under sudo;
  `--state-config` is documented in `--help` and the man page.

## [0.2.11] — 2026-12-04

### Fixed

- **The client verifies the connected peer's identity, not just the socket
  node's owner** (same class as the marketplace verification findings,
  2026-12-04). In a world-writable directory the pre-connect ownership check
  raced a node swap: the stat could pass on one node while the `connect`
  landed on an impostor's replacement. When the parent directory is
  world-writable, the client now also reads the peer's credentials with
  `SO_PEERCRED` from the connected socket — an identity the kernel records at
  connect time and a filesystem swap cannot change — and refuses a peer that
  is neither the invoking user nor root; a credential read failure is refused
  as well.

- **A second daemon invocation can no longer unlink the running daemon's
  socket** (marketplace verification finding, 2026-12-04). The startup path
  removed a stale socket node *before* acquiring the singleton lock, so a
  second `omavrythingd --socket …` invocation could unlink the live socket of
  a running daemon, then exit on lock contention — leaving the running daemon
  listening on a node no client can reach. The location check still runs
  first, but the stale node is now removed only *under* the singleton lock
  (`remove_stale_socket`, still ownership-checked: only a socket owned by the
  daemon's user or root is ever unlinked), and a regression test holds the
  lock with a live socket and asserts a losing invocation leaves it in place.

- **The udev monitor ignores uevents that do not come from the kernel**
  (same class as the marketplace verification findings, 2026-12-04). The
  netlink receiver read datagrams without checking the sender, so another
  local process that joined the uevent multicast group could feed the daemon
  a forged `ACTION=add`/`DEVNAME` event and wake the NTFS hotplug pass
  (unbounded enumeration work that would otherwise stay quiescent, defeating
  its backoff). Datagrams whose netlink port id is not 0 (the kernel) are now
  dropped before parsing — the same origin check libudev makes. A forged
  event never steered a mount directly (the pass re-enumerates volumes from
  `blkid`), so the impact was bounded nuisance work, but the trigger input
  must still be authentic.

- **The daemon's socket is found by identity, not by a predictable path**
  (same class as the marketplace verification findings, 2026-12-04). The
  daemon removed whatever sat at the socket path and created the singleton
  lock with `File::create`, both at a predictable location with a `/tmp`
  fallback: a planted symlink at `<socket>.lock` was followed by
  `File::create` — for a root daemon, truncating an arbitrary
  attacker-chosen file — and a squatted socket either failed opaquely or was
  evicted by root, after which no client could tell an impostor daemon from
  the real one. The daemon now refuses to bind a socket whose parent
  directory is world-writable, removes an existing node only when it is a
  socket owned by the daemon's user or root, and creates/opens the lock
  without following symlinks and only for a regular file of its own uid or
  root's. The CLI/library client refuses to connect to a socket in a
  world-writable directory unless the node is owned by the invoking user
  (or root), so an impostor at the `/tmp` fallback can no longer receive
  query text or serve fake results; the QML overlay drops its `/tmp` socket
  fallback entirely (the same rule its query mirror already used), and
  `restart-all.sh` requires `XDG_RUNTIME_DIR` and no longer runs a root
  `rm` on a user-controlled path — the invoking user owns their runtime
  directory, which already grants unlink.

- **Concurrent NTFS state-file saves can no longer collide on a shared temp
  file, and the files are created owner-only** (same class as issue 145 and
  the marketplace verification findings, 2026-12-04). `MountOwnership` and
  `NtfsPolicy` wrote their temp files with a plain, fixed
  `<file>.state.tmp` name and `0666 & ~umask`: two concurrent saves could
  truncate each other's temp file between the write and the rename,
  publishing a torn body, and the temp carried a group/world-readable mode
  for an interval another local process could open it in. Both writers now
  serialize through their own write lock, use a per-saver unique temp name,
  and create the temp through `private_file::open_private` — final mode
  from the moment it exists (owner-only for new files), never a leftover
  inode, never through a planted symlink.

- **The privileged installer no longer reads any input from the user-writable
  checkout after authorization** (marketplace verification finding, 2026-12-04,
  medium). `pkexec` authorized one moment in time, but `install.sh` went on
  reading the pin file, systemd unit, D-Bus and polkit policy, and plugin files
  individually as root, so a user-level process could change the bytes between
  two privileged reads. Every privileged input is now copied once into a
  root-owned snapshot immediately after escalation, and the binary
  verification and all system installs use only that snapshot. The pins the
  running install was verified against are additionally recorded root-side at
  `/usr/lib/omavrything/daemon-checksums.txt` (root-owned, read-only), and
  every future upgrade refuses to run when a previously recorded released
  digest was rewritten or removed in the checkout's pin file (the file is
  merged append-only; a deliberate re-pin removes the recorded file first).

- **A legacy path-only remembered volume no longer auto-mounts** (marketplace
  verification finding, 2026-12-04, medium). Device paths are volatile: a
  different UUID-less drive that reuses the remembered name would inherit the
  saved mount-and-index authorization. Remembered entries now authorize
  exclusively through the filesystem UUID; legacy `/dev/...` entries are
  dropped at startup with a warning, and the daemon no longer records a
  volume whose filesystem exposes no UUID (it can still be mounted explicitly
  from the settings UI, it is just not remembered across reconnects).

- **`GetConfig` and `ListRoots` are restricted to the search group**
  (marketplace verification finding, 2026-12-04, medium). Every local account
  could read the indexed roots, exclusion patterns, snapshot path, and
  remembered volume identifiers over the system bus. Both methods now apply
  the same gate as the `GetStatus` path-sample redaction (root, the daemon's
  uid, or a search-group member) and fail closed for everyone else, and the
  shipped D-Bus policy only allows the `omavrything` group to call them.

## [0.2.10] — 2026-12-04

### Fixed

- **Bootstrap installs only verified binaries on the normal setup path**
  (marketplace verification finding, 2026-12-04, medium). `bootstrap.sh`
  preferred binaries found next to the plugin and passed `--no-verify` to the
  privileged installer, so any executable dropped into the plugin tree would be
  installed and run as root. The normal setup path now always fetches and
  verifies the pinned release asset; a local build is used only with an
  explicit `--local` developer opt-in.

- **Remembered volumes are identified by their filesystem UUID, not a volatile
  device path** (marketplace verification finding, 2026-12-04, medium).
  Mounting through D-Bus stores `uuid=<uuid>` in the state config; at startup
  remembered entries are resolved against a live block probe, and an entry
  that matches nothing (device gone, or its name reused by a different drive)
  is skipped instead of being mounted or indexed. Legacy device-path entries
  are honored only while that exact device is currently detected, still has no
  filesystem UUID (the only case in which a path entry was ever recorded), and
  are then migrated to the UUID form; unmount forgets both forms.

- **The D-Bus mount handlers are admission-controlled like ListVolumes**
  (marketplace finding, 2026-12-04, same class as 2026-12-02). Mounting now
  decides admission (`volumes::admit_mount`) before any blocking task is
  submitted: a duplicate request for a volume already being mounted, and a
  request beyond the small global concurrency bound, are rejected busy and
  queue no work, instead of stacking unbounded udisks/`MFT`/rescan jobs.
  The `blkid` probes in the mount paths (`list_ntfs_partitions`) run on the
  blocking pool rather than directly on the few async D-Bus workers, where a
  slow device previously wedged every method, including unauthenticated
  `GetStatus`.

- **Toggling NTFS support can no longer stack full indexing passes**
  (marketplace finding, 2026-12-04). `set_config("ntfs")` spawned a startup
  thread per call, each enumerating every partition and running an unbounded
  MFT enumeration per volume; concurrent toggles now share a single pass
  (guarded by an atomic that a panic also resets) and later toggles are
  no-ops.

- **The installer verifies and installs the same bytes** (marketplace finding,
  2026-12-04, TOCTOU). `install.sh` hashed the binaries in the invoking user's
  directory and then installed them as root, leaving a window in which a
  user-level process could swap the bytes between the check and the copy. The
  binaries are now staged into a root-owned `0700` directory and the staged
  copies — the exact bytes that were hashed — are what gets installed.

- **The plugin no longer raises the pkexec prompt on its own** (marketplace
  finding, 2026-12-04, hardening). `Service.qml` used to run the bootstrap on
  every shell start until the daemon was installed, so any user-level malware
  could simply wait for the routine prompt and swap what the plugin executes
  as root. The setup now runs only from explicit user actions: a new
  "System daemon" row in the search overlay's settings panel (shown while the
  daemon is unavailable) or the `setup` IPC.

- **The raw MFT reader refuses images that are mostly unparseable**
  (marketplace finding, 2026-12-04, hardening). A drive carrying a remembered
  NTFS UUID is mounted and its MFT parsed unattended, so a crafted image can
  reach the parser without a prompt. Enumeration now tracks the
  fixup/parse-failure rate and aborts with an error past a majority (all-zero
  never-used records are excluded, so sparse real volumes are unaffected),
  and a deterministic mutation-fuzz test drives `open` + `enumerate` with
  hundreds of corrupted images to assert the parser never panics.

- **`restart-all.sh --sudo` states that it executes the local build as root**
  (marketplace finding, 2026-12-04, accepted for the developer workflow). The
  script prints a warning before the escalated exec; the repo tree is
  developer-writable and a `--sudo` run deliberately executes its own build,
  so digest verification is not applicable there.

## [0.2.9] — 2026-12-04

### Fixed

- **Upgrades and release generation no longer destroy the last good copy before
  the replacement exists** (issues #130, #134, #135, #137). `install.sh` stages
  the shared/plugin/docs trees and swaps them into place only after every new
  file is ready, removing obsolete files afterwards. `package-release.sh` builds
  and verifies the zip under a temp name before replacing the published
  archive, and `checksums-add.sh` writes `archive-inputs.txt` via temp-then-
  rename. A failed install, missing `zip`, failed reproducibility check, or
  failed archive-input listing now leaves the previous artifact intact.

- **A corrupt or racing snapshot no longer crashes the daemon or loses live
  changes** (issues #129, #133, #136). Materializing an evicted image that can
  no longer be parsed now logs the corruption and recovers via the `.prev`
  snapshot fallback (or an empty index) instead of panicking. The evicted fast
  path skips records with out-of-range parents or path ranges, so a corrupted
  mmap drops the affected event. Periodic and shutdown saves now pair encoded
  bytes with the mutation generation and discard them if the index changed
  before publication, so a checksum-valid stale snapshot cannot hide a newer
  image behind the `.prev` fallback.

- **The search overlay no longer reopens after dismiss or shows stale results**
  (issues #141, #142). `close()` and `dismiss()` now clear the pending socket
  probe so a late daemon-discovery response cannot reopen a dismissed overlay.
  Search responses are tagged with a monotonic request sequence and stale
  responses are dropped, so a slow older query cannot overwrite the current
  results.

- **Defensive correctness fixes for watcher, NTFS parsing, and materialization**
  (issues #138, #139, #140). A panicking materialization thread now clears the
  `materializing` latch before unwinding so an evicted index cannot stay stuck
  in `loading`. Directory renames remap pending inotify move cookies, preventing
  stale child-rename paths from desyncing the index. NTFS data runs reject
  negative LCNs, skip zero-length runs, and use checked arithmetic in the MFT
  reader to avoid hangs or bogus seeks on corrupt metadata.

- **State persistence no longer races, diverges, or stalls on disk I/O**
  (issues #145, #146, #147). `FileConfig::save` writes through a unique temp
  file so concurrent savers cannot collide on a fixed name. `remember_volume`
  and `forget_volume` serialize state saves and only apply in-memory mutations
  after a successful write, and D-Bus callers log persistence failures instead
  of silently discarding them. `MountOwnership` and `NtfsPolicy` capture a
  snapshot under the mutex and perform the atomic file write after dropping the
  guard, so mount/policy users are not stalled by disk I/O.

- **Search ranking and auto-index exclusion correctness fixes** (issues #143,
  #144). `Term::find_in_file_path_lower` now takes the minimum across parent,
  name, and boundary matches, matching `find_in_file_path` so candidate-index
  ranking cannot prefer a later basename match over an earlier boundary match.
  `is_pseudo_fs` now delegates its network/remote portion to `is_network_fs`,
  so `smbfs`, `cephfs`, `ncpfs`, and `fuse.gocryptfs` are excluded from
  auto-indexing as documented.

- **Volume probe admission is bounded before any blocking task is submitted**
  (marketplace verification finding, 2026-12-02). The D-Bus `ListVolumes`
  handler used to spawn a blocking task for every request and only then learn,
  inside the pool, that the request should have been served from the cache or
  rejected as busy, so a request burst queued one blocking job per call. It now
  decides admission (fresh cache, join the in-flight probe, or busy) while
  still holding the probe-state lock, and only admitted callers submit a
  blocking task — at most one probe runner plus a bounded number of waiters.
  A cancelled waiter releases its slot via a guard instead of leaking capacity.

## [0.2.8] — 2026-11-21

### Fixed

- **`omavry status` now shows memory figures in MiB in human-readable output**
  (issue #103). Byte-valued fields (e.g. `memory_bytes: 248303253`) were hard to
  interpret without mental arithmetic. The plain-text output now also prints a
  formatted counterpart (e.g. `memory_mib: 236.80`) for every `*_bytes` field,
  while `--json` and the raw `*_bytes` keys keep exact values so
  `scripts/benchmark.sh` keeps parsing them. Unit test:
  `formats_mib_with_two_decimals`.

- **Hotplug no longer remounts a writable NTFS volume read-only just because it
  was indexed before.** `run_hotplug_monitor` treated a remembered UUID as
  permission and passed `allow_remount = true`, so a volume first seen
  read-only could be indexed automatically and then, when the desktop mounted
  it writable, be remounted read-only even though `ntfs_remount_readonly` was
  empty — taking write access away from desktop applications. Startup and
  hotplug now share `automatic_remount_allowed`, which consults only the
  explicit opt-in list: being remembered authorizes re-indexing, not
  remounting. Regression test:
  `a_remembered_uuid_does_not_authorize_an_automatic_remount`.

- **Non-UTF-8 path handling, traversal, and lock hardening** (issues #109,
  #114–#127). Rescan stale paths are reconstructed from raw bytes instead of
  lossy strings; byte-exact `remove_inner` and non-UTF-8 renames are covered
  by regression tests end to end (including the evicted-delta and rescan
  paths); subtree traversal is bounded against sibling-cycle seeds; the NTFS
  boot-sector shift refuses overflow and releases connection slots on panic;
  the state write lock is dropped during snapshot writes and eviction I/O,
  `SNAPSHOT_LOCK` before the shutdown snapshot write, and the config lock
  across saves (the udev monitor is recovered); `install.sh`/`uninstall.sh`
  guard `rm -rf` against an unresolvable user home; a
  `diagnose_snapshot` example audits snapshot child links and cycles.

## [0.2.7] — 2026-11-14

### Changed

- **Directory removals and renames are resolved through child links instead of
  scanning the whole index** (issues #70, #76). Both the owned index and the
  evicted delta re-validated every record — rebuilding each full path — under
  the manager's state write lock whenever a removed or renamed directory had no
  exact path entry, so a burst of directory churn was O(N × index size) and
  blocked concurrent queries. A compact `SubtreeIndex` (first/next/previous
  child links plus a list of parentless roots) is maintained on insert, rename,
  compaction, and snapshot load, and removal/rename visit only the affected
  subtree. Orphans whose immediate parent was never indexed are still covered
  by checking the small parentless list against the path prefix. Exact-file
  paths keep their existing O(1) lookup. Regression tests:
  `removing_a_directory_visits_only_its_subtree`,
  `renaming_a_directory_does_not_affect_interleaved_siblings`, and
  `removing_a_directory_includes_orphaned_descendants`.
- **CI is green again on `develop`.** Two formatting deviations and one lint
  landed in the merged fixes and failed the `fmt` and `clippy -D warnings` gates:
  a manually wrapped `assert!` in `index.rs`, an over-wrapped `match` arm in
  `manager.rs`, and a `clippy::large_enum_variant` on the daemon's `State::Image`
  (216 bytes against the 8-byte `Owned(Box<Index>)`). The variant's `PathIndex`
  is now boxed, which also keeps the `RwLock<State>` copy small. No behaviour
  change.
- **Single-file removals no longer rebuild every live path, and result windows
  are bounded** (issues #67, #68). `Index::remove`, `Index::rename`, and the
  evicted-delta removal now take an exact-path fast path through the resident
  `PathIndex` before falling back to a subtree scan. Separately, a request could
  size the top-N collector from an attacker-controlled `offset`; every scan
  entry point now clamps to a single `MAX_RESULT_WINDOW`-bound helper, and
  `Request::effective_offset` clamps as well.

### Fixed

- **A rescan no longer tombstones records it did not actually visit** (issue
  #71). Reconciliation treated every unseen record under a walked root as
  deleted, even when the walk deliberately pruned `/run/media` or a nested mount
  boundary, or stopped early on deadline, cancellation, or `read_dir` failure.
  `RescanPlan` now carries per-root coverage (a complete flag plus pruned
  prefixes), and `apply_rescan` only tombstones a path that some covering root
  actually established as absent. Regression tests cover pruned-subtree
  preservation, incomplete-root preservation, and cancellation coverage.
- **The watcher no longer descends through, or watches, symlinked directories**
  (issue #74). The watcher decided directory-ness by following symlinks while
  the scanner classifies entries with `readdir`'s `d_type` and never descends
  through links, so it recursed into symlink targets, watched subtrees with no
  index entries, and overwrote the real directory's watch-descriptor mapping
  when the target was also inside a root. `Watcher::watch_dir` now uses
  `DirEntry::file_type()`, recording a symlinked directory as a single symlink
  record, and the daemon's post-create watch step checks `symlink_metadata`, so
  a symlink created after startup is not watched through either.
- **The inotify watch set is reconciled as subtrees move out and roots appear**
  (issues #56, #57). `forget_subtree` only dropped a moved-out subtree's path
  mappings and left its kernel watches installed, and `run_watcher` never
  watched a root added after startup (a D-Bus mount, a remembered volume, NTFS
  startup/hotplug), so those roots were indexed but not live-updated.
  `forget_subtree` now removes the kernel watches, and `run_watcher` reconciles
  against `index.roots()` each poll so a late root goes through the same
  `watch_dir` path. Regression tests:
  `move_out_of_tree_drops_subtree_watches` and
  `watches_roots_added_after_the_watcher_starts`.
- **Subprocess pipes are drained, and un-excluded subtrees are watched again**
  (issues #64, #65). The bounded command runner piped `stdout`/`stderr` but
  never read them, so a talkative child could block on a full pipe until its
  deadline; the reader threads now drain to EOF while `try_wait` polls, and are
  detached rather than joined when the deadline fires. `Watcher::set_excludes`
  now drops watches for directories the new set excludes, and `run_watcher`
  re-reads `scan().excludes` on every poll, applies a changed set, and re-walks
  all indexed roots so a subtree that left the exclude list is watched again.
- **A non-ASCII query term containing `/` now matches across the parent/basename
  boundary** (issue #53). `Term::find_boundary` early-returned for every
  non-ASCII term, so a query like `café/report` silently failed to match a file
  `report.pdf` under `/home/sam/café`, contradicting the search-syntax docs.
  The boundary check is now gated on a parse-time `spans_boundary` flag: terms
  without `/` (the overwhelming majority) cost one branch and skip the
  separator scan entirely, so the fix adds no per-record work to the hot path
  and slightly speeds up ASCII matching. Regression test:
  `unicode_term_spans_the_boundary_case_insensitively`.
- **Index eviction now serializes its snapshot write with `SNAPSHOT_LOCK`**
  (issue #54). `evict()` wrote the snapshot through the fixed `.tmp` path
  without the lock the periodic and shutdown writers hold, so a concurrent
  save could fail on `O_EXCL` or persist a stale image over a fresher one. All
  three writers now encode and write under the lock, in one order (snapshot
  lock before state lock). Regression test:
  `concurrent_evict_and_save_serialize_on_the_snapshot_lock`.
- **The evicted index no longer re-hashes the whole snapshot per filesystem
  event** (issue #55). `apply_event` called `IndexImage::from_bytes` on every
  event while evicted, forcing an O(snapshot) FNV-1a checksum even for events
  the delta discards. Eviction now caches the validated `SectionMap` in the
  evicted state; the per-event path borrows the arenas from the mapping in
  O(1) with no checksum, and materialization re-parses from the cached layout
  without re-hashing. No extra memory is held: the arenas still borrow the
  mmap. Regression tests:
  `cached_sections_view_matches_the_validated_parse` and
  `view_rejects_a_short_buffer`.

## [0.2.6] — 2026-11-10

### Changed

- **Release pinning is enforced before the tag instead of checked after it.**
  Both 0.2.4 and 0.2.5 shipped a wrong pin and needed an out-of-band correction,
  for the same reason each time: the digest was produced in one environment and
  verified in another, and verification only ran once the tag had already made
  the release irreversible. Added:
  - `.github/workflows/prepare-release.yml`, a pre-tag gate that builds the
    archive in the exact release container and toolchain and **fails unless
    `scripts/daemon-checksums.txt` already pins the produced bytes**. It reports
    the produced digests so the pin is taken from CI, never from a laptop.
  - `scripts/verify-release-pin.sh`, one verifier used by both the gate and the
    release workflow, so a green gate predicts a green release.
  - `scripts/checksums-add.sh`, which merges a freshly built checksum file into
    the committed pin file **append-only**, so it can no longer drop a released
    pin (the failure that hit 0.2.3, 0.2.4 and 0.2.5 when the file was edited by
    hand on one branch).

### Fixed

- **Automatic NTFS discovery no longer remounts a pre-existing writable mount.**
  Startup and hotplug used to run `mount -o remount,ro` on a mount the daemon did
  not own (a udisks2 auto-mount at login), silently taking write access away from
  the whole desktop whenever the daemon started or restarted. Automatic discovery
  now leaves existing mounts and their options untouched; a writable volume is
  indexed by the generic walker instead. Remounting read-only is now an explicit
  per-volume opt-in via the new `ntfs_remount_readonly` config key (a list of
  NTFS UUIDs), and an explicit `MountNtfs`/`MountVolume` request still remounts
  because the user asked for it. ADR-018 is updated. Regression test:
  `automatic_discovery_never_remounts_a_preexisting_writable_mount`.
- **`ListVolumes` no longer starts an unbounded number of block-device probes.**
  The method is callable by every local UID without polkit, and each call used to
  spawn its own `blkid` child on the blocking pool with no deadline. The probe is
  now coalesced into one shared call with a 2 s result cache, a bounded waiter
  count (a burst past it gets `LimitsExceeded`), and a 5 s child deadline after
  which the child is killed and reaped. Regression tests:
  `concurrent_probes_coalesce_into_one_child`,
  `a_burst_past_the_waiter_bound_is_rejected_as_busy`, and
  `a_cached_result_is_served_without_probing`.
- **The evicted-index delta no longer retains dead record/path bytes without
  bound.** A create followed by a removal of an initially absent path nets zero
  live changes, but the append-only arenas kept one record and its path bytes per
  cycle, and the fold gate consulted only the logical length so it never fired.
  The delta now compacts (dropping tombstones and rebuilding the path arena) once
  tombstones are both numerous (>= 32) and at least half of the records.
  Regression tests: `repeated_create_remove_cycles_do_not_grow_the_delta`,
  `compaction_keeps_live_inserts_and_their_paths`, and
  `an_evicted_manager_bounds_delta_retention_under_create_remove_churn`.

- **The owned index no longer retains tombstones without bound.** The same
  append-only retention the evicted delta had also affected the resident index:
  `Index::compact` was only reached on snapshot encode and after NTFS indexing,
  so with snapshots disabled (`snapshot_interval = 0` / `no_snapshot`) a
  long-running daemon under sustained create/remove churn grew without bound.
  `Index::compact_if_needed` now compacts once tombstones are both numerous
  (>= 1024) and at least half of the records, and is called on the live-update
  and rescan paths. Regression tests:
  `repeated_create_remove_cycles_do_not_grow_the_owned_index` and
  `compact_if_needed_is_a_noop_below_the_threshold`.
- **`GetStatus` and `ListRoots` no longer re-parse the whole snapshot per call.**
  Both are callable by every local UID without polkit, and when the index was
  evicted each call ran `IndexImage::from_bytes`, which verifies an FNV-1a
  checksum over the entire snapshot body — an O(snapshot) cost a local caller
  could force repeatedly. The evicted state now caches the roots and live count
  at eviction time, making those methods O(1). Regression test:
  `evicted_roots_and_len_are_served_from_the_cache`.
- **`blkid` probes are now bounded everywhere.** `volumes::probe_fstype` and the
  NTFS crate's `probe_blkid`/`list_ntfs_partitions` ran `blkid` with no deadline;
  a hung probe (a failing device, a stuck udev) would wedge the caller, and the
  hotplug monitor calls `list_ntfs_partitions` on every pass. Both now kill and
  reap the child after 5 s. Regression tests:
  `command_timeout_kills_a_hung_process` and
  `command_timeout_returns_output_for_a_fast_process`.

### Security

- **The docs-site workflow no longer runs on the release runner.** `pages.yml`
  executes repo code (`site/build.py`, `pip install`) and ran on the same
  on-premise host as the write-privileged release job, so a merged change to the
  build script could persist state a later release build would consume. It now
  runs on GitHub-hosted `ubuntu-latest` (and its invalid `actions/checkout@v7`
  was corrected to `@v4`).
- **CI and release no longer share a writable Cargo cache.** Pull-request and
  push-to-`main` jobs now run on GitHub-hosted runners; push-to-`develop` keeps
  the on-premise runner. Both run the same `archlinux:base-devel` image and the
  same pinned toolchain, so the digest-pinned release stays reproducible. The
  release job uses its own `release-cache` volume that CI can never write, and
  checks out with `persist-credentials: false` (the release step receives the
  token explicitly). This closes the path where a PR job could leave a
  `$CARGO_HOME/config.toml` `rustc-wrapper` that a later write-privileged release
  build would execute.

## [0.2.5] — 2026-11-09

### Fixed

- **Compaction and snapshot encoding no longer reinterpret a live child of a
  tombstoned parent as a top-level file (issue #43).** A delta fold can replace a
  directory record (tombstoning the old one) while its children stay live. Both
  `Index::compact` and `snapshot::encode` remapped the dead parent to the
  parentless sentinel but kept the child's basename storage, so the basename was
  then treated as a full path and the record became unreachable by its real path.
  Both paths now write the full path for such orphaned records. Regression tests:
  `compact_keeps_full_paths_when_a_parent_is_tombstoned` and
  `encode_keeps_full_paths_when_a_parent_is_tombstoned`.
- **`Index::compact` preserves forward parent links (issue #42, duplicate of
  #40).** A live record can point at a parent with a greater record index — a
  file moved into a directory created after it, or one loaded from a snapshot.
  The remap table is now built in a prepass over every live record before the
  rewrite, mirroring `snapshot::encode`, so such a child keeps its parent instead
  of collapsing to `u32::MAX` and having its stored basename misread as a full
  path. Regression test: `compact_preserves_forward_parent_links`.

### Changed

- **Version bumped to `0.2.5`.** The shell plugin manifest, the workspace,
  `Cargo.lock`, the AUR `PKGBUILD`, the man page, and the docs are updated to
  match. The `0.2.5` archive and both binaries are built on the pinned
  toolchain, verified byte-identical across independent target directories, and
  pinned in `scripts/daemon-checksums.txt` alongside the existing `0.2.1`–`0.2.4`
  entries.

## [0.2.4] — 2026-11-04

### Security

- **A repetitive query term can no longer exhaust the daemon's memory.**
  `CandidateIndex::term_candidates` expanded and retained one posting list per
  trigram window, including repeated identical trigrams. A permitted ~64 KiB
  term built from one repeated character could therefore expand the same large
  posting list tens of thousands of times — about 24 GB of transient payload for
  an index with 100,000 descendants — before matching or pagination ran. Query
  trigrams are now deduplicated, the intersection is streamed one posting list
  at a time (most selective first, so only the accumulator and the current list
  are resident), and a term with more than `MAX_TERM_TRIGRAMS` distinct trigrams
  declines to narrow so the linear matcher handles it instead. The candidate set
  remains a superset of the matches.

### Fixed

- **Candidate narrowing covers scan-root and parentless path components
  (issue #34).** A bulk record with `parent == u32::MAX` — a configured scan
  root or a file whose parent was never indexed — now posts its full lowercased
  path at the record level (and at the directory level for a directory). A query
  matching a component above the root, such as `tmp` for `/tmp/qa-probe-scan`,
  now returns the same records as the linear scan instead of zero.
- **Excluded subtrees stay excluded even when a subtree scan is handed the
  excluded root (issue #36).** `live::apply` and `apply_delta` already pruned
  created and renamed-in paths, but `scan_subtree` and `scan_subtree_into_delta`
  walked a root without testing it against the excludes. A parent watcher still
  delivers a `CREATE` for an excluded directory (with the common `**/.cache`
  spelling only the root matches), so the subtree scanners now reject an
  excluded walk root. The record itself and every descendant stay out of the
  index.

### Changed

- **Version bumped to `0.2.4`.** The shell plugin manifest, the workspace,
  `Cargo.lock`, the AUR `PKGBUILD`, the man page, and the docs are updated to
  match. The `0.2.4` release archive and both binaries are built reproducibly
  from this tree and pinned in `scripts/daemon-checksums.txt`, so the plugin can
  fetch and install them.
- **Release digests are pinned before the tag, not after it.** The release
  workflow now rebuilds the archive from the tagged tree and fails if its
  SHA-256 does not match `scripts/daemon-checksums.txt`. It no longer opens a
  post-release digest pull request, which the 0.2.3 workflow could not create
  (`GitHub Actions is not permitted to create or approve pull requests`) and
  which forced a manual re-push just for the digest.

## [0.2.3] — 2026-11-02

### Security

- **A same-version rebuild now reaches existing installations.** 0.2.2 shipped
  two different daemon builds under the same version string: an earlier build
  that disclosed failed-scan pathnames to unprivileged callers, and the fixed
  build. `scripts/bootstrap.sh` skipped installation when
  `omavrythingd --version` matched the manifest, so an installation made from the
  earlier 0.2.2 build kept the vulnerable daemon after the plugin updated, and
  `--force` did not help because it only bypassed the dismissal marker. The
  version is bumped to `0.2.3` so the installed daemon no longer matches the
  plugin, and `--force` now bypasses the already-installed shortcut so a
  same-version rebuild can always be reinstalled. See the 0.2.2 `GetStatus`
  redaction entry below for the underlying fix.

### Fixed

- **Live filesystem events now honor exclude globs.** `live::apply` and
  `apply_delta` previously inserted created and renamed-in paths without
  consulting `ScanConfig::excludes`, so an excluded file or a `.git` directory
  stayed searchable until the next rescan. Created, modified, and rename
  destinations are now pruned, and a rename into an excluded subtree drops the
  source record (issue #32).
- **A cold scan with multiple roots now computes every root's descendant range.**
  All roots were bulk-inserted before any walk entry, so the candidate index's
  incremental stack closed each root but the last at the next root's index; a
  query matching a root name then returned only the root record. Subtree ranges
  are now recomputed from the parent links after each batch insert (issue #30).
- **Candidate queries now match path components above a configured root.** The
  bulk build posted only basenames, so a term present only in an ancestor of the
  root had no posting and the candidate scan returned zero results while the
  linear scan matched the root and its descendants. A root now posts its full
  lowercased path at both trigram levels (issue #31).

### Changed

- **Version bumped to `0.2.3`.** The shell plugin manifest, the workspace,
  `Cargo.lock`, the AUR `PKGBUILD`, the man page, and the docs are updated to
  match. The `0.2.3` release archive and both binaries are published and pinned
  in `scripts/daemon-checksums.txt`, so the plugin can fetch and install them.

## [0.2.2] — 2026-11-01

### Security

- **`GetStatus` no longer discloses failed-scan pathnames to unprivileged local
  users.** The method returns a bounded sample of directories whose traversal
  failed. Because the system-bus policy lets every local user call `GetStatus`,
  a user outside the `omavrything` search group could learn up to 32 pathnames
  inside an indexed private subtree when such a subtree had a traversal failure.
  The path sample is now redacted (the `scan_errors` count remains available)
  unless the caller is root, the daemon itself, or a member of the search group.

### Fixed

- **`Index::rename` now rewrites a file's stored basename when its parent
  directory is indexed.** A direct file rename previously updated `by_path` and
  the candidate index but left the record arena holding the old basename, so
  `find(new)` and `find(old)` both returned `None`, search hits reported the old
  path, later `Modified` events were dropped, a second rename could duplicate the
  record, and the stale name survived snapshot round trips and compaction. Rename
  now also chooses full-path vs basename storage from the post-rename parent, so
  moves into or out of the indexed tree stay consistent.
- **Directory renames now capture each descendant's old path before mutating the
  tree.** Reconstructing it inside the mutation loop observed the already-moved
  ancestor and computed the wrong suffix whenever the old and new prefixes
  differed in length.
- **Rename now recomputes `depth` for every affected record**, including files
  whose basename did not change but whose ancestors moved to a different depth.
- **Delta folding no longer resurrects tombstoned inserts.** When the index was
  evicted, a path created and then removed before the delta was folded was only
  flagged `FLAG_DELETED` by `DeltaIndex::remove_path`; `Index::apply_delta`
  ignored the flag and re-inserted every delta record through
  `insert_with_flags`, which rebuilds the flags and loses the tombstone. The
  path then appeared in search results until a rescan. The fold now skips
  deleted delta records, and `DeltaIndex::len`/`is_empty` ignore them so a delta
  holding only dead inserts neither counts toward the fold threshold nor keeps
  `has_pending_delta` true.

### Changed

- **The release archive is now reproducible.** `scripts/package-release.sh`
  normalises entry timestamps (fixed ZIP epoch, UTC), modes (fixed umask),
  ownership (no extra fields), and entry order (sorted), and refuses to publish
  an archive that is not byte-identical when the staging tree is zipped twice.
  Previously `zip -qr` recorded each file's staging mtime (always "now") and the
  filesystem's traversal order, so a digest pinned from one build did not match
  the archive built for the release — which broke `fetch-daemon.sh`'s pinned
  verification. A rebuild from the same tree now yields the same SHA-256, so the
  digest committed in `scripts/daemon-checksums.txt` matches the uploaded asset.
- **Version bumped to `0.2.2`.** The shell plugin manifest, the workspace, the
  AUR `PKGBUILD`, and the man page are updated to match.
- **CI now isolates each run's cargo target directory by event and ref.** A push
  run and the pull-request run for the same commit previously shared one
  `CARGO_TARGET_DIR`; two concurrent cargo invocations could then delete an
  rlib that the other's doctest was still linking, failing the release test
  with `extern location for omavrything_core does not exist`.

## [0.2.1] — 2026-10-25

The standard-installation release. `omarchy plugin add <url> --enable` now yields
a working plugin with the full system daemon: the plugin **self-provisions** the
privileged install through a one-time polkit-authenticated escalation, so the
user authenticates once in a GUI prompt and never runs a command.

### Security

- **The fetch and the installer now verify the release artifacts against
  digests pinned in the reviewed source.** `scripts/fetch-daemon.sh` previously
  downloaded both the archive and its `.sha256` from the same GitHub release.
  That release is mutable (GitHub reports `immutable: false`), so anyone able to
  replace one asset could replace the other and satisfy the checksum with an
  arbitrary binary — which `scripts/bootstrap.sh` then hands to the
  authenticated installer, which copies it into `/usr/bin` and runs it as root.
  The expected SHA-256 digests are now recorded in
  `scripts/daemon-checksums.txt`, a committed file: the archive digest is
  checked by `scripts/fetch-daemon.sh`, and the per-binary digests are checked
  by `scripts/install.sh` at the point of installation, so the check holds no
  matter how the binaries reached the installer (fetch, release archive, or a
  `--bindir` override) and re-checks the exact bytes the installer reads. Both
  fail closed when there is no pinned entry. A local build
  (`scripts/build.sh`) is not the pinned release binary and is installed with
  `--no-verify`. The release workflow commits the digests for each new release
  to the default branch, so the shipped binaries are bound to the reviewed
  commit that carries them. The `.sha256` release asset is still published, but
  only for manual verification.

### Added

- **Plugin self-provisioning.** The `service` plugin runs `scripts/bootstrap.sh`
  on first start. It ensures the daemon binary is available, then escalates with
  `pkexec` to run `scripts/install.sh --from-plugin` as root; the Omarchy polkit
  agent (`omarchy.polkit`) shows the authentication dialog. A dismissal writes a
  marker so the prompt does not recur on every shell restart, and
  `omarchy-shell tech.alatcerdas.omavrything setup` retries.
- **Fetch-on-first-run binary distribution.** `scripts/fetch-daemon.sh`
  downloads the release asset `omavrything-<version>-<arch>.zip` and verifies it
  against a SHA-256 digest pinned in the reviewed source
  (`scripts/daemon-checksums.txt`) before extracting. `scripts/bootstrap.sh`
  prefers a local build (the plugin tree `shell/omavrything/bin/`, then `bin/`),
  then fetches. The release workflow publishes the `.sha256` asset alongside the
  archive for manual verification.
- **`install.sh --from-plugin` and `--bindir`.** `--from-plugin` skips the
  plugin-copy step (the plugin is already installed by `omarchy plugin add`) and
  the shell restart; `--bindir` locates the binaries from the plugin tree. The
  installer resolves the invoking user from `PKEXEC_UID` (then `SUDO_USER`).

### Changed

- **Version bumped to `0.2.1`.** The shell plugin manifest, the workspace, and
  the AUR `PKGBUILD` are updated to match.
- **`scripts/build.sh` stages the binaries into the plugin tree**
  (`shell/omavrything/bin/`) in addition to `bin/`, so a plugin installed from a
  source checkout finds them without a network fetch.
- **`scripts/uninstall.sh` removes the bootstrap dismissal marker**, so a
  reinstall prompts again instead of silently skipping the system install.

### Documentation

- The README and `docs/install.md` lead with the one-liner
  `omarchy plugin add … --enable` and the "authenticate once" step; the manual
  `sudo scripts/install.sh` path is documented for headless/offline installs.
- `docs/omarchy-shell-integration.md` describes the `Service.qml` bootstrap and
  the `pkexec` escalation; `docs/troubleshooting.md` documents the polkit-agent
  dependency and the `sudo` fallback.
- ADR-019 records the self-provisioning and fetch-on-first-run decisions.
## [0.2.0] — 2026-10-23

The v0.2.0 release. It rolls up the release candidates
`0.2.0-rc1` … `0.2.0-rc11`; see those sections below for the per-candidate
detail. The theme is robust indexing, mounting, and setup.

### Added

- **Indexing and search performance (M23).** A trigram candidate index narrows a
  query to a superset of candidates, a compact lowercased name arena is scanned
  first, and a sorted token table serves single-token prefix queries. The
  postings are a delta + varint-encoded CSR arena, the most frequent trigrams
  are stop-listed, and the token table stores one basename entry per record.
  Rescans apply deltas instead of rebuilding, and the snapshot is a versioned,
  directly mappable image with an optional mmap load. A `candidate_index` config
  key (default `true`) can disable the n-gram index and fall back to a linear
  scan on very large indexes.
- **NTFS forced-close and shutdown safety (M25).** The daemon unmounts every
  mount it created on `SIGTERM`/`SIGINT`, retries a busy unmount before a lazy
  fallback, and reconciles stale daemon-created mounts on startup after a
  `SIGKILL` or crash. Every mount is verified read-only before indexing.
- **Mount correctness and hotplug (M19).** Mount and unmount commands are
  time-boxed; both the udisks2 and private `ntfs3` paths mount
  `ro,nosuid,nodev,noexec`; a UUID-less volume uses its device basename for the
  private mount point; and the NTFS policy is written atomically under a lock. A
  udev netlink monitor wakes the hotplug pass on block-device add/remove/change.
- **Indexing correctness, observability, and snapshot staleness (M15–M17).** The
  walker no longer crosses a nested mount that shares the root's device and
  tracks a visited `(dev, inode)` set to prevent loops. Traversal failures are
  recorded and surfaced in `GetStatus`; a scan is cancelled promptly on shutdown
  or when a newer rescan supersedes it; unwatched subtrees are rescanned on a
  targeted cadence; and network-filesystem traversal is time-boxed. A warm start
  detects offline changes on ext4/xfs/f2fs via a root mtime watermark.
- **Install/uninstall completeness and hardening (M13–M14).** The release
  archive ships `uninstall.sh` and `doctor.sh`; install and uninstall are
  idempotent; an `omavrythingd(8)` man page is installed; and a CI job exercises
  install → enable → search → uninstall in the Arch container.
- **Non-manual setup (M21).** The release archive ships a download-then-run
  bootstrap script that installs the daemon and plugin, enables the service, and
  verifies the install.
- **No-match keeps the last results.** When a query has no matches, the overlay
  keeps the previous result page visible (dimmed) instead of blanking the list,
  and tints the input's last character red — mimicking Voidtools Everything. The
  stale page is display-only: the cursor and Enter are disabled until a query
  matches again.

### Changed

- **Idle index eviction is now disabled by default.** `evict_idle_secs`
  defaults to `0` (disabled). Eviction is an **optional, experimental**
  memory-saving feature: it releases the in-memory index when the desktop is
  idle, at the cost of a reload on the next query. Set `evict_idle_secs` to a
  positive number of seconds to opt in. See
  [`docs/memory-optimization.md`](docs/memory-optimization.md).
- **Version bumped to `0.2.0`.** The shell plugin manifest and the AUR
  `PKGBUILD` are updated to match.

### Fixed

- See the `0.2.0-rc1` … `0.2.0-rc11` sections below for the fixes rolled into
  this release (NTFS remount re-indexing, evicted-index materialization, the
  idle-evictor starvation, the `uninstall.sh` live-mount recursion, and more).

## [0.2.0-rc11] — 2026-10-19

Rollup of fixes and improvements from rc1–rc10. See those sections for
per-candidate detail.

## [0.2.0-rc10] — 2026-10-18

### Added

- **M19 mount correctness and hotplug.** NTFS mount and unmount commands are
  now time-boxed, so a hung `mount`/`udisksctl` cannot wedge the daemon. Both
  the udisks2 and private `ntfs3` paths mount `ro,nosuid,nodev,noexec`, and a
  pre-existing writable mount is remounted read-only. A UUID-less volume now
  uses its device basename for the private mount point instead of the shared
  constant `volume`. The NTFS policy file is written atomically under a lock.
  Mounting prefers the udisks2 D-Bus API through zbus 6, which returns the
  mount point directly; `udisksctl` and the private read-only `ntfs3` mount are
  fallbacks. A udev netlink monitor wakes the hotplug pass on block-device
  add/remove/change, with a 30 s fallback and a 2 s mount-table poll if the
  socket is unavailable. A remembered partition that appears is mounted and
  indexed; a mount that disappears has its entries dropped.

### Changed

- **Version bumped to `0.2.0-rc10`.** The systemd unit now states
  `PrivateMounts=no`/`PrivateTmp=no` explicitly to preserve the host mount
  namespace, and the tmpfiles drop-in creates `/run/omavrything/ntfs` with the
  service account's ownership. `uninstall.sh` falls back to `/proc/mounts` when
  `findmnt` is unavailable.

### Fixed

- **NTFS remount re-indexing.** Unmounting a volume now removes its root from
  the index, not just its records. Previously the stale root made the volume
  still report `indexed` with no searchable entries, and the hotplug monitor
  skipped re-indexing when the volume was mounted again. A remount now
  re-indexes and the files are searchable.

## [0.2.0-rc9] — 2026-10-17

### Added

- **NTFS forced-close and shutdown safety (M25).** The daemon now unmounts
  every mount it created on `SIGTERM`/`SIGINT`, retrying a busy unmount a
  bounded number of times before a lazy (`umount -l`) fallback, and reconciles
  stale daemon-created mounts under `/run/omavrything/ntfs` on startup after a
  `SIGKILL` or crash. Every mount is verified read-only before indexing, and a
  writable mount is refused. The systemd unit sets `KillSignal=SIGTERM` and an
  `ExecStopPost` sweep so `systemctl stop`, reboot, and poweroff release mounts
  before the local filesystems are unmounted.
- **Indexing correctness (M15).** The walker no longer crosses a nested mount
  that shares the root's device (bind mounts, btrfs subvolumes), using the
  `/proc/self/mountinfo` mount points, and tracks a visited `(dev, inode)` set
  so a traversal cycle cannot loop. NTFS `entry.path` values are validated
  before being joined onto the mount point, so a crafted MFT record cannot
  escape it.
- **Indexing observability and lifecycle (M16).** Traversal failures are
  recorded (an exact count plus a bounded path sample) and surfaced in
  `GetStatus` and the `ScanProgress` signal. A scan is cancelled promptly on
  shutdown or when a newer rescan supersedes it. Subtrees that could not be
  watched (`max_user_watches` exhaustion) are rescanned on a targeted cadence
  and counted in status. Traversal of network filesystems is time-boxed so a
  stalled mount cannot block a scan.

### Changed

- **`zbus` upgraded from 5 to 6.** The 5.x `zbus_names`, `zvariant`, and
  `zvariant_derive` crates are unmaintained (RUSTSEC-2026-0370/0371/0372) and
  were merged into `zbus` 6.0.0, so `cargo audit` failed the CI job. The
  workspace now depends on `zbus` 6 with the `tokio`, `proxy`, and `service`
  features, and the polkit subject uses the renamed `zbus::Variant` (formerly
  `zbus::zvariant::Value`). The workspace MSRV rises to 1.89 (zbus 6's minimum).

### Fixed

- **NTFS volumes mount, index, search, and open again.** The earlier
  host-namespace mount attempt (`nsenter -t 1 -m`) could never work: a
  non-root daemon cannot open `/proc/1/ns/mnt` (it requires ptrace access to a
  root process), so every mount fell back to the daemon's sandboxed mount
  namespace, the host mount table could not see it, and each volume failed with
  "mount ... vanished before the read-only check". The daemon now mounts in its
  own namespace and reads `/proc/mounts` again — and the unit no longer gives
  the service a private mount namespace at all: the filesystem-view options
  (`ProtectSystem=`, `ProtectHome=`, `PrivateTmp=`, `ProtectKernelTunables=`,
  `ProtectKernelLogs=`, `ProtectControlGroups=`, `ReadWritePaths=`) and the
  bind-mount options (`ProtectKernelModules=`, `ProtectHostname=`,
  `RuntimeDirectory=`, `StateDirectory=`) each create one, so they are dropped
  and the read-only `ntfs3` mount lands in the host namespace where the desktop
  can open the indexed files. `/run/omavrything` is now created by a tmpfiles.d
  drop-in instead of `RuntimeDirectory=`. The daemon keeps its dedicated
  unprivileged user, two-capability bounding set, `NoNewPrivileges`, syscall
  filter, and the remaining hardening.
- **`uninstall.sh` no longer recurses into a live NTFS mount.** The script
  removed `/run/omavrything` with a plain `rm -rf`, which descended into any
  daemon-created read-only mount under `/run/omavrything/ntfs/<uuid>`: on a
  read-only mount that produced a flood of failed-removal errors, and on a
  writable mount it would have deleted the user's files. The script now
  unmounts every mount under the runtime directory first (with a lazy fallback)
  and removes the directory with `rm -rf --one-file-system`, so a mount that
  could not be unmounted is still never crossed.
- **Removable media is now indexed only through the NTFS MFT path (ADR-018).**
  The generic walker no longer descends into `/run/media` (it is filtered from
  the walk roots and pruned in the walk), so a udisks2 NTFS mount is no longer
  double-indexed by the walker while the MFT path refuses it. The MFT path now
  remounts a writable pre-existing mount read-only and keeps it read-only, so
  the read-only invariant (B12) is enforced instead of silently bypassed. A
  writable NTFS partition therefore loses desktop write access while the daemon
  runs (safety over write access).
- **The daemon no longer logs a misleading `ERROR ntfs: failed to index` for a
  writable mount.** The writable-mount refusal is an expected, non-fatal
  outcome (the walker used to cover it) and is now logged at `info` with a
  clarifying message; `error` is reserved for genuine failures.
- **The smoke test's NTFS ownership guard named a function that never
  existed.** `ci-smoke.sh` asserted `record_owned_mount` in `ntfs.rs`; the
  function is `mount_index_and_remember_with_ownership`. The guard now names
  the real symbol (the check had been failing 113/114).
- **An evicted index is materialized on the first query instead of being
  linear-scanned.** A query while evicted now returns `state: "loading"`
  immediately and starts a background materialization of the owned index
  (folding the live-update delta in); the next query is served at full speed.
  Previously the query scanned the mmap image, which took 8–16 s at 1.38 M
  records, so the widget's first search after the 20 s idle eviction appeared
  to return nothing. The overlay's reload retry is spaced to 500 ms to match.
  The smoke test's evicted-image check now retries the search until the marker
  appears, matching the new loading-then-served contract.
- **Background indexing no longer resets the idle-eviction timer.**
  `IndexManager::with_index_mut` used to call `touch()`, so NTFS/volume
  indexing, snapshot encoding, and materialization all restarted the idle
  window and delayed eviction until the last background pass finished. Only
  user-driven work (a query, or a mutation requested through the control
  interface) now touches the timer; the D-Bus mount/unmount/rescan/config
  handlers call `touch()` explicitly. This is the same principle rc8 applied
  to filesystem events.
- **A failed eviction is no longer reported as a successful one.**
  `IndexManager::evict` now returns whether the index actually became evicted,
  and `evict_if_idle` propagates that result. Previously a snapshot write
  failure (for example an unwritable snapshot path) still logged
  `index evicted (idle)` and retried every ~1.2 s; the evictor now logs a
  warning and backs off for 30 s instead of spinning.
- **The installer and package now create `/var/lib/omavrything`.** The daemon
  runs as the unprivileged `omavrything` user and cannot create a directory
  under root-owned `/var/lib`, so the snapshot write and every `SetConfig`
  (which persists the state config) failed with `Permission denied`. The
  tmpfiles drop-in now creates `/var/lib/omavrything` with the daemon's
  ownership, and the installer and the pacman scriptlet run
  `systemd-tmpfiles --create`. This also lets the daemon write a snapshot on
  shutdown and warm-start from it, so the first eviction after a restart no
  longer waits for a full cold scan.

## [0.2.0-rc8] — 2026-10-17

### Fixed

- **The daemon failed to compile after the 0.1.9 fixes were rebased onto the
  rc6+ codebase.** The rebase resolution kept the pre-rc6 two-argument
  `spawn_thread` call at the D-Bus ntfs-startup site; it now passes the explicit
  `CONTROL_STACK` stack size like every other call site.
- **The idle evictor could be starved by filesystem events.** Event bursts kept
  resetting the idle window so eviction never ran on busy filesystems; the
  evictor now bounds how long event activity can defer an eviction pass.

### Changed

#### 0.2.0-rc6 — daemon RSS overhead

The rc5 index accounting reached 81.2 B/record on the 1 M synthetic tree, but the
end-to-end RSS/record was still dominated by the daemon's own overhead. rc6 cuts
that overhead:

- **Release profile.** A `[profile.release]` with fat LTO, one codegen unit, and
  stripped symbols cut the daemon binary from 7.66 MB to 4.04 MB (−47 %). The
  resident text is the largest fixed cost. `panic = "abort"` is deliberately not
  set, because it would defeat the NTFS `catch_unwind` containment.
- **Threads and runtimes.** The rayon global pool is bounded to `min(cores, 4)`
  (override with `OMAVRYTHING_SCAN_THREADS`), the D-Bus tokio runtime uses 2
  worker threads, and the daemon's threads get explicit stack sizes. Thread count
  fell from 20 to 8.
- **Allocator.** `M_MMAP_THRESHOLD`/`M_TRIM_THRESHOLD` are lowered to 64 KiB and
  `trim_heap()` now runs after the live-update shrink.
- **Capacity slack.** The record and path vectors were found at exactly 2× their
  length on the live daemon (~75 MB of spare capacity) because the live-update
  and rescan paths never shrank them. A new `Index::shrink_if_slack()` is called
  from the watcher, and the full `shrink()` after a rescan.
- **Benchmark.** `scripts/benchmark.sh` now reports the RSS breakdown
  (`RssAnon`/`RssFile`/`RssShmem`/threads), an empty-index baseline, and the
  index capacity-vs-length figures.

Measured: the empty-index baseline is 5 MiB; the 500 k hermetic tree fell from
115.7 to ~104 B/record; the live-update burst RSS fell from 104 MiB to ~33 MiB
(451 → ~145 B/record). mimalloc was evaluated and rejected (315 MiB vs 49 MiB at
500 k).

### Planned

- **Indexing and search performance (highest priority).** The search path is
  currently a linear scan. v0.2.0 adds a candidate-narrowing (n-gram) index, a
  cache-friendly hot layout, a prefix/token index, incremental index maintenance,
  faster snapshot load/save, query-result caching, and parallelism/SIMD tuning,
  with p50/p95 performance budgets enforced in CI. This lands first so the rest
  of the release has timing headroom.
- **Toggleable menu-entry (app shortcut) indexing.** Freedesktop `.desktop`
  entries and Omarchy's own menu config become searchable, launchable results
  behind an `index_menu_entries` config toggle, with a distinct icon/type and
  `Enter`-to-launch.
- **NTFS mount/unmount safety on forced close.** Clean unmount on
  `SIGTERM`/`SIGINT`, startup reconciliation after `SIGKILL` or a crash, a
  systemd `ExecStopPost` sweep on stop/reboot/poweroff, a tmpfs mount root, and
  read-only mounts so a forced close cannot leak a mount or dirty the volume.
- **Robustness and setup.** Mount-boundary correctness, scan cancellation and
  error reporting, non-btrfs snapshot staleness, mount ownership and hotplug,
  install/uninstall hardening, and a single copyable setup command.

### Fixed

- **The idle evictor could be starved by filesystem activity, so the index
  never evicted and the daemon's resident set stayed at its peak.** Every
  inotify event reset the idle-eviction timer, and a desktop fires events
  (real changes, excluded paths, metadata noise) far more often than the
  default 20 s idle period. Filesystem events no longer count as activity:
  "idle" means no queries and no user-driven mutations (config changes,
  rescans), which is when the memory should be released. While evicted,
  events accumulate in the delta as before. The evictor also now sleeps
  until the idle deadline instead of polling at fixed intervals, so eviction
  happens within about one idle period of the last query rather than up to
  two poll intervals late.
- **Added `--evict-idle-secs <secs>`** to `omavrythingd` (the idle period was
  previously configurable only through the config file), so tests and
  hermetic setups can exercise eviction directly.


## [0.2.0-rc7] — 2026-10-16

Rollup of fixes and improvements from rc1–rc6. See those sections for
per-candidate detail.

## [0.2.0-rc6] — 2026-10-15

Rollup of fixes and improvements from rc1–rc5. See those sections for
per-candidate detail.

## [0.2.0-rc5] — 2026-10-14

Rollup of fixes and improvements from rc1–rc4. See those sections for
per-candidate detail.

## [0.2.0-rc4] — 2026-10-13

Rollup of fixes and improvements from rc1–rc3. See those sections for
per-candidate detail.

## [0.2.0-rc3] — 2026-10-12

Rollup of fixes and improvements from rc1–rc2. See those sections for
per-candidate detail.

## [0.2.0-rc2] — 2026-10-11

Rollup of fixes and improvements from rc1. See those sections for
per-candidate detail.

## [0.2.0-rc1] — 2026-10-10

Rollup of initial release candidate fixes. See those sections for
per-candidate detail.

## [0.1.11] — 2026-10-17

### Fixed

- **A client that kept supplying malformed requests without reading replies
  could retain all eight client slots across repeated write timeouts.** The
  malformed-request path ignored a failed error-response write and continued
  serving the connection, so the socket-search denial remained possible even
  after the 0.1.10 write timeout. A failed error-reply write now drops the
  connection and releases its slot; all reply writes fail closed.

## [0.1.10] — 2026-10-17

### Fixed

- **A search-authorized user could deny socket search to other users by
  stopping reading replies.** The daemon set only a read timeout on client
  connections; reply writes were blocking with no output deadline. A client
  that kept sending requests but never read responses (including
  malformed-request error replies, which require no large index) filled the
  socket buffer and blocked its serving thread forever in `write`, holding
  one of the eight client slots indefinitely. Writes now carry a 30-second
  write timeout, so a stalled reader's connection is dropped and its slot
  freed. The bundled socket client also bounds its blocking reads with the
  same deadline.

## [0.1.9] — 2026-10-16

### Fixed

- **A local group member could crash the system daemon via connection
  exhaustion.** The daemon admitted 64 concurrent client threads while the
  shipped systemd service runs with `TasksMax=64`, which must also cover the
  daemon's own threads (watcher, scheduler, snapshot writer, D-Bus, shutdown
  handler, tokio/zbus workers). A member of the search group could hold idle
  connections until the task budget was exhausted; the then-failing
  `thread::spawn` panicked the accept loop and terminated the service, and
  every reconnect after the automatic restart repeated the outage. Client
  threads are now conservatively capped at 8, and every thread spawn in the
  daemon (client connections, background tasks, the shutdown handler, and the
  D-Bus NTFS startup path) logs a spawn failure instead of panicking, so a
  tight task budget degrades gracefully rather than taking the service down.

## [0.1.8] — 2026-10-14

A security-hardening release for the `omarchy-shell` QML integration, closing
the findings that blocked marketplace verification.

### Security

- **Index-derived text is rendered as plain text.** `Text` defaults to
  `AutoText`, so a file name or parent path that "looks like" HTML was handed to
  Qt's rich-text engine; an `<img src="...">` in a directory name (any local user
  can create one) would load and decode an attacker-chosen local file
  (PNG/JPG/SVG/PDF/…) or fetch a remote URL during a search — a
  memory-exhaustion vector in the shared shell. Every `Text` that renders
  index- or query-derived data now sets `textFormat: Text.PlainText`.
- **The query mirror no longer falls back to `/tmp`.** The overlay writes the
  query to a runtime file the bar watches. With `XDG_RUNTIME_DIR` unset the path
  was `/tmp/omavrything-query`, world-writable: another local user could
  pre-create it as a symlink (the overlay would overwrite the link target with
  the query) or feed the bar arbitrary content. The mirror now uses
  `$XDG_RUNTIME_DIR` (0700) and is disabled when it is unset.
- **The socket response is bounded.** `handleResponse` trusted the daemon's
  result count; a spoofed socket or a compromised daemon could make the shell
  allocate an unbounded result set. The page is now sliced to `maxResults`.
- **`xdg-open` only receives an absolute path.** A spoofed daemon could return a
  URL or an option-like string (`--help`); the overlay now rejects anything that
  is not an absolute path.

### Added

- Regression guards **C14** (index-derived `Text` must be `PlainText`) and
  **C15** (the query mirror must not use `/tmp`) in `scripts/ci-smoke.sh` and
  `scripts/test-install-uninstall.sh`.

### Documentation

- `plans/security-posture-omacom-impact.md` §7 records the QML integration
  security review (fixed and pending), and `plans/risks.md` gains R22 (systemic
  `/tmp` socket fallback) and R23 (QML integration review readability).

## [0.1.7] — 2026-10-13

### Security

- **The overlay's search input is no longer a native editable `TextInput`.** The
  0.1.6 fix gated the input's `Loader` on the overlay's open state, which removed
  it only while the window was hidden; while the overlay was open the field was
  still an editable native `TextInput`. On Qt 6.12 a `TextInput` connects to
  `QClipboard::dataChanged` and synchronously reads the foreign text over the
  Wayland transfer with no aggregate byte limit and no total deadline, so a
  streaming clipboard owner could stall or exhaust the shared shell with no
  paste action and no field focus. The field is now a custom, non-native input
  (a focusable `Item` that renders the query with a `Text` element and edits it
  from `Keys.onPressed`), so it has no clipboard connection at all and the class
  cannot recur. The `Loader` still gates creation on the open state, and
  `scripts/ci-smoke.sh` and `scripts/test-install-uninstall.sh` guard the
  absence of a clipboard-connected text input.

### Added

- **`scripts/benchmark.sh` — an end-to-end search and indexing benchmark.** It
  drives a real daemon over the Unix socket and reports wall-clock latency
  distributions (p50/p95/p99/max) for selective, broad, and no-match queries,
  the cold-scan indexing throughput, and search latency *while the index is
  being rebuilt* (a rescan) and *while it is being updated live* (an inotify
  burst). It also samples the daemon's resident set size (RSS) and its peak
  (`VmHWM`), and reports the per-record memory cost — including the index's own
  bytes per record for the live daemon — for both the live and hermetic modes.
  It benchmarks the live installed daemon when one is reachable, and can
  optionally run the Criterion micro-benchmark and the standalone profiler
  example. The script ships in the release archive under `scripts/` and in the
  AUR package under `/usr/share/omavrything/scripts/`; the archive checks in
  `scripts/ci-smoke.sh` and `scripts/test-install-uninstall.sh` guard its
  presence. The default run is a fast (~10 s) profile; `--full`/`--all` run the
  larger, more comprehensive sizes. The 0.1.7 baseline numbers are recorded in
  [`docs/benchmarks.md`](docs/benchmarks.md).

## [0.1.6] — 2026-10-12

A diagnostics-and-hardening release. It adds read-only NTFS mount and volume
diagnostics for the known mount-lifecycle defect, and closes a clipboard stall
in the overlay.

### Security

- **The overlay's editable input is now created only while the overlay is
  open.** The plugin is `keepLoaded`, so the `TextInput` in
  `SearchOverlay.qml` was instantiated permanently, including while the window
  was hidden. On Qt 6.12 a clipboard change makes a `TextInput` synchronously
  read the foreign text over the Wayland transfer with no total byte limit or
  deadline, so a streaming clipboard owner could stall or exhaust the shared
  shell with no paste action and no field focus. The input is now created by a
  `Loader` gated on the overlay's open state and torn down on close, and
  `scripts/ci-smoke.sh` guards the lazy instantiation.

### Added

- **NTFS mount and volume diagnostics.** The daemon now logs, at `info`, every
  NTFS mount attempt and result (udisks2 and the private `ntfs3` fallback),
  whether a mount was reused or daemon-created, and the filesystem type and
  options from `/proc/mounts`. It also reads the `$Volume` record's
  `$VOLUME_INFORMATION` flags (a read-only probe) and logs the dirty bit before
  the MFT read, so a volume Windows did not unmount cleanly is visible in the
  logs. On shutdown the daemon warns with the list of daemon-created mounts it
  does **not** unmount (the known defect, `plans/risks.md` R13), and
  `scripts/uninstall.sh` warns about any live mounts under
  `/run/omavrything/ntfs` before removing the runtime directory.

## [0.1.5] — 2026-10-12

A release that fixes four defects that made a fresh 0.1.4 install unusable, and
replaces the multi-command install flow with a single, option-free installer.

### Fixed

- **A fresh install never started the daemon.** `scripts/install.sh` installed
  the systemd unit but did not enable or start it, did not add the invoking user
  to the `omavrything` group, and swallowed `systemd-sysusers` errors. After the
  documented commands the unit was inactive and the user was not in the socket
  group, so the widget reported "Search daemon unavailable" and the CLI could not
  connect. The installer now creates the user (failing loudly), adds `$SUDO_USER`
  to the group, and enables and starts the daemon. The release instructions and
  `INSTALL.txt` were updated.
- **The D-Bus policy was installed but never reloaded.** A bus that was already
  running before the install did not see the new policy, so the daemon could not
  own its name and every control command returned
  `ServiceUnknown: The name is not activatable`. `install.sh` and the AUR
  install scriptlet now reload the bus.
- **The overlay could not reach the system socket.** The socket probe only
  checked that the system socket existed, not that it was reachable, and the
  `Socket` held a failed connection instead of retrying. The probe now requires
  the socket to be writable, falls back to the per-user socket, and forces a
  reconnect on every open.
- **polkit `SetConfig` could never prompt.** The daemon used a `unix-user`
  subject, which polkit cannot prompt for, so `SetConfig` failed instantly with
  `AccessDenied`. It now uses a `system-bus-name` subject. The cosmetic
  `background_opacity` key moved to a new
  `tech.alatcerdas.omavrything.set-config` action (`allow_active=yes`), so the
  settings panel saves without a prompt and without sharing the privileged
  `control` action with `MountNtfs`.
- **polkit `CheckAuthorization` used the pre-0.126 argument order.** The daemon
  sent `s(sa{sv})a{ss}u` (action first); polkit 127 expects `(sa{sv})sa{ss}us`
  (subject first, plus a trailing `cancellation_id`), so the call failed with
  `InvalidArgs` and every non-root `SetConfig` was denied. The daemon now sends
  `(subject, action, details, flags, "")`. polkit 127 also only lets trusted
  callers (uid 0 or an action owner) check another identity, so both actions
  carry the `org.freedesktop.policykit.owner` annotation for
  `unix-user:omavrything`; without it the unprivileged daemon is refused with
  `NotAuthorized`.

### Changed

- **The installer is now a single, option-free command.** `scripts/install.sh`
  (system-only) replaces the old `--system`/`--user`/`--no-start` interface and
  the `scripts/install-plugin.sh` helper; `scripts/uninstall.sh` is likewise
  system-only. The installer removes any previous installation first (keeping the
  config, the dedicated user, and the cached index), waits for the daemon socket
  **and** the D-Bus name before returning, and applies the `setfacl` ACL bridge
  so the widget works in the current session without a re-login.
- **The daemon's default log level is now `error`.** A production daemon is
  quiet unless something is wrong; `info` was too verbose for end users. Raise it
  with `--log-level info`/`debug`, the `log_level` config key, or
  `OMAVRYTHING_LOG`. The shipped `config.toml`, the man page, and the docs were
  updated.
- `scripts/doctor.sh` now checks group membership, daemon enablement, the
  `set-config` polkit action, and hints at reloading D-Bus.
- `scripts/ci-smoke.sh` asserts the user/group, daemon enablement, the new polkit
  action, and the overlay socket fallback. It now also **exercises the daemon's
  polkit `CheckAuthorization` path** (a non-root `SetConfig` in an active session
  must be authorized and persist) and asserts the fail-closed inverse (a non-root
  caller cannot set a privileged key or rescan), so the polkit 127 argument-order
  regression is caught by CI.

## [0.1.4] — 2026-10-12

The install/uninstall completeness and hardening milestone (M13–M14), shipped as
a stable checkpoint before the indexing and mounting work.

### Added

- `scripts/uninstall.sh` ships in the release archive, with `--user` (no root
  for a plugin-only install) and `--keep-state` (preserve the index snapshot)
  modes; every install path now has a matching removal path.
- `scripts/doctor.sh` ships in the release archive: one sudo-run script that
  queries plugin and daemon component statuses (systemd unit, D-Bus and polkit,
  socket, index/snapshot, mounts, inotify watches) and prints a diagnosis with
  remediation hints.
- An `omavrythingd(8)` man page, installed by `install.sh` and the PKGBUILD.
- Post-install verification: `install.sh` runs `omarchy plugin validate` and a
  daemon health check and fails loudly on regression.
- A CI job (`scripts/ci-smoke.sh`) exercising install → enable → search →
  uninstall in the Arch container, asserting every step.

### Changed

- `install.sh --user` restarts the shell, matching `install-plugin.sh`.
- `install.sh --system` clears stale `/usr/share/omavrything` files and reports
  the installed version.
- Install and uninstall are idempotent: re-running either script is a no-op.
- `omavry --version` (and `-V`), matching `omavrythingd --version`, so both
  binaries answer the version query the same way.
- `scripts/ci-smoke.sh` now asserts every step instead of only running it:
  exit codes and output of the install/uninstall scripts, the `--version` /
  `--help` / usage-failure contract of both binaries, search as an
  unprivileged user (including the refusal outside the `omavrything` group),
  JSON search output, the second-daemon refusal, D-Bus status where systemd is
  available, and that uninstall leaves nothing behind. It also builds as the
  invoking user under sudo so `target/` is not left with root-owned artifacts.

## [0.1.3] — 2026-10-11

A security release. The defect was found during the marketplace review of 0.1.2,
and it is the same mistake 0.1.2 set out to fix, one step further on.

### Security

- **A temporary file left behind by an interrupted run was reopened rather than
  replaced.** `open_private`, the shared helper added in 0.1.2, still opened
  whatever was already at the temp path and corrected the mode afterwards.
  `open` ignores the mode for a file that already exists, so a `0644`
  `index.snapshot.tmp` left by an interrupted run was reopened `0644`, truncated
  and written, with the mode forced only after that -- the same interval as in
  0.1.2, and the guard added in 0.1.2 is what made it look closed. A local
  process that opened the leftover during the interval kept read access to the
  snapshot written through it, which lists the path names and metadata of every
  indexed file; the state configuration behaved identically. The helper now
  removes any leftover and creates a fresh inode with `O_EXCL`, so no data is
  ever written to an inode this process did not create, and a symlink planted at
  the temp path is removed rather than followed. Reported by @HANCORE-linux.
- **`<snapshot>.prev` was published before it was tightened.** The previous
  snapshot was renamed to `.prev` and only then corrected, so a snapshot left
  `0644` by an older build produced a complete, readable `.prev` for the length
  of that interval. The outgoing snapshot is now tightened before the rename --
  the same fix as above, one path over. Found while fixing the report; not
  reported separately.

### Changed

- `open_private` now fails (`O_EXCL`) rather than writing through a file that
  appears at the temp path between the removal and the creation, so two writers
  that fail to serialize can no longer write through the same temp file.

## [0.1.2] — 2026-10-11

A security release. Both defects were found during the marketplace review of
0.1.1.

### Security

- **The index snapshot and the state configuration were group- and
  world-readable while being written.** Both are written to a temporary file that
  is renamed into place, and that temporary file was created as `0666 & ~umask`
  (`0644` under the usual `022`), with the mode corrected by a later `chmod`.
  Permissions are checked only when a file is *opened*, so another local process
  that opened the temporary file during the interval between the two kept read
  access to everything written through its descriptor, however the mode ended up.
  The snapshot lists the path names and metadata of every indexed file, so this
  exposed the user's file list; the state configuration exposes the indexed roots
  and exclusions. Both files are now created with their final mode, so the
  interval does not exist. Reported by @HANCORE-linux.
- **A malformed NTFS record could stop the indexer.** `parse_record` accepted an
  eight-byte attribute ending exactly on the record's last used byte and then read
  the attribute header past the end of the record, which panicked the NTFS startup
  thread and left the remaining partitions unindexed. The read of a truncated
  `$DATA` attribute ran off the end in the same way, and a one-byte sector size in
  a crafted boot sector underflowed the update-sequence fixup offsets. All three
  reads are now bounds-checked, and a panic while parsing one partition is
  contained so the other partitions are still indexed. Reported by
  @HANCORE-linux.

### Changed

- `omavrything_core::private_file::open_private` is now the single implementation
  of the create-with-final-mode pattern, used by both the snapshot and the state
  configuration, so the two cannot drift apart again.

## [0.1.1] — 2026-10-11

Packaging and identity release: the project is now installable from the Omarchy
plugin marketplace. The search behaviour of the daemon and the UI is unchanged.

### Changed

- **Breaking: plugin id.** The `omarchy-shell` plugin id is now
  `tech.alatcerdas.omavrything` (was `omavrything`), and `manifest.json` moved
  from `shell/omavrything/` to the repository root, where the marketplace
  installer expects it. Anything that names the old id must be updated:
  `omarchy plugin enable …`, `omarchy-shell … focus`, the hotkey binding in
  `~/.config/hypr/bindings.lua`, and `~/.config/omarchy/plugins/omavrything/`.
- **Breaking: D-Bus and polkit.** The daemon's bus name, interface, object path
  and polkit action moved out of Omarchy's own `org.omarchy.*` namespace into
  ours:

  | | Before | After |
  | --- | --- | --- |
  | bus name | `org.omarchy.omavrything` | `tech.alatcerdas.omavrything` |
  | interface | `org.omarchy.omavrything.Manager` | `tech.alatcerdas.omavrything.Manager` |
  | object path | `/org/omarchy/omavrything` | `/tech/alatcerdas/omavrything` |
  | polkit action | `org.omarchy.omavrything.control` | `tech.alatcerdas.omavrything.control` |

- Local installs and release archives now produce the same plugin directory
  layout that `omarchy plugin add` produces from the git URL, so a single root
  `manifest.json` is authoritative for every install path.
- The systemd memory limits are set from measurement rather than guesswork:
  `MemoryHigh=1200M` and `MemoryMax=1536M` (previously `3G` / `4G`). The daemon
  settles below 300 MB RSS at idle, and a cold initial index of ~3M files never
  exceeded 900 MB.
- Documentation: the stale "pre-alpha" wording is gone, and the README gained
  Requirements, Removal, and an explicit description of the privilege boundary.

### Added

- `license` (MIT) and a real `author` in the plugin manifest.

### Upgrade from 0.1.0

Remove the old plugin and the old bus/polkit files, then install 0.1.1:

```sh
omarchy plugin disable omavrything
omarchy plugin remove omavrything --yes
sudo rm -f /usr/share/dbus-1/system.d/org.omarchy.omavrything.conf
sudo rm -f /usr/share/polkit-1/actions/org.omarchy.omavrything.policy
```

Then install 0.1.1, run `omavrything-install-plugin`, and enable
`tech.alatcerdas.omavrything`. Update the hotkey to
`omarchy-shell tech.alatcerdas.omavrything focus`.

## [0.1.0] — 2026-10-10

First release: the `omavrythingd` index daemon, the `omavry` CLI, and the
`omarchy-shell` search plugin (bar widget, overlay, service).

[0.1.9]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.9
[0.1.8]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.8
[0.1.7]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.7
[0.1.6]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.6
[0.1.5]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.5
[0.1.3]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.3
[0.1.2]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.2
[0.1.1]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.1
[0.1.0]: https://github.com/brrrassica/omavrything/releases/tag/v0.1.0