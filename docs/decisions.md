# Decision log (ADRs)

Each entry records a resolved decision point, the choice, and the rationale.
These are the architectural decisions behind `omavrything`; the code and the rest
of `docs/` reference them by number.

---

## ADR-001 — Privilege model and indexing scope

**Decision:** A single **system daemon** (`omavrythingd`, a `systemd` system
service) indexes all mounted filesystems and handles NTFS directly. It runs as
the dedicated `omavrything` user with only the capabilities it needs, not as
full root.

**Rationale:** Closest to Everything's "index everything" model and the simplest
process model — one owner of the index, one place that touches raw devices and
mounts. Avoids the coordination overhead of a user daemon plus a privileged
helper.

**Consequences:** Larger security surface; the daemon must be carefully
hardened, run with minimal capabilities, and expose only a narrow IPC surface.
The search hot path is still served over a Unix socket to unprivileged clients.

**Alternatives considered:** Unprivileged user daemon + polkit-gated root helper;
user daemon only with udisks2 mounts and no raw MFT access.

---

## ADR-002 — Daemon language

**Decision:** **Rust** for the daemon, core library, NTFS reader, and CLI.

**Rationale:** Memory safety and predictable performance for a long-running
system daemon; a strong ecosystem for filesystem traversal, inotify, D-Bus
(`zbus`), and the small libc/syscall surface the daemon needs; matches the
conventions of the author's prior Omarchy projects.

**Alternatives considered:** C++ (Qt-native), Go, Zig.

---

## ADR-003 — Index storage

**Decision:** **In-RAM index + periodic on-disk snapshot** for warm start.

**Rationale:** Everything keeps the whole index in RAM, which is what makes
queries instant. A snapshot avoids a full cold scan on every boot while keeping
the query path purely in-memory.

**Consequences:** Memory scales with file count (roughly a few hundred bytes per
file including the path arenas, path map, and derived candidate index). The
current design adds a trigram candidate index and an mmap-backed idle image; a
very large index may still need a memory cap.

**Alternatives considered:** In-RAM only, rebuilt on boot; memory-mapped LMDB;
SQLite FTS.

---

## ADR-004 — IPC transport

**Decision:** **Unix domain socket** for the search hot path + **D-Bus** for
control and status.

**Rationale:** The Unix socket gives the lowest-latency, highest-throughput path
for per-keystroke queries and is directly usable from QML via
`Quickshell.Io.Socket`. D-Bus is the standard, discoverable surface for control
operations and integrates with polkit.

**Consequences:** Two protocols to maintain. The socket protocol is
newline-delimited JSON for simplicity and QML-friendliness; the result set is
bounded so serialization is not the bottleneck.

**Alternatives considered:** D-Bus only (simpler, higher per-call latency);
custom binary framing (faster, harder to consume from QML).

---

## ADR-005 — Live updates and rescans

**Decision:** **inotify** for live updates + **idle-gated periodic rescans**.

**Rationale:** inotify gives immediate, low-cost change events for Linux
filesystems. Periodic rescans catch events missed due to watch limits or
filesystems that do not emit events, and gating them on system idleness keeps the
daemon from competing with foreground work.

**Consequences:** Watch-limit exhaustion must be detected and reported; the
rescan is the safety net. Idle detection reads `/proc/loadavg`, `/proc/stat`,
`/proc/diskstats`, and the login1 idle hint.

**Alternatives considered:** fanotify (whole-FS, needs root — viable since the
daemon has the needed capabilities, but more complex); polling only.

---

## ADR-006 — NTFS access

**Decision:** A **pure-Rust NTFS reader** for MFT enumeration and USN journal
parsing; the daemon mounts read-only via the **kernel `ntfs3`** driver for
indexing and triggers a **udisks2** user mount so the desktop sees the partition.

**Rationale:** Reading the MFT directly from the raw device is the fastest path
and the Everything approach. A pure-Rust reader avoids a C dependency and an
unsafe FFI surface while remaining fast enough for the MFT walk. udisks2 keeps
the user-visible mount consistent with the rest of the desktop.

**Consequences:** The daemon needs raw block-device access
(`CAP_DAC_READ_SEARCH`). USN parsing is implemented but **live** USN updates are
not yet wired into the index; the daemon uses an MFT read plus the periodic
rescan. The libntfs-ng (ntfs-3g) binding was considered and rejected in favor of
the pure-Rust reader (see [`architecture.md`](architecture.md) and
[`daemon.md`](daemon.md)).

**Alternatives considered:** FFI to libntfs-ng (mature, but a C dependency and
unsafe FFI surface); shelling out to `ntfsprogs` (simplest, slowest, fragile).

---

## ADR-007 — UI model

> **Superseded by ADR-008** for the focus mechanism; the persistent bar and
> summoned results window remain.

**Decision:** A **persistent search bar** in the `omarchy-shell` bar
(right-center aligned) with a **summoned floating results window** below it.
`SUPER + <hotkey>` focuses the search input; `Esc` dismisses the results window.

**Rationale:** Matches the requested UX: the search affordance is always present,
but the results window only appears when there is something to show, keeping the
desktop uncluttered.

**Consequences:** The bar widget hosts the `TextInput` and must receive keyboard
focus on hotkey. A layer-shell bar normally has `keyboardFocus: None`, so this is
validated by an early feasibility spike with a documented fallback (see ADR-008).

**Alternatives considered:** Hotkey-summoned overlay for both input and results;
a standalone always-visible panel.

---

## ADR-008 — Search bar focus mechanism

**Decision:** The **bar widget is a visual mirror** and a **companion overlay**
hosts the input and results. The overlay is a `PanelWindow` with
`WlrLayershell.keyboardFocus: WlrKeyboardFocus.Exclusive` while open, anchored to
the top and right-center aligned.

**Rationale:** An early feasibility spike confirmed the primary design is
infeasible: the built-in bar's `PanelWindow` does not set
`WlrLayershell.keyboardFocus`, so it defaults to `WlrKeyboardFocus.None` and a
`TextInput` inside a bar widget never receives keystrokes. The fallback
(documented here in advance) is therefore adopted.

**Consequences:** The persistent search bar in the bar is a visual mirror; the
interactive input lives in the overlay, which appears under the bar widget when
summoned. A persistent `tech.alatcerdas.omavrything` IPC target (a `service` plugin) provides
`focus`, which summons the overlay and focuses the input.

**Alternatives considered:** Bar widget hosting the input directly (ruled out by
the spike); a standalone always-visible panel.

---

## ADR-009 — Search semantics

**Decision:** Case-insensitive **substring** matching over the **name and full
path**, with **space-separated AND terms**, ranked by match position, name vs
path, path length, depth, and recency.

**Rationale:** This is the Everything default and covers the overwhelming
majority of real queries without the complexity of regex/glob or a query parser.

**Consequences:** Regex/glob, whole-word, and content search are deferred.

**Alternatives considered:** Regex/glob from the start; whole-word default.

---

## ADR-010 — Initial release scope

**Decision:** The initial release ships btrfs/ext4/xfs/f2fs traversal + inotify;
NTFS MFT read-only; substring search with AND terms; the action is open file;
configurable result window size. **Deferred:** NTFS USN live updates,
regex/glob, content search.

**Rationale:** Delivers the core "instant search" experience end-to-end on the
target machine (btrfs root, optional NTFS) before adding advanced matching and
live NTFS journaling.

**Consequences:** USN parsing is implemented in `omavrything-ntfs` but is not
yet wired into live updates.

**Alternatives considered:** A broader initial release including USN and
regex/glob; a minimal release without NTFS.

---

## ADR-011 — Feasibility-first milestone ordering

**Decision:** Order the work **vertical-slice-first**: the first milestone is an
`omarchy-shell` UI spike (persistent search bar, hotkey focus, floating results
with fake data) and the second is a walking skeleton (minimal daemon + Unix
socket + UI end-to-end with real data). The full daemon work follows.

**Rationale:** The two riskiest assumptions are (a) that the bar can host a
focusable search input and (b) that the UI-to-daemon path is workable. Validating
both before building the index, scanner, and NTFS layers means the project fails
cheaply if it is not feasible, rather than after significant effort.

**Consequences:** The first milestone carries a hard gate: if the bar cannot
focus the input and the fallback companion overlay is also unworkable, the
project stops and is reassessed. The daemon is built against a UI that is already
proven.

**Alternatives considered:** Build the daemon first and integrate the UI last
(the original ordering); build both in parallel.

---

## ADR-012 — Scratchpad UI shape

**Decision:** The search UI is a **centered scratchpad tile** (~70% width x up to
70% height) with **high transparency** (>40%), containing the input at the top
and the results table below. The bar widget is a summon affordance that mirrors
the query.

**Rationale:** A centered tile gives the results table enough width for the
columns that distinguish duplicates, and reads as an ephemeral scratchpad rather
than a cramped dropdown. High transparency keeps the desktop visible behind it.

**Consequences:** The tile is larger than the previous top-right card; the
overlay geometry and the bar widget's role change. The input is a **custom,
non-native field** (a focusable `Item` with a `Text` display and `Keys`
handling), not a `TextInput`: on Qt 6.12 a native editable `TextInput` connects
to `QClipboard::dataChanged` and synchronously reads the foreign text over the
Wayland transfer with no aggregate byte limit and no total deadline, so a
streaming clipboard owner could stall or exhaust the shared shell with no paste
action and no field focus. A custom input has no AMBIENT clipboard connection
(amended 2026-12-30: v0.3.0 added an explicit, bounded Ctrl+V paste — `timeout 1`,
8 KiB cap, plain text only — so the no-ambient-property still holds).

**Alternatives considered:** A wider top-anchored window; a narrow dropdown.

---

## ADR-013 — Result columns

**Decision:** Each result row shows **name** (basename), **size**, **modified**
(mtime), and **path** (parent directory), with a header row.

**Rationale:** Everything users rarely organize their files and accumulate
duplicates; showing size, modified, and path alongside the name is how Everything
lets users tell duplicates apart. The name alone is ambiguous.

**Consequences:** The protocol and index must carry size and mtime; the UI must
format them compactly.

**Alternatives considered:** Name + path only; a two-line row.

---

## ADR-014 — Bar widget query mirror

**Decision:** The bar widget mirrors the query typed in the scratchpad, so it
reacts to every keystroke. The mirror is carried over a small runtime file
(`$XDG_RUNTIME_DIR/omavrything-query`) that the overlay writes and the bar widget
watches.

**Rationale:** The bar widget and the overlay are separate components and cannot
share QML state directly; a runtime file is the simplest channel that keeps all
monitors' bar widgets in sync.

**Consequences:** A file write per keystroke (negligible); the mechanism is a
spike-level channel that can be replaced by a shared singleton or a daemon
broadcast later.

**Alternatives considered:** A single component hosting both the bar box and the
scratchpad (per-monitor query state); a daemon pub/sub channel.

---

## ADR-015 — Settings menu

**Decision:** The scratchpad exposes a **settings menu** opened from a **gear
button** in its top-right corner. Settings include the tile opacity, snapshot
interval, idle-eviction period, log level, NTFS toggle, and the detected-volume
list with mount/unmount actions.

**Rationale:** The tile's appearance (opacity, size) is user-tunable, and a
gear button is the conventional affordance.

**Consequences:** The menu is implemented. Settings are read from the daemon
with `omavry config get --json` and written back through `omavry config set`
(the polkit-gated D-Bus `SetConfig`), so they persist in the daemon's state
config. The cosmetic `background_opacity` key uses the `set-config` action
(`allow_active=yes`) and saves without a prompt; the privileged keys prompt.

**Alternatives considered:** A separate config file; CLI-only settings.

---

## ADR-016 — Branching and release model

**Decision:** `main` is a **protected marketplace/release branch** that is never
written to directly. All work lands on the **`develop`** integration branch via
short-lived topic branches (`feat/*`, `fix/*`, `docs/*`, `chore/*`), and reaches
`main` only through a reviewed pull request. Releases are tagged on `main` after
the `develop` → `main` merge.

**Rationale:** The Omarchy Marketplace tracks `main`, so a direct commit there
changes what every marketplace user installs, with no review and no chance to run
the full CI matrix first. Keeping `main` releasable at all times and routing work
through `develop` gives a review gate and a stable release branch.

**Consequences:** Contributors and agents must branch off `develop` and open PRs
into `develop`; only a maintainer merges into `main` and tags a release. `main`
has **branch protection enabled on the upstream repository** as a server-side
failsafe, so a direct push is rejected even if the convention is forgotten. CI
already runs on every push and PR, so `develop` is covered without workflow
changes; the docs site still publishes only from `main`.

**Alternatives considered:** Committing directly to `main` (rejected: no review
gate on the marketplace-tracked branch); a `release/*` branch per version
(rejected: unnecessary for a single-package project); tagging on `develop`
(rejected: the marketplace and docs site track `main`).

---

## ADR-017 — Evictable, image-backed index

**Decision:** The snapshot format is a **directly-mappable image** (v6): a
header, a section table, and four 8-byte aligned sections (`ROOTS`, `RECORDS`,
`PATHS`, `ROOT_STRINGS`). The `RECORDS` section is a contiguous `#[repr(C)]`
`FileRecord` array cast directly from the mapping, so loading is an `mmap` plus
header validation — no decode, no rebuild. The daemon's `IndexManager` **evicts**
the owned index to this image when idle; while evicted, only the mapping (file
backed, reclaimable) and a resident path -> index map remain. A query while
evicted reports `loading` and starts a **background materialization** of the
owned index (folding the `DeltaIndex` of live updates in), so the next query is
served at full speed; the image is never linear-scanned on the query path (that
took 8–16 s at 1.38 M records). v6 adds a per-root `mtime` watermark to the
`ROOTS` section (M17/A4), so a warm start on a non-btrfs filesystem can detect a
root that changed while the daemon was down.

**Rationale:** The v4 warm-start decode rebuilt `by_path` and the candidate index
(~580 ms). A byte-identical image removes that cost and lets the daemon drop the
owned record/path arenas and the candidate index when idle, cutting RSS. The
candidate index is not persisted (it is the largest component), so an evicted
query cannot narrow; it materializes the owned index in the background instead
of scanning the image, which measured 8–16 s at 1.38 M records.

**Consequences:** The snapshot format is versioned and older versions are
rejected (a one-time cold scan after upgrade). Live updates while evicted
accumulate in a bounded delta that is folded into a new snapshot past a
threshold. The daemon keeps a resident path -> index map while evicted so the
watcher can resolve a removed path to its base-image record index. Idle eviction
is **optional and experimental** and is **disabled by default**
(`evict_idle_secs = 0`); it is a memory-saving feature for very large indexes on
memory-constrained machines, and the default keeps the index resident so every
query is served at full speed.

**Alternatives considered:** Keeping the owned index resident (rejected: no RSS
reduction); persisting the candidate index in the image (rejected: it is the
largest component and the linear scan is fast enough); storing delta removals by
path (rejected: the base scan would pay a per-match path check).

## ADR-018 — Removable media is indexed only through the NTFS MFT path

**Decision:** The generic filesystem walker **never** descends into
`/run/media` (the udisks2 removable-media root): it is filtered out of the walk
roots in `resolve_roots` and pruned in the walker's descend check. Removable
media is indexed only by the daemon's NTFS MFT path.

When that path finds a **pre-existing** mount that is writable (a udisks2
auto-mount at login), the daemon's behaviour depends on who asked:

* **Automatic discovery** (startup, hotplug) **never remounts** a mount it does
  not own. The desktop's options are left exactly as they are. The MFT path
  refuses the writable mount and the volume stays indexed by the generic walker
  (read-only access) — or, on `/run/media`, is simply not indexed.
* **An explicit `ntfs_remount_readonly` UUID** in the config opts that specific
  volume in to automatic read-only remounting.
* **An explicit `MountNtfs`/`MountVolume` request** remounts read-only, because
  the user asked for that volume to be indexed via the MFT path.

**Rationale:** Before this, the walker indexed `/run/media` (it was deliberately
a scan root) while the MFT path refused the same writable mount, so the volume
was indexed by the walker and the daemon logged a contradictory "refusing to
index writable mount" error. The MFT path is both faster (it reads the MFT
directly) and the only path that can honour the read-only invariant (B12): the
walker cannot make a mount read-only, so letting it index removable media
silently bypassed the dirty-bit safety rule. Making the MFT path the sole owner
of removable media removes the double-index and the contradiction.

**Consequences:** A pre-existing writable NTFS mount keeps its desktop options
during automatic discovery: startup and hotplug never remount a mount the daemon
does not own, so the desktop never silently loses write access because the
daemon (re)started. Such a volume is indexed by the generic walker instead (or,
on `/run/media`, not indexed automatically). A volume whose UUID is listed in
`ntfs_remount_readonly`, or that the user mounts explicitly via
`MountNtfs`/`MountVolume`, **is** remounted read-only and the desktop loses write
access to that partition while the daemon runs (the deliberate trade-off: safety
over write access, B12). The daemon needs `CAP_SYS_ADMIN` to remount, which the
systemd unit already grants. A remount failure is logged and the partition is
skipped (never indexed writable). Non-NTFS removable media (e.g. a vfat USB
stick) is not auto-indexed, since the MFT path only handles NTFS; a targeted
rescan of a volume the user explicitly mounted can still index it
(`allow_removable`).

**Alternatives considered:** Keeping the walker indexing `/run/media` and only
fixing the log (rejected: the read-only invariant stays bypassed and the volume
is double-indexed); a transient remount (read-only for the MFT read, then
read-write again — rejected: a race window where the desktop can write during
the read, and the daemon's model is read-only mounts); a private second
read-only mount of the same device (rejected: mounting one NTFS device twice is
not reliably supported by the kernel driver).

---

## ADR-019 — The plugin self-provisions the system daemon via polkit

> **Amended 2026-12-30:** the "self-provisions on first start" behavior was
> REMOVED: the plugin never raises the polkit prompt on its own — not on
> shell startup, not on any timer (`Service.qml`'s header comment records the
> rule; the 2026-12-04 marketplace finding is the reason). The mechanism below
> (bootstrap.sh, pinned digests, `pkexec install.sh --from-plugin`) is
> unchanged, but it runs only on an explicit user action: the search overlay's
> settings panel (the **System daemon** row, "Not installed — click to set
> up") or the `setup` IPC target.
> ADR-019's bootstrap-on-first-start description is historical.

**Decision (historical):** The `omarchy-shell` plugin **self-provisions** the system daemon.
On first start, `Service.qml` runs `scripts/bootstrap.sh`, which ensures the
daemon binary is available and escalates with **`pkexec`** (polkit) to run
`scripts/install.sh --from-plugin` as root. The user authenticates once in the
Omarchy polkit dialog (the `omarchy.polkit` shell plugin); they never run a
command. The system distribution (systemd unit, sysusers, tmpfiles, D-Bus and
polkit policy, man page, config, and the installer) **stays in the plugin repo**.

**Rationale:** `omarchy plugin add <url> --enable` must yield a working plugin
with the full system daemon — the `omavrything` user/group, the systemd service,
and the NTFS capabilities — without a manual `sudo` step. `pkexec` uses the
default `org.freedesktop.policykit.exec` action, so no custom `.policy` file is
needed for the first run (avoiding the chicken-and-egg of installing a policy
that itself needs root). Omarchy ships a polkit agent in the session, and its own
guidance sanctions `pkexec` for a graphical background process.

**Binary distribution:** **fetch-on-first-run.** A bare clone has no binaries
(`bin/` and `shell/omavrything/bin/` are gitignored). `scripts/bootstrap.sh`
prefers a local build (the plugin tree, then `bin/`), otherwise
`scripts/fetch-daemon.sh` downloads the release asset
`omavrything-<version>-<arch>.zip` and verifies it against a SHA-256 digest
pinned in the reviewed source (`scripts/daemon-checksums.txt`) before
extracting. `scripts/install.sh` then re-verifies the individual binaries
against the per-binary digests in the same file before copying them into
`/usr/bin` and running them as root, so the check holds at the point of
installation regardless of how the binaries reached it. The digests are not
fetched from the release: the archive and its `.sha256` asset live in the same
mutable release, so a checksum downloaded alongside the archive proves nothing.
A local build is not the pinned release binary and is installed with
`--no-verify`. The release workflow publishes the `.sha256` alongside the
archive for manual verification, and commits the pinned digests to the default
branch. A committed prebuilt was rejected: it is arch-specific and goes stale in
a monorepo unless rebuilt per release.

**Consequences:** The plugin keeps the installer and the privilege escalation, so
the automated marketplace baseline may still report `privilege` / `installer` /
`service-management` capabilities; the standard-installation request must argue
self-provisioning (the user authenticates, they do not run commands). A polkit
agent must be running in the session (Omarchy ships one); if absent, the
documented `sudo scripts/install.sh` path remains for headless/offline installs.
A dismissal writes a marker so the prompt does not recur on every shell restart;
`omarchy-shell tech.alatcerdas.omavrything setup` retries.

**Alternatives considered:** Moving the system artefacts out of the plugin repo
(the "Option A" direction in `plans/copyable-installer.md` — rejected: it splits
the distribution and still needs a privileged step); a committed prebuilt binary
(rejected: arch-specific and stale); an unprivileged user-mode daemon (the
fallback if the marketplace rejects the escalation).

---

## ADR-020 — The plugin escalation runs a root-owned, digest-anchored launcher

**Decision:** The plugin bootstrap (`scripts/bootstrap.sh`) escalates through
`/usr/lib/omavrything/privileged-install` — a root-owned launcher installed by
a *previous* root moment (the AUR package, or a manual
`sudo scripts/install.sh`) — whenever it exists. The launcher digest-checks
the plugin tree's `scripts/install.sh` against a root-owned pin
(`/usr/lib/omavrything/installer-digests.txt`, mirrored from the reviewed
source's `scripts/installer-digests.txt`, one `install.sh-<version>` line per
release, append-only), copies the inputs the installer reads into a root-owned
staging directory, and runs the staged copy. The plugin flow itself never
writes anything under `/usr/lib/omavrything`, and `install.sh --from-plugin`
never installs the launcher or re-records the trust anchors — a plugin-driven
install must not be able to plant the trust chain it is verified against.
Missing anchor for the plugin's version exits 124 with re-anchor guidance (the
system package predates the plugin); a digest mismatch exits 125.

**Rationale:** `pkexec` resolves the program path after the polkit dialog is
accepted. Executing the plugin tree's `install.sh` directly left a
swap-after-authorization window: a user-level process could replace the
installer in that window, and every snapshot/verification the installer
performs lives inside the very file being swapped (issue #196, residual of the
2026-12-04 marketplace findings class). Anchoring the *executed* file to the
reviewed source closes it: the checked bytes are the executed bytes, and the
anchor can only change through a reviewed commit or a root-owned package
update. The first install on a system without any previous root moment keeps
the direct-pkexec fallback — a deliberate, documented residual, bounded by the
rule that pkexec is only ever raised by an explicit user action (ADR-019's
amendment), because no root-owned trust data can exist before the first root
moment by construction.

**Consequences:** A plugin upgrade now requires the running system's anchored
digest to cover the plugin's installer version; the bootstrap says so (exit
124) and points at the re-anchor paths (update the system package, or run the
manual installer once from the updated tree) instead of silently widening the
window. `scripts/verify-release-metadata.sh` fails the release gate when the
version being released does not anchor the current `scripts/install.sh`, so
the re-anchor case cannot appear silently in a shipped release.
