//! Applying filesystem change events to the index.

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::glob::GlobSet;
use crate::index::{DeltaIndex, FileRecord, Index, PathIndex, SubtreeIndex};
use crate::scan::{ScanConfig, scan_subtree, scan_subtree_into_delta};

/// A filesystem change observed by the watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsEvent {
    /// A file or directory appeared.
    Created(PathBuf),
    /// A file or directory disappeared.
    Removed(PathBuf),
    /// A file or directory moved (rename or move).
    Renamed { from: PathBuf, to: PathBuf },
    /// A file's contents or metadata changed.
    Modified(PathBuf),
    /// The kernel's inotify event queue overflowed (`IN_Q_OVERFLOW`): events
    /// were dropped. No incremental replay can recover them, so the consumer
    /// must rescan the roots to reconcile (issue 189).
    Overflow,
}

#[cfg(unix)]
#[inline]
fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

#[cfg(not(unix))]
#[inline]
fn path_bytes(path: &Path) -> &[u8] {
    path.to_str().unwrap_or("").as_bytes()
}

/// Apply one event to the index. Returns whether the index changed.
pub fn apply(index: &mut Index, event: &FsEvent, config: &ScanConfig) -> bool {
    let excludes = GlobSet::new(&config.excludes);
    match event {
        FsEvent::Created(path) => {
            if is_excluded(&excludes, path) {
                return false;
            }
            apply_created(index, path, config)
        }
        FsEvent::Removed(path) => index.remove(path),
        FsEvent::Renamed { from, to } => {
            if is_excluded(&excludes, to) {
                // Moving into an excluded subtree must drop the source record.
                // Otherwise the path stays searchable until the next rescan.
                return index.remove(from);
            }
            if index.rename(from, to) {
                true
            } else {
                // Moved in from outside the watched set: treat as a create.
                apply_created(index, to, config)
            }
        }
        FsEvent::Modified(path) => {
            if is_excluded(&excludes, path) {
                false
            } else {
                apply_modified(index, path)
            }
        }
        // An overflow is consumed by the caller (a full rescan), not by the
        // index.
        FsEvent::Overflow => false,
    }
}

/// Whether `path` is pruned by the configured exclude globs.
fn is_excluded(excludes: &GlobSet, path: &Path) -> bool {
    !excludes.is_empty() && excludes.matches(path)
}

fn apply_created(index: &mut Index, path: &Path, config: &ScanConfig) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let is_dir = metadata.is_dir();
    let is_symlink = metadata.file_type().is_symlink();
    let size = if is_dir { 0 } else { metadata.len() };
    let mtime = mtime_of(&metadata);

    // A create over an existing record is an update: the old record — and,
    // when it was a live directory, its whole subtree — is stale once the
    // path is reused (the directory was deleted while events were dropped,
    // e.g. after a queue overflow). Tombstone it exactly like `Index::remove`
    // before inserting the replacement, mirroring `delta_created`'s fix for
    // the same ghost-descendant staleness in the evicted-delta overlay
    // (issues 157 and 160).
    if index.find(path).is_some() {
        index.remove(path);
    }
    index.insert_with_flags(path, is_dir, is_symlink, size, mtime);
    if is_dir {
        // A new directory may already contain files (e.g. a move-in).
        scan_subtree(index, path, config);
    }
    true
}

fn apply_modified(index: &mut Index, path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let size = if metadata.is_dir() { 0 } else { metadata.len() };
    index.update_metadata(path, size, mtime_of(&metadata))
}

/// Apply one event to a [`DeltaIndex`] overlay while the base image is evicted.
///
/// `by_path` is the resident path -> base-index map, and `records`/`paths` are
/// the base image's arenas (used to confirm the map's hash matches). Returns
/// whether the delta changed.
///
/// This builds a [`SubtreeIndex`] from `records` for the call. The manager
/// caches one alongside the evicted image and calls
/// [`apply_delta_with_subtree`] so a per-event removal does not rebuild it.
pub fn apply_delta(
    delta: &mut DeltaIndex,
    by_path: &PathIndex,
    records: &[FileRecord],
    paths: &[u8],
    event: &FsEvent,
    config: &ScanConfig,
) -> bool {
    let subtree = SubtreeIndex::build_image(records);
    apply_delta_with_subtree(delta, by_path, &subtree, records, paths, event, config)
}

/// Like [`apply_delta`], but reuses a prebuilt base-image subtree locator.
pub fn apply_delta_with_subtree(
    delta: &mut DeltaIndex,
    by_path: &PathIndex,
    subtree: &SubtreeIndex,
    records: &[FileRecord],
    paths: &[u8],
    event: &FsEvent,
    config: &ScanConfig,
) -> bool {
    let excludes = GlobSet::new(&config.excludes);
    match event {
        FsEvent::Created(path) => {
            if is_excluded(&excludes, path) {
                return false;
            }
            delta_created(delta, by_path, subtree, records, paths, path, config)
        }
        FsEvent::Removed(path) => delta_removed(delta, by_path, subtree, records, paths, path),
        FsEvent::Renamed { from, to } => {
            let changed = delta_removed(delta, by_path, subtree, records, paths, from);
            if is_excluded(&excludes, to) {
                changed
            } else {
                delta_created(delta, by_path, subtree, records, paths, to, config) || changed
            }
        }
        FsEvent::Modified(path) => {
            if is_excluded(&excludes, path) {
                false
            } else {
                delta_modified(delta, by_path, subtree, records, paths, path)
            }
        }
        // An overflow is consumed by the caller (a full rescan), not by the
        // index.
        FsEvent::Overflow => false,
    }
}

fn delta_created(
    delta: &mut DeltaIndex,
    by_path: &PathIndex,
    subtree: &SubtreeIndex,
    records: &[FileRecord],
    paths: &[u8],
    path: &Path,
    config: &ScanConfig,
) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let is_dir = metadata.is_dir();
    let is_symlink = metadata.file_type().is_symlink();
    let size = if is_dir { 0 } else { metadata.len() };
    // A create over an existing base record is an update: drop the base
    // record. If the base record was a directory, its descendants are stale
    // once the path is reused (the directory was deleted while events were
    // dropped, e.g. after a queue overflow), so tombstone the whole base
    // subtree like `delta_removed` does.
    let key_bytes = path_bytes(path);
    let prefix_bytes: Vec<u8> = if key_bytes.ends_with(b"/") {
        key_bytes.to_vec()
    } else {
        let mut p = Vec::with_capacity(key_bytes.len() + 1);
        p.extend_from_slice(key_bytes);
        p.push(b'/');
        p
    };
    let exact = by_path.get(key_bytes, records, paths);
    if let Some(idx) = exact {
        let rec = &records[idx as usize];
        if !rec.is_deleted() {
            if rec.is_dir() {
                let mut descendants: Vec<u32> = Vec::new();
                subtree.collect_under_path(
                    records,
                    paths,
                    exact,
                    key_bytes,
                    &prefix_bytes,
                    &mut descendants,
                );
                for &i in &descendants {
                    if !records[i as usize].is_deleted() {
                        delta.remove(i);
                    }
                }
            }
            delta.remove(idx);
        }
    }
    // Pending inserts of an old subtree at this path have no base record;
    // drop them before inserting the replacement so stale children do not
    // survive alongside it.
    delta.remove_subtree(path);
    delta.insert(path, is_dir, is_symlink, size, mtime_of(&metadata));
    if is_dir {
        scan_subtree_into_delta(delta, path, config);
    }
    true
}

fn delta_removed(
    delta: &mut DeltaIndex,
    by_path: &PathIndex,
    subtree: &SubtreeIndex,
    records: &[FileRecord],
    paths: &[u8],
    path: &Path,
) -> bool {
    let mut changed = false;
    // A base record that is a regular file cannot have descendants.
    let mut known_file = false;
    let key_bytes = path_bytes(path);
    // For the filesystem root "/", the subtree prefix is "/" itself; for any
    // other path it is "<key>/".
    let prefix_bytes: Vec<u8> = if key_bytes.ends_with(b"/") {
        key_bytes.to_vec()
    } else {
        let mut p = Vec::with_capacity(key_bytes.len() + 1);
        p.extend_from_slice(key_bytes);
        p.push(b'/');
        p
    };
    let exact = by_path.get(key_bytes, records, paths);
    if let Some(idx) = exact {
        let rec = &records[idx as usize];
        if !rec.is_deleted() {
            if !rec.is_dir() {
                // A file has no descendants, so the resident path map resolves
                // the base removal in O(1) instead of scanning every base record.
                known_file = true;
                delta.remove(idx);
                changed = true;
            } else {
                // A directory's descendants are reachable through the base
                // image's child links, so visit only that subtree instead of
                // every base record.
                let mut descendants: Vec<u32> = Vec::new();
                subtree.collect_under_path(
                    records,
                    paths,
                    Some(idx),
                    key_bytes,
                    &prefix_bytes,
                    &mut descendants,
                );
                for &i in &descendants {
                    if !records[i as usize].is_deleted() {
                        delta.remove(i);
                        changed = true;
                    }
                }
            }
        }
    }
    if !changed {
        // A path whose own record is missing (or already tombstoned) may still
        // have indexed children, so resolve them from the stored base subtree
        // or the parentless roots instead of scanning every base record.
        // inotify reports a directory removal or rename as one event, without
        // per-child events, so drop the whole base subtree, not just the exact
        // path.
        let mut descendants: Vec<u32> = Vec::new();
        subtree.collect_under_path(
            records,
            paths,
            exact,
            key_bytes,
            &prefix_bytes,
            &mut descendants,
        );
        for &i in &descendants {
            if !records[i as usize].is_deleted() {
                delta.remove(i);
                changed = true;
            }
        }
    }
    // Pending inserts of the old subtree were created while evicted, so they
    // have no base record; tombstone them too. A regular file cannot have
    // descendants, so skip the scan unless a pending insert recreated the same
    // path (which may have made it a directory again).
    if !known_file || delta.contains_path(path) {
        changed |= delta.remove_subtree(path);
    }
    changed
}

fn delta_modified(
    delta: &mut DeltaIndex,
    by_path: &PathIndex,
    subtree: &SubtreeIndex,
    records: &[FileRecord],
    paths: &[u8],
    path: &Path,
) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let is_dir = metadata.is_dir();
    let is_symlink = metadata.file_type().is_symlink();
    let size = if is_dir { 0 } else { metadata.len() };
    // A modify usually keeps the entry's type, so the base record's
    // descendants stay reachable through the replacement record. But if the
    // base record was a directory and the path is now not a directory (the
    // directory was deleted and the path reused by a file while events were
    // dropped), its descendants are stale: tombstone the whole base subtree
    // like `delta_removed` does.
    if let Some(idx) = by_path.get(path_bytes(path), records, paths) {
        let rec = &records[idx as usize];
        if !rec.is_deleted() && rec.is_dir() && !is_dir {
            let key_bytes = path_bytes(path);
            let prefix_bytes: Vec<u8> = if key_bytes.ends_with(b"/") {
                key_bytes.to_vec()
            } else {
                let mut p = Vec::with_capacity(key_bytes.len() + 1);
                p.extend_from_slice(key_bytes);
                p.push(b'/');
                p
            };
            let mut descendants: Vec<u32> = Vec::new();
            subtree.collect_under_path(
                records,
                paths,
                Some(idx),
                key_bytes,
                &prefix_bytes,
                &mut descendants,
            );
            for &i in &descendants {
                if !records[i as usize].is_deleted() {
                    delta.remove(i);
                }
            }
            // Pending inserts of the old subtree have no base record; drop
            // them so the non-directory replacement stands alone.
            delta.remove_subtree(path);
        }
        delta.remove(idx);
    }
    delta.insert(path, is_dir, is_symlink, size, mtime_of(&metadata));
    true
}

fn mtime_of(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("omavrything-live-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn created_file_is_indexed() {
        let base = temp_dir("created");
        let file = base.join("a.txt");
        fs::write(&file, b"hello").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        assert!(apply(&mut index, &FsEvent::Created(file.clone()), &config));

        let hit = index.search("a.txt", 10, 0);
        assert_eq!(hit.hits.len(), 1);
        assert_eq!(hit.hits[0].size, 5);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn created_directory_is_scanned_recursively() {
        let base = temp_dir("created-dir");
        let dir = base.join("new");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/deep.txt"), b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(dir.clone()), &config);

        assert_eq!(index.search("deep.txt", 10, 0).hits.len(), 1);
        assert!(index.find(&dir).is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn removed_path_is_dropped() {
        let base = temp_dir("removed");
        let file = base.join("gone.txt");
        fs::write(&file, b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(file.clone()), &config);
        assert_eq!(index.search("gone.txt", 10, 0).hits.len(), 1);

        fs::remove_file(&file).unwrap();
        assert!(apply(&mut index, &FsEvent::Removed(file), &config));
        assert_eq!(index.search("gone.txt", 10, 0).hits.len(), 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn renamed_path_updates_the_index() {
        let base = temp_dir("renamed");
        let from = base.join("old.txt");
        let to = base.join("new.txt");
        fs::write(&from, b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(from.clone()), &config);

        fs::rename(&from, &to).unwrap();
        assert!(apply(
            &mut index,
            &FsEvent::Renamed {
                from: from.clone(),
                to: to.clone()
            },
            &config
        ));
        assert_eq!(index.search("old.txt", 10, 0).hits.len(), 0);
        assert_eq!(index.search("new.txt", 10, 0).hits.len(), 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn renamed_child_file_updates_the_index() {
        // Regression: the parent directory is indexed, so the file stores only
        // its basename and the rename must rewrite it.
        let base = temp_dir("renamed-child");
        let dir = base.join("dir");
        fs::create_dir_all(&dir).unwrap();
        let from = dir.join("old.txt");
        let to = dir.join("new.txt");
        fs::write(&from, b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(dir.clone()), &config);
        assert!(index.find(&from).is_some());

        fs::rename(&from, &to).unwrap();
        assert!(apply(
            &mut index,
            &FsEvent::Renamed {
                from: from.clone(),
                to: to.clone()
            },
            &config
        ));

        let idx = index.find(&to).expect("renamed path missing");
        assert_eq!(index.path(idx), to.to_string_lossy());
        assert_eq!(index.name(idx), "new.txt");
        assert!(index.find(&from).is_none());
        assert_eq!(index.search("old.txt", 10, 0).hits.len(), 0);
        let hits = index.search("new.txt", 10, 0).hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, to.to_string_lossy());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn renamed_directory_drops_base_descendants_from_delta() {
        // Regression: a directory rename arrives as one event, so the delta
        // must remove the old subtree from the base image instead of only the
        // directory record, or searches return both the old and new children.
        let base = temp_dir("delta-renamed-dir");
        let from = base.join("base");
        let to = base.join("moved");
        fs::create_dir_all(from.join("sub")).unwrap();
        let old_child = from.join("sub/child.txt");
        let new_child = to.join("sub/child.txt");
        fs::write(&old_child, b"x").unwrap();

        // Build the base image as an evicted index would hold it.
        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(base.clone()), &config);
        assert!(index.find(&old_child).is_some());
        let by_path = PathIndex::build(index.records(), index.paths());

        // Rename while evicted, then fold the accumulated delta.
        fs::rename(&from, &to).unwrap();
        let mut delta = DeltaIndex::new();
        assert!(apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Renamed {
                from: from.clone(),
                to: to.clone()
            },
            &config
        ));
        index.apply_delta(&delta);

        assert!(index.find(&old_child).is_none());
        assert!(index.find(&new_child).is_some());
        let hits = index.search("child.txt", 10, 0).hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, new_child.to_string_lossy());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn delta_removal_of_a_missing_directory_drops_orphaned_descendants() {
        // Regression: the directory record is absent from the base image, so the
        // removal must resolve its children through the parentless roots rather
        // than walking every base record.
        let mut index = Index::new();
        index.insert(Path::new("/home/sam/a.txt"), false, 1, 0);
        let by_path = PathIndex::build(index.records(), index.paths());
        let config = ScanConfig::default();
        let mut delta = DeltaIndex::new();
        assert!(apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Removed(PathBuf::from("/home/sam")),
            &config
        ));
        index.apply_delta(&delta);
        assert!(index.find(Path::new("/home/sam/a.txt")).is_none());
    }

    #[test]
    fn evicted_delta_remove_and_recreate_non_utf8_path_folds_correctly() {
        // Regression (issue 115): while the base image is evicted, delta
        // event lookups and `DeltaIndex` keys were built from lossy UTF-8
        // strings, so a non-UTF-8 base record was never resolved: the
        // removal missed the base record, and the recreated insert
        // collided with the surviving tombstone at fold time, leaving
        // the path permanently unsearchable. The whole evicted-delta
        // path is byte-keyed now, so remove + recreate + fold must yield
        // exactly one live record that `find` resolves by raw bytes.
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let base = temp_dir("evicted-delta-non-utf8");
        let name = OsString::from_vec(b"bad\xff.txt".to_vec());
        let file = base.join(&name);
        fs::write(&file, b"first").unwrap();

        // Build the base image as an evicted index would hold it.
        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(base.clone()), &config);
        assert!(index.find(&file).is_some());
        let by_path = PathIndex::build(index.records(), index.paths());

        // Remove while evicted: the delta must tombstone the base record.
        fs::remove_file(&file).unwrap();
        let mut delta = DeltaIndex::new();
        assert!(apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Removed(file.clone()),
            &config
        ));
        index.apply_delta(&delta);
        assert!(index.find(&file).is_none(), "removed record survived fold");
        assert_eq!(index.search("bad", 10, 0).hits.len(), 0);

        // Recreate the same non-UTF-8 path while evicted again, then fold.
        fs::write(&file, b"second").unwrap();
        let by_path = PathIndex::build(index.records(), index.paths());
        let mut delta = DeltaIndex::new();
        assert!(apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Created(file.clone()),
            &config
        ));
        index.apply_delta(&delta);

        let idx = index
            .find(&file)
            .expect("recreated non-UTF-8 path not findable");
        assert!(!index.record(idx).is_deleted());
        assert_eq!(index.search("bad", 10, 0).hits.len(), 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn evicted_delta_modified_non_utf8_path_stays_findable() {
        // Regression (issue 115): a Modified event for a non-UTF-8 path
        // resolved the base record through lossy keys, so the queued
        // insert stored lossy bytes and the fold left a dead record that
        // shadowed the live one. Byte-keyed lookups keep the record live
        // and metadata-correct.
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let base = temp_dir("evicted-modified-non-utf8");
        let name = OsString::from_vec(b"m\xffd.txt".to_vec());
        let file = base.join(&name);
        fs::write(&file, b"small").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(base.clone()), &config);
        let by_path = PathIndex::build(index.records(), index.paths());

        fs::write(&file, b"much longer contents").unwrap();
        let mut delta = DeltaIndex::new();
        assert!(apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Modified(file.clone()),
            &config
        ));
        index.apply_delta(&delta);

        let idx = index
            .find(&file)
            .expect("modified non-UTF-8 path not findable");
        assert!(!index.record(idx).is_deleted());
        assert_eq!(
            index.record(idx).size as usize,
            "much longer contents".len()
        );
        // Search by the lossy-visible prefix and require exactly one hit for
        // the recreated path itself (the temp dir's own name may match the
        // term too, so match on the path, not on the hit count).
        let hits = index.search("m", 50, 0).hits;
        assert_eq!(
            hits.iter()
                .filter(|h| h.path == file.to_string_lossy())
                .count(),
            1
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn modified_updates_size() {
        let base = temp_dir("modified");
        let file = base.join("grow.txt");
        fs::write(&file, b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(file.clone()), &config);
        assert_eq!(index.search("grow.txt", 10, 0).hits[0].size, 1);

        fs::write(&file, b"much longer contents").unwrap();
        assert!(apply(&mut index, &FsEvent::Modified(file), &config));
        assert_eq!(index.search("grow.txt", 10, 0).hits[0].size, 20);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn modified_directory_keeps_evicted_children_after_fold() {
        // A metadata event on an evicted directory queues a removal of the base
        // record plus an insert at the same path. Folding that delta must move
        // the live children onto the replacement, or removing the directory
        // later leaves its children searchable forever.
        let base = temp_dir("delta-modified-dir");
        let dir = base.join("dir");
        let child = dir.join("sub/child.txt");
        fs::create_dir_all(child.parent().unwrap()).unwrap();
        fs::write(&child, b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(base.clone()), &config);
        let by_path = PathIndex::build(index.records(), index.paths());

        let mut delta = DeltaIndex::new();
        assert!(apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Modified(dir.clone()),
            &config
        ));
        index.apply_delta(&delta);

        let replacement = index.find(&dir).unwrap();
        let sub_idx = index.find(&dir.join("sub")).unwrap();
        assert_eq!(index.record(sub_idx).parent, replacement);
        let child_idx = index.find(&child).unwrap();
        assert_eq!(index.record(child_idx).parent, sub_idx);

        assert!(index.remove(&dir));
        assert!(index.find(&child).is_none());
        assert_eq!(index.search("child.txt", 10, 0).total, 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn evicted_delta_created_over_base_dir_drops_ghost_descendants() {
        // Regression (issue #157): an indexed directory is deleted and the
        // path reused by a file while inotify events are dropped (queue
        // overflow). The Created event must tombstone the base directory's
        // descendants like `delta_removed` does, or the ghost children stay
        // searchable until the next periodic rescan.
        let base = temp_dir("delta-created-swap");
        let dir = base.join("swap");
        let child = dir.join("child.txt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&child, b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(base.clone()), &config);
        assert!(index.find(&child).is_some());
        let by_path = PathIndex::build(index.records(), index.paths());

        // Delete the directory, reuse the path for a file, then replay only
        // the create (the removal was dropped).
        fs::remove_dir_all(&dir).unwrap();
        fs::write(&dir, b"file").unwrap();

        let mut delta = DeltaIndex::new();
        assert!(apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Created(dir.clone()),
            &config
        ));
        index.apply_delta(&delta);

        assert!(index.find(&child).is_none(), "ghost child survived fold");
        assert_eq!(index.search("child.txt", 10, 0).total, 0);
        let idx = index.find(&dir).expect("replacement file missing");
        assert!(!index.record(idx).is_deleted());
        assert!(!index.record(idx).is_dir());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn evicted_delta_modified_dir_to_file_swap_drops_ghost_descendants() {
        // Regression (issue #157): a type swap from directory to file whose
        // removal/create events were dropped can still deliver a Modified
        // event. The base directory's descendants must be tombstoned, while a
        // plain metadata modify of a live directory keeps its children.
        let base = temp_dir("delta-modified-swap");
        let dir = base.join("swap");
        let child = dir.join("child.txt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&child, b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(base.clone()), &config);
        assert!(index.find(&child).is_some());
        let by_path = PathIndex::build(index.records(), index.paths());

        // Delete the directory, reuse the path for a file, then replay only
        // the modify (the removal and the create were dropped).
        fs::remove_dir_all(&dir).unwrap();
        fs::write(&dir, b"file").unwrap();

        let mut delta = DeltaIndex::new();
        assert!(apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Modified(dir.clone()),
            &config
        ));
        index.apply_delta(&delta);

        assert!(index.find(&child).is_none(), "ghost child survived fold");
        assert_eq!(index.search("child.txt", 10, 0).total, 0);
        let idx = index.find(&dir).expect("replacement file missing");
        assert!(!index.record(idx).is_dir());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn live_created_over_base_dir_drops_ghost_descendants() {
        // Regression (issue #160): a Created event for a path that already has
        // a base record inserted the replacement alongside it. When the old
        // record was a live directory, its descendants stayed searchable
        // ghosts until the next rescan; the replacement must tombstone the old
        // subtree like `Index::remove` does, mirroring `delta_created`'s fix
        // for the evicted-delta overlay (issue #157).
        let base = temp_dir("live-created-swap");
        let dir = base.join("swap");
        let child = dir.join("child.txt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&child, b"x").unwrap();

        let mut index = Index::new();
        let config = ScanConfig::with_roots(vec![base.clone()]);
        apply(&mut index, &FsEvent::Created(base.clone()), &config);
        assert!(index.find(&child).is_some());

        // Delete the directory, reuse the path for a file, then replay only
        // the create (the removal was dropped).
        fs::remove_dir_all(&dir).unwrap();
        fs::write(&dir, b"file").unwrap();

        assert!(apply(&mut index, &FsEvent::Created(dir.clone()), &config));

        assert!(
            index.find(&child).is_none(),
            "ghost child survived the create"
        );
        assert_eq!(index.search("child.txt", 10, 0).total, 0);
        let idx = index.find(&dir).expect("replacement file missing");
        assert!(!index.record(idx).is_deleted());
        assert!(!index.record(idx).is_dir());
        assert_eq!(index.record(idx).size as usize, "file".len());
    }

    #[test]
    fn excluded_paths_are_not_added_by_live_events() {
        // Regression (issue #32): `apply` never consulted the excludes, so a
        // created (or renamed-in) excluded file/directory was indexed even
        // though a rescan would drop it.
        let base = temp_dir("excluded");
        let mut config = ScanConfig::with_roots(vec![base.clone()]);
        config.excludes = vec!["**/*.tmp".into(), "**/skip/**".into()];

        let mut index = Index::new();

        let noise = base.join("noise.tmp");
        fs::write(&noise, b"x").unwrap();
        assert!(!apply(
            &mut index,
            &FsEvent::Created(noise.clone()),
            &config
        ));
        assert!(index.find(&noise).is_none());
        assert_eq!(index.search("noise.tmp", 10, 0).hits.len(), 0);

        let skip = base.join("skip");
        fs::create_dir_all(skip.join("sub")).unwrap();
        fs::write(skip.join("sub/secret.txt"), b"x").unwrap();
        assert!(!apply(&mut index, &FsEvent::Created(skip.clone()), &config));
        assert!(index.find(&skip).is_none());
        assert!(index.find(&skip.join("sub/secret.txt")).is_none());
        assert_eq!(index.search("secret.txt", 10, 0).hits.len(), 0);

        // A rename whose destination is excluded must drop the old record and
        // leave the destination unindexed.
        let old = base.join("old.txt");
        fs::write(&old, b"x").unwrap();
        assert!(apply(&mut index, &FsEvent::Created(old.clone()), &config));
        let moved = base.join("moved.tmp");
        fs::rename(&old, &moved).unwrap();
        assert!(apply(
            &mut index,
            &FsEvent::Renamed {
                from: old.clone(),
                to: moved.clone()
            },
            &config
        ));
        assert!(index.find(&old).is_none());
        assert!(index.find(&moved).is_none());
        assert_eq!(index.search("old.txt", 10, 0).hits.len(), 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn excluded_directory_without_trailing_glob_is_not_indexed() {
        // Regression (issue #36): the watcher does not watch an excluded
        // directory, but its parent still delivers a `CREATE` for it. With the
        // common `**/.cache` spelling (no trailing `/**`) only the directory
        // itself matches the exclude, so the event must be dropped before the
        // subtree scan runs.
        let base = temp_dir("excluded-cache");
        let cache = base.join(".cache");
        fs::create_dir_all(cache.join("sub")).unwrap();
        fs::write(cache.join("sub/big.bin"), b"x").unwrap();

        let mut config = ScanConfig::with_roots(vec![base.clone()]);
        config.excludes = vec!["**/.cache".into()];

        let mut index = Index::new();
        assert!(!apply(
            &mut index,
            &FsEvent::Created(cache.clone()),
            &config
        ));
        assert!(index.find(&cache).is_none());
        assert!(index.find(&cache.join("sub")).is_none());
        assert!(index.find(&cache.join("sub/big.bin")).is_none());
        assert_eq!(index.search("big", 10, 0).hits.len(), 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn delta_events_ignore_an_excluded_directory_root() {
        // The evicted-image path must apply the same exclusion rule: a create
        // for an excluded directory adds no base records and no delta entries.
        let base = temp_dir("excluded-cache-delta");
        let cache = base.join(".cache");
        fs::create_dir_all(cache.join("sub")).unwrap();
        fs::write(cache.join("sub/big.bin"), b"x").unwrap();

        let mut config = ScanConfig::with_roots(vec![base.clone()]);
        config.excludes = vec!["**/.cache".into()];

        let mut index = Index::new();
        let by_path = PathIndex::build(index.records(), index.paths());
        let mut delta = DeltaIndex::new();
        assert!(!apply_delta(
            &mut delta,
            &by_path,
            index.records(),
            index.paths(),
            &FsEvent::Created(cache.clone()),
            &config
        ));
        index.apply_delta(&delta);
        assert!(index.find(&cache).is_none());
        assert!(index.find(&cache.join("sub/big.bin")).is_none());

        let _ = fs::remove_dir_all(&base);
    }
}
