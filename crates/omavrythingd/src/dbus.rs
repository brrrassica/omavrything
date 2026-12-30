//! D-Bus control interface (`tech.alatcerdas.omavrything.Manager`).
//!
//! The search hot path stays on the Unix socket; this interface carries control
//! and status. It is served on the system bus and gated by the bus policy and
//! the `tech.alatcerdas.omavrything.control` polkit action.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use omavrything_core::scan::{ScanCancel, ScanConfig, apply_rescan, plan_rescan_cancellable};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{error, info, warn};
use zbus::interface;
use zbus::object_server::SignalEmitter;

use crate::config::SharedConfig;
use crate::manager::IndexManager;
use crate::ntfs::{self, NtfsPolicy};
use crate::peer;
use crate::polkit;
use crate::volumes;

/// The well-known bus name.
pub const SERVICE_NAME: &str = "tech.alatcerdas.omavrything";
/// The object path the manager is registered at.
pub const OBJECT_PATH: &str = "/tech/alatcerdas/omavrything";

/// An index event forwarded to the D-Bus signal task.
#[derive(Debug, Clone)]
pub enum IndexEvent {
    /// The index changed; carries the new live entry count.
    Changed { entries: u64 },
    /// A scan is in progress. `errors` is the traversal failure count (A2).
    ScanProgress {
        phase: String,
        entries: u64,
        errors: u64,
    },
}

/// Typed errors for the scan methods (issue #199).
///
/// The supersession outcome used to travel as `fdo::Error::Failed` with its
/// reason inside the message, matched with `contains("superseded")` — a
/// reworded message would silently break the MountVolume retry. These
/// variants cross the wire as stable error names
/// (`tech.alatcerdas.omavrything.<Variant>`), so both the daemon's own
/// MountVolume retry and any D-Bus client can match them structurally.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "tech.alatcerdas.omavrything")]
enum ScanError {
    /// A newer scan superseded this one; retry once the newer walk ends.
    Superseded,
    /// The daemon is shutting down; do not retry.
    ShuttingDown,
    /// The requested root is not an indexed root.
    UnknownRoot(String),
    /// The scan walk failed inside the blocking task.
    Panicked(String),
    /// Everything else (polkit denial, internal failures), passed through
    /// with its own error name.
    #[zbus(error)]
    ZBus(zbus::Error),
}

/// The `tech.alatcerdas.omavrything.Manager` interface.
pub struct Manager {
    index: Arc<IndexManager>,
    config: Arc<SharedConfig>,
    started: Instant,
    events: UnboundedSender<IndexEvent>,
    policy: Arc<Mutex<NtfsPolicy>>,
}

impl Manager {
    pub fn new(
        index: Arc<IndexManager>,
        config: Arc<SharedConfig>,
        started: Instant,
        events: UnboundedSender<IndexEvent>,
        policy: Arc<Mutex<NtfsPolicy>>,
    ) -> Self {
        Self {
            index,
            config,
            started,
            events,
            policy,
        }
    }
}

/// Reset the `STARTUP_RUNNING` flag when the NTFS startup thread ends, whether
/// it finished, returned early, or panicked (a leaked flag would permanently
/// disable the pass; the hotplug monitor's `RUNNING` never resets because that
/// thread is meant to run forever).
struct ResetStartupFlag;

impl Drop for ResetStartupFlag {
    fn drop(&mut self) {
        NTFS_STARTUP_RUNNING.store(false, Ordering::SeqCst);
    }
}

/// Only one NTFS startup pass may run at a time, however often the setting is
/// toggled (see `set_config`).
static NTFS_STARTUP_RUNNING: AtomicBool = AtomicBool::new(false);

#[interface(name = "tech.alatcerdas.omavrything.Manager")]
impl Manager {
    /// Daemon status: version, entries, roots, memory, scan state, uptime.
    async fn get_status(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> HashMap<String, String> {
        let mut map = HashMap::new();
        map.insert("version".into(), omavrything_core::VERSION.into());
        map.insert("entries".into(), self.index.len().to_string());
        map.insert("roots".into(), self.index.roots().len().to_string());
        map.insert("memory_bytes".into(), self.index.memory_bytes().to_string());
        // rc7: the resident (capacity) figure, so the benchmark can attribute the
        // gap between the index accounting and RSS to reclaimable slack.
        map.insert(
            "memory_capacity_bytes".into(),
            self.index.capacity_bytes().to_string(),
        );
        let b = self.index.memory_breakdown();
        map.insert("records_len".into(), b.records_len.to_string());
        map.insert("records_cap".into(), b.records_cap.to_string());
        map.insert("paths_len".into(), b.paths_len.to_string());
        map.insert("paths_cap".into(), b.paths_cap.to_string());
        map.insert("map_len".into(), b.map_len.to_string());
        map.insert("map_cap_bytes".into(), b.map_cap_bytes.to_string());
        map.insert("candidate_bytes".into(), b.candidate_bytes.to_string());
        map.insert(
            "candidate_capacity_bytes".into(),
            b.candidate_capacity_bytes.to_string(),
        );
        // Per-component candidate-index breakdown (F11).
        map.insert("candidate_lower".into(), b.candidate.lower.to_string());
        map.insert("candidate_off".into(), b.candidate.off.to_string());
        map.insert("candidate_len".into(), b.candidate.len.to_string());
        map.insert("candidate_parent".into(), b.candidate.parent.to_string());
        map.insert(
            "candidate_postings".into(),
            b.candidate.postings.to_string(),
        );
        map.insert("candidate_map".into(), b.candidate.map.to_string());
        map.insert("candidate_subtree".into(), b.candidate.subtree.to_string());
        map.insert("candidate_stop".into(), b.candidate.stop.to_string());
        // rc7: per-component capacity, so the slack in each arena is visible.
        map.insert(
            "candidate_lower_cap".into(),
            b.candidate.lower_cap.to_string(),
        );
        map.insert("candidate_off_cap".into(), b.candidate.off_cap.to_string());
        map.insert("candidate_len_cap".into(), b.candidate.len_cap.to_string());
        map.insert(
            "candidate_parent_cap".into(),
            b.candidate.parent_cap.to_string(),
        );
        map.insert(
            "candidate_postings_cap".into(),
            b.candidate.postings_cap.to_string(),
        );
        map.insert("candidate_map_cap".into(), b.candidate.map_cap.to_string());
        map.insert(
            "candidate_subtree_cap".into(),
            b.candidate.subtree_cap.to_string(),
        );
        map.insert(
            "candidate_stop_cap".into(),
            b.candidate.stop_cap.to_string(),
        );
        map.insert(
            "candidate_stack_cap".into(),
            b.candidate.stack_cap.to_string(),
        );
        map.insert("scanning".into(), self.config.scanning().to_string());
        // A2: the last scan's traversal failures, with a bounded path sample.
        let (scan_errors, scan_error_paths) = self.config.last_scan_errors();
        map.insert("scan_errors".into(), scan_errors.to_string());
        // The sample can name directories inside indexed private subtrees, and
        // the system-bus policy lets every local user call GetStatus. Reveal it
        // only to callers that may use the search socket (root, the daemon's own
        // uid, or a member of the socket group); everyone else gets the count.
        let paths = if may_read_private_state(&header, connection).await {
            scan_error_paths.join(";")
        } else {
            String::new()
        };
        map.insert("scan_error_paths".into(), paths);
        // A5: how many subtrees could not be watched (watch-limit exhaustion).
        map.insert(
            "unwatched_dirs".into(),
            self.config.unwatched().len().to_string(),
        );
        map.insert(
            "uptime_secs".into(),
            self.started.elapsed().as_secs().to_string(),
        );
        map
    }

    /// Rescan all roots (empty `root`) or a single root; returns entries added.
    ///
    /// The error is the typed [`ScanError`]: a superseded rescan reaches the
    /// client as `tech.alatcerdas.omavrything.Superseded`, not as a generic
    /// `Failed` whose message would have to be string-matched.
    async fn rescan(
        &self,
        root: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<u64, ScanError> {
        authorize(&header, connection, polkit::ACTION)
            .await
            .map_err(zbus::Error::from)
            .map_err(ScanError::from)?;
        run_rescan(
            Arc::clone(&self.index),
            Arc::clone(&self.config),
            self.events.clone(),
            &root,
        )
        .await
    }

    /// The current configuration.
    ///
    /// The map names the indexed roots, the exclusion patterns, the snapshot
    /// path, and the remembered volumes (marketplace finding, 2026-12-04), so
    /// it is gated like the `GetStatus` path sample: root, the daemon's own
    /// uid, or a member of the search group.
    async fn get_config(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<HashMap<String, String>> {
        if !may_read_private_state(&header, connection).await {
            return Err(zbus::fdo::Error::AccessDenied(
                "the configuration is restricted to the search group".into(),
            ));
        }
        Ok(self.config.as_map())
    }

    /// Set a configuration value.
    async fn set_config(
        &self,
        key: String,
        value: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        // Cosmetic keys (the scratchpad opacity) use the ungated-for-active-users
        // `set-config` action; every other key keeps the privileged `control`
        // action, so changing the UI does not also grant MountNtfs.
        let action = if polkit::is_cosmetic_key(&key) {
            polkit::CONFIG_ACTION
        } else {
            polkit::ACTION
        };
        authorize(&header, connection, action).await?;
        // The persist inside `set` does blocking file I/O (write + fsync +
        // rename) while holding the state-save mutex (issue 191). The async
        // runtime has few workers shared with every other method, so run the
        // set on the blocking pool: a slow fsync must not stall unrelated
        // D-Bus calls.
        let config = Arc::clone(&self.config);
        let cfg_key = key.clone();
        let cfg_value = value.clone();
        tokio::task::spawn_blocking(move || config.set(&cfg_key, &cfg_value))
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::InvalidArgs)?;
        // Changing the excludes changes what should be indexed; reconcile now so
        // newly excluded paths stop being served without waiting for the next
        // scheduled rescan.
        if key == "excludes" {
            if let Err(err) = run_rescan(
                Arc::clone(&self.index),
                Arc::clone(&self.config),
                self.events.clone(),
                "",
            )
            .await
            {
                // The excludes ARE persisted; only the reconcile walk failed.
                // Say so loudly instead of silently serving the old coverage
                // until the next scheduled rescan (mirrors the mount path).
                warn!(error = %err, "excludes changed but the reconcile rescan failed; the next scheduled rescan will apply them");
            }
        }
        // Enabling NTFS detection indexes any partitions that are already
        // present; disabling it only records the preference (nothing is
        // unmounted).
        if key == "ntfs" && self.config.ntfs() {
            // The startup pass enumerates every partition and runs an unbounded
            // MFT enumeration per volume, so it must never stack: a burst of
            // toggles starts at most one pass (the same RUNNING pattern as the
            // hotplug monitor; marketplace finding, 2026-12-04). A toggle while
            // a pass runs is a no-op — the running pass already sees the
            // enabled preference through the shared config.
            if NTFS_STARTUP_RUNNING.swap(true, Ordering::SeqCst) {
                return Ok(());
            }
            // The ownership state file is a disk read: keep it off the bus
            // executor (issue-191 discipline).
            let ownership_path = crate::ntfs::default_ownership_path();
            let ownership = Arc::new(std::sync::Mutex::new(
                tokio::task::spawn_blocking(move || {
                    crate::ntfs::MountOwnership::load(ownership_path)
                })
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?,
            ));
            let index = Arc::clone(&self.index);
            let policy = Arc::clone(&self.policy);
            let config = Arc::clone(&self.config);
            crate::spawn_thread("ntfs-startup", crate::CONTROL_STACK, move || {
                // A panic in the pass must not leave the flag set forever,
                // which would silently disable every later toggle.
                let _reset = ResetStartupFlag;
                crate::run_ntfs_startup(index, policy, config, ownership);
            });
            self.index.touch();
        }
        // F10: apply the candidate-index preference to the running index so the
        // change takes effect without a restart (disabling reclaims its memory).
        if key == "candidate_index" {
            let enabled = self.config.candidate_index();
            self.index
                .with_index_mut(|index| index.set_candidate_enabled(enabled));
            self.index.touch();
        }
        Ok(())
    }

    /// The indexed roots.
    ///
    /// Root paths are exactly what `GetConfig` publishes under `roots`, and
    /// they disclose where the index looks for private data, so this is gated
    /// by the same check (marketplace finding, 2026-12-04).
    async fn list_roots(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<Vec<String>> {
        if !may_read_private_state(&header, connection).await {
            return Err(zbus::fdo::Error::AccessDenied(
                "the indexed roots are restricted to the search group".into(),
            ));
        }
        Ok(self
            .index
            .roots()
            .iter()
            .map(|r| r.path.to_string_lossy().into_owned())
            .collect())
    }

    /// Every detected block volume with its indexing status.
    ///
    /// NTFS volumes are omitted while NTFS support is disabled, matching the
    /// detection gate. Read-only and callable by every local UID, so the
    /// underlying `blkid` probe is coalesced into one shared, cached, bounded
    /// probe (see [`volumes::admit_block_volumes`]): a local burst joins the
    /// in-flight probe or is told the daemon is busy, instead of starting one
    /// blocking job and one child per call. Crucially, admission (cache hit,
    /// join, or busy) is decided by [`volumes::admit_block_volumes`] **before**
    /// any blocking task is submitted, so a request burst can queue at most
    /// one runner plus a bounded number of waiter tasks --
    /// never one blocking job per call (marketplace finding, 2026-12-02).
    async fn list_volumes(&self) -> zbus::fdo::Result<Vec<HashMap<String, String>>> {
        let ntfs_enabled = self.config.ntfs();
        let detected = match volumes::admit_block_volumes() {
            volumes::ProbeAdmission::Ready(volumes) => volumes,
            volumes::ProbeAdmission::Busy => {
                return Err(zbus::fdo::Error::LimitsExceeded(
                    "volume probe already in flight; retry shortly".into(),
                ));
            }
            volumes::ProbeAdmission::Runner => {
                tokio::task::spawn_blocking(volumes::run_block_volumes_probe)
                    .await
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            }
            volumes::ProbeAdmission::Waiter(guard) => {
                match tokio::task::spawn_blocking(|| volumes::wait_shared_probe(guard))
                    .await
                    .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
                {
                    volumes::VolumesProbe::Ready(volumes) => volumes,
                    volumes::VolumesProbe::Busy => {
                        return Err(zbus::fdo::Error::LimitsExceeded(
                            "volume probe wait timed out; retry shortly".into(),
                        ));
                    }
                }
            }
        };
        let list = detected
            .into_iter()
            .filter(|v| ntfs_enabled || !v.is_ntfs())
            .map(|v| {
                let mut map = HashMap::new();
                map.insert("device".into(), v.device.display().to_string());
                map.insert("uuid".into(), v.uuid.clone().unwrap_or_default());
                map.insert("label".into(), v.label.clone().unwrap_or_default());
                map.insert("fstype".into(), v.fstype.clone());
                map.insert(
                    "mount_point".into(),
                    v.mount_point
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                );
                map.insert("status".into(), volumes::status(&v, &self.index).into());
                map
            })
            .collect();
        Ok(list)
    }

    /// Mount a volume by device path and index it. Returns the mount point.
    ///
    /// NTFS uses the MFT path (read-only mount); every other filesystem is
    /// mounted through udisks2 and added as an index root.
    async fn mount_volume(
        &self,
        device: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<String> {
        authorize(&header, connection, polkit::ACTION).await?;
        let device = PathBuf::from(device);
        // Admit before any blocking work (same class as the ListVolumes
        // finding, 2026-12-02): a rejected or duplicate request must queue no
        // blocking task at all, and at most a small constant number of mount
        // operations may run concurrently. The guard is held for the whole
        // request, including the rescan walk.
        let _mount = match volumes::admit_mount(&device.to_string_lossy()) {
            volumes::MountAdmission::Admitted(guard) => guard,
            volumes::MountAdmission::Busy => {
                return Err(zbus::fdo::Error::LimitsExceeded(format!(
                    "a mount for {} is already in progress; retry shortly",
                    device.display()
                )));
            }
        };
        let probe_device = device.clone();
        let fstype = tokio::task::spawn_blocking(move || volumes::probe_fstype(&probe_device))
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .ok_or_else(|| {
                zbus::fdo::Error::InvalidArgs(format!(
                    "no filesystem detected on {}",
                    device.display()
                ))
            })?;
        let is_ntfs = matches!(fstype.as_str(), "ntfs" | "ntfs3");
        if is_ntfs && !self.config.ntfs() {
            return Err(zbus::fdo::Error::AccessDenied(
                "NTFS support is disabled".into(),
            ));
        }

        if is_ntfs {
            // `list_ntfs_partitions` shells out to `blkid` (bounded by a 5 s
            // kill timeout): never run it on the async workers, which are few
            // and shared with unauthenticated methods (marketplace finding,
            // 2026-12-04).
            let probe_device = device.clone();
            let partition = tokio::task::spawn_blocking(move || {
                omavrything_ntfs::list_ntfs_partitions()
                    .into_iter()
                    .find(|p| p.device == probe_device)
            })
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .ok_or_else(|| {
                zbus::fdo::Error::InvalidArgs(format!("no NTFS partition at {}", device.display()))
            })?;
            let index = Arc::clone(&self.index);
            let policy = Arc::clone(&self.policy);
            let partition_uuid = partition.uuid.clone();
            let mount_point = tokio::task::spawn_blocking(move || {
                ntfs::mount_index_and_remember(&index, &policy, &partition)
            })
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::Failed)?;
            self.index.touch();
            let entries = self.index.len() as u64;
            let _ = self.events.send(IndexEvent::Changed { entries });
            // Remember the stable UUID, not the volatile device path, so a
            // reconnect cannot authorize a different drive under the same
            // name (marketplace finding, 2026-12-04). An NTFS partition with
            // no readable UUID is not remembered, for the same reason as in
            // the generic branch below.
            match partition_uuid.as_deref() {
                Some(uuid) => {
                    // Persist on the blocking pool (issue 191).
                    let config = Arc::clone(&self.config);
                    let vol = device.to_string_lossy().into_owned();
                    let uuid = uuid.to_string();
                    let saved = tokio::task::spawn_blocking(move || {
                        config.remember_volume(&vol, Some(&uuid))
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                    if let Err(e) = saved {
                        warn!(device = %device.display(), error = %e, "failed to persist remembered volume");
                    }
                }
                None => info!(
                    device = %device.display(),
                    "volume has no filesystem uuid; it will not be remembered across reconnects"
                ),
            }
            return Ok(mount_point.display().to_string());
        }

        // Non-NTFS: mount through udisks2, add the mount point as a root, and
        // walk it. The indexing guard makes the settings UI show "indexing"
        // while the walk runs.
        let mount_device = device.clone();
        let mount_point =
            tokio::task::spawn_blocking(move || volumes::mount_generic(&mount_device))
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
                .map_err(zbus::fdo::Error::Failed)?;

        let kind = omavrything_core::mounts::fs_kind(&fstype);
        self.index
            .with_index_mut(|idx| idx.add_root(&mount_point, kind));
        let _indexing = volumes::IndexingGuard::new(&device);
        // The targeted rescan of this mount can be superseded by any other
        // scan winning the generation (an explicit Rescan, a concurrent
        // SetConfig("excludes") — which always rescans — a second concurrent
        // mount, or the watcher's overflow recovery). Failing the MOUNT for
        // that would: report an error after the volume is already mounted,
        // skip remember_volume (the volume is forgotten across restarts),
        // and — worst — leave the volume's existing entries unindexed
        // forever: full rescans drop /run/media roots and the watcher only
        // sees events from now on. Retry a bounded number of times — every
        // retry bumps the generation itself, so it takes the walk slot as
        // soon as the current walk yields — and if it still cannot win,
        // log loudly and finish the mount anyway.
        let target = mount_point.display().to_string();
        let mut indexed = false;
        for attempt in 0..10u32 {
            match run_rescan(
                Arc::clone(&self.index),
                Arc::clone(&self.config),
                self.events.clone(),
                &target,
            )
            .await
            {
                Ok(_) => {
                    indexed = true;
                    break;
                }
                // Structural supersession match (issue #199): the typed
                // error replaced an `err.to_string().contains("superseded")`
                // probe whose breakage a reworded message would have hidden.
                Err(ScanError::Superseded) => {
                    warn!(device = %device.display(), attempt, "mount rescan superseded; retrying");
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                Err(err) => return Err(zbus::fdo::Error::Failed(err.to_string())),
            }
        }
        if !indexed {
            error!(
                device = %device.display(),
                root = %target,
                "mount rescan repeatedly superseded; the volume's existing entries are not indexed — run 'omavry rescan --root <mount point>' once the other scan finishes"
            );
        }
        // Remember the stable filesystem UUID, not the volatile device path
        // (marketplace finding, 2026-12-04). A volume whose filesystem has no
        // UUID has no stable identifier and is not remembered: a path-only
        // entry would auto-mount whatever UUID-less drive next reuses the
        // device name (marketplace finding, 2026-12-04).
        let probe = device.clone();
        let uuid = tokio::task::spawn_blocking(move || volumes::uuid_for_device(&probe))
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        match uuid.as_deref() {
            Some(uuid) => {
                // Persist on the blocking pool (issue 191).
                let config = Arc::clone(&self.config);
                let vol = device.to_string_lossy().into_owned();
                let uuid = uuid.to_string();
                let saved =
                    tokio::task::spawn_blocking(move || config.remember_volume(&vol, Some(&uuid)))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                if let Err(e) = saved {
                    warn!(device = %device.display(), error = %e, "failed to persist remembered volume");
                }
            }
            None => info!(
                device = %device.display(),
                "volume has no filesystem uuid; it will not be remembered across reconnects"
            ),
        }
        Ok(mount_point.display().to_string())
    }

    /// Mount an NTFS partition by UUID and index it via the MFT. Returns the
    /// mount point.
    async fn mount_ntfs(
        &self,
        uuid: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<String> {
        authorize(&header, connection, polkit::ACTION).await?;
        // The runtime NTFS-disabled gate binds this method too: without it, a
        // polkit-authorized caller could still mount and index a partition by
        // UUID after `SetConfig("ntfs", "false")`, which `mount_volume` (the
        // fstype-probed sibling) already refuses (issue 163).
        if !self.config.ntfs() {
            return Err(zbus::fdo::Error::AccessDenied(
                "NTFS support is disabled".into(),
            ));
        }
        // Admit before any blocking work, keyed by the stable UUID the caller
        // asked for (marketplace finding, 2026-12-04): a duplicate request for
        // a volume already being mounted queues no blocking task. The key
        // differs from `mount_volume`'s device-path key, but the global
        // concurrency bound in `admit_mount` still applies to both.
        let _mount = match volumes::admit_mount(&format!("uuid={uuid}")) {
            volumes::MountAdmission::Admitted(guard) => guard,
            volumes::MountAdmission::Busy => {
                return Err(zbus::fdo::Error::LimitsExceeded(format!(
                    "a mount for the volume {uuid} is already in progress; retry shortly"
                )));
            }
        };
        // `list_ntfs_partitions` shells out to `blkid`: never run it on the
        // async workers (marketplace finding, 2026-12-04).
        let wanted = uuid.clone();
        let partition = tokio::task::spawn_blocking(move || {
            omavrything_ntfs::list_ntfs_partitions()
                .into_iter()
                .find(|p| p.uuid.as_deref() == Some(wanted.as_str()))
        })
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
        .ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs(format!("no NTFS partition with uuid {uuid}"))
        })?;

        let index = Arc::clone(&self.index);
        let policy = Arc::clone(&self.policy);
        let device = partition.device.clone();
        let mount_point = tokio::task::spawn_blocking(move || {
            ntfs::mount_index_and_remember(&index, &policy, &partition)
        })
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
        .map_err(zbus::fdo::Error::Failed)?;
        self.index.touch();

        let entries = self.index.len() as u64;
        let _ = self.events.send(IndexEvent::Changed { entries });
        // Persist on the blocking pool (issue 191).
        let config = Arc::clone(&self.config);
        let vol = device.clone();
        let saved = tokio::task::spawn_blocking(move || {
            config.remember_volume(&vol.to_string_lossy(), Some(uuid.as_str()))
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = saved {
            warn!(device = %device.display(), error = %e, "failed to persist remembered volume");
        }
        Ok(mount_point.display().to_string())
    }

    /// Unmount a volume by device path and drop its index entries.
    async fn unmount_volume(
        &self,
        device: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        authorize(&header, connection, polkit::ACTION).await?;
        let device = PathBuf::from(device);
        // /proc/mounts is a file read: keep it off the bus executor (the
        // issue-191 discipline — every blocking call in an async method goes
        // to spawn_blocking).
        let probe_device = device.clone();
        let mount_point =
            tokio::task::spawn_blocking(move || volumes::existing_mount_point(&probe_device))
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let Some(mount_point) = mount_point else {
            return Ok(());
        };
        let unmount_device = device.clone();
        let unmount_point = mount_point.clone();
        tokio::task::spawn_blocking(move || volumes::unmount(&unmount_device, &unmount_point))
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .map_err(zbus::fdo::Error::Failed)?;

        // The volume is gone: stop serving its records and forget the root.
        self.index
            .with_index_mut(|idx| idx.remove_root(&mount_point));
        self.index.touch();
        // The ownership file save does blocking file I/O (issue 191); run it
        // on the blocking pool like the config persists.
        let save_point = mount_point.clone();
        let saved: Result<(), String> = tokio::task::spawn_blocking(move || {
            let mut ownership = ntfs::MountOwnership::load(ntfs::default_ownership_path());
            if ownership.forget(&save_point) {
                ownership.save().map_err(|e| e.to_string())
            } else {
                Ok(())
            }
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = saved {
            warn!(mount_point = %mount_point.display(), error = %e, "failed to persist mount ownership");
        }
        // The stable UUID is resolved so both the legacy device-path entry and
        // the `uuid=` entry are forgotten (marketplace finding, 2026-12-04).
        let probe = device.clone();
        let uuid = tokio::task::spawn_blocking(move || volumes::uuid_for_device(&probe))
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        // Persist on the blocking pool (issue 191).
        let config = Arc::clone(&self.config);
        let vol = device.to_string_lossy().into_owned();
        let forgotten =
            tokio::task::spawn_blocking(move || config.forget_volume(&vol, uuid.as_deref()))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = forgotten {
            warn!(device = %device.display(), error = %e, "failed to persist forgotten volume");
        }
        let entries = self.index.len() as u64;
        let _ = self.events.send(IndexEvent::Changed { entries });
        Ok(())
    }

    /// Emitted when the index changes.
    #[zbus(signal)]
    async fn index_changed(emitter: &SignalEmitter<'_>, entries: u64) -> zbus::Result<()>;

    /// Emitted during a scan.
    #[zbus(signal)]
    async fn scan_progress(
        emitter: &SignalEmitter<'_>,
        phase: String,
        entries: u64,
        errors: u64,
    ) -> zbus::Result<()>;
}

/// Rescan all roots (empty `root`) or a single root, returning entries added.
///
/// The rescan runs against a clone of the index which is swapped in on
/// completion, so socket searches keep serving the previous index instead of
/// blocking on a long write lock. A non-empty `root` must be one of the
/// configured roots; otherwise the scan would inject records for an unmanaged
/// root that the snapshot loader never validates or drops.
async fn run_rescan(
    index: Arc<IndexManager>,
    config: Arc<SharedConfig>,
    events: UnboundedSender<IndexEvent>,
    root: &str,
) -> Result<u64, ScanError> {
    if !root.is_empty() {
        let known = index
            .roots()
            .iter()
            .any(|r| r.path.as_path() == Path::new(root));
        if !known {
            return Err(ScanError::UnknownRoot(root.to_string()));
        }
    }

    let _ = events.send(IndexEvent::ScanProgress {
        phase: "start".into(),
        entries: 0,
        errors: 0,
    });
    // A3: supersede any running scan before starting this one. The captured
    // generation decides at exit whether this scan still owns the status
    // flag and the error bookkeeping (a superseded scan exiting later must
    // not clear `scanning` while the newer walk runs, nor wipe its error
    // sample).
    let generation = config.begin_scan();

    let root = root.to_string();
    let task_index = Arc::clone(&index);
    let task_config = Arc::clone(&config);
    let added = tokio::task::spawn_blocking(move || {
        let scan = task_config.scan();
        // A3: this walk stops promptly on shutdown or when a newer rescan
        // supersedes it.
        let cancel = ScanCancel::new(task_config.generation_cell(), task_config.shutdown_cell());
        // Walk outside the lock, then reconcile under it. This avoids cloning the
        // whole index (which doubled peak memory) while keeping searches
        // unblocked during the filesystem traversal.
        let plan = if root.is_empty() {
            plan_rescan_cancellable(&scan, Some(&cancel))
        } else {
            let sub = ScanConfig {
                roots: vec![PathBuf::from(&root)],
                excludes: scan.excludes.clone(),
                skip_pseudo: scan.skip_pseudo,
                metadata: scan.metadata,
                // A targeted rescan of a volume the user explicitly mounted may
                // live under /run/media; the full scan still excludes it.
                allow_removable: omavrything_core::mounts::is_removable_media_path(Path::new(
                    &root,
                )),
            };
            plan_rescan_cancellable(&sub, Some(&cancel))
        };
        if cancel.cancelled() {
            // Superseded or shutting down: discard the partial plan. The
            // caller tells the user via the returned error; the error
            // bookkeeping stays with whichever scan is still current. The
            // two outcomes are distinct so callers can react differently —
            // a superseded scan is worth retrying (the newer walk will end
            // and free the slot), a shutdown is not.
            let superseded = task_config
                .generation_cell()
                .load(std::sync::atomic::Ordering::Relaxed)
                != generation;
            return Err(if superseded {
                ScanError::Superseded
            } else {
                ScanError::ShuttingDown
            });
        }
        let report = task_index.with_index_mut(|idx| {
            // Re-check UNDER the lock, fused with the apply (mirrors
            // rescan_roots in main.rs): a bump landing between the walk's
            // last cancellation check and this lock must not apply a stale
            // plan or record its bookkeeping. The lock makes the decision
            // atomic against every other applier, so the newest generation's
            // plan always lands last.
            if cancel.cancelled() {
                return None;
            }
            let report = apply_rescan(idx, plan);
            // Only the scan that is STILL the current generation (decided
            // under the same lock as the apply) owns the error bookkeeping:
            // an unguarded set would wipe the newer walk's error sample with
            // a partial-walk one.
            task_config.set_last_scan_errors(report.errors, report.error_paths.clone());
            Some(report)
        });
        let report = match report {
            Some(report) => report,
            None => {
                // Superseded or shutting down in the check→lock window: the
                // same distinct outcomes as the pre-apply check above (a
                // superseded scan is worth retrying, a shutdown is not).
                let superseded = task_config
                    .generation_cell()
                    .load(std::sync::atomic::Ordering::Relaxed)
                    != generation;
                return Err(if superseded {
                    ScanError::Superseded
                } else {
                    ScanError::ShuttingDown
                });
            }
        };
        Ok((report.entries as u64, report.errors as u64))
    })
    .await
    // A panic inside the blocking task (JoinError) must not be reported as a
    // successful "0 entries added": the caller would conclude the index is
    // reconciled when it may not be. Surface it as a typed scan error.
    .unwrap_or_else(|join_err| {
        error!(error = %join_err, "rescan task panicked");
        Err(ScanError::Panicked("rescan task panicked".into()))
    });

    // Only the scan that is STILL the current generation owns the flag: a
    // superseded scan exiting late must not report scanning=false while the
    // newer walk is still running. (The error sample was recorded under the
    // index lock, fused with the apply.)
    config.release_scan_flag(generation);
    // A rescan is user-driven (the control interface or a volume mount), so it
    // counts as activity and restarts the idle-eviction timer.
    index.touch();
    let (added, errors) = added?;
    let entries = index.len() as u64;
    let _ = events.send(IndexEvent::ScanProgress {
        phase: "done".into(),
        entries,
        errors,
    });
    let _ = events.send(IndexEvent::Changed { entries });
    Ok(added)
}

/// Whether the D-Bus caller may read private state.
///
/// Some methods are reachable by every local user on the system bus, but
/// reveal private details: the `GetStatus` path sample can name directories
/// inside indexed private subtrees, and `GetConfig`/`ListRoots` publish the
/// indexed roots, exclusion patterns, snapshot path, and remembered volumes
/// (marketplace finding, 2026-12-04). Apply the same gate as the search
/// socket: root, the daemon's own uid, or a member of the socket group. If
/// the group does not exist, fail closed for other users.
async fn may_read_private_state(
    header: &zbus::message::Header<'_>,
    connection: &zbus::Connection,
) -> bool {
    let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
    let Ok(uid) = polkit::peer_uid(connection, &sender).await else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        let daemon_uid = omavrything_core::sys::current_uid();
        let group = peer::group_gid(crate::SOCKET_GROUP);
        may_read_private_state_for(uid, daemon_uid, group)
    })
    .await
    .unwrap_or(false)
}

/// The disclosure decision, split out so the security boundary can be tested.
fn may_read_private_state_for(uid: u32, daemon_uid: u32, group: Option<libc::gid_t>) -> bool {
    uid == 0 || uid == daemon_uid || group.is_some_and(|gid| peer::uid_in_group(uid, gid))
}

/// Authorize a control call via polkit for `action`.
async fn authorize(
    header: &zbus::message::Header<'_>,
    connection: &zbus::Connection,
    action: &str,
) -> zbus::fdo::Result<()> {
    let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
    let uid = polkit::peer_uid(connection, &sender)
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
    if polkit::is_authorized(connection, uid, &sender, action).await {
        Ok(())
    } else {
        Err(zbus::fdo::Error::AccessDenied(format!(
            "not authorized for {action}"
        )))
    }
}

/// Run the D-Bus service on a dedicated thread with a tokio runtime.
///
/// If the system bus is unavailable the service logs and returns, leaving the
/// socket search path unaffected.
pub fn run(
    index: Arc<IndexManager>,
    config: Arc<SharedConfig>,
    started: Instant,
    mut events: tokio::sync::mpsc::UnboundedReceiver<IndexEvent>,
    event_tx: UnboundedSender<IndexEvent>,
    policy: Arc<Mutex<NtfsPolicy>>,
) {
    // The D-Bus service is event-driven and does no CPU-bound work, so a small
    // fixed worker pool is enough; the default (one worker per core) spawns a
    // thread per core that is idle for the daemon's whole life (rc6 RSS spike).
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            error!(error = %e, "dbus: failed to build runtime");
            return;
        }
    };

    runtime.block_on(async move {
        // The bus can be absent at boot (ordering) or mid-flight (a dbus or
        // polkit package update restarts the broker and tears the connection
        // down with it — a fresh daemon then stayed bus-less until a manual
        // `systemctl restart omavrythingd`). Retry connect → register →
        // request_name until it succeeds or the daemon shuts down; the socket
        // search path is unaffected meanwhile.
        loop {
            let connection = match zbus::Connection::system().await {
                Ok(connection) => connection,
                Err(e) => {
                    warn!(error = %e, "dbus: cannot connect to the system bus");
                    if config.shutting_down() {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    continue;
                }
            };

            let manager = Manager::new(
                Arc::clone(&index),
                Arc::clone(&config),
                started,
                event_tx.clone(),
                Arc::clone(&policy),
            );
            if let Err(e) = connection.object_server().at(OBJECT_PATH, manager).await {
                error!(error = %e, "dbus: failed to register object");
                if config.shutting_down() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                continue;
            }
            if let Err(e) = connection.request_name(SERVICE_NAME).await {
                error!(service = SERVICE_NAME, error = %e, "dbus: failed to request name");
                if config.shutting_down() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                continue;
            }
            info!(service = SERVICE_NAME, path = OBJECT_PATH, "dbus: serving");

            let iface = match connection
                .object_server()
                .interface::<_, Manager>(OBJECT_PATH)
                .await
            {
                Ok(iface) => iface,
                Err(e) => {
                    error!(error = %e, "dbus: interface lookup failed");
                    return;
                }
            };

            while let Some(event) = events.recv().await {
                match event {
                    IndexEvent::Changed { entries } => {
                        let _ = Manager::index_changed(iface.signal_emitter(), entries).await;
                    }
                    IndexEvent::ScanProgress {
                        phase,
                        entries,
                        errors,
                    } => {
                        let _ =
                            Manager::scan_progress(iface.signal_emitter(), phase, entries, errors)
                                .await;
                    }
                }
            }
            // The events channel closed (shutdown): done, do not reconnect.
            return;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use omavrything_core::index::{FsKind, Index};
    use std::path::Path;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn private_state_is_withheld_from_unprivileged_callers() {
        // The gate shared by the GetStatus path sample, GetConfig, and
        // ListRoots (marketplace finding, 2026-12-04).
        let daemon_uid = omavrything_core::sys::current_uid();
        assert!(may_read_private_state_for(0, daemon_uid, None));
        assert!(may_read_private_state_for(daemon_uid, daemon_uid, None));
        // No group (or no membership) means an unrelated uid sees nothing.
        let outsider = if daemon_uid == 424_242 {
            424_243
        } else {
            424_242
        };
        assert!(!may_read_private_state_for(outsider, daemon_uid, None));
    }

    #[tokio::test]
    async fn rescan_rejects_an_unknown_root() {
        let mut index = Index::new();
        index.add_root(Path::new("/known"), FsKind::Other);
        let index = Arc::new(IndexManager::new(index, Vec::new(), None));
        let config = Arc::new(SharedConfig::new(crate::config::ConfigInit {
            scan: ScanConfig::default(),
            scan_interval: 900,
            snapshot_interval: 300,
            evict_idle_secs: 120,
            snapshot: None,
            watch: true,
            ntfs: true,
            ntfs_remount_readonly: Vec::new(),
            log_level: crate::logging::LogLevel::Info,
            background_opacity: 0.75,
            candidate_index: true,
            state: crate::config_file::FileConfig::default(),
            state_path: None,
        }));
        let (tx, _rx) = unbounded_channel();

        let err = run_rescan(Arc::clone(&index), config, tx, "/unknown")
            .await
            .unwrap_err();
        // Issue #199: the unknown-root rejection is typed, not a generic
        // InvalidArgs whose meaning lives only in its message.
        assert!(
            matches!(err, ScanError::UnknownRoot(ref root) if root == "/unknown"),
            "{err:?}"
        );
    }
}
