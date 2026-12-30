//! The `omavrythingd` index daemon.
//!
//! Discovers mounted filesystems (or uses explicit roots), scans them in
//! parallel, keeps the index current with inotify, runs idle-gated periodic
//! rescans, and persists a snapshot for warm starts. Queries are served as
//! newline-delimited JSON over a Unix socket; control and status are exposed on
//! D-Bus.

mod config;
mod config_file;
mod dbus;
mod logging;
mod manager;
mod ntfs;
mod peer;
mod polkit;
mod udev;
mod udisks;
mod volumes;

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omavrything_core::VERSION;
use omavrything_core::glob::GlobSet;
use omavrything_core::idle::{IdleMonitor, IdleThresholds, RescanScheduler};
use omavrything_core::index::Index;
use omavrything_core::live::FsEvent;
use omavrything_core::protocol::{IndexState, Method, Response, ResultItem, parse_request};
use omavrything_core::scan::{
    ScanCancel, ScanConfig, ScanReport, apply_rescan, plan_rescan_cancellable, plan_subtree_rescan,
    scan,
};
use omavrything_core::snapshot::{self, WarmStart};
use omavrything_core::watch::Watcher;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, error, info, warn};

use config::{ConfigInit, SharedConfig};
use config_file::{DEFAULT_CONFIG_PATH, FileConfig};
use dbus::IndexEvent;
use logging::LogLevel;
use manager::IndexManager;

/// Maximum number of concurrent client-connection threads.
///
/// Deliberately small: the systemd service runs with `TasksMax=64`, which must
/// also cover the daemon's own threads (watcher, scheduler, snapshot writer,
/// D-Bus, shutdown handler, plus tokio/zbus workers). A local search-group
/// member opening idle connections must not be able to exhaust that budget, so
/// clients are capped well below it.
const MAX_CONNECTIONS: usize = 8;
/// Per-connection read timeout.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-connection write timeout. Without it, a client that stops reading
/// replies (while still sending requests) blocks its serving thread forever
/// in a blocking `write`, holding one of the limited client slots and denying
/// socket search to other users.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How often an established connection re-runs `peer_allowed` (issue #200).
///
/// Authorization is decided at accept; `SO_PEERCRED` is connect-time, so a
/// user revoked from the `omavrything` group (or whose socket ACL was
/// cleared) would keep search access for as long as their established
/// connection lives — the 30 s timeouts only fire on inactivity. Each
/// connection re-checks at most this often: the NSS lookups (`getpwuid_r`,
/// `getgrouplist`) cost milliseconds and a client bursts requests per
/// keystroke, so a per-request check would pay them for no exposure gain.
/// `peer_allowed` short-circuits root and the daemon's own uid without NSS.
const REAUTHZ_INTERVAL: Duration = Duration::from_secs(5);
/// How long the watcher blocks waiting for events before checking pending moves.
const WATCH_POLL: Duration = Duration::from_millis(500);
// Minimum spacing between overflow-triggered full rescans: a rescan walk
// suspends event reading, so the queue can overflow again during the rescan
// itself; without a backoff a large sync waves rescan → overflow → rescan and
// starves incremental updates.
const OVERFLOW_RESCAN_COOLDOWN: Duration = Duration::from_secs(30);
/// Default interval between periodic snapshot writes.
const DEFAULT_SNAPSHOT_INTERVAL: u64 = 300;
/// Idle period (seconds) after which the index is evicted to its snapshot image.
/// Eviction is an optional, experimental memory-saving feature and is disabled
/// by default (0); the settings menu offers 0 s (disabled) or 10-60 s in 10 s
/// steps.
const EVICT_IDLE_SECS: u64 = 0;
/// The group that may use the system socket.
pub(crate) const SOCKET_GROUP: &str = "omavrything";

/// Serializes snapshot writes between the periodic writer, the shutdown
/// handler, and eviction, which share a fixed temp path.
pub(crate) static SNAPSHOT_LOCK: Mutex<()> = Mutex::new(());

/// Spawn a named daemon thread with a bounded stack, logging instead of
/// panicking on failure.
///
/// `std::thread::spawn` aborts the whole daemon if the OS refuses the spawn
/// (e.g. under a tight `TasksMax` cgroup budget); background tasks like the
/// watcher or D-Bus loop should degrade gracefully rather than take the
/// service down. The explicit stack size keeps per-thread RSS bounded (rc6).
pub(crate) fn spawn_thread<F>(name: &str, stack: usize, f: F)
where
    F: FnOnce() + Send + 'static,
{
    match std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(stack)
        .spawn(f)
    {
        Ok(_join) => {}
        Err(err) => error!(thread = name, error = %err, "failed to spawn thread"),
    }
}

fn main() {
    // Constrain the allocator before any thread spawns so the scan's transient
    // buffers are returned to the OS rather than retained in per-thread arenas.
    tune_allocator();
    // Bound the rayon pool before the scan builds it, so the daemon does not
    // spawn one worker per core for an I/O-bound walk (rc6 RSS spike).
    tune_scan_pool();
    let args = match Args::parse() {
        Ok(args) => args,
        Err(err) => {
            eprintln!("omavrythingd: {err}");
            std::process::exit(2);
        }
    };
    logging::init(args.log_level);

    info!(version = VERSION, "omavrythingd starting");
    let scan_config = args.scan_config();
    let started = Instant::now();

    // Diagnostics: log the roots the scan will walk, so a slow startup can be
    // attributed to a specific (e.g. large NTFS) mount.
    {
        let roots = omavrything_core::scan::resolve_roots(&scan_config);
        info!(count = roots.len(), "scan: resolved roots");
        for (root, kind) in &roots {
            info!(path = %root.display(), fs_kind = ?kind, "scan: root");
        }
    }

    // Non-blocking startup: the manager starts with an empty index and a
    // `loading` flag, the socket and D-Bus are served immediately, and the scan
    // (or snapshot warm start) runs in a background thread that swaps the real
    // index in when it lands. A cold scan of large NTFS mounts can take minutes;
    // building it synchronously here used to delay the socket bind and the D-Bus
    // name registration past the install script's 30 s wait, which reported the
    // daemon as dead while it was merely still scanning.
    let index = Arc::new(IndexManager::new(
        Index::new(),
        Vec::new(),
        args.snapshot.clone(),
    ));
    index.set_loading(true);
    let config = Arc::new(SharedConfig::new(ConfigInit {
        scan: scan_config,
        scan_interval: args.scan_interval,
        snapshot_interval: args.snapshot_interval,
        evict_idle_secs: args.evict_idle_secs,
        snapshot: args.snapshot.clone(),
        watch: args.watch,
        ntfs: args.ntfs,
        ntfs_remount_readonly: args.ntfs_remount_readonly.clone(),
        log_level: args.log_level,
        background_opacity: args.background_opacity,
        candidate_index: args.candidate_index,
        state: args.state.clone(),
        state_path: args.state_path.clone(),
    }));
    let policy = Arc::new(Mutex::new(ntfs::NtfsPolicy::load(
        ntfs::default_policy_path(),
    )));

    // Index events are forwarded to the D-Bus signal task. If D-Bus is
    // disabled the receiver is dropped and sends are ignored.
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<IndexEvent>();

    // Block SIGTERM/SIGINT before spawning threads so they inherit the mask and
    // a dedicated thread can perform a clean snapshot write on shutdown.
    install_shutdown_handler(
        Arc::clone(&index),
        Arc::clone(&config),
        args.snapshot.clone(),
        args.socket.clone(),
    );

    if args.dbus {
        let index = Arc::clone(&index);
        let config = Arc::clone(&config);
        let events = event_tx.clone();
        let policy = Arc::clone(&policy);
        spawn_thread("omavry-dbus", CONTROL_STACK, move || {
            dbus::run(index, config, started, event_rx, events, policy)
        });
    }

    // Build the index in the background; `run_startup` swaps it in and then
    // starts the watch/schedule/snapshot/evict/NTFS threads.
    {
        let index = Arc::clone(&index);
        let config = Arc::clone(&config);
        let policy = Arc::clone(&policy);
        let events = event_tx.clone();
        let opts = StartupOpts {
            snapshot: args.snapshot.clone(),
            watch: args.watch,
            query_cache: args.query_cache,
            started,
        };
        spawn_thread("omavry-startup", CONTROL_STACK, move || {
            run_startup(index, config, policy, events, opts)
        });
    }

    // A stale socket from a previous run would make bind() fail. The socket
    // path is predictable (it is how the shell plugin and the CLI find the
    // daemon), so nothing at a user-writable location may be trusted blindly:
    // refuse to serve from a world-writable directory, and only remove a stale
    // node after the singleton lock is held and it is genuinely this daemon's
    // leftover socket (marketplace finding, 2026-12-04). Removing unconditionally
    // would let a --socket path assembled from user input (e.g. $XDG_RUNTIME_DIR)
    // delete an arbitrary foreign node, and binding at a squatted path in a
    // sticky world-writable directory would either fail opaquely or, for a root
    // daemon, evict an impostor the client cannot distinguish from this daemon.
    secure_socket_location(&args.socket);
    // Refuse to start a second daemon on the same socket.
    let _singleton = match acquire_singleton(&args.socket) {
        Ok(file) => file,
        Err(err) => {
            error!(
                socket = %args.socket.display(),
                error = %err,
                "cannot acquire the daemon lock: either another omavrythingd \
                 is running on this socket, or the lock path is not usable"
            );
            std::process::exit(1);
        }
    };
    // The lock is held now: a stale node is this daemon's leftover, and a
    // second invocation that lost the lock never got here, so it cannot have
    // unlinked the running daemon's socket.
    remove_stale_socket(&args.socket);
    // Issue #201: the per-socket singleton does not exclude an instance
    // started with a custom --socket, and both would operate the fixed
    // private-mount root — the newcomer's startup reconciliation or shutdown
    // sweep would lazy-unmount the running instance's live read-only NTFS
    // mounts. A second flock inside the root excludes every instance that can
    // touch the root, whatever its socket. Held for the process lifetime.
    //
    // Only an instance that actually operates the private-mount root takes
    // the lock: with NTFS disabled (`ntfs = false`) the daemon never runs the
    // reconciliation, the shutdown sweep, or the hotplug watcher, so it
    // cannot disturb the root and has nothing to exclude. Taking the lock
    // unconditionally would make two concurrent NTFS-disabled instances
    // (integration tests, a developer's second daemon) fatal to each other
    // for no protective gain.
    let _mount_root_lock = if config.ntfs() {
        match ntfs::acquire_mount_root_lock() {
            Ok(Some(file)) => Some(file),
            Ok(None) => None,
            Err(err) => {
                error!(
                    error = %err,
                    "cannot acquire the private-mount root lock: another omavrythingd \
                     is using it, or the lock path is not usable"
                );
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let listener = match UnixListener::bind(&args.socket) {
        Ok(listener) => listener,
        Err(err) => {
            error!(socket = %args.socket.display(), error = %err, "failed to bind socket");
            std::process::exit(1);
        }
    };
    if let Err(err) = prepare_socket(&args.socket) {
        error!(
            socket = %args.socket.display(),
            error = %err,
            "could not secure socket"
        );
        let _ = std::fs::remove_file(&args.socket);
        std::process::exit(1);
    }
    info!(socket = %args.socket.display(), "listening");

    let allowed_gid = peer::group_gid(SOCKET_GROUP);
    if allowed_gid.is_none() {
        warn!(
            group = SOCKET_GROUP,
            "group not found; relying on socket permissions"
        );
    }

    // Opt-in per-query profiling: when `OMAVRYTHING_PROFILE` is set, every
    // search logs a stage-by-stage timing breakdown to stderr. Off by default so
    // the hot path pays nothing.
    let profile = std::env::var_os("OMAVRYTHING_PROFILE").is_some();
    if profile {
        info!("query profiling enabled (OMAVRYTHING_PROFILE set)");
    }

    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                // The allowed peer's credentials are kept: `serve` re-checks
                // authorization on a timer (issue #200).
                let cred = match peer::peer_cred(&stream) {
                    Some(cred) if peer::peer_allowed(&cred, allowed_gid) => cred,
                    Some(cred) => {
                        warn!(
                            uid = cred.uid,
                            gid = cred.gid,
                            pid = cred.pid,
                            "rejecting connection"
                        );
                        drop(stream);
                        continue;
                    }
                    None => {
                        warn!("rejecting connection: could not read peer credentials");
                        drop(stream);
                        continue;
                    }
                };
                if active.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                    warn!("connection limit reached; dropping client");
                    drop(stream);
                    continue;
                }
                active.fetch_add(1, Ordering::Relaxed);
                let index = Arc::clone(&index);
                let active = Arc::clone(&active);
                let active_err = Arc::clone(&active);
                // A failed spawn must not panic the accept loop: decrement the
                // counter and drop the stream so the daemon keeps serving.
                match std::thread::Builder::new()
                    .name("omavry-conn".to_owned())
                    .stack_size(CONNECTION_STACK)
                    .spawn(move || {
                        // A panic in `serve` must not leak the connection
                        // slot: the bare decrement that used to follow `serve`
                        // is skipped by an unwind, so one slot of
                        // `MAX_CONNECTIONS` would be gone for good and
                        // repeated panics would permanently stop the daemon
                        // accepting clients. The guard's `Drop` runs on unwind
                        // too; containing the panic also matches the
                        // job-runner defence (`contain_panic`) so one bad
                        // request never kills the connection thread at all.
                        let _guard = SlotGuard { active: &active };
                        let _ = contain_panic(|| serve(stream, index, profile, cred, allowed_gid));
                    }) {
                    Ok(_join) => {}
                    Err(err) => {
                        active_err.fetch_sub(1, Ordering::Relaxed);
                        warn!(error = %err, "failed to spawn client thread; dropping client");
                    }
                }
            }
            Err(err) => warn!(error = %err, "accept error"),
        }
    }
}

/// Build the index in the background and swap it into the manager, then start
/// the watch/schedule/snapshot/evict/NTFS threads.
///
/// The socket and D-Bus are already serving while this runs: searches return an
/// empty page with the `loading` flag set until the index lands. The background
/// services start only after the swap: the watcher would otherwise apply events
/// to an index the swap replaces, and the snapshot writer would persist the
/// empty warming index over a good snapshot.
///
/// Everything the startup needs that is not shared state, bundled so the
/// function signature stays readable.
struct StartupOpts {
    snapshot: Option<PathBuf>,
    watch: bool,
    query_cache: bool,
    started: Instant,
}

fn run_startup(
    index: Arc<IndexManager>,
    config: Arc<SharedConfig>,
    policy: Arc<Mutex<ntfs::NtfsPolicy>>,
    events: UnboundedSender<IndexEvent>,
    opts: StartupOpts,
) {
    let StartupOpts {
        snapshot,
        watch,
        query_cache,
        started,
    } = opts;
    let scan_config = config.scan();
    let (mut built, report, identities, outcome) = match &snapshot {
        Some(path) => {
            // Load the snapshot through an mmap (F6): it avoids the intermediate
            // read buffer, and falls back to a plain read if mapping fails.
            let warm = snapshot::warm_start_with(&scan_config, path, snapshot::SnapshotLoad::Mmap);
            (warm.index, warm.report, warm.identities, Some(warm.outcome))
        }
        None => {
            let (index, report) = scan(&scan_config);
            let identities = index
                .roots()
                .iter()
                .filter_map(|r| snapshot::root_identity(r.path.as_path()))
                .collect();
            (index, report, identities, None)
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Some(WarmStart::Snapshot) => info!(
            entries = %built.len(),
            elapsed_ms,
            "warm-started from snapshot"
        ),
        Some(WarmStart::Partial { rescanned }) => info!(
            entries = %built.len(),
            rescanned,
            elapsed_ms,
            "warm-started from snapshot"
        ),
        Some(WarmStart::ColdScan) => info!(
            entries = %report.entries,
            roots = %report.roots,
            skipped = %report.skipped,
            unreadable = %report.errors,
            elapsed_ms,
            "no usable snapshot; cold scan"
        ),
        None => info!(
            entries = %report.entries,
            roots = %report.roots,
            skipped = %report.skipped,
            unreadable = %report.errors,
            elapsed_ms,
            "indexed"
        ),
    }
    for root in built.roots() {
        info!(path = %root.path.display(), fs_kind = ?root.fs_kind, "root");
    }

    // F10: honour the candidate-index preference before the index settles, so a
    // disabled index is not consulted (and its memory is reclaimed).
    if !config.candidate_index() {
        built.set_candidate_enabled(false);
    }
    // F7: the benchmark disables the query cache to measure the cold path.
    if !query_cache {
        built.set_query_cache(false);
    }

    // Reclaim the doubling slack left by the scan or snapshot load, then return
    // the scan's freed transient pages to the OS before the daemon idles.
    built.shrink();
    trim_heap();
    log_memory(&built, "startup");

    // Hand the built index to the manager; every subsequent query sees it.
    let entries = built.len() as u64;
    index.replace_index(built, identities);
    info!(entries, elapsed_ms, "index ready; daemon serving");
    let _ = events.send(IndexEvent::Changed { entries });

    if watch {
        let index = Arc::clone(&index);
        let config = Arc::clone(&config);
        let events = events.clone();
        spawn_thread("omavry-watch", CONTROL_STACK, move || {
            run_watcher(index, config, events)
        });
    }

    if config.scan_interval() > 0 {
        let index = Arc::clone(&index);
        let config = Arc::clone(&config);
        let events = events.clone();
        spawn_thread("omavry-sched", CONTROL_STACK, move || {
            run_scheduler(index, config, events)
        });
    }

    if let Some(path) = &snapshot {
        if config.snapshot_interval() > 0 {
            let index = Arc::clone(&index);
            let config = Arc::clone(&config);
            let path = path.clone();
            spawn_thread("omavry-snap", CONTROL_STACK, move || {
                run_snapshot(index, config, path)
            });
        }
        // Eviction needs a snapshot to map, so only run the evictor when one is
        // configured.
        let index = Arc::clone(&index);
        let config = Arc::clone(&config);
        spawn_thread("omavry-evict", CONTROL_STACK, move || {
            run_evictor(index, config)
        });
    }

    if config.ntfs() {
        let ownership = Arc::new(Mutex::new(ntfs::MountOwnership::load(
            ntfs::default_ownership_path(),
        )));
        let startup_index = Arc::clone(&index);
        let startup_policy = Arc::clone(&policy);
        let startup_config = Arc::clone(&config);
        spawn_thread("omavry-ntfs", CONTROL_STACK, move || {
            run_ntfs_startup(startup_index, startup_policy, startup_config, ownership)
        });
    }

    // Mount and index volumes the user mounted through the settings UI. NTFS
    // volumes are skipped here: the NTFS startup pass above already remembers
    // them by UUID in its own policy file.
    {
        let index = Arc::clone(&index);
        let config = Arc::clone(&config);
        let events = events.clone();
        spawn_thread("omavry-volumes", CONTROL_STACK, move || {
            run_remembered_volumes(index, config, events)
        });
    }
}

/// The filesystem UUID a remembered-volume entry authorizes, if any.
///
/// Only the stable `uuid=<uuid>` form identifies a volume: a legacy bare
/// `/dev/...` path (or any unrecognized prefix) yields `None`, because a
/// different UUID-less drive can reuse the same device name and a path alone
/// cannot tell them apart (marketplace finding, 2026-12-04).
fn remembered_volume_uuid(entry: &str) -> Option<&str> {
    match entry.split_once('=') {
        Some(("uuid", uuid)) => Some(uuid),
        _ => None,
    }
}

/// Mount and index the non-NTFS volumes remembered in the state config.
///
/// Entries are resolved against a live block probe before anything is mounted
/// (marketplace finding, 2026-12-04): a `uuid=<uuid>` entry matches the volume
/// carrying that filesystem UUID, which is stable across reconnects. A
/// remembered entry that matches nothing is skipped instead of being mounted.
///
/// A legacy bare `/dev/...` path entry authorizes nothing at all: a different
/// UUID-less drive can reuse the same device name and a path alone cannot tell
/// them apart (marketplace finding, 2026-12-04). Legacy entries are dropped,
/// and the daemon no longer records path-only entries; a volume whose
/// filesystem has no UUID can still be mounted explicitly from the settings
/// UI, it is just not remembered across reconnects.
fn run_remembered_volumes(
    index: Arc<IndexManager>,
    config: Arc<SharedConfig>,
    events: UnboundedSender<IndexEvent>,
) {
    let entries = config.remembered_volumes();
    if entries.is_empty() {
        return;
    }
    info!(
        count = entries.len(),
        "volumes: mounting remembered volumes"
    );
    let detected = volumes::list_block_volumes();
    for entry in entries {
        let uuid = match remembered_volume_uuid(&entry) {
            Some(uuid) => uuid,
            // A legacy bare device path (or an unknown prefix): never mount
            // on the strength of a path, and drop the entry so it stops
            // warning on every start.
            _ => {
                warn!(
                    entry = %entry,
                    "volumes: dropping the legacy device-path entry; device paths do not identify a volume"
                );
                if let Err(e) = config.forget_volume(&entry, None) {
                    warn!(
                        entry = %entry,
                        error = %e,
                        "volumes: could not drop the legacy device-path entry"
                    );
                }
                continue;
            }
        };
        let Some(volume) = detected.iter().find(|v| v.uuid.as_deref() == Some(uuid)) else {
            warn!(
                entry = %entry,
                "volumes: remembered volume is not currently detected; skipping"
            );
            continue;
        };
        // NTFS is handled by the NTFS startup pass (its policy remembers UUIDs).
        if volume.is_ntfs() {
            continue;
        }
        let device = volume.device.clone();
        let mount_point = match volumes::mount_generic(&device) {
            Ok(mount_point) => mount_point,
            Err(err) => {
                warn!(
                    device = %device.display(),
                    error = %err,
                    "volumes: could not mount remembered volume"
                );
                continue;
            }
        };
        if index
            .roots()
            .iter()
            .any(|r| r.path.as_path() == mount_point.as_path())
        {
            continue;
        }
        let kind = omavrything_core::mounts::fs_kind(&volume.fstype);
        index.with_index_mut(|idx| idx.add_root(&mount_point, kind));
        let scan = config.scan();
        let sub = ScanConfig {
            roots: vec![mount_point.clone()],
            excludes: scan.excludes.clone(),
            skip_pseudo: scan.skip_pseudo,
            metadata: scan.metadata,
            allow_removable: true,
        };
        let plan = plan_rescan_cancellable(&sub, None);
        let report = index.with_index_mut(|idx| apply_rescan(idx, plan));
        info!(
            device = %device.display(),
            mount_point = %mount_point.display(),
            entries = report.entries,
            "volumes: remembered volume indexed"
        );
    }
    let entries = index.len() as u64;
    let _ = events.send(IndexEvent::Changed { entries });
}

/// Secure the socket location before anything is removed or bound there.
///
/// The socket path is predictable — it is how every client finds the daemon —
/// so a location another local user can write to cannot be trusted:
///
/// * A world-writable parent directory lets another user squat the path (a
///   fake daemon clients cannot tell from the real one) or plant a node this
///   daemon would then remove or open. Refuse, and say how to fix it.
///
/// The stale node itself is removed only *after* the singleton lock is held
/// (in [`run`]): removing here, before the lock, would let a second daemon
/// invocation unlink the running daemon's live socket and then exit on lock
/// contention, leaving the running daemon unreachable for new clients
/// (marketplace finding, 2026-12-04). The removal is also ownership-checked
/// then: only a stale socket owned by this daemon's user or by root is
/// removed, never a foreign node an attacker planted or a `--socket` path
/// assembled from user input.
fn secure_socket_location(socket: &Path) {
    if let Some(parent) = socket.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            warn!(path = %parent.display(), error = %err, "failed to create socket directory");
        }
    }
    if let Err(reason) = check_socket_location(socket) {
        error!(socket = %socket.display(), "{reason}");
        std::process::exit(1);
    }
}

/// Under the singleton lock, remove a stale socket node from a previous run.
///
/// The node is re-checked here rather than removed unconditionally: only a
/// socket owned by this daemon's user or by root — this daemon's leftover —
/// is ever unlinked, never a node an attacker planted or a `--socket` path
/// assembled from user input. Holding the lock while removing it also means a
/// second daemon invocation cannot unlink the running daemon's live socket
/// and then exit on lock contention (marketplace finding, 2026-12-04).
fn remove_stale_socket(socket: &Path) {
    if let Err(reason) = check_socket_location(socket) {
        error!(socket = %socket.display(), "{reason}");
        std::process::exit(1);
    }
    if let Err(err) = std::fs::remove_file(socket) {
        if err.kind() != io::ErrorKind::NotFound {
            error!(socket = %socket.display(), error = %err, "failed to remove the stale socket");
            std::process::exit(1);
        }
    }
}

/// The disclosure decision, split out so the security boundary can be tested.
fn check_socket_location(socket: &Path) -> Result<(), String> {
    if let Some(parent) = socket.parent() {
        let world_writable = std::fs::metadata(parent)
            .map(|m| m.permissions().mode() & 0o002 != 0)
            .unwrap_or(false);
        if world_writable {
            return Err(
                "refusing to bind a socket in a world-writable directory; set \
                 XDG_RUNTIME_DIR or pass --socket inside a directory only the \
                 daemon user can write (marketplace finding, 2026-12-04)"
                    .into(),
            );
        }
    }
    match std::fs::symlink_metadata(socket) {
        Ok(meta) => {
            use std::os::unix::fs::FileTypeExt;
            if !meta.file_type().is_socket() {
                return Err("refusing to remove the existing node: it is not a socket".into());
            }
            let euid = omavrything_core::sys::current_uid();
            if meta.uid() != euid && meta.uid() != 0 {
                return Err("refusing to remove a socket owned by another user".into());
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("cannot inspect the socket path: {err}")),
    }
}

/// Set the socket to mode `0660` and, when running as root, group
/// `omavrything`.
fn prepare_socket(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    if omavrything_core::sys::current_uid() == 0 {
        // Prefer the `omavrything` group. When it does not exist (a dev setup),
        // hand the socket to the user who invoked `sudo` so their session can
        // connect; otherwise the socket would be root-only and the shell plugin
        // could not search.
        let (uid, gid) = match peer::group_gid(SOCKET_GROUP) {
            Some(gid) => (u32::MAX, gid),
            None => match sudo_invoker() {
                Some(owner) => {
                    // No `omavrything` group exists: the invoker's SUDO_GID is
                    // their PRIMARY group, which on some hosts is shared by
                    // every user (a common `users` group) — 0660 would then
                    // admit all of them at the kernel gate. On this fallback
                    // path the socket serves the invoking session alone, so
                    // mode 0600.
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                    owner
                }
                None => return Ok(()),
            },
        };
        std::os::unix::fs::chown(path, Some(uid), Some(gid))?;
    }
    Ok(())
}

/// The uid/gid of the user who invoked `sudo`, from `SUDO_UID`/`SUDO_GID`.
fn sudo_invoker() -> Option<(libc::uid_t, libc::gid_t)> {
    let uid = std::env::var("SUDO_UID").ok()?.parse().ok()?;
    let gid = std::env::var("SUDO_GID").ok()?.parse().ok()?;
    Some((uid, gid))
}

/// Acquire an exclusive lock on `<socket>.lock` so only one daemon runs per
/// socket. The returned `File` must be kept alive for the process lifetime.
fn acquire_singleton(socket: &Path) -> io::Result<File> {
    let lock_path = with_lock_suffix(socket);
    // The lock path is predictable, so never write through an inode this call
    // did not create: `File::create` would follow a symlink planted there
    // (as root, truncating whatever it points at) and would ignore the mode
    // for an existing file (marketplace finding, 2026-12-04). Create a fresh
    // inode instead, and when a lock already exists open it without following
    // symlinks and only if it is a regular file of this uid or root's.
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&lock_path)?;
            if !meta.is_file() {
                return Err(io::Error::other(format!(
                    "{} is not a regular file; refusing to use it as the daemon lock",
                    lock_path.display()
                )));
            }
            let euid = omavrything_core::sys::current_uid();
            if meta.uid() != euid && meta.uid() != 0 {
                return Err(io::Error::other(format!(
                    "{} is owned by another user; refusing to use it as the daemon lock",
                    lock_path.display()
                )));
            }
            // O_NOFOLLOW closes the check-then-open race with a planted symlink.
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&lock_path)?
        }
        Err(err) => return Err(err),
    };
    // SAFETY: `file` is a valid open fd; `flock` has no other preconditions.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// The lock-file path for a socket path.
fn with_lock_suffix(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

/// Cached system-bus connection for the login1 idle-hint query (issue #202).
///
/// The scheduler polls `IdleHint` every 5 s while the local monitor reports
/// idle; opening a fresh `Connection::system()` per poll meant a full D-Bus
/// handshake (auth + Hello) per poll on the machine's idle path. The
/// connection is created and used only from the scheduler thread's runtime
/// (the single `login1_idle_hint` call site), so the cached handle's internal
/// tasks always have the same reactor. A broker restart (a dbus or polkit
/// package update) tears the connection down; the property error then
/// invalidates the cache and one fresh connect is attempted in the same
/// poll. A failing connect leaves the cache empty and the next poll retries —
/// the 5 s poll cadence is the reconnect backoff, mirroring the D-Bus
/// service's own reconnect loop (dbus.rs).
static LOGIN1_BUS: Mutex<Option<zbus::Connection>> = Mutex::new(None);

/// Read `IdleHint` from login1 over an existing connection.
async fn query_login1_idle_hint(connection: &zbus::Connection) -> Option<bool> {
    let proxy = zbus::Proxy::new(
        connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .ok()?;
    proxy.get_property::<bool>("IdleHint").await.ok()
}

/// Query the systemd login1 idle hint. Returns `None` when login1 is
/// unavailable, in which case the caller must not treat it as a veto.
fn login1_idle_hint(rt: &tokio::runtime::Runtime) -> Option<bool> {
    rt.block_on(async {
        // Fast path: reuse the cached connection. On a property error the
        // connection stays taken (dead) and one fresh connect is attempted
        // below, in this poll.
        let cached = LOGIN1_BUS.lock().ok().and_then(|mut slot| slot.take());
        if let Some(connection) = cached {
            if let Some(idle) = query_login1_idle_hint(&connection).await {
                if let Ok(mut slot) = LOGIN1_BUS.lock() {
                    *slot = Some(connection);
                }
                return Some(idle);
            }
        }
        let connection = zbus::Connection::system().await.ok()?;
        let idle = query_login1_idle_hint(&connection).await?;
        if let Ok(mut slot) = LOGIN1_BUS.lock() {
            *slot = Some(connection);
        }
        Some(idle)
    })
}

/// Watch indexed roots that appeared since the last reconciliation.
///
/// Volumes can be mounted and indexed after the watcher starts (D-Bus mount,
/// remembered volumes, NTFS startup/hotplug). `known` remembers the roots
/// already handed to the watcher so the periodic reconciliation only watches
/// newly added roots instead of re-walking every tree.
fn watch_new_roots(watcher: &mut Watcher, index: &IndexManager, known: &mut HashSet<PathBuf>) {
    for root in index.roots() {
        let path = root.path.clone();
        if !known.insert(path.clone()) {
            continue;
        }
        watcher.watch_dir(&path);
    }
}

/// Watch a directory created under an already-watched root.
///
/// `symlink_metadata` (unlike `Path::is_dir`, which follows links) mirrors the
/// scanner and `apply_event`: a symlink to a directory is indexed as a single
/// symlink record, so watching its target would deliver events for paths the
/// scanner never indexes.
fn watch_created_dir(watcher: &mut Watcher, path: &Path) {
    let is_dir = std::fs::symlink_metadata(path)
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if is_dir {
        watcher.watch_dir(path);
    }
}

/// Watch the indexed roots with inotify and apply events to the index.
fn run_watcher(
    index: Arc<IndexManager>,
    config: Arc<SharedConfig>,
    events: UnboundedSender<IndexEvent>,
) {
    let mut watcher = match Watcher::new() {
        Ok(w) => w,
        Err(err) => {
            error!(error = %err, "inotify init failed");
            return;
        }
    };

    // Do not watch excluded subtrees. The scanner prunes them, so watching them
    // only delivers events `apply_event` discards; a churning excluded directory
    // (e.g. `~/.cache`) then floods the watcher under the index write lock.
    let mut known_excludes = config.scan().excludes;
    watcher.set_excludes(GlobSet::new(&known_excludes));

    let mut known_roots = HashSet::new();
    watch_new_roots(&mut watcher, &index, &mut known_roots);
    let mut reported_failed = watcher.failed().len();
    if reported_failed > 0 {
        warn!(
            failed = reported_failed,
            "directories could not be watched (max_user_watches exhausted?)"
        );
    }
    // A5: publish the unwatched subtrees so the scheduler can rescan them on a
    // targeted cadence and GetStatus can surface the count.
    config.set_unwatched(watcher.failed().to_vec());
    info!(directories = watcher.watch_count(), "watching");

    let mut buffer = [0u8; 8192];
    // Cooldown for overflow-triggered rescans: see the overflow branch below.
    let mut last_overflow_rescan: Option<std::time::Instant> = None;
    loop {
        // A runtime `SetConfig("excludes")` updates the scan config and rescans,
        // but the watcher's exclude set is otherwise fixed at startup. Apply
        // the new set: `set_excludes` drops watches for newly excluded
        // subtrees, then re-walking the roots watches a subtree that left the
        // exclude list again (inotify reuses the watches already in place).
        let excludes = config.scan().excludes;
        if excludes != known_excludes {
            watcher.set_excludes(GlobSet::new(&excludes));
            // The re-walk re-attempts every watch, so the failure list starts
            // from scratch; still-failing directories are re-recorded by the
            // walk itself.
            watcher.clear_failed();
            for root in index.roots() {
                let path = root.path.clone();
                watcher.watch_dir(&path);
            }
            // Publish unconditionally: the re-walk re-attempted every watch,
            // so the failure set may have changed without growing (a healed
            // subtree plus a new failure nets to the same count) — the
            // growth-gated publish below would then leave unwatched_dirs and
            // the targeted-rescan list stale.
            config.set_unwatched(watcher.failed().to_vec());
            reported_failed = watcher.failed().len();
            known_excludes = excludes;
        }
        // Roots added after startup (D-Bus mounts, remembered volumes, NTFS
        // startup/hotplug) must start delivering events too.
        watch_new_roots(&mut watcher, &index, &mut known_roots);
        let failed = watcher.failed().len();
        if failed > reported_failed {
            warn!(
                additional = failed - reported_failed,
                "more directories could not be watched (max_user_watches exhausted?)"
            );
            reported_failed = failed;
            config.set_unwatched(watcher.failed().to_vec());
        }
        match watcher.read_events(&mut buffer, WATCH_POLL) {
            Ok(batch) => {
                if batch.is_empty() {
                    continue;
                }
                // A queue overflow means the kernel dropped events (issue
                // 189): no incremental replay can recover them, so reconcile
                // with a full rescan of the roots now instead of waiting for
                // the next idle-rescan window to serve stale or ghost
                // records in the meantime.
                //
                // Two follow-ups the recovery itself needs:
                //   * Re-walk the roots into the watcher afterwards. The
                //     rescan repairs the INDEX, but the dropped window may
                //     also have hidden a `Created(dir)` event, which is what
                //     normally adds the watch — a directory created during the
                //     overflow would otherwise be indexed once and never
                //     watched. Re-adding an existing watch returns the same
                //     descriptor, so the walk is idempotent. `clear_failed`
                //     first: the walk re-attempts every watch, so only this
                //     walk's failures are the truth.
                //   * A cooldown. While a rescan walks, the watcher is not
                //     reading events, so the queue can overflow again during
                //     the rescan itself; without a backoff a large sync waves
                //     rescan → overflow → rescan with no incremental updates
                //     in between. During the cooldown the idle scheduler and
                //     the next successful overflow still reconcile.
                if batch.iter().any(|e| matches!(e, FsEvent::Overflow)) {
                    if last_overflow_rescan.is_none_or(|t| t.elapsed() >= OVERFLOW_RESCAN_COOLDOWN)
                    {
                        warn!("inotify queue overflow; rescanning the roots");
                        last_overflow_rescan = Some(std::time::Instant::now());
                        rescan_roots(&index, &config, &events);
                        watcher.clear_failed();
                        for root in index.roots() {
                            let path = root.path.clone();
                            watcher.watch_dir(&path);
                        }
                        // Publish unconditionally: the re-walk re-attempted
                        // every watch, so the failure SET may have changed
                        // without growing (a stale entry healed, a new one
                        // appeared) — count-gating would leave
                        // unwatched_dirs and the scheduler's targeted-rescan
                        // list pointing at the wrong subtrees.
                        config.set_unwatched(watcher.failed().to_vec());
                        reported_failed = watcher.failed().len();
                    } else {
                        warn!(
                            cooldown_secs = OVERFLOW_RESCAN_COOLDOWN.as_secs(),
                            "inotify queue overflow during the rescan cooldown; deferring reconciliation"
                        );
                    }
                    continue;
                }
                let scan = config.scan();
                // Apply the batch in bounded sub-batches under one write lock
                // each, so a sync wave cannot monopolize the lock against
                // queued searches (issue 154).
                let changed = index.apply_events(&batch, &scan);
                // Reclaim the doubling slack the inserts left, so a long-running
                // daemon does not hold 2x capacity forever (rc6 RSS spike). Only
                // run it when the batch actually changed the index: a batch of
                // no-op events (excluded paths, metadata noise) leaves no slack,
                // so shrinking on every batch is pure write-lock churn. A no-op
                // when the index is evicted or the slack is small.
                if changed && index.shrink_if_owned() {
                    // The shrink freed pages; return them to the OS rather than
                    // leaving them in the glibc arena (rc6 RSS spike).
                    trim_heap();
                }
                // Watch newly created directories.
                for event in &batch {
                    if let FsEvent::Created(path) = event {
                        watch_created_dir(&mut watcher, path);
                    }
                }
                let entries = index.len() as u64;
                let _ = events.send(IndexEvent::Changed { entries });
            }
            Err(err) => {
                // A single transient read error (EINTR lands here when it
                // races the read, EAGAIN on a spurious wake) used to kill
                // the watch thread for the daemon's whole lifetime: live
                // updates silently stopped after one log line. Retry on
                // the transient kinds; a persistent failure still breaks,
                // and the periodic/idle rescans remain the backstop.
                error!(error = %err, "inotify read error");
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) {
                    continue;
                }
                break;
            }
        }
    }
}

/// Rescan all indexed roots now and reconcile the index.
///
/// This is the idle scheduler's reconciliation path, shared with the watcher's
/// inotify queue-overflow recovery (issue 189): a rescan tombstones stale
/// records and re-adds missing ones, so it repairs whatever the dropped events
/// would have applied incrementally.
fn rescan_roots(
    index: &Arc<IndexManager>,
    config: &Arc<SharedConfig>,
    events: &UnboundedSender<IndexEvent>,
) {
    let _ = events.send(IndexEvent::ScanProgress {
        phase: "start".into(),
        entries: 0,
        errors: 0,
    });
    // Participate in the A3 supersession protocol like the D-Bus rescan:
    // begin_scan bumps the generation (stopping any walk already running —
    // no two full walks doubling the I/O) and raises the status flag as one
    // mutex-tied step, so the flag cannot be stranded by a preemption.
    let generation = config.begin_scan();
    let scan = config.scan();
    // A3: the walk stops promptly on shutdown or when a newer rescan
    // supersedes this one.
    let cancel = ScanCancel::new(config.generation_cell(), config.shutdown_cell());
    // Walk the filesystem outside the lock, then reconcile under it.
    // This keeps searches unblocked during the traversal without cloning
    // the whole index (which doubled peak memory).
    let plan = plan_rescan_cancellable(&scan, Some(&cancel));
    let cancelled = cancel.cancelled();
    let (report, entries, applied) = if cancelled {
        warn!("rescan superseded or shutting down; discarding the partial plan");
        (ScanReport::default(), index.len() as u64, false)
    } else {
        index.with_index_mut(|idx| {
            // Re-check UNDER the lock, fused with the apply: a generation bump
            // landing between the walk's last cancellation check and this lock
            // must not let the stale plan win the apply. The lock makes the
            // decision atomic against every other applier, so the newest
            // generation's plan always lands last.
            if cancel.cancelled() {
                return (ScanReport::default(), idx.len() as u64, false);
            }
            let report = apply_rescan(idx, plan);
            // A rescan tombstones stale records and appends the new
            // entries; drop the tombstones once they dominate, then
            // reclaim the doubled capacity (rc6 RSS spike).
            idx.compact_if_needed();
            idx.shrink();
            (report, idx.len() as u64, true)
        })
    };
    // Only the scan that is STILL the current generation owns the status flag
    // and the error bookkeeping: a superseded walk exiting later must not
    // clear `scanning` while the newer walk runs, nor wipe the newer scan's
    // error sample with an empty default report. `applied` was decided under
    // the lock together with the apply itself, so the decision sees every
    // bump that landed during the lock wait.
    if applied {
        config.finish_scan(generation, report.errors, report.error_paths.clone());
    } else if config.shutting_down() {
        // Cancelled by shutdown while still current: release the flag.
        config.release_scan_flag(generation);
    }
    trim_heap();
    if !report.error_paths.is_empty() {
        warn!(
            paths = ?report.error_paths,
            "rescan: directories could not be read"
        );
    }
    info!(
        added = %report.entries,
        stale = %report.skipped,
        unreadable = %report.errors,
        "rescan complete"
    );
    let _ = events.send(IndexEvent::ScanProgress {
        phase: "done".into(),
        entries,
        errors: report.errors as u64,
    });
    let _ = events.send(IndexEvent::Changed { entries });
}

/// Periodically rescan the roots when the system is idle.
fn run_scheduler(
    index: Arc<IndexManager>,
    config: Arc<SharedConfig>,
    events: UnboundedSender<IndexEvent>,
) {
    let mut monitor = IdleMonitor::new(IdleThresholds::default());
    let mut scheduler = RescanScheduler::new(Duration::from_secs(config.scan_interval().max(1)));
    // A5: the targeted-rescan cadence for unwatched subtrees: one pass every
    // 60 polls (5 minutes at the 5 s poll interval).
    const TARGETED_RESCAN_POLLS: u32 = 60;
    let mut polls = 0u32;
    // A current-thread runtime for the login1 idle-hint query. If it cannot be
    // built, the hint is simply unavailable.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok();
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let interval = config.scan_interval();
        if interval == 0 {
            continue;
        }
        scheduler.set_interval(Duration::from_secs(interval));
        // The login1 hint is a secondary signal: when unavailable it does not
        // veto a rescan. Only queried when the LOCAL monitor already says
        // idle — the hint cannot change the outcome otherwise, and asking it
        // anyway meant opening a fresh system-bus connection every 5 s poll.
        let monitor_idle = monitor.is_idle();
        let login1_idle = if monitor_idle {
            rt.as_ref().and_then(login1_idle_hint).unwrap_or(true)
        } else {
            true
        };
        let idle = monitor_idle && login1_idle;
        if scheduler.should_rescan(Instant::now(), idle) {
            info!("idle: rescanning roots");
            rescan_roots(&index, &config, &events);
        }
        // A5: targeted rescan of the subtrees that could not be watched, on
        // their own cadence, so watch-limit exhaustion does not leave those
        // subtrees permanently stale.
        polls += 1;
        if polls >= TARGETED_RESCAN_POLLS {
            polls = 0;
            let unwatched = config.unwatched();
            if !unwatched.is_empty() && !config.shutting_down() {
                // Lock hygiene (the plan/apply split used by rescan_roots):
                // the traversal runs OUTSIDE the index write lock and only
                // the reconcile takes it. Walking under the lock stalled
                // every search for the whole traversal (up to 256 subtrees),
                // and a SIGTERM arriving mid-walk blocked the shutdown
                // handler on the same lock until TimeoutStopSec expired and
                // SIGKILL discarded the shutdown snapshot. This pass does
                // NOT bump the scan generation — a routine freshness walk
                // must not supersede a user's rescan — but it YIELDS to one:
                // the cancel fires when a rescan bumps the generation or
                // shutdown begins, so a stale plan can never apply.
                let mut scan = config.scan();
                scan.roots = unwatched.clone();
                let cancel = ScanCancel::new(config.generation_cell(), config.shutdown_cell());
                let plan = plan_subtree_rescan(&scan, &unwatched, Some(&cancel));
                if !cancel.cancelled() {
                    let entries = index.with_index_mut(|idx| {
                        // Re-check UNDER the lock, fused with the apply (see
                        // rescan_roots): a bump landing during the lock wait
                        // must not apply a stale plan.
                        if !cancel.cancelled() {
                            apply_rescan(idx, plan);
                        }
                        idx.len() as u64
                    });
                    info!(
                        subtrees = unwatched.len(),
                        "targeted rescan of unwatched subtrees"
                    );
                    let _ = events.send(IndexEvent::Changed { entries });
                }
            }
        }
    }
}

/// Detect NTFS partitions at startup: auto-mount and index previously indexed
/// ones, and log newly seen ones as offers.
/// Run `job`, converting a panic into `Err` so that one bad input cannot stop a
/// whole startup pass.
pub(crate) fn contain_panic<T>(job: impl FnOnce() -> T) -> Result<T, ()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).map_err(|_| ())
}

pub(crate) fn run_ntfs_startup(
    index: Arc<IndexManager>,
    policy: Arc<Mutex<ntfs::NtfsPolicy>>,
    config: Arc<SharedConfig>,
    ownership: Arc<Mutex<ntfs::MountOwnership>>,
) {
    // B10: reconcile the ownership state left by a SIGKILL or crash — unmount
    // stale daemon-created private mounts before indexing. This runs on the
    // NTFS startup thread, so it does not block the rest of startup, and a
    // failed unmount is non-fatal (B14): a stuck mount cannot put the daemon
    // into a restart loop.
    ntfs::reconcile_stale_mounts();
    // M18 (B2): the persisted mount-ownership state is loaded by the caller and
    // shared with the hotplug monitor. Reconcile it here — entries for mounts
    // that are no longer live are pruned, and a tracked mount that vanished
    // while the daemon was down has its index entries dropped (B8). A mount
    // that is live again is re-indexed below by the normal partition pass.
    {
        let snapshot = {
            let mut o = ownership.lock().unwrap_or_else(|e| e.into_inner());
            if !o.is_empty() {
                info!(mounts = o.len(), "ntfs: tracked mount ownership");
            }
            // B8: a recorded mount that is no longer live had its entries indexed
            // before the daemon stopped; drop them so the index matches the volume.
            // `drop_mount_entries` is a no-op for a mount that is live again, which
            // the partition pass below then re-indexes.
            for mp in o.mount_points() {
                ntfs::drop_mount_entries(&index, &mp);
            }
            // Prune the state of mounts that are no longer live.
            if o.reconcile() {
                Some(o.save_snapshot())
            } else {
                None
            }
        };
        if let Some((path, body)) = snapshot {
            if let Err(e) = ntfs::MountOwnership::save_snapshot_to(&path, &body) {
                warn!(error = %e, "ntfs: could not persist the reconciled ownership state");
            }
        }
    }
    {
        let p = policy.lock().unwrap_or_else(|e| e.into_inner());
        if !p.is_empty() {
            info!(partitions = p.len(), "ntfs: previously indexed partitions");
        }
    }
    let partitions = omavrything_ntfs::list_ntfs_partitions();
    for part in &partitions {
        let uuid = part.uuid.clone().unwrap_or_default();
        let known = {
            let p = policy.lock().unwrap_or_else(|e| e.into_inner());
            !uuid.is_empty() && p.is_known(&uuid)
        };
        // A partition that is already mounted is indexed; an unmounted one is
        // auto-mounted only if it was previously indexed, otherwise offered.
        let mounted = ntfs::existing_mount_point(&part.device).is_some();
        if !known && !mounted {
            info!(
                device = %part.device.display(),
                label = part.label.as_deref().unwrap_or("no label"),
                "ntfs: new partition; use MountNtfs to index it"
            );
            continue;
        }
        // Parsing reads attacker-controlled on-disk structures. Contain a panic to
        // this one partition: without it, a single malformed volume unwinds the
        // whole startup thread and no later partition is indexed at all. The index
        // and policy locks are reached through `unwrap_or_else(|e| e.into_inner())`
        // everywhere, so a lock poisoned by a contained panic stays usable.
        // Automatic discovery must never change a pre-existing mount's options
        // (the desktop owns that mount). Only a volume explicitly listed in
        // `ntfs_remount_readonly` is remounted read-only here; every other
        // writable mount is left untouched and the MFT path refuses it, so the
        // generic walker indexes it read-only instead.
        let allow_remount = ntfs::automatic_remount_allowed(config.as_ref(), part);
        match contain_panic(|| {
            ntfs::mount_index_and_remember_with_ownership(
                index.as_ref(),
                policy.as_ref(),
                ownership.as_ref(),
                part,
                allow_remount,
            )
        }) {
            Ok(Ok(mount_point)) => info!(
                device = %part.device.display(),
                mount_point = %mount_point.display(),
                "ntfs: indexed"
            ),
            // A writable mount is refused by design (B12): MFT parsing reads the
            // raw device, which risks the volume's dirty bit. This is not a
            // failure — the generic filesystem walker still indexes the mount —
            // so it is logged at `info`, not `error`.
            Ok(Err(err)) if err.starts_with(ntfs::WRITABLE_MOUNT_ERR) => info!(
                device = %part.device.display(),
                error = %err,
                "ntfs: skipping MFT indexing of a writable mount (the filesystem walker still indexes it)"
            ),
            Ok(Err(err)) => error!(
                device = %part.device.display(),
                error = %err,
                "ntfs: failed to index"
            ),
            Err(()) => error!(
                device = %part.device.display(),
                "ntfs: panic while indexing; skipping this partition"
            ),
        }
    }
    // MFT parsing allocates large transient buffers and the re-index appends to
    // the arenas; compact, reclaim the doubling slack, and return the freed pages
    // before the daemon idles.
    index.with_index_mut(|idx| {
        idx.compact();
        idx.shrink();
        let b = idx.memory_breakdown();
        info!(
            records_len = b.records_len,
            records_cap = b.records_cap,
            paths_len = b.paths_len,
            paths_cap = b.paths_cap,
            "index shrunk after NTFS indexing"
        );
    });
    trim_heap();

    // B4: start the hotplug monitor only after the startup pass has finished,
    // so it cannot race the initial mount/index of a large volume. The monitor
    // is idempotent (a static guard prevents a second instance when NTFS is
    // toggled on again at runtime).
    let hotplug_index = Arc::clone(&index);
    let hotplug_policy = Arc::clone(&policy);
    let hotplug_config = Arc::clone(&config);
    let hotplug_ownership = Arc::clone(&ownership);
    spawn_thread("omavry-ntfs-hotplug", CONTROL_STACK, move || {
        ntfs::run_hotplug_monitor(
            hotplug_index,
            hotplug_policy,
            hotplug_config,
            hotplug_ownership,
        )
    });
}

/// Periodically write a snapshot of the index.
/// Evict the index to its snapshot image after a period with no queries or
/// mutations, so the daemon's resident set falls to the mapping plus the delta.
fn run_evictor(index: Arc<IndexManager>, config: Arc<SharedConfig>) {
    loop {
        let idle = config.evict_idle_secs();
        if idle == 0 {
            // Eviction is disabled; just idle without spinning.
            std::thread::sleep(Duration::from_secs(30));
            continue;
        }
        // Sleep until the idle deadline would actually be reached (capped at
        // 30 s so a runtime `evict_idle_secs` change is picked up promptly),
        // so eviction happens within ~one poll of the configured period rather
        // than up to two poll intervals late.
        let elapsed = index.idle_secs(idle);
        let remaining = idle.saturating_sub(elapsed).max(1);
        std::thread::sleep(Duration::from_secs(remaining.min(30)));
        if index.evict_if_idle(idle) {
            info!(idle_secs = idle, "index evicted (idle)");
            trim_heap();
        } else if !index.is_evicted() && index.idle_secs(idle) >= idle {
            // The idle deadline passed but the eviction failed (for example the
            // snapshot path is not writable). Back off instead of retrying every
            // second, which would spin the evictor and spam the log.
            warn!(idle_secs = idle, "index eviction failed; retrying in 30 s");
            std::thread::sleep(Duration::from_secs(30));
        }
    }
}

fn run_snapshot(index: Arc<IndexManager>, config: Arc<SharedConfig>, path: PathBuf) {
    loop {
        let interval = config.snapshot_interval();
        if interval == 0 {
            std::thread::sleep(Duration::from_secs(5));
            continue;
        }
        std::thread::sleep(Duration::from_secs(interval));
        // When evicted with no pending delta, the on-disk snapshot is already
        // current (eviction wrote it), so there is nothing to persist.
        if index.is_evicted() && !index.has_pending_delta() {
            continue;
        }
        // Encode under SNAPSHOT_LOCK (snapshot lock before the state lock, as
        // `evict()` does), but release it before publishing. The state write
        // lock is held only for the compaction and encode, so a million-record
        // save does not freeze socket searches (issue 117). The compaction is
        // threshold-gated like the event path (issue 153): compacting on every
        // save rebuilt the whole arena set for a handful of tombstones, and a
        // tombstone-bearing snapshot is normal — encode skips deleted records.
        // Capture the generation with the encoded bytes: an event landing
        // between encode and write must discard these bytes rather than
        // overwrite a newer image (issue 133). `write_snapshot_if_current`
        // re-acquires the lock and re-checks immediately before the write.
        let (bytes, generation) = {
            let _guard = SNAPSHOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let ids = index.identities();
            index.with_index_mut_generation(|idx| {
                idx.compact_if_needed();
                snapshot::encode(idx, &ids)
            })
        };
        match index.write_snapshot_if_current(&bytes, generation, &path) {
            Ok(true) => {}
            Ok(false) => debug!("skipping stale snapshot save; the index changed during encode"),
            Err(e) => error!(error = %e, "snapshot save failed"),
        }
        // The encoded snapshot is a large transient buffer; return its pages.
        drop(bytes);
        trim_heap();
    }
}

/// Write end of the self-pipe used by the signal handler, or -1.
static SHUTDOWN_PIPE: AtomicI32 = AtomicI32::new(-1);

/// Async-signal-safe handler: wake the shutdown thread via the self-pipe.
extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    let fd = SHUTDOWN_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = [1u8];
        // SAFETY: `write` is async-signal-safe and `byte` is a valid 1-byte
        // buffer. The return value is intentionally ignored.
        unsafe {
            libc::write(fd, byte.as_ptr() as *const libc::c_void, 1);
        }
    }
}

/// Install a SIGTERM/SIGINT handler that writes a snapshot and exits cleanly.
///
/// A self-pipe is used: the signal handler (which must be async-signal-safe)
/// only writes a byte, and a dedicated thread performs the snapshot write. The
/// handler is installed process-wide; it does not block the signals.
fn install_shutdown_handler(
    index: Arc<IndexManager>,
    config: Arc<SharedConfig>,
    snapshot: Option<PathBuf>,
    socket: PathBuf,
) {
    // A safe connected socket pair (std has no safe `pipe(2)` here): the
    // reader end is owned by the shutdown thread, the writer fd is stored for
    // the async-signal-safe handler. The writer is leaked deliberately so the
    // fd stays valid for the daemon's lifetime; dropping it would close the
    // connection out from under the handler.
    let (mut reader, writer) = match std::os::unix::net::UnixStream::pair() {
        Ok(ends) => ends,
        Err(err) => {
            error!(error = %err, "failed to create shutdown pipe");
            return;
        }
    };
    SHUTDOWN_PIPE.store(writer.as_raw_fd(), Ordering::Relaxed);
    std::mem::forget(writer);
    let handler: extern "C" fn(libc::c_int) = handle_shutdown_signal;
    // SAFETY: `handle_shutdown_signal` is a valid signal handler.
    unsafe {
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
    }

    spawn_thread("omavry-shutdown", CONTROL_STACK, move || {
        let mut byte = [0u8; 1];
        use std::io::Read;
        loop {
            match reader.read(&mut byte) {
                Ok(1) => break,
                Ok(_) => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
        info!("shutdown signal received");
        // A3: running scans stop promptly so the shutdown snapshot is written
        // without waiting for a long traversal to finish.
        config.set_shutting_down(true);
        if let Some(path) = &snapshot {
            // A shutdown while the background startup is still building the
            // index would persist the empty warming index over a possibly good
            // snapshot; skip the write.
            if index.is_loading() {
                warn!("shutdown during startup; snapshot not written");
            } else {
                // Encode under SNAPSHOT_LOCK (snapshot lock before the state
                // lock, as `evict()` does), then release it. Capture the
                // generation inside the lock so an event between encode and
                // publication discards the stale bytes instead of hiding a
                // newer image behind a checksum-valid write (issue 133).
                // `write_snapshot_if_current` re-acquires the lock and
                // re-checks immediately before writing.
                let (bytes, generation);
                {
                    let _guard = SNAPSHOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    (bytes, generation) = index.encode_with_generation();
                }
                match index.write_snapshot_if_current(&bytes, generation, path) {
                    Ok(true) => info!(path = %path.display(), "snapshot written"),
                    Ok(false) => debug!("skipping stale shutdown snapshot; the index changed"),
                    Err(e) => error!(error = %e, "snapshot save failed"),
                }
                drop(bytes);
            }
        }
        // B9: unmount every daemon-created private mount before exiting. Each
        // unmount is bounded by per-mount retries and a lazy (`umount -l`)
        // fallback (B13); a mount that cannot be released is logged and left
        // in place rather than blocking shutdown (B14). The signal handler
        // itself stays async-signal-safe: all work happens on this thread.
        ntfs::unmount_all_private();
        // Remove the socket so a stopped daemon leaves no stale socket behind.
        // The unit no longer uses RuntimeDirectory= (systemd sets that up
        // through a bind mount, which would give the service its own mount
        // namespace and hide its NTFS mounts from the desktop), so systemd does
        // not clean the runtime directory on stop; the daemon must remove its
        // own socket. A stale socket would make clients hang or fail
        // confusingly.
        let _ = std::fs::remove_file(&socket);
        std::process::exit(0);
    });
}

/// Serve one client connection: one request per line, one response per line.
///
/// When `profile` is set, each search logs a stage-by-stage timing breakdown to
/// stderr (see `OMAVRYTHING_PROFILE`).
fn serve(
    stream: UnixStream,
    index: Arc<IndexManager>,
    profile: bool,
    cred: peer::PeerCred,
    allowed_gid: Option<libc::gid_t>,
) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    // The write timeout applies to the socket itself, so it also covers the
    // `try_clone`d read half; a stalled reader cannot wedge the reply write.
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let read_half = match stream.try_clone() {
        Ok(clone) => clone,
        Err(_) => return,
    };
    let mut writer = stream;
    let mut reader = BufReader::new(read_half);
    // The accept loop already authorized this peer; `last_authz` starts there
    // so a burst of requests right after connect pays no re-check.
    let mut last_authz = Instant::now();

    loop {
        let line = match read_line_bounded(
            &mut reader,
            omavrything_core::protocol::MAX_LINE_BYTES,
            READ_TIMEOUT,
        ) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }

        // Issue #200: re-evaluate group/ACL authorization on a timer, not
        // once per connection. A peer revoked while connected is answered
        // with an error and dropped instead of being served by momentum; a
        // peer still allowed keeps serving. Root and the daemon's own uid
        // short-circuit in `peer_allowed`, so the common dedicated-service
        // case pays no NSS cost here.
        if last_authz.elapsed() >= REAUTHZ_INTERVAL {
            last_authz = Instant::now();
            if !peer::peer_allowed(&cred, allowed_gid) {
                warn!(
                    uid = cred.uid,
                    gid = cred.gid,
                    pid = cred.pid,
                    "revoking established connection: peer no longer authorized"
                );
                let _ = write_response(
                    &mut writer,
                    &Response::error("peer authorization revoked; reconnect"),
                );
                break;
            }
        }

        let request = match parse_request(line.as_bytes()) {
            Ok(request) => request,
            Err(err) => {
                // A failed error-reply write (e.g. a write timeout because the
                // client stopped reading) means the connection is wedged:
                // drop it and release the slot instead of continuing to serve
                // a client that can never receive replies.
                if write_response(&mut writer, &Response::error(err)).is_err() {
                    break;
                }
                continue;
            }
        };

        let response = match request.method {
            Method::Search => {
                let started = Instant::now();
                let limit = request.effective_limit();
                let offset = request.effective_offset();
                let (outcome, loading) = index.search(&request.q, limit, offset);
                // An evicted index reports `loading` and is materialized in the
                // background, so the client shows a reloading state and the next
                // query is served from the owned index at full speed.
                if loading {
                    index.ensure_resident();
                }
                if profile {
                    debug!(query = %request.q, hits = outcome.hits.len(), "search");
                }
                let results: Vec<ResultItem> = outcome
                    .hits
                    .iter()
                    .map(|hit| ResultItem {
                        name: hit.name.clone(),
                        path: hit.path.clone(),
                        size: hit.size,
                        mtime: hit.mtime,
                        is_dir: hit.is_dir,
                    })
                    .collect();
                Response {
                    results,
                    total: outcome.total,
                    took_ms: started.elapsed().as_millis() as u64,
                    error: None,
                    state: if loading {
                        Some(IndexState::Loading)
                    } else {
                        None
                    },
                }
            }
        };

        if write_response(&mut writer, &response).is_err() {
            break;
        }
    }
}

/// Serialize and write one response line.
fn write_response(writer: &mut UnixStream, response: &Response) -> io::Result<()> {
    let json = serde_json::to_string(response).map_err(io::Error::other)?;
    writeln!(writer, "{json}")
}

/// Read one newline-terminated line, up to `max` bytes. Returns `Ok(None)` at
/// EOF. A line longer than `max`, or a request that takes longer than
/// `deadline` in total, is an error, so the connection is dropped rather than
/// buffering unbounded input or letting a slow client hold a slot.
fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    max: usize,
    deadline: Duration,
) -> io::Result<Option<String>> {
    let start = Instant::now();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        if start.elapsed() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "request deadline exceeded",
            ));
        }
        let mut byte = [0u8; 1];
        match reader.read(&mut byte) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                break;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= max {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
                }
                buf.push(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// Log the index's used and resident (capacity) memory, so the benchmark can
/// attribute the gap between the accounting and RSS (rc7).
fn log_memory(index: &Index, phase: &str) {
    let b = index.memory_breakdown();
    info!(
        phase,
        entries = index.len(),
        memory_bytes = index.memory_bytes(),
        capacity_bytes = index.capacity_bytes(),
        records_len = b.records_len,
        records_cap = b.records_cap,
        paths_len = b.paths_len,
        paths_cap = b.paths_cap,
        map_len = b.map_len,
        map_cap_bytes = b.map_cap_bytes,
        candidate_bytes = b.candidate_bytes,
        candidate_capacity_bytes = b.candidate_capacity_bytes,
        "index memory"
    );
}

/// Ask the allocator to return freed heap pages to the OS.
///
/// A rescan allocates large transient buffers (the walked entry list) and, on
/// glibc, the freed pages are otherwise retained in the process's arenas, so RSS
/// stays at the peak long after the buffers are dropped. This is a best-effort
/// hint and a no-op on non-glibc targets.
fn trim_heap() {
    // Best-effort hint; a no-op on non-glibc targets.
    let _ = omavrything_core::sys::malloc_trim();
}

/// Constrain the glibc allocator so freed scan buffers are returned to the OS.
///
/// By default glibc creates one arena per thread, and `malloc_trim` only
/// reliably releases the main arena, so the scan's transient allocations (made
/// on rayon worker threads) can stay resident. Forcing a single arena makes
/// [`trim_heap`] effective. A no-op on non-glibc targets.
fn tune_allocator() {
    use omavrything_core::sys::mallopt;
    // One arena instead of one per thread, so a trim reaches everything.
    let _ = mallopt(libc::M_ARENA_MAX, 1);
    // Make large transient buffers (the scan's walk buffer, the candidate
    // build's staging maps, the encoded snapshot) use mmap, so they are
    // returned to the OS on free without waiting for a trim (rc6 RSS spike).
    let _ = mallopt(libc::M_MMAP_THRESHOLD, 64 * 1024);
    // Trim the heap top more eagerly when a large block is freed.
    let _ = mallopt(libc::M_TRIM_THRESHOLD, 64 * 1024);
}

/// Stack size for the daemon's long-lived control threads. The default 8 MiB is
/// virtual and mostly untouched, but an explicit smaller size keeps the resident
/// stack pages bounded (rc6 RSS spike).
pub(crate) const CONTROL_STACK: usize = 1 << 20;
/// Stack size for a per-connection thread.
const CONNECTION_STACK: usize = 512 << 10;

/// Releases the connection slot when the connection thread's body exits,
/// including via a panic unwind. Drop-guard style, since `scopeguard` is not a
/// workspace dependency.
struct SlotGuard<'a> {
    active: &'a AtomicUsize,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Bound the rayon global pool used by the scan and the parallel search.
///
/// The scan is I/O-bound and scales only ~1.4x from one to sixteen cores (F8),
/// so a small pool keeps the throughput while cutting the resident thread
/// stacks. Override with `OMAVRYTHING_SCAN_THREADS`; the default is
/// `min(online CPUs, 4)`.
fn tune_scan_pool() {
    let threads = std::env::var("OMAVRYTHING_SCAN_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            // `available_parallelism` respects the cgroup CPU quota, and a
            // tight quota collapses it to 1: the packaged unit shipped
            // `CPUQuota=50%`, which alone made every parallel candidate scan
            // run single-threaded (~4x slower cold search; 267 ms -> 98 ms
            // when the quota was lifted, measured). The scan is I/O-bound, so
            // a quota should throttle aggregate CPU, not pool width — size
            // the pool from the quota-blind online-CPU count instead
            // (issue 152), falling back to `available_parallelism` when that
            // is unavailable.
            let quota_aware = std::thread::available_parallelism().map_or(4, |n| n.get());
            omavrything_core::sys::online_cpus()
                .unwrap_or(quota_aware)
                .clamp(1, 4)
        });
    if !omavrything_core::tune_scan_pool(threads) {
        debug!("scan pool already built; OMAVRYTHING_SCAN_THREADS ignored");
    }
}

/// The resolved daemon configuration: command-line flags override the state
/// config, which overrides the base config file, which overrides the built-in
/// defaults.
struct Args {
    roots: Vec<PathBuf>,
    auto: bool,
    excludes: Vec<String>,
    socket: PathBuf,
    watch: bool,
    scan_interval: u64,
    snapshot: Option<PathBuf>,
    snapshot_interval: u64,
    evict_idle_secs: u64,
    dbus: bool,
    ntfs: bool,
    /// NTFS UUIDs whose pre-existing writable mount automatic discovery may
    /// remount read-only (empty: never remount during discovery).
    ntfs_remount_readonly: Vec<String>,
    metadata: bool,
    log_level: LogLevel,
    background_opacity: f64,
    /// Whether the n-gram candidate index is built (F10).
    candidate_index: bool,
    /// Whether repeated queries are served from the memoization cache (F7).
    query_cache: bool,
    /// The persisted runtime overrides, carried for `SetConfig` persistence.
    state: FileConfig,
    /// Where to persist `state`; `None` disables persistence.
    state_path: Option<PathBuf>,
}

/// Raw command-line options. `None` means "not specified on the command line",
/// so the config file (or the built-in default) can supply the value.
#[derive(Default)]
struct RawArgs {
    roots: Vec<PathBuf>,
    auto: bool,
    excludes: Vec<String>,
    socket: Option<PathBuf>,
    watch: Option<bool>,
    scan_interval: Option<u64>,
    snapshot: Option<PathBuf>,
    no_snapshot: bool,
    snapshot_interval: Option<u64>,
    evict_idle_secs: Option<u64>,
    dbus: Option<bool>,
    ntfs: Option<bool>,
    no_metadata: bool,
    config: Option<PathBuf>,
    state_config: Option<PathBuf>,
    no_config: bool,
    log_level: Option<String>,
    candidate_index: Option<bool>,
    no_query_cache: bool,
}

impl Args {
    /// Parse the command line, load the base and state configs, and merge them.
    fn parse() -> Result<Self, String> {
        let raw = RawArgs::parse()?;
        let base = load_file_config(&raw)?;
        let state_path = resolve_state_path(&raw);
        let state = load_state_config(&state_path)?;
        Self::resolve(raw, base, state, state_path)
    }

    /// Merge the command line over the state config over the base config over
    /// the defaults.
    fn resolve(
        raw: RawArgs,
        base: FileConfig,
        state: FileConfig,
        state_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        let log_level = match &raw.log_level {
            Some(level) => level.parse::<LogLevel>()?,
            None => state
                .log_level()
                .or_else(|| base.log_level())
                .unwrap_or_default(),
        };

        let auto = raw.auto || state.auto.or(base.auto).unwrap_or(false);
        let roots = if !raw.roots.is_empty() {
            raw.roots
        } else {
            state.roots.clone().or(base.roots).unwrap_or_default()
        };

        // Command-line excludes extend the state/base excludes.
        let mut excludes = state.excludes.clone().or(base.excludes).unwrap_or_default();
        excludes.extend(raw.excludes);

        let socket = raw
            .socket
            .or(state.socket.clone())
            .or(base.socket)
            .unwrap_or_else(default_socket_path);

        let no_snapshot = raw.no_snapshot
            || state.no_snapshot.unwrap_or(false)
            || base.no_snapshot.unwrap_or(false);
        let snapshot = if no_snapshot {
            None
        } else {
            raw.snapshot
                .or(state.snapshot.clone())
                .or(base.snapshot)
                .or_else(|| Some(default_snapshot_path()))
        };

        let scan_interval = raw
            .scan_interval
            .or(state.scan_interval)
            .or(base.scan_interval)
            .unwrap_or(900);
        let snapshot_interval = raw
            .snapshot_interval
            .or(state.snapshot_interval)
            .or(base.snapshot_interval)
            .unwrap_or(DEFAULT_SNAPSHOT_INTERVAL);
        let evict_idle_secs = raw
            .evict_idle_secs
            .or(state.evict_idle_secs)
            .or(base.evict_idle_secs)
            .unwrap_or(EVICT_IDLE_SECS);
        let watch = raw.watch.or(state.watch).or(base.watch).unwrap_or(true);
        let dbus = raw.dbus.or(state.dbus).or(base.dbus).unwrap_or(true);
        let ntfs = raw.ntfs.or(state.ntfs).or(base.ntfs).unwrap_or(true);
        let ntfs_remount_readonly = state
            .ntfs_remount_readonly
            .clone()
            .or(base.ntfs_remount_readonly)
            .unwrap_or_default();
        let metadata = if raw.no_metadata {
            false
        } else {
            state.metadata.or(base.metadata).unwrap_or(true)
        };
        let background_opacity = state
            .background_opacity
            .or(base.background_opacity)
            .unwrap_or(0.75);
        let candidate_index = raw
            .candidate_index
            .or(state.candidate_index)
            .or(base.candidate_index)
            .unwrap_or(true);
        let query_cache = !raw.no_query_cache;

        Ok(Self {
            roots,
            auto,
            excludes,
            socket,
            watch,
            scan_interval,
            snapshot,
            snapshot_interval,
            evict_idle_secs,
            dbus,
            ntfs,
            ntfs_remount_readonly,
            metadata,
            log_level,
            background_opacity,
            candidate_index,
            query_cache,
            state,
            state_path,
        })
    }

    /// Build the scan configuration. `--auto` discovers roots from the mount
    /// table; explicit roots take precedence; otherwise `$HOME` is indexed (a
    /// development convenience).
    fn scan_config(&self) -> ScanConfig {
        let roots = if self.auto {
            Vec::new()
        } else if self.roots.is_empty() {
            vec![
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/")),
            ]
        } else {
            self.roots.clone()
        };
        ScanConfig {
            roots,
            excludes: self.excludes.clone(),
            skip_pseudo: true,
            metadata: self.metadata,
            allow_removable: false,
        }
    }
}

impl RawArgs {
    fn parse() -> Result<Self, String> {
        let mut raw = RawArgs::default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--root" => {
                    if let Some(value) = args.next() {
                        raw.roots.push(PathBuf::from(value));
                    }
                }
                "--auto" => raw.auto = true,
                "--exclude" => {
                    if let Some(value) = args.next() {
                        raw.excludes.push(value);
                    }
                }
                "--socket" => {
                    if let Some(value) = args.next() {
                        raw.socket = Some(PathBuf::from(value));
                    }
                }
                "--no-watch" => raw.watch = Some(false),
                "--scan-interval" => {
                    if let Some(value) = args.next() {
                        raw.scan_interval = Some(
                            value
                                .parse()
                                .map_err(|_| format!("invalid --scan-interval: {value}"))?,
                        );
                    }
                }
                "--snapshot" => {
                    if let Some(value) = args.next() {
                        raw.snapshot = Some(PathBuf::from(value));
                    }
                }
                "--no-snapshot" => raw.no_snapshot = true,
                "--snapshot-interval" => {
                    if let Some(value) = args.next() {
                        raw.snapshot_interval = Some(
                            value
                                .parse()
                                .map_err(|_| format!("invalid --snapshot-interval: {value}"))?,
                        );
                    }
                }
                "--evict-idle-secs" => {
                    if let Some(value) = args.next() {
                        raw.evict_idle_secs = Some(
                            value
                                .parse()
                                .map_err(|_| format!("invalid --evict-idle-secs: {value}"))?,
                        );
                    }
                }
                "--no-dbus" => raw.dbus = Some(false),
                "--no-ntfs" => raw.ntfs = Some(false),
                "--no-metadata" => raw.no_metadata = true,
                "--config" => {
                    if let Some(value) = args.next() {
                        raw.config = Some(PathBuf::from(value));
                    }
                }
                "--state-config" => {
                    if let Some(value) = args.next() {
                        raw.state_config = Some(PathBuf::from(value));
                    }
                }
                "--no-config" => raw.no_config = true,
                "--no-candidate-index" => raw.candidate_index = Some(false),
                "--no-query-cache" => raw.no_query_cache = true,
                "--log-level" => {
                    if let Some(value) = args.next() {
                        raw.log_level = Some(value);
                    }
                }
                "-V" | "--version" => {
                    println!("omavrythingd {VERSION}");
                    std::process::exit(0);
                }
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => {
                    eprintln!("unknown argument: {other}");
                    print_help();
                    std::process::exit(2);
                }
            }
        }
        Ok(raw)
    }
}

/// Load the base configuration file: the `--config` path when given, otherwise
/// the default path when it exists. `--no-config` skips loading entirely.
fn load_file_config(raw: &RawArgs) -> Result<FileConfig, String> {
    if raw.no_config {
        return Ok(FileConfig::default());
    }
    match &raw.config {
        Some(path) => FileConfig::load(path),
        None => {
            let path = Path::new(DEFAULT_CONFIG_PATH);
            if path.exists() {
                FileConfig::load(path)
            } else {
                Ok(FileConfig::default())
            }
        }
    }
}

/// The state config path: `--state-config` when given, otherwise the default.
/// `--no-config` disables persistence.
fn resolve_state_path(raw: &RawArgs) -> Option<PathBuf> {
    if raw.no_config {
        return None;
    }
    Some(
        raw.state_config
            .clone()
            .unwrap_or_else(default_state_config_path),
    )
}

/// Load the state config, or an empty one when it does not exist.
fn load_state_config(path: &Option<PathBuf>) -> Result<FileConfig, String> {
    match path {
        Some(p) if p.exists() => FileConfig::load(p),
        _ => Ok(FileConfig::default()),
    }
}

/// The default socket path: `/run/omavrything` for the root system service,
/// the per-user runtime directory otherwise.
fn default_socket_path() -> PathBuf {
    if omavrything_core::sys::current_uid() == 0 {
        PathBuf::from("/run/omavrything/omavrything.sock")
    } else {
        match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) => PathBuf::from(dir).join("omavrything.sock"),
            None => PathBuf::from("/tmp/omavrything.sock"),
        }
    }
}

/// The default snapshot path: `/var/lib` for the root system service, the XDG
/// state directory for a user-run daemon.
fn default_snapshot_path() -> PathBuf {
    if omavrything_core::sys::current_uid() == 0 {
        PathBuf::from("/var/lib/omavrything/index.snapshot")
    } else {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join("omavrything/index.snapshot")
    }
}

/// The default state config path: `/var/lib` for the root system service, the
/// XDG state directory for a user-run daemon.
fn default_state_config_path() -> PathBuf {
    if omavrything_core::sys::current_uid() == 0 {
        PathBuf::from("/var/lib/omavrything/config.toml")
    } else {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join("omavrything/config.toml")
    }
}

fn print_help() {
    println!(
        "omavrythingd {VERSION}\n\
         \n\
         Usage: omavrythingd [--config <path>] [--root <dir>]... [--auto] [--exclude <glob>]...\n\
         \x20                  [--no-watch] [--scan-interval <secs>] [--socket <path>]\n\
         \x20                  [--snapshot <path>] [--no-snapshot] [--snapshot-interval <secs>]\n\
         \x20                  [--evict-idle-secs <secs>]\n\
         \x20                  [--no-dbus] [--no-ntfs] [--no-metadata] [--log-level <level>]\n\
         \x20                  [--no-candidate-index] [--no-query-cache]\n\
         \n\
         Options:\n\
           --config <path>       Configuration file (default: {DEFAULT_CONFIG_PATH})\n\
           --no-config           Ignore the configuration file\n\
           --root <dir>          Directory to index (repeatable; default: $HOME)\n\
           --auto                Discover roots from the mount table (skip pseudo-fs)\n\
           --exclude <glob>      Exclude glob, e.g. '**/.git/**' (repeatable)\n\
           --no-watch            Disable inotify live updates\n\
           --scan-interval <s>   Idle-gated rescan interval in seconds (0 disables; default 900)\n\
           --socket <path>       Unix socket path (default: /run/omavrything/omavrything.sock as root,\n\
         \x20                       else $XDG_RUNTIME_DIR/omavrything.sock)\n\
           --snapshot <path>     Snapshot path (default: /var/lib/omavrything/index.snapshot as root,\n\
         \x20                       else $XDG_STATE_HOME/omavrything/index.snapshot)\n\
           --state-config <path> Runtime state config written by SetConfig\n\
         \x20                       (default: /var/lib/omavrything/config.toml as root,\n\
         \x20                       else $XDG_STATE_HOME/omavrything/config.toml)\n\
           --no-snapshot         Disable snapshot persistence\n\
           --snapshot-interval <s>  Snapshot write interval in seconds (0 disables; default 300)\n\
           --evict-idle-secs <s> Idle period before the index is evicted to its\n\
          \x20                       snapshot image in seconds (0 disables; default 0)\n\
           --no-dbus             Disable the D-Bus control interface\n\
           --no-ntfs             Disable NTFS partition detection and indexing\n\
           --no-metadata         Skip per-file size/mtime stats (names-only; faster scan)\n\
           --no-candidate-index  Disable the n-gram candidate index (linear scan; bounds memory)\n\
           --no-query-cache      Disable the query-result memoization cache (cold-path measurement)\n\
           --log-level <level>   Log level: error, warn, info, debug, trace (default: error)\n\
           -V, --version         Show the version\n\
           -h, --help            Show this help"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_device_path_entry_never_yields_a_uuid() {
        // Marketplace finding (2026-12-04): a remembered entry authorizes a
        // mount only through the stable filesystem UUID. A device path —
        // legacy state or an unknown prefix — must not resolve to anything,
        // or a different UUID-less drive reusing the name would inherit the
        // saved authorization.
        assert_eq!(remembered_volume_uuid("uuid=AAAA-BBBB"), Some("AAAA-BBBB"));
        assert_eq!(remembered_volume_uuid("/dev/sdb1"), None);
        assert_eq!(remembered_volume_uuid("weird=form"), None);
    }

    #[test]
    fn singleton_lock_is_exclusive() {
        let dir =
            std::env::temp_dir().join(format!("omavrything-singleton-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("omavrything.sock");

        let first = acquire_singleton(&sock).unwrap();
        assert!(acquire_singleton(&sock).is_err());
        drop(first);
        // Once released, the lock can be re-acquired.
        assert!(acquire_singleton(&sock).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_invocation_cannot_unlink_the_running_daemons_socket() {
        // Marketplace finding (2026-12-04): removing the socket node before
        // the singleton lock let a second daemon invocation unlink the live
        // socket of a running daemon and then exit on lock contention,
        // leaving the running daemon unreachable. The new order checks the
        // location, fails to acquire the lock, and must leave the running
        // daemon's socket in place; only under the lock does
        // `remove_stale_socket` remove it.
        let dir =
            std::env::temp_dir().join(format!("omavrything-sockorder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("omavrything.sock");

        // The "running" daemon: socket node present, singleton lock held.
        let running_listener = UnixListener::bind(&sock).unwrap();
        let running_lock = acquire_singleton(&sock).unwrap();
        let _ = &running_lock;

        // The second invocation's startup path, before any removal: the
        // location is acceptable and the lock is contended, but the socket
        // node must survive both.
        secure_socket_location(&sock);
        assert!(acquire_singleton(&sock).is_err());
        assert!(
            std::fs::symlink_metadata(&sock)
                .map(|m| {
                    use std::os::unix::fs::FileTypeExt;
                    m.file_type().is_socket()
                })
                .unwrap_or(false),
            "the running daemon's socket must not be unlinked before the lock"
        );

        // The running daemon exits and drops its lock; the stale socket is
        // now removed under the new invocation's lock, then rebound.
        drop(running_lock);
        drop(running_listener);
        let new_lock = acquire_singleton(&sock).unwrap();
        remove_stale_socket(&sock);
        assert!(UnixListener::bind(&sock).is_ok());
        drop(new_lock);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_planted_symlink_at_the_lock_path_is_never_written_through() {
        // Marketplace finding (2026-12-04): the lock path is predictable, and
        // `File::create` would follow a symlink planted there — as root,
        // truncating whatever it points at. The lock must refuse the node.
        let dir = std::env::temp_dir().join(format!("omavrything-lock-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"do not touch").unwrap();
        let sock = dir.join("omavrything.sock");
        std::os::unix::fs::symlink(&victim, sock.with_extension("sock.lock")).unwrap();

        let err = acquire_singleton(&sock).unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "unexpected error: {err}"
        );
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"do not touch",
            "the symlink target must be untouched"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_socket_location_check_refuses_untrusted_locations() {
        // Marketplace finding (2026-12-04): the socket path is predictable, so
        // a world-writable directory (the /tmp fallback) and a foreign-owned
        // stale node must both be refused; this daemon's own leftover socket
        // in a private directory is accepted.
        let dir = std::env::temp_dir().join(format!("omavrything-sockloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // A stale socket owned by this daemon's user, in a private directory.
        let sock = dir.join("omavrything.sock");
        std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(check_socket_location(&sock).is_ok());

        // A world-writable parent directory: refused even with no node.
        let world = dir.join("world");
        std::fs::create_dir_all(&world).unwrap();
        std::fs::set_permissions(&world, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(check_socket_location(&world.join("omavrything.sock")).is_err());

        // A non-socket node: refused.
        let plain = dir.join("plain");
        std::fs::write(&plain, b"not a socket").unwrap();
        assert!(check_socket_location(&plain).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_line_bounded_enforces_deadline() {
        let mut reader = std::io::Cursor::new(b"no newline here".to_vec());
        let err = read_line_bounded(&mut reader, 1024, Duration::ZERO).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn read_line_bounded_rejects_overlong_lines() {
        let mut reader = std::io::Cursor::new(b"aaaaaaaaaa\n".to_vec());
        let err = read_line_bounded(&mut reader, 4, Duration::from_secs(30)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_line_bounded_reads_a_line() {
        let mut reader = std::io::Cursor::new(b"hello\nworld\n".to_vec());
        let line = read_line_bounded(&mut reader, 1024, Duration::from_secs(30))
            .unwrap()
            .unwrap();
        assert_eq!(line, "hello");
    }

    #[test]
    fn contain_panic_turns_a_panic_into_an_error() {
        assert_eq!(contain_panic(|| 7), Ok(7));
        assert!(contain_panic(|| panic!("malformed volume")).is_err());
    }

    #[test]
    fn a_panicking_connection_still_releases_its_slot() {
        // Issue #107: the spawn body wraps `serve` in `contain_panic` behind a
        // `SlotGuard`; even if the unwind escaped the guard would drop, so the
        // slot is released either way. Simulate the body's exact shape.
        let active = Arc::new(AtomicUsize::new(1));
        let handle = {
            let active = Arc::clone(&active);
            std::thread::spawn(move || {
                let _guard = SlotGuard { active: &active };
                let _ = contain_panic(|| panic!("malformed volume"));
            })
        };
        handle.join().ok();
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn watches_roots_added_after_the_watcher_starts() {
        let base =
            std::env::temp_dir().join(format!("omavrything-late-root-{}", std::process::id()));
        let late = std::env::temp_dir().join(format!(
            "omavrything-late-root-added-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&late);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(late.join("nested")).unwrap();

        let mut initial = Index::new();
        initial.add_root(&base, omavrything_core::index::FsKind::Other);
        let index = Arc::new(IndexManager::new(initial, Vec::new(), None));

        let mut watcher = Watcher::new().unwrap();
        let mut known = HashSet::new();
        watch_new_roots(&mut watcher, &index, &mut known);
        assert_eq!(watcher.watch_count(), 1);

        // A volume mounted after the watcher started adds a new root.
        index.with_index_mut(|idx| idx.add_root(&late, omavrything_core::index::FsKind::Other));
        watch_new_roots(&mut watcher, &index, &mut known);
        assert_eq!(
            watcher.watch_count(),
            3,
            "the late root and its nested directory must be watched"
        );

        let file = late.join("nested").join("late.txt");
        std::fs::write(&file, b"x").unwrap();
        let mut buffer = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut created = false;
        while Instant::now() < deadline && !created {
            let events = watcher
                .read_events(&mut buffer, Duration::from_millis(100))
                .unwrap();
            created = events
                .iter()
                .any(|e| matches!(e, FsEvent::Created(p) if p == &file));
        }
        assert!(
            created,
            "a file created under the late root must produce a Created event"
        );

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&late);
    }

    #[test]
    fn created_symlinked_directory_is_not_watched() {
        let base =
            std::env::temp_dir().join(format!("omavrything-created-link-{}", std::process::id()));
        let target = std::env::temp_dir().join(format!(
            "omavrything-created-link-target-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&target);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(target.join("nested")).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watch_created_dir(&mut watcher, &link);
        assert_eq!(
            watcher.watch_count(),
            0,
            "a created symlink to a directory must not be watched"
        );

        // A real directory is still watched, and its subtree with it.
        let real = base.join("real");
        std::fs::create_dir_all(real.join("nested")).unwrap();
        watch_created_dir(&mut watcher, &real);
        assert_eq!(watcher.watch_count(), 2);

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&target);
    }
}
