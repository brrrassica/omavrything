//! NTFS partition mounting, auto-mount policy, and MFT-based indexing.
//!
//! Mounting prefers udisks2 (so the desktop sees the partition) and falls back
//! to a private read-only `ntfs3` mount. Indexing reads the MFT directly from
//! the raw device via `omavrything-ntfs`, so a partition can be indexed without
//! being mounted.
//!
//! M18 (mount lifecycle): the daemon records which mounts it created in an
//! ownership state file, unmounts only those on shutdown, reconciles the state
//! on restart, and drops a mount's index entries when the mount disappears
//! (re-indexing when it returns).

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omavrything_core::index::{FsKind, Index};
use omavrything_ntfs::{NtfsEntry, NtfsPartition, NtfsVolume};
use tracing::{debug, info, warn};

use crate::config::SharedConfig;
use crate::manager::IndexManager;

/// The private mount root used when udisks2 is unavailable.
pub(crate) const PRIVATE_MOUNT_ROOT: &str = "/run/omavrything/ntfs";

/// B5: every mount is read-only and hardened against setuid, device nodes, and
/// execution. The daemon only reads the MFT, so none of these are needed.
pub(crate) const MOUNT_OPTIONS: &str = "ro,nosuid,nodev,noexec";

/// B5: a mount or udisks2 call that hangs must not wedge the daemon.
pub(crate) const MOUNT_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const UDISKS_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(10);

/// B7: serialize policy-file writes in-process. Callers already hold the
/// `Mutex<NtfsPolicy>`; this lock also covers a save reached through a
/// different policy instance (e.g. startup reconciliation).
static POLICY_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Serialize ownership-file writes the same way: `save_snapshot` is captured
/// outside the ownership mutex (issue 147), so two threads can reach the disk
/// write concurrently.
static OWNERSHIP_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Per-saver temp-name nonce, so concurrent saves never share one fixed temp
/// path (same collision issue 145 fixed for the state config).
static STATE_SAVE_NONCE: AtomicU64 = AtomicU64::new(0);

/// M18 (B2): the mount-ownership state file, next to the auto-mount policy.
/// One `mount_point<TAB>owned` line per tracked mount; `owned` is `1` for a
/// mount the daemon created (unmounted on shutdown) and `0` for a pre-existing
/// user/udisks2 mount (never unmounted).
const OWNED_FILE_NAME: &str = "mounts.state";

/// The error prefix returned when a mount is writable and MFT indexing is
/// refused (B12). This is an expected, non-fatal outcome — the generic
/// filesystem walker still indexes the mount — so callers log it at `info`
/// rather than `error`. Shared so the producer and the caller cannot drift.
pub const WRITABLE_MOUNT_ERR: &str = "refusing to index writable mount";

/// Mount an NTFS device read-only, preferring udisks2 and falling back to a
/// private `ntfs3` mount. Returns the mount point.
///
/// A device that is already mounted (e.g. by udisks2 at login) reuses its
/// existing mount point rather than attempting a second mount.
///
/// `allow_remount` controls what happens when that mount is **writable**. The
/// daemon never indexes a writable mount (B12), but changing a mount someone
/// else created is a host-wide side effect, so it is only done when the caller
/// opts in:
///
/// * `true` — an explicit user request (`MountNtfs`/`MountVolume`): the mount is
///   remounted read-only and kept that way for the daemon's lifetime.
/// * `false` — automatic discovery (startup, hotplug): the existing mount and
///   its options are left untouched and this returns [`WRITABLE_MOUNT_ERR`], so
///   the caller skips MFT indexing. Startup must never silently take write
///   access away from a running desktop.
pub fn mount_readonly(
    device: &Path,
    uuid: Option<&str>,
    allow_remount: bool,
) -> Result<PathBuf, String> {
    if let Some(mount_point) = existing_mount_point(device) {
        // Diagnostics: a pre-existing mount is *not* daemon-created, and its
        // read-write state is whatever the desktop (udisks2) chose. Log it so
        // the mount-ownership and ro/rw questions can be answered from logs.
        let state = mount_state(device);
        info!(
            device = %device.display(),
            mount_point = %mount_point.display(),
            fs_type = state.as_ref().map(|s| s.0.as_str()).unwrap_or("?"),
            options = state.as_ref().map(|s| s.1.as_str()).unwrap_or("?"),
            "ntfs: reusing pre-existing mount (not daemon-created)"
        );
        // B12: the daemon only indexes read-only mounts. A pre-existing mount
        // (e.g. a udisks2 auto-mount at login) is usually writable. Remounting
        // it changes a mount the daemon does not own, so automatic discovery
        // refuses instead and leaves the desktop's options alone.
        //
        // `mount_is_readonly` re-reads the mount table: a mount that vanished
        // between this and the `existing_mount_point` read reports `None`,
        // which used to fall into `PreexistingMount::Use` and index entries
        // under a root that no longer existed (issue #203c). A vanished mount
        // is treated as not-mounted: fall through and make a fresh (private,
        // read-only) mount, which is also the correct recovery when the table
        // itself could not be read.
        let readonly = match mount_is_readonly(&mount_point) {
            Some(readonly) => readonly,
            None => {
                info!(
                    device = %device.display(),
                    mount_point = %mount_point.display(),
                    "ntfs: mount vanished between mount-table reads; mounting fresh"
                );
                return mount_fresh(device, uuid);
            }
        };
        match pre_existing_mount_action(Some(readonly), allow_remount) {
            PreexistingMount::Use => return Ok(mount_point),
            PreexistingMount::Remount => {
                remount_readonly(&mount_point)?;
                return Ok(mount_point);
            }
            PreexistingMount::Refuse => {
                return Err(format!(
                    "{WRITABLE_MOUNT_ERR} {} (pre-existing writable mount; \
                     list its UUID in ntfs_remount_readonly to opt in)",
                    mount_point.display()
                ));
            }
        }
    }
    mount_fresh(device, uuid)
}

/// Make a fresh mount of `device`, preferring the daemon's private read-only
/// root. Shared by the no-pre-existing-mount path of [`mount_readonly`] and
/// its vanished-mount recovery (issue #203c): in both cases nothing usable is
/// on disk for this device, so the daemon creates the mount itself.
///
/// B3: prefer the udisks2 D-Bus API. It returns the mount point directly,
/// so no English output is parsed. A system service may be denied by
/// udisks2/polkit; fall back to `udisksctl`, then to the private ntfs3
/// mount.
fn mount_fresh(device: &Path, uuid: Option<&str>) -> Result<PathBuf, String> {
    match crate::udisks::mount(device, Some(MOUNT_OPTIONS)) {
        Ok(mount_point) => {
            info!(
                device = %device.display(),
                mount_point = %mount_point.display(),
                "ntfs: udisks2 D-Bus mount succeeded"
            );
            return Ok(mount_point);
        }
        Err(err) => {
            debug!(
                device = %device.display(),
                error = %err,
                "ntfs: udisks2 D-Bus mount failed; falling back"
            );
        }
    }
    if let Some(mount_point) = mount_via_udisks(device) {
        return Ok(mount_point);
    }
    mount_via_ntfs3(device, uuid)
}

/// What to do with a mount that already exists when the daemon wants to index
/// the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreexistingMount {
    /// Already read-only (or unverifiable): index it as-is.
    Use,
    /// Writable and the caller opted in: remount read-only and keep it.
    Remount,
    /// Writable and automatic discovery: leave the desktop's mount alone.
    Refuse,
}

/// Decide the action for a pre-existing mount from its read-only state and
/// whether the caller may remount it.
///
/// This is the whole safety rule in one place so it is unit-testable without a
/// real block device: **automatic discovery never remounts** a mount it does not
/// own, regardless of configuration; only an explicit opt-in (the UUID listed in
/// `ntfs_remount_readonly`, or an explicit user mount request) allows it.
fn pre_existing_mount_action(readonly: Option<bool>, allow_remount: bool) -> PreexistingMount {
    match readonly {
        // Read-only already, or `/proc/mounts` no longer lists it.
        Some(true) | None => PreexistingMount::Use,
        Some(false) if allow_remount => PreexistingMount::Remount,
        Some(false) => PreexistingMount::Refuse,
    }
}

/// Whether automatic discovery (startup or the hotplug monitor) may remount
/// this partition's pre-existing writable mount read-only.
///
/// Being **known** — its UUID is in the auto-mount policy because the daemon
/// indexed it before — is not consent to change a mount the daemon does not
/// own: that policy records which volumes to re-index, not which mounts the
/// user allows to be remounted. Only an explicit `ntfs_remount_readonly` entry
/// opts a volume in, so startup and hotplug share this decision and cannot
/// drift apart.
pub(crate) fn automatic_remount_allowed(config: &SharedConfig, partition: &NtfsPartition) -> bool {
    config.may_remount_readonly(partition.uuid.as_deref())
}

/// Remount `mount_point` read-only (B12). Requires `CAP_SYS_ADMIN`, which the
/// systemd unit grants. The remount is kept: the daemon never indexes a
/// writable mount, so a pre-existing writable mount (a udisks2 auto-mount) is
/// made read-only for the daemon's lifetime.
fn remount_readonly(mount_point: &Path) -> Result<(), String> {
    info!(
        mount_point = %mount_point.display(),
        command = "mount -o remount,ro,nosuid,nodev,noexec <mount_point>",
        "ntfs: remounting a writable mount read-only"
    );
    let mount_point_str = mount_point.to_string_lossy();
    let output = run_command_timeout(
        "mount",
        &["-o", "remount,ro,nosuid,nodev,noexec", &mount_point_str],
        MOUNT_TIMEOUT,
    )
    .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        warn!(
            mount_point = %mount_point.display(),
            stderr = %stderr,
            "ntfs: remount read-only failed"
        );
        return Err(format!(
            "could not remount {} read-only: {stderr}",
            mount_point.display()
        ));
    }
    Ok(())
}

/// The filesystem type and mount options for `device` from `/proc/mounts`, as
/// `(fs_type, options)`. Used only for diagnostics.
fn mount_state(device: &Path) -> Option<(String, String)> {
    let mounts = mount_table().ok()?;
    let dev = device.to_string_lossy();
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let source = fields.next()?;
        let _target = fields.next()?;
        let fs_type = fields.next()?;
        let options = fields.next().unwrap_or("");
        if source == dev {
            return Some((fs_type.to_string(), options.to_string()));
        }
    }
    None
}

/// The mount points of daemon-created private NTFS mounts (under
/// [`PRIVATE_MOUNT_ROOT`]) that are currently live, from `/proc/mounts`.
pub fn private_mounts() -> Vec<PathBuf> {
    mount_table()
        .map(|text| private_mounts_from(&text))
        .unwrap_or_default()
}

/// Parse the private mount points out of a `/proc/mounts` body.
fn private_mounts_from(text: &str) -> Vec<PathBuf> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _source = fields.next()?;
            let target = fields.next()?;
            let target = PathBuf::from(unescape_mount(target));
            target.starts_with(PRIVATE_MOUNT_ROOT).then_some(target)
        })
        .collect()
}

/// Whether the mount at `mount_point` is mounted read-only, from
/// `/proc/mounts`. `None` when the mount point is not currently mounted.
///
/// Used to enforce the read-only invariant (B12): a writable mount is never
/// indexed, so a forced close or power loss cannot set a dirty bit or lose
/// data through the daemon.
pub fn mount_is_readonly(mount_point: &Path) -> Option<bool> {
    mount_table()
        .ok()
        .and_then(|text| mount_is_readonly_from(&text, mount_point))
}

/// Parse the read-only state of `mount_point` out of a `/proc/mounts` body.
fn mount_is_readonly_from(text: &str, mount_point: &Path) -> Option<bool> {
    let target = mount_point.to_string_lossy();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let _source = fields.next()?;
        let mp = fields.next()?;
        let _fs_type = fields.next()?;
        let options = fields.next().unwrap_or("");
        if unescape_mount(mp) == target {
            return Some(readonly_from_options(options));
        }
    }
    None
}

/// Whether a `/proc/mounts` option list marks the mount read-only.
fn readonly_from_options(options: &str) -> bool {
    options.split(',').any(|o| o == "ro")
}

/// The mount point of `device` if it is already mounted, from `/proc/mounts`.
///
/// A device can be mounted in more than one place at once (the desktop's
/// udisks2 mount under `/run/media` AND the daemon's private read-only mount
/// under [`PRIVATE_MOUNT_ROOT`]). When both exist the private mount wins
/// (issue #203a): the pre-existing-mount decision in [`mount_readonly`] used
/// to hinge on whichever entry `/proc/mounts` happened to list first, so the
/// same device could be reused at the desktop's writable mount (refused by
/// the B12 writable check or remounted) even though the daemon's own
/// read-only mount was live the whole time.
pub fn existing_mount_point(device: &Path) -> Option<PathBuf> {
    let mounts = mount_table().ok()?;
    existing_mount_point_from(&mounts, device)
}

/// [`existing_mount_point`] over an explicit mount-table body (testable).
fn existing_mount_point_from(mounts: &str, device: &Path) -> Option<PathBuf> {
    let dev = device.to_string_lossy();
    let mut first: Option<PathBuf> = None;
    let mut private: Option<PathBuf> = None;
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let Some(source) = fields.next() else {
            continue;
        };
        let Some(target) = fields.next() else {
            continue;
        };
        if source != dev {
            continue;
        }
        let target = PathBuf::from(unescape_mount(target));
        if target.starts_with(PRIVATE_MOUNT_ROOT) {
            private.get_or_insert(target);
        } else {
            first.get_or_insert(target);
        }
    }
    private.or(first)
}

/// The daemon's mount table (`/proc/mounts`).
///
/// The daemon's mount namespace is a slave of the host's, so mounts the desktop
/// creates (udisks2) propagate down into it, and mounts the daemon creates are
/// visible here too. `/proc/1/mounts` (the host table) is not readable by the
/// unprivileged daemon user and would hide daemon-created mounts anyway, so
/// mounting happens in the daemon's own namespace.
fn mount_table() -> io::Result<String> {
    std::fs::read_to_string("/proc/mounts")
}

/// Run `prog` with `args`, capturing its output, and kill it if it does not
/// finish within `timeout` (B5). A hung `mount`/`udisksctl` must not wedge the
/// daemon's startup or hotplug thread.
pub(crate) fn run_command_timeout(
    prog: &str,
    args: &[&str],
    timeout: Duration,
) -> io::Result<Output> {
    let mut child = Command::new(prog)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Drain both pipes concurrently with the wait loop. A child that writes
    // more than the pipe capacity (about 64 KiB) blocks in `write` until a
    // reader consumes it, so polling `try_wait` alone would never see it exit
    // and would report a spurious timeout.
    let stdout = child.stdout.take().map(spawn_reader);
    let stderr = child.stderr.take().map(spawn_reader);
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            // The readers are deliberately not joined: a descendant that
            // inherited the pipe could hold it open past the deadline.
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{prog} timed out after {timeout:?}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stdout = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Read `pipe` to EOF on its own thread so a blocked child can still be reaped.
fn spawn_reader<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Decode the octal escapes used by `/proc/mounts` (`\040` space, `\011` tab,
/// `\012` newline, `\134` backslash).
fn unescape_mount(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 4 <= bytes.len() {
            if let Ok(n) = u8::from_str_radix(&s[i + 1..i + 4], 8) {
                out.push(n);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Mount via `udisksctl` (a udisks2 user mount), returning the mount point.
fn mount_via_udisks(device: &Path) -> Option<PathBuf> {
    let device_str = device.to_string_lossy();
    info!(
        device = %device.display(),
        command = "udisksctl mount --no-user-interaction -b <device> -o ro,nosuid,nodev,noexec",
        "ntfs: attempting udisks2 mount"
    );
    let output = run_command_timeout(
        "udisksctl",
        &[
            "mount",
            "--no-user-interaction",
            "-b",
            &device_str,
            "-o",
            MOUNT_OPTIONS,
        ],
        UDISKS_TIMEOUT,
    )
    .ok()?;
    if !output.status.success() {
        warn!(
            device = %device.display(),
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "ntfs: udisksctl mount failed"
        );
        return None;
    }
    // B3: prefer the kernel mount table over parsing English output. The
    // `udisksctl` text is only a fallback for a mount that has not appeared in
    // `/proc/mounts` yet.
    let mount_point = existing_mount_point(device)
        .or_else(|| parse_udisks_mount_point(&String::from_utf8_lossy(&output.stdout)));
    if let Some(ref mp) = mount_point {
        let state = mount_state(device);
        info!(
            device = %device.display(),
            mount_point = %mp.display(),
            fs_type = state.as_ref().map(|s| s.0.as_str()).unwrap_or("?"),
            options = state.as_ref().map(|s| s.1.as_str()).unwrap_or("?"),
            "ntfs: udisks2 mount result"
        );
    }
    mount_point
}

/// Parse the mount point from `udisksctl mount` output, e.g.
/// `Mounted /dev/sda1 at /run/media/sam/Data.`
fn parse_udisks_mount_point(text: &str) -> Option<PathBuf> {
    let idx = text.find(" at ")?;
    let rest = &text[idx + 4..];
    let end = rest.find('.').unwrap_or(rest.len());
    let path = rest[..end].trim();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// B6: a stable, collision-free private mount-point name. Prefer the UUID;
/// fall back to the device basename (e.g. `sda1`) when the volume has no UUID,
/// so two UUID-less volumes never share the constant `volume` mount point.
fn private_mount_name(device: &Path, uuid: Option<&str>) -> String {
    let raw = uuid
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| {
            device
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "volume".to_string());
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "volume".to_string()
    } else {
        sanitized
    }
}

/// Mount via the kernel `ntfs3` driver at a private read-only mount point.
fn mount_via_ntfs3(device: &Path, uuid: Option<&str>) -> Result<PathBuf, String> {
    let name = private_mount_name(device, uuid);
    let mount_point = PathBuf::from(PRIVATE_MOUNT_ROOT).join(name);
    std::fs::create_dir_all(&mount_point).map_err(|e| e.to_string())?;
    let device_str = device.to_string_lossy();
    let mount_point_str = mount_point.to_string_lossy();
    info!(
        device = %device.display(),
        mount_point = %mount_point.display(),
        command = "mount -t ntfs3 -o ro,nosuid,nodev,noexec <device> <mount_point>",
        "ntfs: attempting private ntfs3 mount (daemon-created)"
    );
    let output = run_command_timeout(
        "mount",
        &[
            "-t",
            "ntfs3",
            "-o",
            MOUNT_OPTIONS,
            &device_str,
            &mount_point_str,
        ],
        MOUNT_TIMEOUT,
    )
    .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        warn!(
            device = %device.display(),
            mount_point = %mount_point.display(),
            stderr = %stderr,
            "ntfs: private ntfs3 mount failed"
        );
        return Err(stderr);
    }
    let state = mount_state(device);
    info!(
        device = %device.display(),
        mount_point = %mount_point.display(),
        fs_type = state.as_ref().map(|s| s.0.as_str()).unwrap_or("?"),
        options = state.as_ref().map(|s| s.1.as_str()).unwrap_or("?"),
        "ntfs: private ntfs3 mount result (daemon-created; unmounted on shutdown)"
    );
    Ok(mount_point)
}

/// How many times a busy unmount is retried before the lazy fallback, and how
/// long to wait between attempts (B13).
const BUSY_UNMOUNT_RETRIES: u32 = 3;
const BUSY_UNMOUNT_BACKOFF: Duration = Duration::from_millis(200);

/// Whether `mount_point` is still a live mount under [`PRIVATE_MOUNT_ROOT`].
fn still_mounted(mount_point: &Path) -> bool {
    private_mounts().iter().any(|m| m == mount_point)
}

/// Unmount one private mount point, retrying a bounded number of times when
/// the mount is busy, then falling back to a lazy (`umount -l`) unmount (B13).
/// Returns whether the mount was released; a mount that survives even the lazy
/// unmount is logged with its mount point and reported (never fatal, B14).
fn unmount_mount_point(mount_point: &Path) -> bool {
    let mount_point_str = mount_point.to_string_lossy();
    for attempt in 1..=BUSY_UNMOUNT_RETRIES {
        let ok = run_command_timeout("umount", &[&mount_point_str], UNMOUNT_TIMEOUT)
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok && !still_mounted(mount_point) {
            return true;
        }
        debug!(
            mount_point = %mount_point.display(),
            attempt,
            "ntfs: umount failed or the mount is still live; retrying"
        );
        std::thread::sleep(BUSY_UNMOUNT_BACKOFF);
    }
    let lazy = run_command_timeout("umount", &["-l", &mount_point_str], UNMOUNT_TIMEOUT)
        .map(|o| o.status.success())
        .unwrap_or(false);
    if lazy && !still_mounted(mount_point) {
        info!(
            mount_point = %mount_point.display(),
            "ntfs: lazy unmount released the busy mount"
        );
        return true;
    }
    warn!(
        mount_point = %mount_point.display(),
        "ntfs: mount could not be released even with a lazy unmount; leaving it in place (non-fatal)"
    );
    false
}

/// Unmount every live daemon-created private mount. Used on shutdown (B9) and
/// by startup reconciliation (B10). Each unmount is bounded by the retry loop
/// and the lazy fallback (B13); a failure is logged, never fatal (B14).
///
/// M18 (B1): only mounts the daemon created are unmounted. A private mount
/// under [`PRIVATE_MOUNT_ROOT`] is daemon-created by construction; a
/// pre-existing user/udisks2 mount (e.g. under `/run/media`) is never in that
/// set, so it is never touched. Released mounts are forgotten from the
/// ownership state (B2).
pub fn unmount_all_private() {
    let mounts = private_mounts();
    if mounts.is_empty() {
        return;
    }
    let mut ownership = MountOwnership::load(default_ownership_path());
    let owned = daemon_owned_mounts(mounts, &ownership);
    if owned.is_empty() {
        return;
    }
    info!(
        mounts = ?owned,
        "ntfs: unmounting daemon-created private mounts"
    );
    let mut dirty = false;
    for mount_point in &owned {
        if unmount_mount_point(mount_point) {
            dirty |= ownership.forget(mount_point);
        }
    }
    if dirty {
        if let Err(e) = ownership.save() {
            warn!(error = %e, "ntfs: could not persist mount ownership");
        }
    }
}

/// B1: select only the mounts the daemon owns. A private mount under
/// [`PRIVATE_MOUNT_ROOT`] is daemon-created by construction; the ownership
/// state is consulted so a mount recorded as pre-existing is never selected.
fn daemon_owned_mounts(mounts: Vec<PathBuf>, ownership: &MountOwnership) -> Vec<PathBuf> {
    mounts
        .into_iter()
        .filter(|mp| mp.starts_with(PRIVATE_MOUNT_ROOT) || ownership.is_owned(mp))
        .collect()
}

/// M18 (B2): the persisted mount-ownership state.
///
/// Maps mount point -> owned flag. A mount the daemon created (`owned`) is
/// unmounted on shutdown and reconciled on restart; a pre-existing user or
/// udisks2 mount (`!owned`) is never unmounted. The state is written
/// atomically (temp file + rename) so a crash mid-write leaves the previous
/// state intact.
#[derive(Debug, Default)]
pub struct MountOwnership {
    path: PathBuf,
    entries: std::collections::HashMap<PathBuf, bool>,
}

impl MountOwnership {
    /// Load the ownership state from `path`. A missing or unreadable file is
    /// an empty state (nothing is owned yet).
    pub fn load(path: PathBuf) -> Self {
        let entries = std::fs::read_to_string(&path)
            .map(|text| {
                text.lines()
                    .filter_map(|line| {
                        let (mp, owned) = line.split_once('\t')?;
                        Some((PathBuf::from(mp), owned == "1"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self { path, entries }
    }

    /// Whether `mount_point` is tracked as daemon-owned.
    pub fn is_owned(&self, mount_point: &Path) -> bool {
        self.entries.get(mount_point).copied().unwrap_or(false)
    }

    /// The tracked mount points.
    pub fn mount_points(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self.entries.keys().cloned().collect();
        v.sort();
        v
    }

    /// The number of tracked mounts.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the state is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Record `mount_point` with `owned`. Does not persist; call
    /// [`Self::save`] or persist a [`Self::save_snapshot`] outside any mutex.
    pub fn record(&mut self, mount_point: &Path, owned: bool) {
        self.entries.insert(mount_point.to_path_buf(), owned);
    }

    /// Drop the entry for `mount_point`. Returns `true` if the state changed.
    pub fn forget(&mut self, mount_point: &Path) -> bool {
        self.entries.remove(mount_point).is_some()
    }

    /// Prune entries whose mount point is no longer live in `/proc/mounts`
    /// (a mount that disappeared while the daemon was down). Returns `true` if
    /// the state changed.
    pub fn reconcile(&mut self) -> bool {
        let live: HashSet<PathBuf> = private_mounts()
            .into_iter()
            .chain(existing_mount_points_anywhere())
            .collect();
        let before = self.entries.len();
        self.entries.retain(|mp, _| live.contains(mp));
        self.entries.len() != before
    }

    /// Serialize the state for an atomic write. Capture this under the mutex,
    /// drop the guard, then pass it to [`Self::save_snapshot`] so disk I/O does
    /// not stall other ownership users (issue 147).
    pub fn save_snapshot(&self) -> (PathBuf, String) {
        let mut lines: Vec<String> = self
            .entries
            .iter()
            .map(|(mp, owned)| format!("{}\t{}", mp.display(), if *owned { "1" } else { "0" }))
            .collect();
        lines.sort();
        let mut body = lines.join("\n");
        if !body.is_empty() {
            body.push('\n');
        }
        (self.path.clone(), body)
    }

    /// Atomically write a previously captured snapshot.
    pub fn save_snapshot_to(path: &Path, body: &str) -> io::Result<()> {
        let _guard = OWNERSHIP_WRITE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        save_state_atomically(path, body)
    }

    /// Persist the current state atomically.
    pub fn save(&self) -> io::Result<()> {
        let (path, body) = self.save_snapshot();
        Self::save_snapshot_to(&path, &body)
    }
}

/// Atomically replace the NTFS state file `path` with `body`.
///
/// Each saver writes its own uniquely named temp file — a shared fixed temp
/// name collides when two saves run concurrently (issue 145) — and the temp is
/// created through [`omavrything_core::private_file::open_private`], so it
/// carries its final mode from the moment it exists (a plain write would be
/// `0666 & ~umask` for an interval another local process could open it in),
/// never reuses a leftover inode, and does not write through a symlink planted
/// at the predictable path (marketplace finding, 2026-12-04). An existing file
/// keeps its mode; a new one is owner-only, since these files record mount
/// points and volume UUIDs. Writers to the same file are serialized by the
/// caller's write lock.
fn save_state_atomically(path: &Path, body: &str) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mode = std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o600);
    let nonce = STATE_SAVE_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("state.tmp.{}.{}", std::process::id(), nonce));
    let result = (|| {
        let mut file = omavrything_core::private_file::open_private(&tmp, mode)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Every mount point currently live in `/proc/mounts`, not just the private
/// ones. Used by [`MountOwnership::reconcile`] so pre-existing (udisks2) mounts
/// stay tracked.
fn existing_mount_points_anywhere() -> Vec<PathBuf> {
    let Ok(mounts) = mount_table() else {
        return Vec::new();
    };
    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _source = fields.next()?;
            let target = fields.next()?;
            Some(PathBuf::from(unescape_mount(target)))
        })
        .collect()
}

/// The default ownership-state path, next to the auto-mount policy.
pub fn default_ownership_path() -> PathBuf {
    let mut base = default_policy_path();
    base.set_file_name(OWNED_FILE_NAME);
    base
}

/// M18 (B8): drop the index entries of a mount whose mount point is no longer
/// live. Returns whether entries were dropped.
///
/// This must remove the root as well as its records. `Index::remove` only
/// tombstones the records; leaving the root in `Index::roots` makes the volume
/// still report `indexed` and makes the hotplug monitor skip re-indexing when
/// the volume is mounted again.
pub fn drop_mount_entries(index: &IndexManager, mount_point: &Path) -> bool {
    let still_there = existing_mount_points_anywhere()
        .iter()
        .any(|mp| mp == mount_point);
    if still_there {
        return false;
    }
    let dropped = index.with_index_mut(|idx| idx.remove_root(mount_point));
    if dropped {
        info!(
            mount_point = %mount_point.display(),
            "ntfs: mount disappeared; root and index entries dropped"
        );
    }
    dropped
}

/// The lock file guarding the private-mount root (issue #201).
///
/// A dot-file name: mount points created under the root use device basenames
/// or UUIDs, which never start with a dot, so the lock cannot collide with a
/// mount point, and it is a plain file, never a live mount, so the stale-mount
/// reconciliation and shutdown sweep (which act on `/proc/mounts` entries)
/// never touch it.
const MOUNT_ROOT_LOCK_NAME: &str = ".daemon-lock";

/// Exclusive access to the private-mount root, held for the process lifetime.
///
/// The per-socket singleton (`acquire_singleton` in main.rs) does not exclude
/// a second instance started with a custom `--socket`: both instances share
/// the fixed [`PRIVATE_MOUNT_ROOT`] and its ownership state (`mounts.state`),
/// and the newcomer's startup reconciliation ([`reconcile_stale_mounts`]) or
/// shutdown sweep ([`unmount_all_private`]) would lazy-unmount the RUNNING
/// instance's live read-only NTFS mounts. A second flock on a lock file
/// inside the root excludes every instance that can touch the root, whatever
/// its socket path.
///
/// The file is created and held with the same rigor as the daemon singleton:
/// a fresh inode via `create_new` (never write through an inode this call did
/// not create), `O_NOFOLLOW` on the already-exists path, and a regular-file +
/// ownership check before use.
///
/// Returns the held lock file. `Ok(None)` means this uid cannot operate the
/// root at all (the usual case: a developer instance whose user has no write
/// access to the 0750 `omavrything:omavrything` root created by tmpfiles): it
/// cannot mount there (the same permission error fails at mount time) and
/// cannot unmount the mounts that are there (it is not the mounting uid), so
/// there is nothing to exclude it from; it runs without private NTFS mounts,
/// exactly as before. An `Err` is fatal in the caller: the root is in use by
/// another instance, or the lock path is not usable.
pub(crate) fn acquire_mount_root_lock() -> Result<Option<File>, io::Error> {
    acquire_mount_root_lock_at(Path::new(PRIVATE_MOUNT_ROOT))
}

/// [`acquire_mount_root_lock`] over an explicit root (testable).
fn acquire_mount_root_lock_at(root: &Path) -> Result<Option<File>, io::Error> {
    let lock_path = root.join(MOUNT_ROOT_LOCK_NAME);
    // This uid cannot operate the root at all: every private-mount operation
    // would fail with the same permission error, so continue without NTFS
    // private mounts instead of failing startup.
    let run_without = |err: &io::Error| -> Result<Option<File>, io::Error> {
        warn!(
            root = %root.display(),
            error = %err,
            "ntfs: private-mount root is not accessible to this user; running without private NTFS mounts"
        );
        Ok(None)
    };
    if let Err(err) = std::fs::create_dir_all(root) {
        if err.kind() == io::ErrorKind::PermissionDenied {
            return run_without(&err);
        }
        return Err(io::Error::other(format!(
            "cannot create the private-mount root {}: {err}",
            root.display()
        )));
    }
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            // The lock path is predictable, so never write through an inode
            // this call did not create, and only use a regular file of this
            // uid's or root's (mirrors `acquire_singleton`).
            let meta = match std::fs::symlink_metadata(&lock_path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    return run_without(&err);
                }
                Err(err) => return Err(err),
            };
            if !meta.is_file() {
                return Err(io::Error::other(format!(
                    "{} is not a regular file; refusing to use it as the private-mount-root lock",
                    lock_path.display()
                )));
            }
            let euid = omavrything_core::sys::current_uid();
            if meta.uid() != euid && meta.uid() != 0 {
                return Err(io::Error::other(format!(
                    "{} is owned by another user; refusing to use it as the private-mount-root lock",
                    lock_path.display()
                )));
            }
            // O_NOFOLLOW closes the check-then-open race with a planted symlink.
            match OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&lock_path)
            {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    // A lock file this uid may not open: an earlier root
                    // instance left a root-owned lock behind. A uid that
                    // cannot write the root is harmless and continues; a uid
                    // that CAN write the root must not run unsupervised.
                    if !path_is_writable(root) {
                        return run_without(&err);
                    }
                    return Err(io::Error::other(format!(
                        "{} exists but cannot be opened by this uid; if no omavrythingd \
                         is running, remove the stale lock file",
                        lock_path.display()
                    )));
                }
                Err(err) => return Err(err),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            // Cannot create the lock file: usually a uid with no write access
            // to the root. If the root were writable this would be an odd
            // state (a read-only /run?); fail closed rather than run
            // unsupervised.
            if !path_is_writable(root) {
                return run_without(&err);
            }
            return Err(io::Error::other(format!(
                "cannot create the private-mount-root lock {}: {err}",
                lock_path.display()
            )));
        }
        Err(err) => return Err(err),
    };
    // SAFETY: `file` is a valid open fd; `flock` has no other preconditions.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Err(io::Error::other(format!(
                "{} is already held: another omavrythingd instance is using the \
                 private-mount root {}",
                lock_path.display(),
                root.display()
            )));
        }
        return Err(err);
    }
    Ok(Some(file))
}

/// Whether this (effective) uid has write access to `path`. Root always does.
fn path_is_writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if omavrything_core::sys::current_uid() == 0 {
        return true;
    }
    match std::ffi::CString::new(path.as_os_str().as_bytes()) {
        Ok(c) => (unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) }) == 0,
        Err(_) => false,
    }
}

/// Reconcile the private-mount root on startup: unmount stale daemon-created
/// mounts left behind by a `SIGKILL` or crash, before indexing (B10). Called
/// on the NTFS startup thread, so it is non-blocking for the rest of startup,
/// and a failed unmount is non-fatal (B14): a stuck mount cannot put the
/// daemon into a restart loop.
pub fn reconcile_stale_mounts() {
    let stale = private_mounts();
    if stale.is_empty() {
        return;
    }
    warn!(
        mounts = ?stale,
        "ntfs: stale daemon-created mounts from a previous run; unmounting"
    );
    unmount_all_private();
}

/// B4: react to udev block-device events and reconcile the NTFS mounts.
///
/// The daemon shares the host mount namespace, so a udisks2 mount made by the
/// desktop and a private `ntfs3` mount made by the daemon are both visible in
/// `/proc/mounts`. A udev netlink monitor wakes this pass on a block-device
/// add/remove/change; a 30 s timeout is a fallback for a missed event. If the
/// udev socket cannot be opened, the pass falls back to a 2 s poll.
pub fn run_hotplug_monitor(
    index: Arc<IndexManager>,
    policy: Arc<Mutex<NtfsPolicy>>,
    config: Arc<SharedConfig>,
    ownership: Arc<Mutex<MountOwnership>>,
) {
    // Only one monitor may run, even if NTFS is toggled on more than once.
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::SeqCst) {
        debug!("ntfs: hotplug monitor already running");
        return;
    }
    const POLL: Duration = Duration::from_secs(2);
    const FALLBACK: Duration = Duration::from_secs(30);
    const RETRY: Duration = Duration::from_secs(60);
    // Whether the udev monitor is (still) connected. The receiver dies
    // permanently if the uevent thread hits a fatal `recv` error, so track it
    // explicitly instead of treating a disconnected channel like a timeout —
    // that would busy-spin the loop with no blocking wait and no sleep
    // (issue 121).
    let mut events = crate::udev::monitor().ok();
    if events.is_none() {
        warn!("ntfs: udev monitor unavailable; falling back to mount-table polling");
    }
    let mut retry_at: HashMap<PathBuf, Instant> = HashMap::new();
    loop {
        // Drop entries for tracked mounts that vanished while the daemon ran.
        let tracked = {
            let o = ownership.lock().unwrap_or_else(|e| e.into_inner());
            o.mount_points()
        };
        for mount_point in tracked {
            if mount_point_is_live(&mount_point) {
                continue;
            }
            drop_mount_entries(index.as_ref(), &mount_point);
            let snapshot = {
                let mut o = ownership.lock().unwrap_or_else(|e| e.into_inner());
                if o.forget(&mount_point) {
                    Some(o.save_snapshot())
                } else {
                    None
                }
            };
            if let Some((path, body)) = snapshot {
                if let Err(e) = MountOwnership::save_snapshot_to(&path, &body) {
                    warn!(error = %e, "ntfs: could not persist mount ownership");
                }
            }
        }

        // Mount and index a remembered partition that appeared.
        for part in omavrything_ntfs::list_ntfs_partitions() {
            // The runtime gate also binds the hotplug path: after
            // `SetConfig("ntfs", "false")` (which deliberately unmounts
            // nothing), a remembered partition that (re)appears must not be
            // re-indexed behind the user's back (issue 164).
            if !config.ntfs() {
                continue;
            }
            let Some(mount_point) = existing_mount_point(&part.device) else {
                continue;
            };
            if index
                .roots()
                .iter()
                .any(|root| root.path.as_path() == mount_point.as_path())
            {
                continue;
            }
            let known = part
                .uuid
                .as_deref()
                .map(|uuid| {
                    policy
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_known(uuid)
                })
                .unwrap_or(false);
            if !known {
                continue;
            }
            if retry_at
                .get(&part.device)
                .is_some_and(|deadline| *deadline > Instant::now())
            {
                continue;
            }
            // A known UUID (remembered from an earlier index) authorizes
            // re-indexing, NOT remounting a mount the desktop owns. Automatic
            // discovery may remount read-only only when the volume is
            // explicitly listed in `ntfs_remount_readonly`.
            let allow_remount = automatic_remount_allowed(config.as_ref(), &part);
            // A malformed volume makes the MFT parser (and the run-list decode
            // behind it) read attacker-controlled on-disk data. Contain a panic
            // here — as the startup pass does — so a crafted volume backs off
            // this partition instead of terminating the monitor thread.
            match crate::contain_panic(|| {
                mount_index_and_remember_with_ownership(
                    index.as_ref(),
                    policy.as_ref(),
                    ownership.as_ref(),
                    &part,
                    allow_remount,
                )
            }) {
                Ok(Ok(mount_point)) => {
                    retry_at.remove(&part.device);
                    info!(
                        device = %part.device.display(),
                        mount_point = %mount_point.display(),
                        "ntfs: hotplug mount indexed"
                    );
                }
                Ok(Err(err)) => {
                    warn!(
                        device = %part.device.display(),
                        error = %err,
                        "ntfs: hotplug mount failed; backing off"
                    );
                    retry_at.insert(part.device.clone(), Instant::now() + RETRY);
                }
                Err(()) => {
                    warn!(
                        device = %part.device.display(),
                        "ntfs: hotplug mount panicked on malformed volume; backing off"
                    );
                    retry_at.insert(part.device.clone(), Instant::now() + RETRY);
                }
            }
        }
        match &mut events {
            Some(rx) => {
                if crate::udev::wait_for_block_event(rx, FALLBACK)
                    == crate::udev::EventWait::Disconnected
                {
                    // The monitor thread died (fatal `recv` error). Try to
                    // rebuild it; if that fails, poll the mount table until it
                    // can be recreated rather than spinning on a dead
                    // receiver (issue 121).
                    match crate::udev::monitor() {
                        Ok(rx) => events = Some(rx),
                        Err(err) => {
                            warn!(
                                error = %err,
                                "ntfs: udev monitor lost; falling back to mount-table polling"
                            );
                            events = None;
                            std::thread::sleep(POLL);
                        }
                    }
                }
            }
            None => std::thread::sleep(POLL),
        }
    }
}

/// Whether `mount_point` is currently live in `/proc/mounts`.
fn mount_point_is_live(mount_point: &Path) -> bool {
    existing_mount_points_anywhere()
        .iter()
        .any(|live| live == mount_point)
}

/// Enumerate an NTFS device's MFT into a list of entries, without touching the
/// index.
///
/// This is the expensive half of NTFS indexing: it reads the whole MFT from the
/// raw device and parses every record, which takes seconds on a multi-million
/// record volume. Run it **outside** the index lock so searches keep serving,
/// then apply the result with [`apply_entries`] under a brief write lock.
pub fn enumerate_device(device: &Path) -> Result<Vec<NtfsEntry>, String> {
    let file = std::fs::File::open(device).map_err(|e| e.to_string())?;
    let mut volume = NtfsVolume::open(file).map_err(|e| e.to_string())?;
    // Diagnostics: the `$Volume` dirty flag is the state in which the kernel
    // `ntfs3` driver replays the journal on mount. Log it before the MFT read
    // so a dirty volume is visible in the logs. This is a read-only probe.
    match volume.volume_flags() {
        Ok(Some(flags)) => info!(
            device = %device.display(),
            flags = format!("0x{flags:04x}"),
            dirty = flags & omavrything_ntfs::mft::VOLUME_DIRTY != 0,
            "ntfs: volume flags before MFT read"
        ),
        Ok(None) => debug!(
            device = %device.display(),
            "ntfs: volume flags unavailable (no $Volume record)"
        ),
        Err(err) => warn!(
            device = %device.display(),
            error = %err,
            "ntfs: could not read volume flags"
        ),
    }
    volume.enumerate().map_err(|e| e.to_string())
}

/// A7: validate an NTFS `entry.path` before joining it onto the mount point.
/// The path comes from attacker-controlled on-disk MFT structures, so a crafted
/// record must not be able to escape the mount point: reject absolute paths,
/// `..` components, and Windows drive/UNC forms.
fn is_safe_rel_path(path: &str) -> bool {
    if path.is_empty() {
        return true; // the volume root itself
    }
    let bytes = path.as_bytes();
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return false;
    }
    // A Windows drive form (`C:\…`) or a UNC path (`\\server\…`).
    if bytes.len() >= 2 && bytes[1] == b':' {
        return false;
    }
    !path.split(['/', '\\']).any(|c| c == ".." || c == ".")
}

/// Insert pre-enumerated NTFS entries into `index` under `mount_point`. Performs
/// no device I/O, so the caller can hold the index write lock for the duration.
/// Entries whose path fails the A7 validation are skipped. Returns the number
/// of entries added.
pub fn apply_entries(index: &mut Index, mount_point: &Path, entries: &[NtfsEntry]) -> usize {
    index.add_root(mount_point, FsKind::Ntfs);
    let mut added = 0usize;
    for entry in entries {
        if !is_safe_rel_path(&entry.path) {
            warn!(
                path = %entry.path,
                "ntfs: skipping entry with an unsafe MFT path"
            );
            continue;
        }
        let path = mount_point.join(&entry.path);
        if index.find(&path).is_none() {
            index.insert(&path, entry.is_dir, entry.size, entry.mtime);
            added += 1;
        }
    }
    added
}

/// Mount a partition, index it via the MFT, and remember it in the policy.
///
/// The mount happens before the index lock is taken, so a slow mount does not
/// block searches.
pub fn mount_index_and_remember(
    index: &IndexManager,
    policy: &Mutex<NtfsPolicy>,
    partition: &NtfsPartition,
) -> Result<PathBuf, String> {
    mount_index_and_remember_with_ownership(
        index,
        policy,
        &Mutex::new(MountOwnership::load(default_ownership_path())),
        partition,
        // An explicit `MountNtfs`/`MountVolume` request: the user asked for the
        // volume to be indexed, so remounting a writable mount read-only is the
        // documented consequence (ADR-018).
        true,
    )
}

/// Like [`mount_index_and_remember`], but records the mount's ownership in
/// `ownership` (M18, B2): a mount the daemon created is marked owned (unmounted
/// on shutdown); a pre-existing mount is marked not-owned (never unmounted).
///
/// `allow_remount` is forwarded to [`mount_readonly`]: `true` for an explicit
/// user request, `false` for automatic discovery (startup/hotplug), which must
/// never change a pre-existing mount's options.
pub fn mount_index_and_remember_with_ownership(
    index: &IndexManager,
    policy: &Mutex<NtfsPolicy>,
    ownership: &Mutex<MountOwnership>,
    partition: &NtfsPartition,
    allow_remount: bool,
) -> Result<PathBuf, String> {
    let mount_point = mount_readonly(&partition.device, partition.uuid.as_deref(), allow_remount)?;
    // B12: never index through a writable mount. A forced close or power loss
    // on a writable mount can set the volume's dirty bit or lose data, so a
    // mount that is not verifiably read-only is refused.
    match mount_is_readonly(&mount_point) {
        Some(true) => {}
        Some(false) => {
            return Err(format!("{WRITABLE_MOUNT_ERR} {}", mount_point.display()));
        }
        None => {
            return Err(format!(
                "mount {} vanished before the read-only check",
                mount_point.display()
            ));
        }
    }
    // M18 (B2): record whether this mount is daemon-owned. A private mount
    // under PRIVATE_MOUNT_ROOT was created by the daemon; anything else
    // (udisks2, a pre-existing mount) is not ours to unmount.
    let owned = mount_point.starts_with(PRIVATE_MOUNT_ROOT);
    let snapshot = {
        let mut o = ownership.lock().unwrap_or_else(|e| e.into_inner());
        o.record(&mount_point, owned);
        o.save_snapshot()
    };
    if let Err(e) = MountOwnership::save_snapshot_to(&snapshot.0, &snapshot.1) {
        warn!(error = %e, "ntfs: could not persist mount ownership");
    }
    info!(
        device = %partition.device.display(),
        mount_point = %mount_point.display(),
        owned,
        "ntfs: mount event (daemon-created private mounts are unmounted on shutdown)"
    );
    // Read and parse the MFT outside the index lock: on a multi-million-record
    // volume this takes seconds, and holding the write lock for it would stall
    // every search for the duration. The guard reports "indexing" to the
    // settings UI for the duration of the read.
    let entries = {
        let _indexing = crate::volumes::IndexingGuard::new(&partition.device);
        enumerate_device(&partition.device)?
    };
    index.with_index_mut(|idx| apply_entries(idx, &mount_point, &entries));
    if let Some(uuid) = &partition.uuid {
        let snapshot = {
            let mut p = policy.lock().unwrap_or_else(|e| e.into_inner());
            if p.remember(uuid) {
                Some(p.save_snapshot())
            } else {
                None
            }
        };
        if let Some((path, body)) = snapshot {
            if let Err(e) = NtfsPolicy::save_snapshot_to(&path, &body) {
                warn!(error = %e, "ntfs: could not persist NTFS policy");
            }
        }
    }
    Ok(mount_point)
}

/// The auto-mount policy: partitions that were previously indexed are
/// auto-mounted; newly seen ones are only offered.
#[derive(Debug, Default)]
pub struct NtfsPolicy {
    path: PathBuf,
    known: HashSet<String>,
}

impl NtfsPolicy {
    /// Load the policy from `path` (a newline-separated list of UUIDs).
    pub fn load(path: PathBuf) -> Self {
        let known = std::fs::read_to_string(&path)
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Self { path, known }
    }

    /// Whether a partition with `uuid` was previously indexed.
    pub fn is_known(&self, uuid: &str) -> bool {
        self.known.contains(uuid)
    }

    /// The number of remembered partitions.
    pub fn len(&self) -> usize {
        self.known.len()
    }

    /// Whether the policy is empty.
    pub fn is_empty(&self) -> bool {
        self.known.is_empty()
    }

    /// Remember a partition. Returns `true` if the state changed. Does not
    /// persist; call [`Self::save`] or persist a [`Self::save_snapshot`]
    /// outside any mutex (issue 147).
    pub fn remember(&mut self, uuid: &str) -> bool {
        self.known.insert(uuid.to_string())
    }

    /// Serialize the state for an atomic write. Capture this under the mutex,
    /// drop the guard, then pass it to [`Self::save_snapshot_to`] so disk I/O
    /// does not stall other policy users (issue 147).
    pub fn save_snapshot(&self) -> (PathBuf, String) {
        let mut text: Vec<&str> = self.known.iter().map(String::as_str).collect();
        text.sort_unstable();
        let mut body = text.join("\n");
        if !body.is_empty() {
            body.push('\n');
        }
        (self.path.clone(), body)
    }

    /// Atomically write a previously captured snapshot.
    pub fn save_snapshot_to(path: &Path, body: &str) -> io::Result<()> {
        // B7: serialize writers and write atomically (temp file + rename), so a
        // crash mid-write leaves the previous policy intact.
        let _guard = POLICY_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        save_state_atomically(path, body)
    }
}

/// The default policy path: `/var/lib` for the root system service, the XDG
/// state directory otherwise.
pub fn default_policy_path() -> PathBuf {
    if omavrything_core::sys::current_uid() == 0 {
        PathBuf::from("/var/lib/omavrything/ntfs.state")
    } else {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join("omavrything/ntfs.state")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_mft_paths_are_rejected() {
        // Absolute and Windows-absolute forms cannot escape via join, but are
        // rejected anyway so nothing attacker-shaped is ever joined.
        assert!(!is_safe_rel_path("/etc/passwd"));
        assert!(!is_safe_rel_path("\\Windows\\system32"));
        assert!(!is_safe_rel_path("C:\\Windows"));
        assert!(!is_safe_rel_path("\\\\server\\share"));
        // `..` traversal, in both separator styles.
        assert!(!is_safe_rel_path("../escape"));
        assert!(!is_safe_rel_path("sub/../../escape"));
        assert!(!is_safe_rel_path("sub\\..\\..\\escape"));
        // A single `.` component is likewise never legitimate in an MFT path.
        assert!(!is_safe_rel_path("./x"));
        // Legitimate relative paths pass.
        assert!(is_safe_rel_path("hello.txt"));
        assert!(is_safe_rel_path("subdir/world.txt"));
        assert!(is_safe_rel_path("deep/a/b/c.txt"));
        assert!(is_safe_rel_path(""));
    }

    #[test]
    fn a_crafted_mft_path_cannot_escape_the_mount_point() {
        let mut index = Index::new();
        let mount_point = Path::new("/mnt/ntfs");
        let entries = vec![
            NtfsEntry {
                path: "../../etc/passwd".to_string(),
                is_dir: false,
                size: 1,
                mtime: 0,
            },
            NtfsEntry {
                path: "/etc/shadow".to_string(),
                is_dir: false,
                size: 1,
                mtime: 0,
            },
            NtfsEntry {
                path: "safe.txt".to_string(),
                is_dir: false,
                size: 1,
                mtime: 0,
            },
        ];
        let added = apply_entries(&mut index, mount_point, &entries);
        assert_eq!(added, 1);
        assert!(index.find(Path::new("/mnt/ntfs/safe.txt")).is_some());
        // Nothing outside the mount point was indexed.
        assert!(index.find(Path::new("/etc/passwd")).is_none());
        assert!(index.find(Path::new("/etc/shadow")).is_none());
        assert!(index.find(Path::new("/mnt/etc/passwd")).is_none());
    }

    #[test]
    fn automatic_discovery_never_remounts_a_preexisting_writable_mount() {
        // The startup/hotplug finding: a pre-existing writable NTFS mount (a
        // udisks2 auto-mount at login) must never be remounted read-only by
        // automatic discovery, because that takes write access away from a
        // mount the daemon does not own. Both `run_ntfs_startup` and the
        // hotplug monitor derive `allow_remount` from
        // `automatic_remount_allowed`, which is false unless the volume is
        // listed in `ntfs_remount_readonly`.
        assert_eq!(
            pre_existing_mount_action(Some(false), false),
            PreexistingMount::Refuse,
            "automatic discovery must leave a writable mount untouched"
        );

        // An already read-only mount is used as-is.
        assert_eq!(
            pre_existing_mount_action(Some(true), false),
            PreexistingMount::Use
        );
        assert_eq!(
            pre_existing_mount_action(Some(true), true),
            PreexistingMount::Use
        );

        // A mount that vanished between the probe and the check is not usable,
        // but must not trigger a remount either.
        assert_eq!(
            pre_existing_mount_action(None, false),
            PreexistingMount::Use
        );
        assert_eq!(pre_existing_mount_action(None, true), PreexistingMount::Use);

        // Only an explicit opt-in (the UUID listed in ntfs_remount_readonly, or
        // an explicit user mount request) remounts.
        assert_eq!(
            pre_existing_mount_action(Some(false), true),
            PreexistingMount::Remount
        );
    }

    #[test]
    fn a_remembered_uuid_does_not_authorize_an_automatic_remount() {
        // Regression: the hotplug monitor used to pass `allow_remount = true`
        // for every *known* volume. A volume that was first mounted read-only
        // could be indexed and remembered automatically, and when the desktop
        // later mounted it writable the monitor remounted it read-only even
        // though `ntfs_remount_readonly` was empty. Being remembered authorizes
        // re-indexing, never remounting.
        use crate::config::{ConfigInit, SharedConfig};
        use crate::config_file::FileConfig;
        use crate::logging::LogLevel;
        use omavrything_core::scan::ScanConfig;

        let config = SharedConfig::new(ConfigInit {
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
        });
        let partition = NtfsPartition {
            device: PathBuf::from("/dev/sda1"),
            uuid: Some("AAAA-BBBB".to_string()),
            label: None,
        };

        assert!(!automatic_remount_allowed(&config, &partition));

        // The auto-mount policy remembers the volume, but that is not consent
        // to change a mount the daemon does not own.
        let policy = NtfsPolicy {
            known: HashSet::from(["AAAA-BBBB".to_string()]),
            ..NtfsPolicy::default()
        };
        assert!(policy.is_known("AAAA-BBBB"));
        assert!(!automatic_remount_allowed(&config, &partition));

        // Only an explicit opt-in entry allows automatic remounting.
        config
            .set("ntfs_remount_readonly", "AAAA-BBBB")
            .expect("valid config value");
        assert!(automatic_remount_allowed(&config, &partition));
    }

    #[test]
    fn readonly_from_options_matches_ro_only() {
        assert!(readonly_from_options("ro,relatime"));
        assert!(readonly_from_options("relatime,ro"));
        assert!(!readonly_from_options("rw,relatime"));
        assert!(!readonly_from_options("rw,nosuid,nodev,noexec"));
        // A prefix like "roxx" must not count as `ro`.
        assert!(!readonly_from_options("roxx,rw"));
    }

    #[test]
    fn unescapes_mount_points() {
        assert_eq!(
            unescape_mount("/run/media/sam/My\\040Drive"),
            "/run/media/sam/My Drive"
        );
        assert_eq!(unescape_mount("/run/media/sam/Data"), "/run/media/sam/Data");
    }

    #[test]
    fn parses_udisks_mount_output() {
        let text = "Mounted /dev/sda1 at /run/media/sam/Data.\n";
        assert_eq!(
            parse_udisks_mount_point(text),
            Some(PathBuf::from("/run/media/sam/Data"))
        );
        assert_eq!(parse_udisks_mount_point("no mount here"), None);
    }

    #[test]
    fn indexes_a_synthetic_ntfs_image() {
        let dir = std::env::temp_dir().join(format!("omavrything-ntfs-idx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let image_path = dir.join("volume.img");
        std::fs::write(&image_path, omavrything_ntfs::image::build_test_image()).unwrap();

        let mut index = Index::new();
        let mount_point = Path::new("/mnt/ntfs");
        let entries = enumerate_device(&image_path).unwrap();
        let added = apply_entries(&mut index, mount_point, &entries);
        assert_eq!(added, 3);

        assert!(index.find(Path::new("/mnt/ntfs/hello.txt")).is_some());
        assert!(index.find(Path::new("/mnt/ntfs/subdir")).is_some());
        assert!(
            index
                .find(Path::new("/mnt/ntfs/subdir/world.txt"))
                .is_some()
        );

        let hit = index.search("hello.txt", 10, 0);
        assert_eq!(hit.hits.len(), 1);
        assert_eq!(hit.hits[0].size, 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enumerate_and_apply_index_a_synthetic_image() {
        let dir =
            std::env::temp_dir().join(format!("omavrything-ntfs-split-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let image_path = dir.join("volume.img");
        std::fs::write(&image_path, omavrything_ntfs::image::build_test_image()).unwrap();

        // The split path: enumerate outside the lock, then apply under it.
        let entries = enumerate_device(&image_path).unwrap();
        assert_eq!(entries.len(), 3);

        let mut index = Index::new();
        let mount_point = Path::new("/mnt/ntfs");
        let added = apply_entries(&mut index, mount_point, &entries);
        assert_eq!(added, 3);
        assert!(
            index
                .find(Path::new("/mnt/ntfs/subdir/world.txt"))
                .is_some()
        );

        // Applying the same entries again is idempotent.
        assert_eq!(apply_entries(&mut index, mount_point, &entries), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ownership_records_loads_and_reconciles() {
        // M18 (B2): the ownership state persists owned vs pre-existing mounts,
        // prunes entries for mounts that are no longer live, and never touches
        // a pre-existing mount's entry.
        let dir = std::env::temp_dir().join(format!("omavrything-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mounts.state");

        // Paths that are guaranteed not to be live mounts in any environment.
        let owned_mp = Path::new("/run/omavrything/ntfs/omavrything-test-vol");
        let preexisting_mp = Path::new("/omavrything-test-preexisting-mount");

        let mut o = MountOwnership::load(path.clone());
        assert!(o.is_empty());
        o.record(owned_mp, true);
        o.record(preexisting_mp, false);
        o.save().unwrap();
        assert!(o.is_owned(owned_mp));
        assert!(!o.is_owned(preexisting_mp));
        assert_eq!(o.len(), 2);

        // A fresh load sees both entries.
        let reloaded = MountOwnership::load(path.clone());
        assert!(reloaded.is_owned(owned_mp));
        assert!(!reloaded.is_owned(preexisting_mp));

        // Reconcile prunes entries whose mount point is not live. Neither
        // simulated path is mounted in this environment, so both go.
        let mut reloaded = reloaded;
        assert!(reloaded.reconcile());
        assert!(reloaded.is_empty(), "unmounted entries must be pruned");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ownership_save_is_atomic_and_crash_safe() {
        // M18: a crash mid-write leaves the previous state intact because the
        // write goes to a temp file that is renamed.
        let dir =
            std::env::temp_dir().join(format!("omavrything-own-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mounts.state");

        let mut o = MountOwnership::load(path.clone());
        o.record(Path::new("/mp/a"), true);
        o.save().unwrap();
        let good = std::fs::read_to_string(&path).unwrap();

        // A leftover temp file from a crash must not be read as state.
        std::fs::write(path.with_extension("state.tmp"), b"garbage").unwrap();
        let reloaded = MountOwnership::load(path.clone());
        assert_eq!(reloaded.len(), 1);
        assert!(reloaded.is_owned(Path::new("/mp/a")));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), good);
    }

    #[test]
    fn concurrent_ownership_saves_never_share_a_temp_file() {
        // Marketplace finding (2026-12-04), same class as issue 145: a shared
        // fixed temp name lets two concurrent saves truncate each other's temp
        // file between the write and the rename, publishing a torn body. Each
        // saver now owns a uniquely named temp, so every published file is one
        // saver's complete body.
        let dir = std::env::temp_dir().join(format!("omavrything-own-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mounts.state");

        let bodies: Vec<String> = (0..8)
            .map(|i| (0..200).map(|j| format!("/mp/{i}/f{j}\t1\n")).collect())
            .collect();
        let handles: Vec<_> = bodies
            .iter()
            .map(|body| {
                let path = path.clone();
                let body = body.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        MountOwnership::save_snapshot_to(&path, &body).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        // The published file is exactly one of the complete bodies.
        let final_body = std::fs::read_to_string(&path).unwrap();
        assert!(
            bodies.contains(&final_body),
            "published body is torn or foreign"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_ntfs_state_file_is_owner_only_despite_the_umask() {
        // Marketplace finding (2026-12-04): the state files record mount
        // points and volume UUIDs, so a new file must be owner-only from the
        // moment it exists, not `0666 & ~umask` tightened afterwards.
        let dir = std::env::temp_dir().join(format!("omavrything-own-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mounts.state");

        let previous = omavrything_core::sys::set_umask(0);
        MountOwnership::save_snapshot_to(&path, "/mp/a\t1\n").unwrap();
        omavrything_core::sys::set_umask(previous);

        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a new state file must be owner-only");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ownership_forget_drops_the_entry() {
        let dir =
            std::env::temp_dir().join(format!("omavrything-own-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mounts.state");

        let mut o = MountOwnership::load(path.clone());
        o.record(Path::new("/mp/a"), true);
        o.save().unwrap();
        assert!(o.forget(Path::new("/mp/a")));
        o.save().unwrap();
        assert!(o.is_empty());
        assert!(MountOwnership::load(path).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_mount_entries_removes_a_vanished_mounts_subtree() {
        // M18 (B8): when a mount disappears, its root and index entries are
        // dropped; when it is still live, nothing is touched.
        let mut index = Index::new();
        let mp = Path::new("/run/omavrything/ntfs/vol");
        index.add_root(mp, FsKind::Ntfs);
        index.insert(&mp.join("hello.txt"), false, 1, 0);
        assert!(index.find(&mp.join("hello.txt")).is_some());

        // The mount point is not live in /proc/mounts, so the entries go.
        let manager = IndexManager::new(index, Vec::new(), None);
        assert!(drop_mount_entries(&manager, mp));
        assert!(
            manager
                .with_index_mut(|idx| idx.find(&mp.join("hello.txt")))
                .is_none()
        );
        // The root must be gone too, otherwise the volume still reports
        // `indexed` and the hotplug monitor skips the remount.
        assert!(manager.roots().iter().all(|root| root.path.as_path() != mp));

        // A mount point that is still live (any real mount, e.g. /) is kept.
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/etc-hosts-placeholder"), false, 1, 0);
        let manager = IndexManager::new(index, Vec::new(), None);
        assert!(!drop_mount_entries(&manager, Path::new("/")));
    }

    #[test]
    fn a_remounted_volume_is_reindexed_after_drop_mount_entries() {
        // Regression: unmounting drops the root, so a remount is not skipped
        // by the hotplug monitor's `index.roots()` check.
        let mut index = Index::new();
        let mp = Path::new("/run/omavrything/ntfs/vol");
        index.add_root(mp, FsKind::Ntfs);
        index.insert(&mp.join("cat-left-right.mp4"), false, 1, 0);
        let manager = IndexManager::new(index, Vec::new(), None);

        assert!(drop_mount_entries(&manager, mp));
        assert!(manager.roots().iter().all(|root| root.path.as_path() != mp));

        // A remount re-adds the root and the file.
        manager.with_index_mut(|idx| {
            idx.add_root(mp, FsKind::Ntfs);
            idx.insert(&mp.join("cat-left-right.mp4"), false, 1, 0);
        });
        assert!(manager.roots().iter().any(|root| root.path.as_path() == mp));
        assert!(
            manager
                .with_index_mut(|idx| idx.find(&mp.join("cat-left-right.mp4")))
                .is_some()
        );
    }

    #[test]
    fn policy_remembers_and_persists() {
        let dir = std::env::temp_dir().join(format!("omavrything-ntfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ntfs.state");

        let mut policy = NtfsPolicy::load(path.clone());
        assert!(policy.is_empty());
        assert!(!policy.is_known("AAAA-BBBB"));
        assert!(policy.remember("AAAA-BBBB"));
        let (path, body) = policy.save_snapshot();
        NtfsPolicy::save_snapshot_to(&path, &body).unwrap();
        assert!(policy.is_known("AAAA-BBBB"));

        // A fresh load sees the persisted UUID.
        let reloaded = NtfsPolicy::load(path);
        assert!(reloaded.is_known("AAAA-BBBB"));
        assert_eq!(reloaded.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mount_root_lock_is_exclusive() {
        // Issue #201: a second instance touching the private-mount root —
        // whatever its --socket — must be refused while the first holds it,
        // and the lock must be free again after the first exits.
        let dir =
            std::env::temp_dir().join(format!("omavrything-ntfs-rootlock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = acquire_mount_root_lock_at(&dir)
            .expect("the first lock must be taken")
            .expect("an accessible root yields the lock file");
        let err = acquire_mount_root_lock_at(&dir).unwrap_err();
        assert!(err.to_string().contains("already held"), "{err}");
        drop(first);
        assert!(
            acquire_mount_root_lock_at(&dir).is_ok(),
            "the lock must be free again after the holder exits"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mount_root_lock_refuses_a_tampered_lock_path() {
        // Same rigor as the daemon singleton: the predictable lock path is
        // never used through an inode this call did not create.
        let dir = std::env::temp_dir().join(format!(
            "omavrything-ntfs-rootlock-tamper-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A directory squatting at the lock path.
        std::fs::create_dir_all(dir.join(".daemon-lock")).unwrap();
        let err = acquire_mount_root_lock_at(&dir).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        // A symlink planted at the lock path.
        let dir2 = std::env::temp_dir().join(format!(
            "omavrything-ntfs-rootlock-symlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(&dir2).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir2.join(".daemon-lock")).unwrap();
        let err = acquire_mount_root_lock_at(&dir2).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn mount_root_lock_degrades_on_an_unwritable_root() {
        // A uid that cannot write the private-mount root cannot mount there
        // or unmount the service's mounts, so it runs without private NTFS
        // mounts instead of failing startup. Root bypasses the permission
        // checks, so the degraded path only exists for non-root.
        use std::os::unix::fs::PermissionsExt as _;
        if omavrything_core::sys::current_uid() == 0 {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "omavrything-ntfs-rootlock-acc-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let got = acquire_mount_root_lock_at(&dir).expect("degraded, not fatal");
        assert!(got.is_none(), "an unwritable root must yield no lock file");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn policy_save_is_atomic_and_crash_safe() {
        // B7: the policy is written to a temp file and renamed, so a crash
        // mid-write leaves the previous policy intact.
        let dir =
            std::env::temp_dir().join(format!("omavrything-ntfs-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ntfs.state");

        let mut policy = NtfsPolicy::load(path.clone());
        assert!(policy.remember("AAAA-BBBB"));
        let (snapshot_path, body) = policy.save_snapshot();
        NtfsPolicy::save_snapshot_to(&snapshot_path, &body).unwrap();
        let good = std::fs::read_to_string(&path).unwrap();

        // A leftover temp file from a crash must not be read as state.
        std::fs::write(path.with_extension("state.tmp"), b"garbage").unwrap();
        let reloaded = NtfsPolicy::load(path.clone());
        assert!(reloaded.is_known("AAAA-BBBB"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), good);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_mount_name_prefers_uuid_and_falls_back_to_device() {
        // B6: a UUID-less volume uses its device basename, never the constant
        // `volume`, so two such volumes cannot collide.
        assert_eq!(
            private_mount_name(Path::new("/dev/sda1"), Some("AAAA-BBBB")),
            "AAAA-BBBB"
        );
        assert_eq!(private_mount_name(Path::new("/dev/sda1"), None), "sda1");
        assert_eq!(
            private_mount_name(Path::new("/dev/nvme0n1p2"), Some("")),
            "nvme0n1p2"
        );
        assert_eq!(
            private_mount_name(Path::new("/dev/disk/by-uuid/1234"), None),
            "1234"
        );
    }

    #[test]
    fn mount_options_are_read_only_and_hardened() {
        // B5: the daemon never mounts writable, setuid, device, or executable.
        let options: Vec<&str> = MOUNT_OPTIONS.split(',').collect();
        for required in ["ro", "nosuid", "nodev", "noexec"] {
            assert!(
                options.contains(&required),
                "missing mount option {required}"
            );
        }
    }

    #[test]
    fn command_timeout_kills_a_hung_process() {
        // B5: a hung mount/udisksctl call is killed instead of wedging the
        // startup or hotplug thread.
        let start = Instant::now();
        let err = run_command_timeout("sleep", &["5"], Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn command_timeout_drains_output_larger_than_a_pipe_buffer() {
        // A child that writes more than the ~64 KiB pipe buffer blocks in
        // `write` until the reader drains it. The wait loop must not mistake
        // that for a hang.
        let output = run_command_timeout(
            "sh",
            &[
                "-c",
                "head -c 200000 /dev/zero; head -c 200000 /dev/zero >&2",
            ],
            Duration::from_secs(5),
        )
        .expect("a fast command with large output must not time out");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 200_000);
        assert_eq!(output.stderr.len(), 200_000);
    }

    #[test]
    fn two_uuid_less_volumes_get_distinct_private_mount_points() {
        // B6: two UUID-less volumes must not share the constant `volume`.
        let a = private_mount_name(Path::new("/dev/sda1"), None);
        let b = private_mount_name(Path::new("/dev/sdb1"), None);
        assert_ne!(a, b);
        assert_eq!(a, "sda1");
        assert_eq!(b, "sdb1");
    }

    #[test]
    fn private_mounts_from_filters_the_private_root() {
        // B4/M19: only mounts under /run/omavrything/ntfs are daemon-created.
        let text = "\
/dev/sda1 /run/omavrything/ntfs/sda1 ntfs3 ro,nosuid,nodev,noexec 0 0
/dev/sdb1 /run/media/sam/Data ntfs3 rw 0 0
/dev/sdc1 /run/omavrything/ntfs/AAAA-BBBB ntfs3 ro 0 0
";
        assert_eq!(
            private_mounts_from(text),
            vec![
                PathBuf::from("/run/omavrything/ntfs/sda1"),
                PathBuf::from("/run/omavrything/ntfs/AAAA-BBBB"),
            ]
        );
    }

    #[test]
    fn existing_mount_point_prefers_the_private_mount_regardless_of_order() {
        // Issue #203a: when a device is mounted twice (desktop mount under
        // /run/media AND the daemon's private read-only mount), the private
        // mount must win no matter which entry /proc/mounts lists first. The
        // old first-match loop returned the desktop mount when it came first,
        // so B12 decided against a mount the daemon owned all along.
        let desktop_first = "\
/dev/sda1 /run/media/sam/Data ntfs3 rw,relatime 0 0
/dev/sda1 /run/omavrything/ntfs/AAAA-BBBB ntfs3 ro,nosuid,nodev,noexec 0 0
";
        let private_first = "\
/dev/sda1 /run/omavrything/ntfs/AAAA-BBBB ntfs3 ro,nosuid,nodev,noexec 0 0
/dev/sda1 /run/media/sam/Data ntfs3 rw,relatime 0 0
";
        let device = Path::new("/dev/sda1");
        let expected = Some(PathBuf::from("/run/omavrything/ntfs/AAAA-BBBB"));
        assert_eq!(existing_mount_point_from(desktop_first, device), expected);
        assert_eq!(existing_mount_point_from(private_first, device), expected);
        // A second private entry does not displace the first one.
        let two_private = "\
/dev/sda1 /run/omavrything/ntfs/one ntfs3 ro 0 0
/dev/sda1 /run/omavrything/ntfs/two ntfs3 ro 0 0
";
        assert_eq!(
            existing_mount_point_from(two_private, device),
            Some(PathBuf::from("/run/omavrything/ntfs/one"))
        );
    }

    #[test]
    fn existing_mount_point_falls_back_to_the_only_mount() {
        // No private mount: the desktop's mount is still the mount point —
        // the pre-existing-mount decision (B12) runs on it as before.
        let text = "\
/dev/sdb1 /run/media/sam/Other ntfs3 rw,relatime 0 0
";
        assert_eq!(
            existing_mount_point_from(text, Path::new("/dev/sdb1")),
            Some(PathBuf::from("/run/media/sam/Other"))
        );
        // Unmounted and foreign devices resolve to nothing.
        assert_eq!(
            existing_mount_point_from(text, Path::new("/dev/sda1")),
            None
        );
        assert_eq!(existing_mount_point_from("", Path::new("/dev/sdb1")), None);
        // Octal-escaped spaces in the target are unescaped like everywhere
        // else the mount table is parsed.
        let escaped = "\
/dev/sdc1 /run/media/sam/My\\040Volume ntfs3 rw 0 0
";
        assert_eq!(
            existing_mount_point_from(escaped, Path::new("/dev/sdc1")),
            Some(PathBuf::from("/run/media/sam/My Volume"))
        );
    }

    #[test]
    fn mount_is_readonly_from_reads_the_options_field() {
        // B5/B12: the read-only check is based on the mount options, not the
        // filesystem type or the source device.
        let text = "\
/dev/sda1 /run/omavrything/ntfs/sda1 ntfs3 ro,nosuid,nodev,noexec 0 0
/dev/sdb1 /run/media/sam/Data ntfs3 rw,relatime 0 0
";
        assert_eq!(
            mount_is_readonly_from(text, Path::new("/run/omavrything/ntfs/sda1")),
            Some(true)
        );
        assert_eq!(
            mount_is_readonly_from(text, Path::new("/run/media/sam/Data")),
            Some(false)
        );
        assert_eq!(
            mount_is_readonly_from(text, Path::new("/not/mounted")),
            None
        );
    }

    #[test]
    fn daemon_owned_mounts_never_selects_a_preexisting_mount() {
        // B1: a pre-existing udisks2 mount under /run/media is never selected
        // for unmount, even though it is live.
        let ownership = MountOwnership::default();
        let mounts = vec![
            PathBuf::from("/run/omavrything/ntfs/sda1"),
            PathBuf::from("/run/media/sam/Data"),
        ];
        assert_eq!(
            daemon_owned_mounts(mounts, &ownership),
            vec![PathBuf::from("/run/omavrything/ntfs/sda1")]
        );
    }
}
