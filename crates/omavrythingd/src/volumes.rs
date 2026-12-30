//! Block-volume enumeration and indexing status.
//!
//! The settings UI lists every detected block filesystem (NTFS, ext4, btrfs,
//! …) with its current state. Detection uses `blkid -o export`, the same
//! dependency-free probe the NTFS path uses, and mount points come from
//! `/proc/mounts`. A volume is "indexed" when its mount point is one of the
//! index's roots; "indexing" is a transient state recorded while the daemon is
//! reading a volume (the NTFS MFT read or a targeted rescan).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use omavrything_core::mounts;

use crate::manager::IndexManager;

/// Devices currently being indexed. Keyed by the device path so a status query
/// can report "indexing" without holding the index lock.
static INDEXING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn indexing() -> &'static Mutex<HashSet<String>> {
    INDEXING.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Marks a device as indexing for as long as the guard lives, clearing the
/// state on drop (including on an early return or panic).
pub struct IndexingGuard {
    device: String,
}

impl IndexingGuard {
    pub fn new(device: &Path) -> Self {
        let device = device.to_string_lossy().into_owned();
        indexing()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(device.clone());
        Self { device }
    }
}

impl Drop for IndexingGuard {
    fn drop(&mut self) {
        indexing()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.device);
    }
}

/// Whether `device` is currently being indexed.
pub fn is_indexing(device: &Path) -> bool {
    let device = device.to_string_lossy();
    indexing()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(device.as_ref())
}

/// One detected block filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub device: PathBuf,
    pub uuid: Option<String>,
    pub label: Option<String>,
    pub fstype: String,
    pub mount_point: Option<PathBuf>,
}

impl Volume {
    /// Whether this is an NTFS volume (either kernel driver name).
    pub fn is_ntfs(&self) -> bool {
        matches!(self.fstype.as_str(), "ntfs" | "ntfs3")
    }
}

/// Total wall-clock budget for one `blkid` probe. The child is killed and
/// reaped when it is exceeded, so no probe can leak a process or a blocking
/// pool slot.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a completed probe is served to further callers. `blkid` is a
/// blocking, device-touching call, so back-to-back settings-UI refreshes are
/// answered from this snapshot instead of re-probing every block device.
const PROBE_CACHE_TTL: Duration = Duration::from_secs(2);

/// Enumerate every block filesystem `blkid` can identify.
///
/// Swap and empty signatures are skipped: they are not indexable volumes. The
/// probe is bounded by [`PROBE_TIMEOUT`]; a timeout or spawn failure yields an
/// empty list, matching the previous "no volumes detected" behaviour.
pub fn list_block_volumes() -> Vec<Volume> {
    let output = match crate::ntfs::run_command_timeout("blkid", &["-o", "export"], PROBE_TIMEOUT) {
        Ok(output) if output.status.success() => output.stdout,
        _ => return Vec::new(),
    };
    let mut volumes = parse_blkid_export(&String::from_utf8_lossy(&output));
    let mounts = mounts::read_mounts().unwrap_or_default();
    for volume in &mut volumes {
        volume.mount_point = mounts
            .iter()
            .find(|m| Path::new(&m.source) == volume.device)
            .map(|m| m.mount_point.clone());
    }
    // Sort by the parent device and then the partition number, so `/dev/sda1`
    // precedes `/dev/sda2` and NVMe partitions stay in numeric order.
    volumes.sort_by(|a, b| {
        let (a_parent, a_num) = partition_sort_key(&a.device);
        let (b_parent, b_num) = partition_sort_key(&b.device);
        a_parent
            .cmp(&b_parent)
            .then(a_num.cmp(&b_num))
            .then(a.device.cmp(&b.device))
    });
    volumes
}

/// The outcome of a shared volume probe.
#[derive(Debug)]
pub enum VolumesProbe {
    /// A (possibly cached) volume list.
    Ready(Vec<Volume>),
    /// Too many callers were already waiting on the in-flight probe. The
    /// caller is rejected immediately instead of queueing another blocking
    /// job, so a local flood cannot exhaust the blocking pool or spawn a
    /// `blkid` child per request.
    Busy,
}

/// Callers allowed to wait on the single in-flight probe. Past this bound a
/// request is answered `Busy`, which keeps the number of queued blocking tasks
/// proportional to a small constant rather than to the request rate.
const MAX_PROBE_WAITERS: usize = 8;

/// State of the single shared volume probe.
struct ProbeState {
    in_flight: bool,
    waiters: usize,
    /// Completed generation, bumped after each probe finishes so waiters can
    /// tell a fresh result from the one they saw before waiting.
    generation: u64,
    cached: Option<(Instant, Vec<Volume>)>,
}

static PROBE_STATE: Mutex<ProbeState> = Mutex::new(ProbeState {
    in_flight: false,
    waiters: 0,
    generation: 0,
    cached: None,
});
static PROBE_DONE: Condvar = Condvar::new();

/// The admission decision for one `ListVolumes` request, made **before** any
/// blocking task is submitted (marketplace finding, 2026-12-02: the D-Bus
/// handler used to call `spawn_blocking` first and only then discover that the
/// request should have been served from the cache or rejected as busy, so a
/// request burst queued one blocking job per call).
///
/// The caller must act on the variant without ever spawning a blocking task
/// for `Ready` or `Busy`, and with at most one blocking task per admitted
/// caller for `Runner`/`Waiter`. The total number of concurrent blocking
/// tasks is therefore bounded by one runner plus [`MAX_PROBE_WAITERS`]
/// waiters.
pub enum ProbeAdmission {
    /// A fresh cache hit: the caller needs no blocking task at all.
    Ready(Vec<Volume>),
    /// The waiter bound is already reached: reject the request immediately.
    Busy,
    /// The caller must run the probe: submit exactly one blocking task that
    /// calls [`run_block_volumes_probe`].
    Runner,
    /// The caller joins the in-flight probe: submit exactly one blocking task
    /// that calls [`wait_shared_probe`] with the returned guard.
    Waiter(WaiterGuard),
}

/// A reservation of one of the [`MAX_PROBE_WAITERS`] waiter slots. Dropping it
/// releases the slot, so a caller that is cancelled or errors out cannot leak
/// capacity.
pub struct WaiterGuard;

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        // Saturating, not `-= 1`: the counter is process-global and a waiter
        // can outlive the generation it joined (see the coalescing tests for
        // the underflow window CI reported). Under-counting a freed slot is
        // the safe direction: the worst case is admitting one extra waiter,
        // not an underflow panic inside the daemon.
        state.waiters = state.waiters.saturating_sub(1);
    }
}

/// Decide, under the probe-state lock and before any blocking task exists,
/// how one volume request is to be served.
fn admit_probe() -> ProbeAdmission {
    let mut state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    // A fresh cache is served without probing, even if another probe is
    // running (that probe will only replace it with an equivalent, newer
    // list). No blocking task is needed in this case.
    if let Some((at, cached)) = &state.cached {
        if at.elapsed() < PROBE_CACHE_TTL {
            return ProbeAdmission::Ready(cached.clone());
        }
    }
    if state.in_flight {
        if state.waiters >= MAX_PROBE_WAITERS {
            return ProbeAdmission::Busy;
        }
        // Join the in-flight probe instead of starting a second one.
        state.waiters += 1;
        return ProbeAdmission::Waiter(WaiterGuard);
    }
    state.in_flight = true;
    ProbeAdmission::Runner
}

/// Admission step for the D-Bus `ListVolumes` handler: coalesces a request
/// into a **single** shared, cached, bounded probe and returns the decision
/// **before** the handler submits any blocking task.
///
/// `ListVolumes` is callable by every local UID without polkit, and each probe
/// spawns `blkid` and waits for it. Without coalescing, a local burst starts one
/// blocking job and one child per call. Here:
///
/// * a result younger than [`PROBE_CACHE_TTL`] is served directly (no work,
///   no blocking task);
/// * concurrent callers join the in-flight probe instead of starting another;
/// * at most [`MAX_PROBE_WAITERS`] callers may wait, others get
///   [`ProbeAdmission::Busy`];
/// * the probe itself is bounded by [`PROBE_TIMEOUT`], after which the child is
///   killed and reaped before the slot is released.
///
/// See [`ProbeAdmission`] for the required follow-up of each variant: at most
/// one runner task plus `MAX_PROBE_WAITERS` waiter tasks can exist at once.
pub fn admit_block_volumes() -> ProbeAdmission {
    admit_probe()
}

/// The runner half of an admitted [`ProbeAdmission::Runner`]: run the block
/// probe and publish the result to the shared cache, waking waiters. Must be
/// called from inside the single blocking task the runner submitted.
pub fn run_block_volumes_probe() -> Vec<Volume> {
    run_with_probe(list_block_volumes)
}

/// Run `probe` and publish its result to the shared cache, waking waiters.
/// Must be called from inside the single blocking task the runner submitted.
///
/// The admission slot is RAII: if `probe` panics (the caller's JoinError
/// handling aside, the panic must not wedge the shared state), the slot guard
/// releases `in_flight` and wakes the waiters on the way out — without it a
/// single panicked probe would make every later caller wait the full timeout
/// and then get `Busy`, permanently, until the daemon restarts.
fn run_with_probe(probe: impl FnOnce() -> Vec<Volume>) -> Vec<Volume> {
    let _slot = ProbeSlotGuard::new();
    let volumes = probe();

    let mut state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.in_flight = false;
    state.generation = state.generation.wrapping_add(1);
    state.cached = Some((Instant::now(), volumes.clone()));
    drop(state);
    PROBE_DONE.notify_all();
    _slot.disarm();
    volumes
}

/// Releases the probe admission slot on drop unless disarmed (the normal
/// path publishes the result and disarms first).
struct ProbeSlotGuard {
    armed: bool,
}

impl ProbeSlotGuard {
    fn new() -> Self {
        Self { armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ProbeSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if state.in_flight {
            state.in_flight = false;
            drop(state);
            PROBE_DONE.notify_all();
        }
    }
}

/// The waiter half of an admitted [`ProbeAdmission::Waiter`]: wait for the
/// in-flight probe (or the wait deadline) and return its result. Must be
/// called from inside the single blocking task the waiter submitted; `guard`
/// releases the waiter slot on drop.
pub fn wait_shared_probe(guard: WaiterGuard) -> VolumesProbe {
    let state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let seen = state.generation;
    let (state, _) = PROBE_DONE
        .wait_timeout_while(state, PROBE_TIMEOUT + Duration::from_secs(1), |s| {
            s.in_flight && s.generation == seen
        })
        .unwrap_or_else(|e| e.into_inner());
    // Read the result under the current lock hold, release it, and only then
    // drop `guard` (its Drop re-locks to release the waiter slot, so it must
    // not run while this lock is still held).
    let result = match &state.cached {
        Some((_, cached)) => VolumesProbe::Ready(cached.clone()),
        None => VolumesProbe::Busy,
    };
    drop(state);
    drop(guard);
    result
}

/// The filesystem UUID of `device` from a block probe, if any.
///
/// Used when persisting a remembered volume: the stable UUID is stored instead
/// of the volatile device path (marketplace finding, 2026-12-04).
pub fn uuid_for_device(device: &Path) -> Option<String> {
    list_block_volumes()
        .into_iter()
        .find(|v| v.device == device)
        .and_then(|v| v.uuid)
}

/// Concurrent mount/index operations admitted across the D-Bus mount handlers.
/// A mount request runs unbounded work (a udisks2 mount plus a full rescan
/// walk, or a raw-device MFT enumeration), so both the per-device duplicates
/// and the global concurrency must be bounded **before** any blocking task is
/// submitted (same class as the ListVolumes finding, 2026-12-02).
const MAX_CONCURRENT_MOUNTS: usize = 2;

struct MountState {
    /// Keys of the volumes with an admitted, still-running mount operation.
    /// A `Vec` because the bound is a small constant (linear scan) and a
    /// const-initialised static is needed.
    in_flight: Vec<String>,
}

static MOUNT_STATE: Mutex<MountState> = Mutex::new(MountState {
    in_flight: Vec::new(),
});

/// The admission decision for one mount request, made **before** any blocking
/// task is submitted.
pub enum MountAdmission {
    /// The request may run: the guard holds the slot until the request ends.
    Admitted(MountGuard),
    /// The bound is reached or the same volume is already being mounted.
    Busy,
}

/// A reservation of one admitted mount operation. Dropping it releases the
/// slot, so a request that is cancelled or errors out cannot leak capacity.
pub struct MountGuard {
    key: String,
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        let mut state = MOUNT_STATE.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight.retain(|k| k != &self.key);
    }
}

/// Decide, under the mount-state lock and before any blocking task exists,
/// whether one mount request may run. A request is rejected when the same
/// volume (by key) already has an admitted mount in flight, or when
/// [`MAX_CONCURRENT_MOUNTS`] operations are running globally: a burst of
/// requests then queues no work at all instead of one unbounded
/// mount/rescan/MFT job per call.
///
/// The key must identify the *volume*, not the volatile device path, whenever
/// the caller knows a stable identity (the `uuid=<uuid>` form used by
/// `mount_ntfs`); callers that only have a device path use that path, which
/// still bounds duplicates per request. The guard must be held for the whole
/// request and never passed to another task.
pub fn admit_mount(key: &str) -> MountAdmission {
    let mut state = MOUNT_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.in_flight.contains(&key.to_string()) || state.in_flight.len() >= MAX_CONCURRENT_MOUNTS
    {
        return MountAdmission::Busy;
    }
    state.in_flight.push(key.to_string());
    MountAdmission::Admitted(MountGuard {
        key: key.to_string(),
    })
}

/// Split a device path into its parent and trailing partition number.
///
/// `/dev/sda2` -> (`/dev/sda`, 2); `/dev/nvme0n1p3` -> (`/dev/nvme0n1`, 3);
/// a device without a trailing number -> (the whole path, 0).
fn partition_sort_key(device: &Path) -> (String, u32) {
    let text = device.to_string_lossy();
    let bytes = text.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_digit() {
        end -= 1;
    }
    if end == bytes.len() {
        return (text.into_owned(), 0);
    }
    let number = text[end..].parse().unwrap_or(0);
    let mut parent_end = end;
    if parent_end > 0 && bytes[parent_end - 1] == b'p' {
        parent_end -= 1;
    }
    (text[..parent_end].to_string(), number)
}

/// Parse `blkid -o export` output (blank-line-separated device blocks).
fn parse_blkid_export(text: &str) -> Vec<Volume> {
    let mut out = Vec::new();
    let mut device: Option<String> = None;
    let mut uuid: Option<String> = None;
    let mut label: Option<String> = None;
    let mut fstype: Option<String> = None;

    for line in text.lines() {
        if line.trim().is_empty() {
            flush(&mut out, &mut device, &mut uuid, &mut label, &mut fstype);
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            match key {
                "DEVNAME" => device = Some(value.to_string()),
                "UUID" => uuid = Some(value.to_string()),
                "LABEL" => label = Some(value.to_string()),
                "TYPE" => fstype = Some(value.to_string()),
                _ => {}
            }
        }
    }
    flush(&mut out, &mut device, &mut uuid, &mut label, &mut fstype);
    out
}

fn flush(
    out: &mut Vec<Volume>,
    device: &mut Option<String>,
    uuid: &mut Option<String>,
    label: &mut Option<String>,
    fstype: &mut Option<String>,
) {
    if let Some(dev) = device.take() {
        if let Some(fs) = fstype.take() {
            if !fs.is_empty() && fs != "swap" {
                out.push(Volume {
                    device: PathBuf::from(dev),
                    uuid: uuid.take(),
                    label: label.take(),
                    fstype: fs,
                    mount_point: None,
                });
            }
        }
    }
    *uuid = None;
    *label = None;
    *fstype = None;
}

/// Probe a single device's filesystem type with `blkid`.
pub fn probe_fstype(device: &Path) -> Option<String> {
    let device_str = device.to_string_lossy();
    // `--` before the device: the string arrives from a (polkit-gated)
    // caller, and a value starting with `-` would otherwise be permuted by
    // getopt and parsed as options.
    let output = crate::ntfs::run_command_timeout(
        "blkid",
        &["-o", "value", "-s", "TYPE", "--", &device_str],
        PROBE_TIMEOUT,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let fstype = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!fstype.is_empty()).then_some(fstype)
}

/// The status shown in the settings UI: `unmounted`, `indexing`, or `indexed`.
pub fn status(volume: &Volume, index: &IndexManager) -> &'static str {
    if is_indexing(&volume.device) {
        return "indexing";
    }
    let Some(mount_point) = &volume.mount_point else {
        return "unmounted";
    };
    if index
        .roots()
        .iter()
        .any(|r| r.path.as_path() == mount_point.as_path())
    {
        "indexed"
    } else {
        "unmounted"
    }
}

/// Mount a non-NTFS volume through udisks2 and return its mount point.
///
/// A volume that is already mounted reuses its existing mount point. The mount
/// is writable (the desktop's normal behaviour); only the NTFS MFT path needs
/// the read-only invariant.
pub fn mount_generic(device: &Path) -> Result<PathBuf, String> {
    if let Some(mount_point) = existing_mount_point(device) {
        return Ok(mount_point);
    }
    // B3: prefer the udisks2 D-Bus API; it returns the mount point directly.
    match crate::udisks::mount(device, None) {
        Ok(mount_point) => return Ok(mount_point),
        Err(err) => {
            tracing::debug!(
                device = %device.display(),
                error = %err,
                "volumes: udisks2 D-Bus mount failed; falling back to udisksctl"
            );
        }
    }
    let device_str = device.to_string_lossy();
    let output = crate::ntfs::run_command_timeout(
        "udisksctl",
        &["mount", "--no-user-interaction", "-b", &device_str],
        crate::ntfs::UDISKS_TIMEOUT,
    )
    .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("could not mount {}: {stderr}", device.display()));
    }
    // B3: prefer the kernel mount table over parsing English output. The
    // `udisksctl` text is only a fallback for a mount that has not appeared in
    // `/proc/mounts` yet.
    if let Some(mount_point) = existing_mount_point(device) {
        return Ok(mount_point);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(pos) = stdout.find(" at ") {
        let mount_point = stdout[pos + 4..].trim().trim_end_matches('.').trim();
        if !mount_point.is_empty() {
            return Ok(PathBuf::from(mount_point));
        }
    }
    Err(format!(
        "udisksctl mounted {} but its mount point could not be determined",
        device.display()
    ))
}

/// The mount point of `device` from `/proc/mounts`, if mounted.
pub fn existing_mount_point(device: &Path) -> Option<PathBuf> {
    mounts::read_mounts()
        .unwrap_or_default()
        .into_iter()
        .find(|m| Path::new(&m.source) == device)
        .map(|m| m.mount_point)
}

/// Unmount `device` at `mount_point`.
///
/// Daemon-created private NTFS mounts are released with `umount` (retrying a
/// busy mount, then falling back to a lazy unmount). Everything else goes
/// through `udisksctl` so the desktop's view stays consistent, with `umount` as
/// a fallback.
pub fn unmount(device: &Path, mount_point: &Path) -> Result<(), String> {
    let private = mount_point.starts_with(crate::ntfs::PRIVATE_MOUNT_ROOT);
    let mount_point_str = mount_point.to_string_lossy();
    // Success is keyed on THIS mount point being gone, not on the device
    // vanishing from the mount table: a device legitimately mounted at two
    // points made a successful unmount report failure (the other mount kept
    // the device "present").
    let gone = |point: &Path| {
        mounts::read_mounts()
            .unwrap_or_default()
            .iter()
            .all(|m| m.mount_point != point)
    };
    if private {
        for _ in 0..3 {
            let ok = crate::ntfs::run_command_timeout(
                "umount",
                &[&mount_point_str],
                crate::ntfs::UNMOUNT_TIMEOUT,
            )
            .map(|s| s.status.success())
            .unwrap_or(false);
            if ok && gone(mount_point) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = crate::ntfs::run_command_timeout(
            "umount",
            &["-l", &mount_point_str],
            crate::ntfs::UNMOUNT_TIMEOUT,
        );
    } else {
        // B3: prefer the udisks2 D-Bus API.
        if crate::udisks::unmount(device).is_ok() && existing_mount_point(device).is_none() {
            return Ok(());
        }
        let device_str = device.to_string_lossy();
        let output = crate::ntfs::run_command_timeout(
            "udisksctl",
            &["unmount", "--no-user-interaction", "-b", &device_str],
            crate::ntfs::UDISKS_TIMEOUT,
        );
        if let Ok(output) = output {
            if output.status.success() && existing_mount_point(device).is_none() {
                return Ok(());
            }
        }
        let _ = crate::ntfs::run_command_timeout(
            "umount",
            &[&mount_point_str],
            crate::ntfs::UNMOUNT_TIMEOUT,
        );
    }
    if gone(mount_point) {
        Ok(())
    } else {
        Err(format!("could not unmount {}", mount_point.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// The probe tests share the process-global `PROBE_STATE`, so without
    /// serialisation one test's reset can clear the cache between another test's
    /// two calls and make it look like a cache miss.
    /// `a_cached_result_is_served_without_probing` was intermittently failing
    /// for exactly that reason. Each probe test holds this guard for its body.
    static PROBE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_probe_tests() -> std::sync::MutexGuard<'static, ()> {
        PROBE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn parses_all_filesystems_and_skips_swap() {
        let text = "\
DEVNAME=/dev/sda1
UUID=AAAA-BBBB
TYPE=ntfs
LABEL=Windows

DEVNAME=/dev/sda2
UUID=CCCC-DDDD
TYPE=ext4
LABEL=Root

DEVNAME=/dev/sda3
UUID=EEEE-FFFF
TYPE=swap
";
        let volumes = parse_blkid_export(text);
        assert_eq!(volumes.len(), 2);
        assert_eq!(volumes[0].device, PathBuf::from("/dev/sda1"));
        assert_eq!(volumes[0].fstype, "ntfs");
        assert!(volumes[0].is_ntfs());
        assert_eq!(volumes[1].fstype, "ext4");
        assert!(!volumes[1].is_ntfs());
    }

    fn reset_probe_state() {
        let mut state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = false;
        state.waiters = 0;
        state.cached = None;
    }

    /// The mount tests share the process-global `MOUNT_STATE`; serialize them
    /// like the probe tests.
    static MOUNT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn reset_mount_state() {
        let mut state = MOUNT_STATE.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight.clear();
    }

    #[test]
    fn duplicate_mounts_of_the_same_volume_are_rejected() {
        // Marketplace finding (2026-12-04): a second request for a volume
        // already being mounted must be rejected before it queues any blocking
        // work, and the slot must be released when the guard drops.
        let _serial = MOUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_mount_state();

        let guard = match admit_mount("uuid=AAAA-BBBB") {
            MountAdmission::Admitted(guard) => guard,
            MountAdmission::Busy => panic!("fresh mount must be admitted"),
        };
        assert!(matches!(
            admit_mount("uuid=AAAA-BBBB"),
            MountAdmission::Busy
        ));

        drop(guard);
        // The slot is free again after the request ended.
        assert!(matches!(
            admit_mount("uuid=AAAA-BBBB"),
            MountAdmission::Admitted(_)
        ));
        reset_mount_state();
    }

    #[test]
    fn concurrent_mounts_are_globally_bounded() {
        let _serial = MOUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_mount_state();

        let _guards: Vec<MountGuard> = (0..MAX_CONCURRENT_MOUNTS)
            .map(|i| match admit_mount(&format!("uuid=VOL-{i}")) {
                MountAdmission::Admitted(guard) => guard,
                MountAdmission::Busy => panic!("mount {i} must be admitted"),
            })
            .collect();
        // One more distinct volume beyond the global bound is rejected.
        assert!(matches!(admit_mount("uuid=EXTRA"), MountAdmission::Busy));
        reset_mount_state();
    }

    /// The inline coalescing path used by the tests, equivalent to the
    /// runner/waiter halves the D-Bus handler submits as blocking tasks.
    fn shared_probe(probe: impl FnOnce() -> Vec<Volume>) -> VolumesProbe {
        match admit_probe() {
            ProbeAdmission::Ready(volumes) => VolumesProbe::Ready(volumes),
            ProbeAdmission::Busy => VolumesProbe::Busy,
            ProbeAdmission::Runner => VolumesProbe::Ready(run_with_probe(probe)),
            ProbeAdmission::Waiter(guard) => wait_shared_probe(guard),
        }
    }

    #[test]
    fn concurrent_probes_coalesce_into_one_child() {
        // The admission finding: many independent callers must not each start a
        // `blkid` child. One caller runs the probe; the rest join it and receive
        // the same result.
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let _serial = lock_probe_tests();
        reset_probe_state();
        let runs = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(MAX_PROBE_WAITERS + 1));

        let mut handles = Vec::new();
        for _ in 0..MAX_PROBE_WAITERS {
            let runs = Arc::clone(&runs);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                // If this caller wins the race it becomes the probe and blocks
                // briefly, so the others are forced to join rather than start
                // their own.
                match shared_probe(|| {
                    runs.fetch_add(1, AtomicOrdering::SeqCst);
                    std::thread::sleep(Duration::from_millis(50));
                    vec![test_volume("/dev/omavry-probe")]
                }) {
                    VolumesProbe::Ready(v) => v,
                    VolumesProbe::Busy => Vec::new(),
                }
            }));
        }
        barrier.wait();
        // Let the racers run to completion.
        let mut ready = 0;
        for handle in handles {
            let out = handle.join().unwrap();
            if !out.is_empty() {
                ready += 1;
                assert_eq!(out[0].device, PathBuf::from("/dev/omavry-probe"));
            }
        }
        // At most one probe ran: the rest were either cached or joined it.
        assert_eq!(
            runs.load(AtomicOrdering::SeqCst),
            1,
            "concurrent probes must coalesce into a single child"
        );
        assert!(ready > 0, "at least one caller must receive the result");
        reset_probe_state();
    }

    #[test]
    fn a_burst_past_the_waiter_bound_is_rejected_as_busy() {
        let _serial = lock_probe_tests();
        reset_probe_state();
        // Simulate an in-flight probe that already has the maximum number of
        // waiters. The next caller must be rejected immediately instead of
        // queueing another blocking job, so the admission bound holds.
        {
            let mut state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight = true;
            state.waiters = MAX_PROBE_WAITERS;
        }

        assert!(
            matches!(shared_probe(Vec::new), VolumesProbe::Busy),
            "a caller past the waiter bound must get Busy, not a new probe"
        );
        reset_probe_state();
    }

    #[test]
    fn admission_is_decided_before_any_blocking_task_is_submitted() {
        // Marketplace finding (2026-12-02): the D-Bus handler used to submit a
        // blocking task per request and only then learn that the request
        // should have been served from the cache or rejected. Admission must
        // decide cache/busy/runner/waiter with no task submitted, and the
        // runner/waiter split must still coalesce.
        let _serial = lock_probe_tests();
        reset_probe_state();

        // First caller becomes the runner (a task will be submitted).
        assert!(matches!(
            admit_probe(),
            ProbeAdmission::Runner | ProbeAdmission::Waiter(_)
        ));
        // Every subsequent caller while the probe is in flight is admitted as
        // a waiter (one bounded task each), until the bound, then Busy.
        let mut guards = Vec::new();
        for _ in 0..MAX_PROBE_WAITERS {
            match admit_probe() {
                ProbeAdmission::Waiter(guard) => guards.push(guard),
                _ => panic!("an in-flight probe must admit waiters"),
            }
        }
        assert!(matches!(admit_probe(), ProbeAdmission::Busy));
        // Dropping the guards releases the slots, so callers are admitted
        // again: no capacity is leaked by rejected or cancelled callers.
        drop(guards);
        assert!(matches!(
            admit_probe(),
            ProbeAdmission::Waiter(_) | ProbeAdmission::Runner
        ));
        reset_probe_state();

        // A fresh cache needs no blocking task at all.
        {
            let mut state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
            state.cached = Some((Instant::now(), vec![test_volume("/dev/omavry-cache")]));
        }
        match admit_probe() {
            ProbeAdmission::Ready(v) => {
                assert_eq!(v[0].device, PathBuf::from("/dev/omavry-cache"));
            }
            _ => panic!("a fresh cache must be admitted without a task"),
        }
        reset_probe_state();
    }

    #[test]
    fn runner_and_waiter_halves_coalesce_and_release_slots() {
        let _serial = lock_probe_tests();
        reset_probe_state();

        // Runner path publishes the result and releases the slot.
        let runner = std::thread::spawn(|| match admit_probe() {
            ProbeAdmission::Runner => run_with_probe(|| {
                std::thread::sleep(Duration::from_millis(50));
                vec![test_volume("/dev/omavry-split")]
            }),
            _ => panic!("the first caller must be the runner"),
        });
        // Wait until the runner has actually claimed the in-flight slot
        // before spawning the waiter, so admission ordering is deterministic.
        loop {
            let claimed = PROBE_STATE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .in_flight;
            if claimed || runner.is_finished() {
                break;
            }
        }
        // Waiter path joins the runner and receives its published result.
        let waiter = std::thread::spawn(|| match admit_probe() {
            ProbeAdmission::Waiter(guard) => match wait_shared_probe(guard) {
                VolumesProbe::Ready(v) => v,
                VolumesProbe::Busy => panic!("an in-flight probe must be joined, not timed out"),
            },
            _ => panic!("the second caller must be a waiter"),
        });
        assert_eq!(
            runner.join().unwrap()[0].device,
            PathBuf::from("/dev/omavry-split")
        );
        assert_eq!(
            waiter.join().unwrap()[0].device,
            PathBuf::from("/dev/omavry-split")
        );

        let state = PROBE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!state.in_flight);
        assert_eq!(state.waiters, 0, "the waiter slot must be released");
        drop(state);
        reset_probe_state();
    }

    /// Regression for the intermittent CI failure in
    /// `concurrent_probes_coalesce_into_one_child`: "attempt to subtract with
    /// overflow" at the waiter decrement. Re-runs the real coalescing path many
    /// times so the interleaving (a waiter whose generation finished before it
    /// re-acquired the lock) is actually exercised, and asserts the waiter
    /// counter always returns to zero.
    #[test]
    fn repeated_waiter_churn_never_underflows_the_waiter_count() {
        use std::sync::Barrier;

        let _serial = lock_probe_tests();
        for _ in 0..25 {
            reset_probe_state();
            let barrier = Arc::new(Barrier::new(MAX_PROBE_WAITERS + 1));
            let mut handles = Vec::new();
            for _ in 0..MAX_PROBE_WAITERS {
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    // An instant probe maximises the chance that the probe
                    // completes while the other callers are still resuming from
                    // the condvar, which is the underflow window.
                    let _ = shared_probe(Vec::new);
                }));
            }
            barrier.wait();
            for handle in handles {
                handle
                    .join()
                    .expect("a waiter panicked instead of saturating");
            }
            let waiters = PROBE_STATE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .waiters;
            assert_eq!(waiters, 0, "waiter count must return to zero");
        }
        reset_probe_state();
    }

    #[test]
    fn a_cached_result_is_served_without_probing() {
        let _serial = lock_probe_tests();
        reset_probe_state();
        assert!(matches!(
            shared_probe(|| vec![test_volume("/dev/omavry-first")]),
            VolumesProbe::Ready(v) if v[0].device.as_path() == Path::new("/dev/omavry-first")
        ));
        // A second call within the TTL is served from the cache: the probe
        // closure panics if it is ever called.
        assert!(matches!(
            shared_probe(|| panic!("the cache must be served without probing")),
            VolumesProbe::Ready(v) if v[0].device.as_path() == Path::new("/dev/omavry-first")
        ));
        reset_probe_state();
    }

    fn test_volume(device: &str) -> Volume {
        Volume {
            device: PathBuf::from(device),
            uuid: None,
            label: None,
            fstype: "ext4".into(),
            mount_point: None,
        }
    }

    #[test]
    fn indexing_guard_clears_on_drop() {
        let device = Path::new("/dev/omavry-test-volume");
        assert!(!is_indexing(device));
        {
            let _guard = IndexingGuard::new(device);
            assert!(is_indexing(device));
        }
        assert!(!is_indexing(device));
    }
}
