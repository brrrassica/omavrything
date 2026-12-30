//! inotify-based live filesystem watching.
//!
//! Watches directories recursively and translates inotify events into
//! [`FsEvent`]s. `IN_MOVED_FROM`/`IN_MOVED_TO` pairs are matched by cookie so a
//! rename becomes a single [`FsEvent::Renamed`]. A `MOVED_FROM` with no matching
//! `MOVED_TO` (a move *out* of the watched tree) is emitted as a removal once the
//! pairing window elapses, so moved-out entries do not linger in the index.
//! Watch-limit exhaustion (`ENOSPC`) is recorded rather than fatal, so the
//! periodic rescan can act as the safety net.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};

use crate::glob::GlobSet;
use crate::live::FsEvent;
use crate::scan::mount_boundaries;

/// How long to wait for a `MOVED_TO` to pair with a `MOVED_FROM` before treating
/// the move as a removal. In-tree moves pair within the same read batch, so this
/// only affects moves out of the watched tree.
const MOVE_PAIR_TIMEOUT: Duration = Duration::from_secs(1);

/// The events the watcher subscribes to.
fn watch_mask() -> WatchMask {
    WatchMask::CREATE
        | WatchMask::DELETE
        | WatchMask::MOVED_FROM
        | WatchMask::MOVED_TO
        | WatchMask::CLOSE_WRITE
        | WatchMask::ATTRIB
        | WatchMask::DELETE_SELF
        | WatchMask::MOVE_SELF
}

/// A recursive inotify watcher.
pub struct Watcher {
    inotify: Inotify,
    dirs: HashMap<WatchDescriptor, PathBuf>,
    pending_moves: HashMap<u32, (PathBuf, Instant)>,
    failed: Vec<PathBuf>,
    /// Subtrees the scanner never indexes. They are not watched at all: watching
    /// them only floods the watcher with events that `apply_event` then
    /// discards, burning CPU under the index write lock (see `watch_dir`).
    excludes: GlobSet,
}

impl Watcher {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            inotify: Inotify::init()?,
            dirs: HashMap::new(),
            pending_moves: HashMap::new(),
            failed: Vec::new(),
            excludes: GlobSet::default(),
        })
    }

    /// Set the exclude globs. Directories matching one are not watched and are
    /// not descended into, mirroring the scanner's traversal pruning.
    ///
    /// Watches for directories that the new set now excludes are dropped, so a
    /// runtime exclude change (see `run_watcher`) stops delivering events for
    /// them. The caller re-walks the roots afterwards to pick up subtrees that
    /// left the set.
    pub fn set_excludes(&mut self, excludes: GlobSet) {
        self.excludes = excludes;
        let stale: Vec<WatchDescriptor> = self
            .dirs
            .iter()
            .filter(|(_, dir)| self.excludes.matches(dir))
            .map(|(wd, _)| wd.clone())
            .collect();
        for wd in stale {
            self.dirs.remove(&wd);
            let _ = self.inotify.watches().remove(wd);
        }
    }

    /// Recursively watch `dir` and all of its subdirectories.
    ///
    /// Iterative (not recursive) so a deep tree cannot overflow the stack, and
    /// guarded so a pathological tree cannot loop forever: nested mounts are
    /// not crossed (the scanner never indexes them, so their events would only
    /// be discarded) and a `(dev, inode)` visited set breaks bind-mount cycles
    /// where `read_dir` would keep yielding the bind target (issue 165).
    /// Recursively watch `dir` (boundaries + excludes + cycle-safe). Watch
    /// failures never abort the walk: every failure is recorded in the failed
    /// set (surfaced as `unwatched_dirs` and retried by the targeted rescan),
    /// and this function therefore cannot fail — callers have no Err branch.
    pub fn watch_dir(&mut self, dir: &Path) {
        let boundaries = mount_boundaries();
        let root_meta = fs::metadata(dir).ok();
        let root_dev = root_meta.as_ref().map(|m| m.dev());
        // The root's own key starts in the set: a bind mount of the root onto
        // its own descendant must not re-enter it.
        let mut visited: HashSet<(u64, u64)> = HashSet::new();
        if let Some(m) = root_meta.as_ref() {
            visited.insert((m.dev(), m.ino()));
        }
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            // Skip excluded subtrees: the scanner never indexes them, so
            // watching them would only deliver events `apply_event` discards.
            if !self.excludes.is_empty() && self.excludes.matches(&current) {
                continue;
            }
            match self.inotify.watches().add(&current, watch_mask()) {
                Ok(wd) => {
                    self.dirs.insert(wd, current.clone());
                }
                Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => {
                    // max_user_watches exhausted: record and keep going.
                    self.failed.push(current);
                    continue;
                }
                Err(_e) => {
                    // ENOSPC is the only error with a dedicated recovery
                    // story (the overflow cooldown + re-watch). Every other
                    // watch-add failure — EACCES on a directory whose mode
                    // changed mid-walk, ESTALE on a deleted tree — used to
                    // abort the ENTIRE traversal: every directory still on
                    // the stack was never watched and never recorded, so
                    // the failed-set (and the targeted re-walk that reads
                    // it) believed a subtree was covered that was not.
                    // Record the path and keep walking, mirroring the
                    // scanner's per-directory error handling. (No logging
                    // here: core has no logging dependency — the failed set
                    // itself is surfaced as unwatched_dirs in GetStatus.)
                    self.failed.push(current);
                    continue;
                }
            }

            let rd = match fs::read_dir(&current) {
                Ok(rd) => rd,
                Err(_e) => {
                    // Watched but unreadable: nothing below it is watched
                    // either, and no future event will name its children.
                    // Record the subtree so the failed-set stays the truth
                    // for the re-walk/publish logic.
                    self.failed.push(current);
                    continue;
                }
            };
            for entry in rd.flatten() {
                // Match the scanner: `file_type()` comes from `readdir`'s
                // `d_type` and does not follow symlinks. A symlinked
                // directory is indexed as one symlink record, so descending
                // through it would watch a subtree (and alias a watch
                // descriptor) that has no index entries.
                if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let path = entry.path();
                // Mountinfo prunes nested mounts that share the root's
                // device (bind mounts, subvolumes); the walk root itself
                // is, of course, entered.
                if path != dir && boundaries.contains(&path) {
                    continue;
                }
                // Directories are stat'd here (as in the scanner) so the
                // device can be compared and cycles detected.
                let Ok(m) = entry.metadata() else {
                    continue;
                };
                if let Some(root_dev) = root_dev {
                    if m.dev() != root_dev {
                        continue;
                    }
                }
                if !visited.insert((m.dev(), m.ino())) {
                    continue;
                }
                stack.push(path);
            }
        }
    }

    /// Directories that could not be watched (watch-limit exhaustion).
    ///
    /// The list is only appended to by a walk and reset by `clear_failed`
    /// before the next FULL re-walk of the roots: every re-walk re-attempts
    /// every watch, so keeping stale entries (directories whose watch later
    /// succeeded, or duplicates from repeated re-walks) would grow the list
    /// without bound over the daemon's lifetime and inflate the
    /// `unwatched_dirs` status count.
    pub fn failed(&self) -> &[PathBuf] {
        &self.failed
    }

    /// Forget the recorded failures. Call before a full re-walk of the roots
    /// (exclude changes, overflow recovery): that walk re-attempts every
    /// watch, so the only accurate failure list is the one the walk itself
    /// produces.
    pub fn clear_failed(&mut self) {
        self.failed.clear();
    }

    /// The number of directories currently watched.
    pub fn watch_count(&self) -> usize {
        self.dirs.len()
    }

    /// Wait up to `timeout` for events, then translate them.
    ///
    /// Pending moves older than [`MOVE_PAIR_TIMEOUT`] are emitted as removals
    /// before returning, so a move out of the watched tree is reflected even if
    /// no further events arrive.
    pub fn read_events(
        &mut self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Vec<FsEvent>> {
        let mut out = Vec::new();
        self.expire_pending(&mut out);

        if !self.poll_ready(timeout)? {
            return Ok(out);
        }

        match self.inotify.read_events(buffer) {
            Ok(events) => {
                for event in events {
                    self.translate(event, &mut out);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }

        Ok(out)
    }

    /// Poll the inotify fd for readability, up to `timeout`.
    fn poll_ready(&self, timeout: Duration) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.inotify.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: `pfd` is a valid, single-element pollfd array.
        // EINTR is retried (poll is NEVER restarted, not even with SA_RESTART
        // — signal(7)); returning it as a hard error used to end the watch
        // thread's inner loop on the first delivered signal.
        loop {
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc >= 0 {
                return Ok(rc > 0);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    /// Emit removals for moves that never paired with a `MOVED_TO`.
    fn expire_pending(&mut self, out: &mut Vec<FsEvent>) {
        let now = Instant::now();
        let expired: Vec<u32> = self
            .pending_moves
            .iter()
            .filter(|(_, (_, at))| now.duration_since(*at) >= MOVE_PAIR_TIMEOUT)
            .map(|(cookie, _)| *cookie)
            .collect();
        for cookie in expired {
            if let Some((path, _)) = self.pending_moves.remove(&cookie) {
                // The subtree moved out of the watched tree, so its watch
                // descriptors no longer map to a live path here.
                self.forget_subtree(&path);
                out.push(FsEvent::Removed(path));
            }
        }
    }

    /// Rewrite the watch-descriptor path map when a watched directory is
    /// renamed in place. inotify keeps the descriptors valid across a rename,
    /// so only the recorded prefixes are stale.
    ///
    /// A no-op for files and unwatched directories, which have no mapping at or
    /// below `from`.
    fn remap_subtree(&mut self, from: &Path, to: &Path) {
        for dir in self.dirs.values_mut() {
            if dir == from {
                *dir = to.to_path_buf();
            } else if let Ok(rest) = dir.strip_prefix(from) {
                *dir = to.join(rest);
            }
        }
        for (pending_path, _) in self.pending_moves.values_mut() {
            if pending_path == from {
                *pending_path = to.to_path_buf();
            } else if let Ok(rest) = pending_path.strip_prefix(from) {
                *pending_path = to.join(rest);
            }
        }
    }

    /// Drop the path mappings and kernel watches for a subtree that left the
    /// watched tree.
    ///
    /// Moving a directory does not destroy its inode, so its inotify watches
    /// stay registered until explicitly removed. Dropping only the mappings
    /// would leak those watches (and their `max_user_watches` budget) forever.
    fn forget_subtree(&mut self, path: &Path) {
        let stale: Vec<WatchDescriptor> = self
            .dirs
            .iter()
            .filter(|(_, dir)| dir.starts_with(path))
            .map(|(wd, _)| wd.clone())
            .collect();
        for wd in stale {
            self.dirs.remove(&wd);
            let _ = self.inotify.watches().remove(wd);
        }
    }

    /// Translate one raw inotify event into zero or more [`FsEvent`]s.
    fn translate(&mut self, event: inotify::Event<&std::ffi::OsStr>, out: &mut Vec<FsEvent>) {
        // The kernel's event queue overflowed (`IN_Q_OVERFLOW`): events were
        // dropped. The event carries `wd == -1` and no name, so it maps to no
        // watched directory, and no incremental replay can recover what was
        // lost — surface it so the consumer rescans the roots (issue 189).
        if event.mask.contains(EventMask::Q_OVERFLOW) {
            out.push(FsEvent::Overflow);
            return;
        }

        // The watch was removed (e.g. the directory was deleted): forget it.
        if event.mask.contains(EventMask::IGNORED) {
            self.dirs.remove(&event.wd);
            return;
        }

        // The watched directory itself was deleted: forget its watch mapping.
        if event.mask.contains(EventMask::DELETE_SELF) {
            if let Some(dir) = self.dirs.remove(&event.wd) {
                out.push(FsEvent::Removed(dir));
            }
            return;
        }

        // `MOVE_SELF` is also delivered for an in-tree rename, where the
        // directory still exists and its watch descriptors remain valid. The
        // parent's `MOVED_FROM`/`MOVED_TO` pair remaps the paths instead; a
        // genuine move out of the tree is handled by the pending-move timeout.
        if event.mask.contains(EventMask::MOVE_SELF) {
            return;
        }

        let Some(dir) = self.dirs.get(&event.wd) else {
            return;
        };
        let path = match event.name {
            Some(name) => dir.join(name),
            None => dir.clone(),
        };

        if event.mask.contains(EventMask::MOVED_FROM) {
            if event.cookie != 0 {
                self.pending_moves
                    .insert(event.cookie, (path, Instant::now()));
            } else {
                // A MOVED_FROM without a cookie can never pair with a MOVED_TO
                // (which is treated as a plain Created), so no timeout will
                // expire for it. The moved subtree's kernel watches outlive the
                // move, so forget them with the mappings like the expired-move
                // path does; otherwise the watch budget leaks (issue 161).
                self.forget_subtree(&path);
                out.push(FsEvent::Removed(path));
            }
        } else if event.mask.contains(EventMask::MOVED_TO) {
            if event.cookie != 0 {
                if let Some((from, _)) = self.pending_moves.remove(&event.cookie) {
                    // The watch descriptors survive an in-tree rename, so move
                    // them (and every descendant's) onto the new prefix.
                    self.remap_subtree(&from, &path);
                    out.push(FsEvent::Renamed { from, to: path });
                    return;
                }
            }
            out.push(FsEvent::Created(path));
        } else if event.mask.contains(EventMask::CREATE) {
            out.push(FsEvent::Created(path));
        } else if event.mask.contains(EventMask::DELETE) {
            out.push(FsEvent::Removed(path));
        } else if event.mask.contains(EventMask::CLOSE_WRITE)
            || event.mask.contains(EventMask::ATTRIB)
        {
            out.push(FsEvent::Modified(path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;
    use std::time::Instant;

    /// Poll the watcher until an event matching `pred` arrives or the timeout
    /// elapses.
    fn wait_for<F: Fn(&FsEvent) -> bool>(watcher: &mut Watcher, pred: F) -> Option<FsEvent> {
        let mut buffer = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let events = watcher
                .read_events(&mut buffer, Duration::from_millis(100))
                .ok()?;
            for e in events {
                if pred(&e) {
                    return Some(e);
                }
            }
        }
        None
    }

    #[test]
    fn a_bind_mount_cycle_does_not_loop_the_watch_traversal() {
        // Regression (issue 165): `watch_dir` descended into bind mounts (same
        // device, no dev mismatch) and, for a bind of a directory onto its own
        // descendant, `read_dir` kept yielding the bind target — the traversal
        // never terminated. Needs mount privileges; skipped without them.
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-bind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub/deeper")).unwrap();
        fs::write(base.join("sub/a.txt"), b"x").unwrap();

        let mounted = Command::new("mount")
            .args(["--bind"])
            .arg(base.join("sub"))
            .arg(base.join("sub/deeper"))
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !mounted {
            let _ = fs::remove_dir_all(&base);
            println!("skip - bind-mount cycle test (no mount privileges)");
            return;
        }

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);

        // The real subtree (base, sub) is watched; the mount point itself is
        // not (the mountinfo boundary set prunes it), and the cycle target is
        // neither watched twice nor descended into forever. When mountinfo is
        // unreadable, the visited (dev, inode) set still stops the loop, since
        // the bind target shares `sub`'s device and inode.
        assert_eq!(watcher.watch_count(), 2);

        let _ = Command::new("umount").arg(base.join("sub/deeper")).status();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reports_created_and_removed() {
        let base = std::env::temp_dir().join(format!("omavrything-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);

        let file = base.join("created.txt");
        fs::File::create(&file).unwrap().write_all(b"hi").unwrap();

        let created = wait_for(&mut watcher, |e| matches!(e, FsEvent::Created(_)));
        assert!(created.is_some(), "expected a Created event");

        fs::remove_file(&file).unwrap();
        let removed = wait_for(&mut watcher, |e| matches!(e, FsEvent::Removed(_)));
        assert!(removed.is_some(), "expected a Removed event");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pairs_moves_into_a_rename() {
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-mv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);

        let from = base.join("from.txt");
        let to = base.join("to.txt");
        fs::write(&from, b"x").unwrap();
        // Drain the create event.
        let _ = wait_for(&mut watcher, |e| matches!(e, FsEvent::Created(_)));

        fs::rename(&from, &to).unwrap();
        let renamed = wait_for(&mut watcher, |e| matches!(e, FsEvent::Renamed { .. }));
        match renamed {
            Some(FsEvent::Renamed { from: f, to: t }) => {
                assert_eq!(f, from);
                assert_eq!(t, to);
            }
            other => panic!("expected a Renamed event, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn move_out_of_tree_becomes_a_removal() {
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-out-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("omavrything-watch-outside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);

        let from = base.join("leaving.txt");
        fs::write(&from, b"x").unwrap();
        let _ = wait_for(&mut watcher, |e| matches!(e, FsEvent::Created(_)));

        // Move the file out of the watched tree: only MOVED_FROM is delivered.
        fs::rename(&from, outside.join("leaving.txt")).unwrap();
        let removed = wait_for(&mut watcher, |e| matches!(e, FsEvent::Removed(_)));
        assert!(removed.is_some(), "expected a Removed event for a move-out");

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn move_out_of_tree_drops_subtree_watches() {
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-outdir-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!(
            "omavrything-watch-outdir-outside-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(base.join("moved/nested")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);
        assert_eq!(
            watcher.watch_count(),
            3,
            "expected base + moved + nested to be watched"
        );

        let from = base.join("moved");
        fs::rename(&from, outside.join("moved")).unwrap();
        let removed = wait_for(
            &mut watcher,
            |e| matches!(e, FsEvent::Removed(p) if p == &from),
        );
        assert!(
            removed.is_some(),
            "expected a Removed event for the moved-out directory"
        );

        // The moved directory still exists outside the tree, so its inode (and
        // kernel watches) would otherwise leak. Only the base remains watched.
        assert_eq!(
            watcher.watch_count(),
            1,
            "moved-out subtree watches must be removed"
        );

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn no_cookie_moved_from_drops_subtree_watches() {
        // Regression (issue #161): a MOVED_FROM with cookie == 0 can never
        // pair with a MOVED_TO (which is treated as a plain Created), so no
        // expiry timeout will ever fire for it. Unlike the cookie-paired
        // move-out, it is delivered immediately as a removal — and the moved
        // subtree's kernel watches must be forgotten with the mappings, not
        // leaked against max_user_watches.
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-nocookie-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("moved/nested")).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);
        assert_eq!(
            watcher.watch_count(),
            3,
            "expected base + moved + nested to be watched"
        );

        // Drive `translate` directly with the base's real watch descriptor:
        // `inotify::WatchDescriptor` cannot be constructed outside the crate's
        // watcher, and a no-cookie MOVED_FROM is not producible from a modern
        // kernel's pairing semantics.
        let wd = watcher
            .dirs
            .iter()
            .find(|(_, dir)| **dir == base)
            .expect("base watch mapping missing")
            .0
            .clone();
        let event = inotify::Event::<&std::ffi::OsStr> {
            wd,
            mask: EventMask::MOVED_FROM,
            cookie: 0,
            name: Some(std::ffi::OsStr::new("moved")),
        };
        let mut out = Vec::new();
        watcher.translate(event, &mut out);
        assert!(
            matches!(out.as_slice(), [FsEvent::Removed(p)] if *p == base.join("moved")),
            "expected a single Removed event for the moved directory, got {out:?}"
        );
        assert_eq!(
            watcher.watch_count(),
            1,
            "moved subtree watches must be forgotten, not leaked"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn queue_overflow_becomes_an_overflow_event() {
        // Regression (issue #189): `IN_Q_OVERFLOW` (delivered with `wd == -1`,
        // which maps to no watched directory) must surface as
        // `FsEvent::Overflow` for the consumer to rescan the roots, not be
        // discarded by the wd lookup.
        let base = std::env::temp_dir().join(format!(
            "omavrything-watch-qoverflow-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);
        // A real descriptor is used as a stand-in: the overflow's own `wd`
        // is -1 and `inotify::WatchDescriptor` cannot be constructed with it
        // outside the inotify crate, but the handler never reads it.
        let wd = watcher
            .dirs
            .iter()
            .find(|(_, dir)| **dir == base)
            .expect("base watch mapping missing")
            .0
            .clone();
        let event = inotify::Event::<&std::ffi::OsStr> {
            wd,
            mask: EventMask::Q_OVERFLOW,
            cookie: 0,
            name: None,
        };
        let mut out = Vec::new();
        watcher.translate(event, &mut out);
        assert_eq!(out, vec![FsEvent::Overflow]);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn symlinked_directories_are_not_watched() {
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-symlink-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!(
            "omavrything-watch-symlink-outside-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(base.join("real/nested")).unwrap();
        fs::create_dir_all(outside.join("nested")).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("outside-link")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("inside-link")).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);

        // Only base, real and real/nested are watched. The scanner indexes each
        // symlink as a single record and never descends through it, so the
        // watcher must not add watches for either link or the outside target.
        assert_eq!(
            watcher.watch_count(),
            3,
            "expected base + real + real/nested to be watched, not the symlinks"
        );

        fs::write(outside.join("nested/secret.txt"), b"x").unwrap();
        let mut buffer = [0u8; 4096];
        let events = watcher
            .read_events(&mut buffer, Duration::from_millis(300))
            .unwrap();
        assert!(
            !events
                .iter()
                .any(|e| format!("{e:?}").contains("outside-link")),
            "a change through the symlink target must not be delivered: {events:?}"
        );

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn excluded_subtrees_are_not_watched() {
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-excl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".cache")).unwrap();
        fs::create_dir_all(base.join("keep")).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.set_excludes(GlobSet::new(&["**/.cache/**".to_string()]));
        watcher.watch_dir(&base);

        // Only `base` and `keep` are watched; the excluded `.cache` subtree is
        // skipped during the recursive descent.
        assert_eq!(
            watcher.watch_count(),
            2,
            "expected base + keep to be watched, not .cache"
        );

        // A change in the excluded subtree produces no event (it is not watched),
        // so the watcher is not flooded by churn the scanner discards.
        fs::create_dir_all(base.join(".cache/sub")).unwrap();
        fs::write(base.join(".cache/sub/f.txt"), b"x").unwrap();

        let mut buffer = [0u8; 4096];
        let events = watcher
            .read_events(&mut buffer, Duration::from_millis(300))
            .unwrap();
        assert!(
            !events.iter().any(|e| format!("{e:?}").contains(".cache")),
            "no event from an excluded subtree should be delivered: {events:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn un_excluding_a_subtree_starts_watching_it() {
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-unexcl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join(".cache/sub")).unwrap();
        fs::create_dir_all(base.join("keep")).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.set_excludes(GlobSet::new(&["**/.cache/**".to_string()]));
        watcher.watch_dir(&base);
        assert_eq!(
            watcher.watch_count(),
            2,
            "expected base + keep to be watched, not .cache"
        );

        // A runtime exclude update removes `.cache` from the set; the watcher
        // re-walk then installs watches for the subtree it previously skipped.
        watcher.set_excludes(GlobSet::default());
        watcher.watch_dir(&base);
        assert_eq!(
            watcher.watch_count(),
            4,
            "expected base + keep + .cache + sub to be watched"
        );

        // Changes under the re-included subtree must now be delivered.
        let file = base.join(".cache/sub/f.txt");
        fs::write(&file, b"x").unwrap();
        let created = wait_for(
            &mut watcher,
            |e| matches!(e, FsEvent::Created(p) if p == &file),
        );
        assert!(
            created.is_some(),
            "a change in the re-included subtree must produce an event"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn adding_an_exclude_drops_existing_watches() {
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-reexcl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("cache/sub")).unwrap();
        fs::create_dir_all(base.join("keep")).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);
        assert_eq!(watcher.watch_count(), 4);

        // Excluding a subtree at runtime must drop its watches, not just stop
        // new ones from being added.
        watcher.set_excludes(GlobSet::new(&["**/cache/**".to_string()]));
        assert_eq!(
            watcher.watch_count(),
            2,
            "expected the newly excluded cache subtree to be unwatched"
        );

        fs::write(base.join("cache/sub/f.txt"), b"x").unwrap();
        let mut buffer = [0u8; 4096];
        let events = watcher
            .read_events(&mut buffer, Duration::from_millis(300))
            .unwrap();
        assert!(
            !events.iter().any(|e| format!("{e:?}").contains("cache")),
            "no event from a newly excluded subtree should be delivered: {events:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rename_keeps_the_subtree_watched_under_the_new_path() {
        let base =
            std::env::temp_dir().join(format!("omavrything-watch-renamed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let old = base.join("olddir");
        let new = base.join("newdir");
        fs::create_dir_all(old.join("nested")).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);
        assert_eq!(
            watcher.watch_count(),
            3,
            "expected base + olddir + nested to be watched"
        );

        fs::rename(&old, &new).unwrap();

        // Collect the batch until the rename arrives. A rename must be reported
        // once, as `Renamed`, and not also as a `Removed` of the old path.
        let mut buffer = [0u8; 4096];
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let batch = watcher
                .read_events(&mut buffer, Duration::from_millis(100))
                .unwrap();
            let renamed = batch.iter().any(|e| matches!(e, FsEvent::Renamed { .. }));
            events.extend(batch);
            if renamed {
                break;
            }
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, FsEvent::Renamed { from, to } if from == &old && to == &new)),
            "expected a Renamed event for the directory: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, FsEvent::Removed(p) if p == &old)),
            "an in-tree rename must not be reported as a removal: {events:?}"
        );

        // The renamed directory and its descendants must still be watched, now
        // under the new prefix.
        let file = new.join("nested").join("inside.txt");
        fs::write(&file, b"x").unwrap();
        let created = wait_for(
            &mut watcher,
            |e| matches!(e, FsEvent::Created(p) if p == &file),
        );
        assert!(
            created.is_some(),
            "expected a Created event under the new path"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remap_subtree_rewrites_pending_moves() {
        // Issue 139: a directory rename remaps watch descriptors, but a child
        // MOVED_FROM already queued in pending_moves kept its stale old path.
        // When the child's MOVED_TO paired later, the watcher emitted a rename
        // from the old directory, desyncing the index.
        let base = std::env::temp_dir().join(format!(
            "omavrything-watch-remap-pending-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mut watcher = Watcher::new().unwrap();
        watcher.watch_dir(&base);

        let old_dir = base.join("old");
        let new_dir = base.join("new");
        let at = Instant::now();
        watcher
            .pending_moves
            .insert(1, (old_dir.join("child.txt"), at));
        watcher
            .pending_moves
            .insert(2, (old_dir.join("nested/deep.txt"), at));
        watcher.pending_moves.insert(3, (old_dir.clone(), at));
        watcher
            .pending_moves
            .insert(4, (base.join("other/file.txt"), at));

        watcher.remap_subtree(&old_dir, &new_dir);

        assert_eq!(
            watcher.pending_moves.get(&1).unwrap().0,
            new_dir.join("child.txt")
        );
        assert_eq!(
            watcher.pending_moves.get(&2).unwrap().0,
            new_dir.join("nested/deep.txt")
        );
        assert_eq!(watcher.pending_moves.get(&3).unwrap().0, new_dir);
        assert_eq!(
            watcher.pending_moves.get(&4).unwrap().0,
            base.join("other/file.txt")
        );
        assert_eq!(watcher.pending_moves.get(&1).unwrap().1, at);

        let _ = fs::remove_dir_all(&base);
    }
}
