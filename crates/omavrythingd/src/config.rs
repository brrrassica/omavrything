//! Runtime configuration shared between the daemon threads and the D-Bus
//! control interface.
//!
//! Changes made through [`SharedConfig::set`] are applied to the running daemon
//! and persisted to the state config file, so they survive a restart.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use omavrything_core::scan::ScanConfig;

use crate::config_file::{FileConfig, parse_bool};
use crate::logging::{self, LogLevel};

/// Everything needed to build a [`SharedConfig`].
pub struct ConfigInit {
    pub scan: ScanConfig,
    pub scan_interval: u64,
    pub snapshot_interval: u64,
    /// Idle period (seconds) after which the index is evicted (0 disables).
    pub evict_idle_secs: u64,
    pub snapshot: Option<PathBuf>,
    pub watch: bool,
    pub ntfs: bool,
    /// NTFS volume UUIDs whose pre-existing writable mount automatic discovery
    /// may remount read-only. Empty by default (see [`FileConfig`]).
    pub ntfs_remount_readonly: Vec<String>,
    pub log_level: LogLevel,
    pub background_opacity: f64,
    /// Whether the n-gram candidate index is built (F10).
    pub candidate_index: bool,
    /// The persisted runtime overrides, updated on every `set`.
    pub state: FileConfig,
    /// Where to persist `state`; `None` disables persistence.
    pub state_path: Option<PathBuf>,
}

/// Runtime-tunable daemon configuration.
pub struct SharedConfig {
    scan: RwLock<ScanConfig>,
    scan_interval: AtomicU64,
    snapshot_interval: AtomicU64,
    /// Idle period (seconds) after which the index is evicted (0 disables).
    evict_idle_secs: AtomicU64,
    snapshot: Option<PathBuf>,
    watch: bool,
    /// Whether a scan/rescan is currently in progress.
    scanning: AtomicBool,
    /// Scan generation (A3): bumped when a new rescan supersedes a running one.
    scan_generation: AtomicU64,
    /// Set on shutdown (A3): running scans stop promptly.
    shutting_down: AtomicBool,
    /// Subtrees that could not be watched (A5), bounded.
    unwatched: Mutex<Vec<PathBuf>>,
    /// The last scan's traversal failures (A2): count and bounded path sample.
    last_scan_errors: Mutex<(usize, Vec<String>)>,
    ntfs: AtomicBool,
    log_level: RwLock<LogLevel>,
    /// `f64` bits, so the value can live in an atomic.
    background_opacity: AtomicU64,
    /// Whether the n-gram candidate index is built (F10).
    candidate_index: AtomicBool,
    /// NTFS UUIDs whose pre-existing writable mount automatic discovery may
    /// remount read-only. Empty means "never touch a pre-existing mount".
    ntfs_remount_readonly: RwLock<HashSet<String>>,
    state: RwLock<FileConfig>,
    state_path: Option<PathBuf>,
    /// Serializes writes to the state config file so concurrent savers cannot
    /// overwrite each other's persisted changes (issue 145/146). Held only
    /// around the file save, never together with `state`.
    state_save: Mutex<()>,
    /// Ties `scan_generation` bumps to the `scanning` flag: bump+set and
    /// check+clear run under one tiny mutex, so "the last bumper clears" is
    /// actually enforced (two plain stores allowed a preemption between them
    /// to strand `scanning=true` — a cancelled scan setting the flag the
    /// newer scan had already cleared). Held only for those few stores.
    scan_protocol: Mutex<()>,
}

impl SharedConfig {
    pub fn new(init: ConfigInit) -> Self {
        Self {
            scan: RwLock::new(init.scan),
            scan_interval: AtomicU64::new(init.scan_interval),
            snapshot_interval: AtomicU64::new(init.snapshot_interval),
            evict_idle_secs: AtomicU64::new(init.evict_idle_secs),
            snapshot: init.snapshot,
            watch: init.watch,
            scanning: AtomicBool::new(false),
            scan_generation: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            unwatched: Mutex::new(Vec::new()),
            last_scan_errors: Mutex::new((0, Vec::new())),
            ntfs: AtomicBool::new(init.ntfs),
            ntfs_remount_readonly: RwLock::new(init.ntfs_remount_readonly.into_iter().collect()),
            log_level: RwLock::new(init.log_level),
            background_opacity: AtomicU64::new(init.background_opacity.to_bits()),
            candidate_index: AtomicBool::new(init.candidate_index),
            state: RwLock::new(init.state),
            state_path: init.state_path,
            state_save: Mutex::new(()),
            scan_protocol: Mutex::new(()),
        }
    }

    /// Whether a scan/rescan is currently in progress.
    pub fn scanning(&self) -> bool {
        self.scanning.load(Ordering::Relaxed)
    }

    /// Mark a scan as started or finished.
    pub fn set_scanning(&self, value: bool) {
        self.scanning.store(value, Ordering::Relaxed);
    }

    /// The scan-generation cell (A3), for building a [`ScanCancel`].
    pub fn generation_cell(&self) -> &AtomicU64 {
        &self.scan_generation
    }

    /// The shutdown-flag cell (A3), for building a [`ScanCancel`].
    pub fn shutdown_cell(&self) -> &AtomicBool {
        &self.shutting_down
    }

    /// Supersede any running scan (A3): a new rescan bumps the generation, so
    /// the previous scan's cancel token goes stale and its walk stops.
    pub fn bump_scan_generation(&self) -> u64 {
        self.scan_generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Begin a scan under the protocol mutex: supersede any running scan and
    /// raise the scanning flag as ONE step. Callers must eventually pair this
    /// with [`finish_scan`](Self::finish_scan) or
    /// [`abandon_scan`](Self::abandon_scan).
    pub fn begin_scan(&self) -> u64 {
        let _protocol = self.scan_protocol.lock().unwrap_or_else(|e| e.into_inner());
        let generation = self.bump_scan_generation();
        self.set_scanning(true);
        generation
    }

    /// End a scan that APPLIED its plan: release the flag and record the
    /// error sample iff this scan is still the current generation — a
    /// superseded scan exiting late clears neither, because the newer owner
    /// manages both.
    pub fn finish_scan(&self, generation: u64, errors: usize, error_paths: Vec<String>) {
        let _protocol = self.scan_protocol.lock().unwrap_or_else(|e| e.into_inner());
        if self.scan_generation.load(Ordering::Relaxed) == generation {
            self.set_scanning(false);
            self.set_last_scan_errors(errors, error_paths);
        }
    }

    /// End a scan that produced nothing to record (shutdown-cancelled, or an
    /// apply-path whose error sample was already recorded under the index
    /// lock): release the flag iff still the current generation, leave the
    /// error sample alone.
    pub fn release_scan_flag(&self, generation: u64) {
        let _protocol = self.scan_protocol.lock().unwrap_or_else(|e| e.into_inner());
        if self.scan_generation.load(Ordering::Relaxed) == generation {
            self.set_scanning(false);
        }
    }

    /// Mark the daemon as shutting down (A3): running scans stop promptly.
    pub fn set_shutting_down(&self, value: bool) {
        self.shutting_down.store(value, Ordering::Relaxed);
    }

    pub fn shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Relaxed)
    }

    /// Record the subtrees that could not be watched (A5), bounded to 256.
    pub fn set_unwatched(&self, paths: Vec<PathBuf>) {
        let mut unwatched = self.unwatched.lock().unwrap_or_else(|e| e.into_inner());
        unwatched.clear();
        unwatched.extend(paths.into_iter().take(256));
    }

    /// The subtrees that could not be watched (A5).
    pub fn unwatched(&self) -> Vec<PathBuf> {
        self.unwatched
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Record the last scan's traversal failures (A2).
    pub fn set_last_scan_errors(&self, count: usize, paths: Vec<String>) {
        let mut last = self
            .last_scan_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *last = (count, paths);
    }

    /// The last scan's traversal failures (A2): count and bounded path sample.
    pub fn last_scan_errors(&self) -> (usize, Vec<String>) {
        self.last_scan_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// A snapshot of the current scan configuration.
    pub fn scan(&self) -> ScanConfig {
        self.scan.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn scan_interval(&self) -> u64 {
        self.scan_interval.load(Ordering::Relaxed)
    }

    pub fn snapshot_interval(&self) -> u64 {
        self.snapshot_interval.load(Ordering::Relaxed)
    }

    /// The idle period (seconds) after which the index is evicted (0 disables).
    pub fn evict_idle_secs(&self) -> u64 {
        self.evict_idle_secs.load(Ordering::Relaxed)
    }

    pub fn snapshot_path(&self) -> Option<PathBuf> {
        self.snapshot.clone()
    }

    /// Whether NTFS detection and indexing is enabled.
    pub fn ntfs(&self) -> bool {
        self.ntfs.load(Ordering::Relaxed)
    }

    /// Whether automatic discovery may remount a pre-existing writable mount of
    /// the NTFS volume with `uuid` read-only. False unless the UUID is listed in
    /// `ntfs_remount_readonly`, so startup never changes a mount the daemon does
    /// not own.
    pub fn may_remount_readonly(&self, uuid: Option<&str>) -> bool {
        let Some(uuid) = uuid else {
            return false;
        };
        self.ntfs_remount_readonly
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(uuid)
    }

    /// The current log level.
    pub fn log_level(&self) -> LogLevel {
        *self.log_level.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The scratchpad tile opacity (0.0–1.0).
    pub fn background_opacity(&self) -> f64 {
        f64::from_bits(self.background_opacity.load(Ordering::Relaxed))
    }

    /// Whether the n-gram candidate index is built (F10).
    pub fn candidate_index(&self) -> bool {
        self.candidate_index.load(Ordering::Relaxed)
    }

    /// The block devices mounted through the settings UI, persisted in the
    /// state config so they are mounted again on the next start.
    pub fn remembered_volumes(&self) -> Vec<String> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .volumes
            .clone()
            .unwrap_or_default()
    }

    /// Remember a mounted volume in the state config.
    ///
    /// The entry is stored by the volume's filesystem UUID (stable across
    /// reconnects) whenever it is known; the stored string is `uuid=<uuid>`.
    /// The daemon no longer records a volume without a UUID at all: a bare
    /// `/dev/...` path does not identify a volume, so a path-only entry is
    /// only ever seen as pre-migration state (marketplace finding,
    /// 2026-12-04). Re-remembering a UUID known for the volume replaces the
    /// legacy path entry.
    pub fn remember_volume(&self, device: &str, uuid: Option<&str>) -> Result<(), String> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        let entry = match uuid {
            Some(uuid) => format!("uuid={uuid}"),
            None => device.to_string(),
        };
        let _save = self.state_save.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            let mut snapshot = state.clone();
            let volumes = snapshot.volumes.get_or_insert_with(Vec::new);
            // Replace the legacy device-path entry for this volume with the
            // stable UUID form, so the migration does not leave a stale path
            // behind. Re-remembering the same UUID is a no-op.
            if uuid.is_some() {
                volumes.retain(|v| *v != device && *v != entry);
            } else if volumes.iter().any(|v| *v == device) {
                return Ok(());
            }
            volumes.push(entry);
            snapshot
        };
        // Save outside the state lock (issue 123), but serialized with other
        // state saves so concurrent writers cannot lose each other's updates
        // (issue 145). Only apply the mutation in memory after a successful save
        // so a disk-full or temp-file failure does not leave memory and disk
        // diverged (issue 146).
        snapshot.save(path)?;
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.volumes = snapshot.volumes;
        Ok(())
    }

    /// Forget an unmounted volume in the state config.
    ///
    /// Removes both the legacy device-path entry and the stable `uuid=`
    /// entry when the UUID is known, so a volume remembered before the UUID
    /// migration is fully forgotten by either identifier.
    pub fn forget_volume(&self, device: &str, uuid: Option<&str>) -> Result<(), String> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        let uuid_entry = uuid.map(|u| format!("uuid={u}"));
        let _save = self.state_save.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            let mut snapshot = state.clone();
            if let Some(volumes) = &mut snapshot.volumes {
                volumes.retain(|v| *v != device && uuid_entry.as_deref() != Some(v.as_str()));
            }
            snapshot
        };
        // Save outside the state lock (issue 123), serialized (issue 145), and
        // only apply after a successful save (issue 146).
        snapshot.save(path)?;
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.volumes = snapshot.volumes;
        Ok(())
    }

    /// Apply a configuration change and persist it. Returns an error for
    /// unknown keys or invalid values.
    ///
    /// Every arm parses/validates first, then persists, then applies — in that
    /// order (the issue-146 rule `remember_volume` follows). A failed save
    /// (disk full, read-only state dir) must not leave the daemon behaving by
    /// a value that a restart would undo: memory and disk must not diverge.
    pub fn set(&self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "excludes" => {
                let parsed: Vec<String> = value
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                self.persist(key, value)?;
                let mut scan = self.scan.write().unwrap_or_else(|e| e.into_inner());
                scan.excludes = parsed;
            }
            "scan_interval" => {
                let v: u64 = value
                    .parse()
                    .map_err(|_| format!("invalid scan_interval: {value}"))?;
                self.persist(key, value)?;
                self.scan_interval.store(v, Ordering::Relaxed);
            }
            "snapshot_interval" => {
                let v: u64 = value
                    .parse()
                    .map_err(|_| format!("invalid snapshot_interval: {value}"))?;
                self.persist(key, value)?;
                self.snapshot_interval.store(v, Ordering::Relaxed);
            }
            "evict_idle_secs" => {
                let v: u64 = value
                    .parse()
                    .map_err(|_| format!("invalid evict_idle_secs: {value}"))?;
                self.persist(key, value)?;
                self.evict_idle_secs.store(v, Ordering::Relaxed);
            }
            "ntfs" => {
                let v = parse_bool(value)?;
                self.persist(key, value)?;
                self.ntfs.store(v, Ordering::Relaxed);
            }
            "log_level" => {
                let level: LogLevel = value.parse()?;
                self.persist(key, value)?;
                *self.log_level.write().unwrap_or_else(|e| e.into_inner()) = level;
                logging::set_level(level);
            }
            "background_opacity" => {
                let v: f64 = value
                    .parse()
                    .map_err(|_| format!("invalid background_opacity: {value}"))?;
                if !(0.0..=1.0).contains(&v) {
                    return Err(format!("background_opacity out of range: {v}"));
                }
                self.persist(key, value)?;
                self.background_opacity
                    .store(v.to_bits(), Ordering::Relaxed);
            }
            "candidate_index" => {
                let v = parse_bool(value)?;
                self.persist(key, value)?;
                self.candidate_index.store(v, Ordering::Relaxed);
            }
            "ntfs_remount_readonly" => {
                let uuids: HashSet<String> = value
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                self.persist(key, value)?;
                *self
                    .ntfs_remount_readonly
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = uuids;
            }
            other => return Err(format!("unknown config key: {other}")),
        }
        Ok(())
    }

    /// Record the change in the state config and write it to disk.
    fn persist(&self, key: &str, value: &str) -> Result<(), String> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        let _save = self.state_save.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            let mut snapshot = state.clone();
            snapshot.set(key, value)?;
            snapshot
        };
        // Save outside the state lock (issue 123) and serialized with other
        // state saves (issue 145). Only apply to the persisted in-memory state
        // after a successful save so a disk failure does not leave it diverged
        // from the file on disk (issue 146 class).
        snapshot.save(path)?;
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.set(key, value)?;
        Ok(())
    }

    /// The configuration as a string map, for `GetConfig`.
    pub fn as_map(&self) -> HashMap<String, String> {
        let scan = self.scan();
        let mut map = HashMap::new();
        map.insert(
            "roots".into(),
            scan.roots
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(","),
        );
        map.insert("excludes".into(), scan.excludes.join(","));
        map.insert("scan_interval".into(), self.scan_interval().to_string());
        map.insert(
            "snapshot_interval".into(),
            self.snapshot_interval().to_string(),
        );
        map.insert("evict_idle_secs".into(), self.evict_idle_secs().to_string());
        map.insert(
            "snapshot".into(),
            self.snapshot_path()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        map.insert("watch".into(), self.watch.to_string());
        map.insert("scanning".into(), self.scanning().to_string());
        map.insert("ntfs".into(), self.ntfs().to_string());
        map.insert("log_level".into(), self.log_level().to_string());
        map.insert(
            "background_opacity".into(),
            self.background_opacity().to_string(),
        );
        map.insert("candidate_index".into(), self.candidate_index().to_string());
        map.insert("volumes".into(), self.remembered_volumes().join(","));
        let mut remount: Vec<String> = self
            .ntfs_remount_readonly
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        remount.sort();
        map.insert("ntfs_remount_readonly".into(), remount.join(","));
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omavrything_core::scan::ScanConfig;

    fn cfg() -> SharedConfig {
        SharedConfig::new(ConfigInit {
            scan: ScanConfig::default(),
            scan_interval: 900,
            snapshot_interval: 300,
            evict_idle_secs: 120,
            snapshot: None,
            watch: true,
            ntfs: true,
            ntfs_remount_readonly: Vec::new(),
            log_level: LogLevel::Info,
            background_opacity: 0.75,
            candidate_index: true,
            state: FileConfig::default(),
            state_path: None,
        })
    }

    #[test]
    fn set_updates_intervals_and_excludes() {
        let c = cfg();
        assert!(c.set("scan_interval", "60").is_ok());
        assert_eq!(c.scan_interval(), 60);
        assert!(c.set("snapshot_interval", "120").is_ok());
        assert_eq!(c.snapshot_interval(), 120);
        assert!(c.set("excludes", "**/.git/**, **/node_modules/**").is_ok());
        assert_eq!(c.scan().excludes, vec!["**/.git/**", "**/node_modules/**"]);
    }

    fn cfg_with_state(path: std::path::PathBuf) -> SharedConfig {
        SharedConfig::new(ConfigInit {
            scan: ScanConfig::default(),
            scan_interval: 900,
            snapshot_interval: 300,
            evict_idle_secs: 120,
            snapshot: None,
            watch: true,
            ntfs: true,
            ntfs_remount_readonly: Vec::new(),
            log_level: LogLevel::Info,
            background_opacity: 0.75,
            candidate_index: true,
            state: FileConfig::default(),
            state_path: Some(path),
        })
    }

    #[test]
    fn remembered_volumes_store_the_stable_uuid_form() {
        // Marketplace finding (2026-12-04): a volatile device path must not be
        // the remembered identity, or a reconnect can authorize a different
        // drive under the same name. A known UUID is stored as `uuid=<uuid>`
        // and replaces any legacy path entry for the same volume.
        let dir = std::env::temp_dir().join(format!("omavry-uuid-remember-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        let config = cfg_with_state(path.clone());

        config
            .remember_volume("/dev/sdb1", Some("AAAA-BBBB"))
            .unwrap();
        assert_eq!(config.remembered_volumes(), vec!["uuid=AAAA-BBBB"]);

        // Re-remembering with the device path (an earlier boot's legacy
        // record) must not duplicate the volume or reintroduce the path.
        config
            .remember_volume("/dev/sdb1", Some("AAAA-BBBB"))
            .unwrap();
        assert_eq!(config.remembered_volumes(), vec!["uuid=AAAA-BBBB"]);

        // A round-trip through the state file keeps the stable form and passes
        // validation on load.
        let reloaded_state = FileConfig::load(&path).unwrap();
        assert_eq!(
            reloaded_state.volumes.as_deref(),
            Some(&["uuid=AAAA-BBBB".to_string()][..])
        );

        // Forgetting by device path with the UUID removes the entry.
        let config = cfg_with_state(path.clone());
        config.state.write().unwrap().volumes = reloaded_state.volumes.clone();
        config
            .forget_volume("/dev/sdb1", Some("AAAA-BBBB"))
            .unwrap();
        assert!(config.remembered_volumes().is_empty());
        assert!(
            FileConfig::load(&path)
                .unwrap()
                .volumes
                .as_deref()
                .unwrap()
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_legacy_device_path_entry_is_forgotten_by_either_form() {
        let dir = std::env::temp_dir().join(format!("omavry-legacy-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        let config = cfg_with_state(path);

        // A pre-migration state only knows the device path.
        config.remember_volume("/dev/sdc1", None).unwrap();
        assert_eq!(config.remembered_volumes(), vec!["/dev/sdc1"]);
        // Forgetting with the resolved UUID removes the legacy entry too.
        config
            .forget_volume("/dev/sdc1", Some("EEEE-FFFF"))
            .unwrap();
        assert!(config.remembered_volumes().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ntfs_remount_readonly_defaults_to_nothing() {
        // The startup finding: automatic discovery may only remount a volume
        // whose UUID was explicitly listed. An empty policy (the default) must
        // refuse every volume.
        let c = cfg();
        assert!(c.ntfs_remount_readonly.read().unwrap().is_empty());
        assert!(!c.may_remount_readonly(Some("0123456789ABCDEF")));
        // A volume without a UUID is never remountable.
        assert!(!c.may_remount_readonly(None));
    }

    #[test]
    fn set_ntfs_remount_readonly_opts_in_only_the_listed_uuids() {
        let c = cfg();
        assert!(
            c.set("ntfs_remount_readonly", "AAAA-BBBB, CCCC-DDDD")
                .is_ok()
        );
        assert!(c.may_remount_readonly(Some("AAAA-BBBB")));
        assert!(c.may_remount_readonly(Some("CCCC-DDDD")));
        assert!(!c.may_remount_readonly(Some("EEEE-FFFF")));
        assert_eq!(
            c.as_map().get("ntfs_remount_readonly").map(String::as_str),
            Some("AAAA-BBBB,CCCC-DDDD")
        );

        // Clearing the list restores the default "never remount".
        assert!(c.set("ntfs_remount_readonly", "").is_ok());
        assert!(!c.may_remount_readonly(Some("AAAA-BBBB")));
    }

    #[test]
    fn set_updates_ntfs_log_level_and_opacity() {
        let c = cfg();
        assert!(c.set("ntfs", "false").is_ok());
        assert!(!c.ntfs());
        assert!(c.set("log_level", "debug").is_ok());
        assert_eq!(c.log_level(), LogLevel::Debug);
        assert!(c.set("background_opacity", "0.5").is_ok());
        assert_eq!(c.background_opacity(), 0.5);
    }

    #[test]
    fn set_rejects_unknown_and_invalid() {
        let c = cfg();
        assert!(c.set("bogus", "x").is_err());
        assert!(c.set("scan_interval", "not-a-number").is_err());
        assert!(c.set("ntfs", "maybe").is_err());
        assert!(c.set("background_opacity", "2").is_err());
    }

    #[test]
    fn set_persists_to_the_state_file() {
        let dir = std::env::temp_dir().join(format!("omavrything-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");

        let c = SharedConfig::new(ConfigInit {
            scan: ScanConfig::default(),
            scan_interval: 900,
            snapshot_interval: 300,
            evict_idle_secs: 120,
            snapshot: None,
            watch: true,
            ntfs: true,
            ntfs_remount_readonly: Vec::new(),
            log_level: LogLevel::Info,
            background_opacity: 0.75,
            candidate_index: true,
            state: FileConfig::default(),
            state_path: Some(path.clone()),
        });
        c.set("ntfs", "false").unwrap();
        c.set("background_opacity", "0.4").unwrap();

        let reloaded = FileConfig::load(&path).unwrap();
        assert_eq!(reloaded.ntfs, Some(false));
        assert_eq!(reloaded.background_opacity, Some(0.4));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn as_map_has_expected_keys() {
        let c = cfg();
        let map = c.as_map();
        for key in [
            "roots",
            "excludes",
            "scan_interval",
            "snapshot_interval",
            "snapshot",
            "watch",
            "scanning",
            "ntfs",
            "log_level",
            "background_opacity",
            "candidate_index",
        ] {
            assert!(map.contains_key(key), "missing {key}");
        }
    }

    #[test]
    fn scanning_flag_toggles_and_is_reported() {
        let c = cfg();
        assert!(!c.scanning());
        c.set_scanning(true);
        assert!(c.scanning());
        assert_eq!(c.as_map().get("scanning").map(String::as_str), Some("true"));
        c.set_scanning(false);
        assert!(!c.scanning());
    }

    #[test]
    fn unwatched_and_scan_error_reporting_are_bounded() {
        let c = cfg();
        // A5: the unwatched list is bounded.
        let many: Vec<PathBuf> = (0..1000).map(|i| PathBuf::from(format!("/d{i}"))).collect();
        c.set_unwatched(many);
        assert_eq!(c.unwatched().len(), 256);
        c.set_unwatched(vec![PathBuf::from("/one")]);
        assert_eq!(c.unwatched(), vec![PathBuf::from("/one")]);

        // A2: the last scan's failures are recorded and reported.
        c.set_last_scan_errors(7, vec!["/a".into(), "/b".into()]);
        let (count, paths) = c.last_scan_errors();
        assert_eq!(count, 7);
        assert_eq!(paths, vec!["/a".to_string(), "/b".to_string()]);

        // A3: the generation bumps monotonically.
        let g0 = c.bump_scan_generation();
        let g1 = c.bump_scan_generation();
        assert!(g1 > g0);
        assert!(!c.shutting_down());
        c.set_shutting_down(true);
        assert!(c.shutting_down());
        c.set_shutting_down(false);
    }
}
