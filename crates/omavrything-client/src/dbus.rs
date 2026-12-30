//! Client for the daemon's D-Bus control interface.

use std::collections::HashMap;

use zbus::proxy;

/// The control interface exposed by `omavrythingd` on the system bus.
#[proxy(
    interface = "tech.alatcerdas.omavrything.Manager",
    default_service = "tech.alatcerdas.omavrything",
    default_path = "/tech/alatcerdas/omavrything"
)]
pub trait Manager {
    /// Daemon status: version, entries, roots, uptime.
    fn get_status(&self) -> zbus::Result<HashMap<String, String>>;
    /// Rescan all roots (empty `root`) or a single root; returns entries added.
    fn rescan(&self, root: &str) -> zbus::Result<u64>;
    /// The current configuration.
    fn get_config(&self) -> zbus::Result<HashMap<String, String>>;
    /// Set a configuration value.
    fn set_config(&self, key: &str, value: &str) -> zbus::Result<()>;
    /// The indexed roots.
    fn list_roots(&self) -> zbus::Result<Vec<String>>;
    /// Every detected block volume with its indexing status.
    fn list_volumes(&self) -> zbus::Result<Vec<HashMap<String, String>>>;
    /// Mount an NTFS partition by UUID and index it; returns the mount point.
    fn mount_ntfs(&self, uuid: &str) -> zbus::Result<String>;
    /// Mount a volume by device path and index it; returns the mount point.
    fn mount_volume(&self, device: &str) -> zbus::Result<String>;
    /// Unmount a volume by device path and drop its index entries.
    fn unmount_volume(&self, device: &str) -> zbus::Result<()>;

    /// Emitted when the index changes.
    #[zbus(signal)]
    fn index_changed(&self, entries: u64) -> zbus::Result<()>;
    /// Emitted during a scan.
    #[zbus(signal)]
    fn scan_progress(&self, phase: &str, entries: u64, errors: u64) -> zbus::Result<()>;
}

/// A client for the D-Bus control interface.
pub struct DbusClient {
    proxy: ManagerProxy<'static>,
}

/// The per-call method timeout.
///
/// The daemon runs rescans INLINE in the D-Bus call (the method returns the
/// entries added), so the timeout must cover a full walk of a large root —
/// minutes, not seconds. It exists to turn "wedged bus / hung daemon" into an
/// error instead of an eternal hang, not to bound normal work.
const DBUS_METHOD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// Whether `err` is a method-reply timeout: the proxy's `method_timeout`
/// fired and zbus surfaced it as an I/O error of kind `TimedOut`
/// (zbus 6.x `runtime::timeout`).
///
/// Distinguishing this from a daemon-reported failure lets the CLI add a
/// hint where the timeout is expected to mean "the inline walk is still
/// running" (issue #199): the daemon's MountVolume times out client-side
/// after 600 s while a huge volume is still being indexed.
pub fn is_method_timeout(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::InputOutput(e) if e.kind() == std::io::ErrorKind::TimedOut
    )
}

impl DbusClient {
    /// Connect to the system bus and bind the manager proxy.
    pub async fn connect() -> zbus::Result<Self> {
        let connection = zbus::connection::Builder::system()
            .method_timeout(DBUS_METHOD_TIMEOUT)
            .build()
            .await?;
        let proxy = ManagerProxy::new(&connection).await?;
        Ok(Self { proxy })
    }

    /// Daemon status.
    pub async fn status(&self) -> zbus::Result<HashMap<String, String>> {
        self.proxy.get_status().await
    }

    /// Rescan all roots (empty `root`) or a single root.
    pub async fn rescan(&self, root: &str) -> zbus::Result<u64> {
        self.proxy.rescan(root).await
    }

    /// The current configuration.
    pub async fn config(&self) -> zbus::Result<HashMap<String, String>> {
        self.proxy.get_config().await
    }

    /// Set a configuration value.
    pub async fn set_config(&self, key: &str, value: &str) -> zbus::Result<()> {
        self.proxy.set_config(key, value).await
    }

    /// Every detected block volume with its indexing status.
    pub async fn volumes(&self) -> zbus::Result<Vec<HashMap<String, String>>> {
        self.proxy.list_volumes().await
    }

    /// Mount an NTFS partition by UUID and index it; returns the mount point.
    pub async fn mount_ntfs(&self, uuid: &str) -> zbus::Result<String> {
        self.proxy.mount_ntfs(uuid).await
    }

    /// Mount a volume by device path and index it; returns the mount point.
    pub async fn mount_volume(&self, device: &str) -> zbus::Result<String> {
        self.proxy.mount_volume(device).await
    }

    /// Unmount a volume by device path and drop its index entries.
    pub async fn unmount_volume(&self, device: &str) -> zbus::Result<()> {
        self.proxy.unmount_volume(device).await
    }
}
