//! Production in-memory index: arena-backed records with ranked substring
//! search.
//!
//! Records live in a flat `Vec<FileRecord>`; path bytes live in a single arena
//! so a query scans contiguous memory. To avoid duplicating a directory's path
//! in every descendant, **directories store their full path** while **files
//! store only their basename** and reference their parent; a file's full path is
//! `parent_path + "/" + basename`, reconstructed on demand. Directories are
//! records too, so the tree can be reconstructed and subtree updates can splice.
//!
//! Deletions are tombstones (`FLAG_DELETED`): the arena is append-only, so a
//! removed record's bytes are not reclaimed until a future compaction pass. A
//! [`PathIndex`] maps full paths to record indices for O(1)
//! insert/remove/rename lookups; it keys on a 32-bit hash of the path and
//! confirms matches against the reconstructed path, so it does **not** duplicate
//! the path bytes (the previous `HashMap<Box<str>, u32>` did, and dominated the
//! index's memory use).

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::candidate::{CandidateIndex, CandidateMemory};
use crate::protocol::MAX_RESULT_WINDOW;
use crate::query::{Query, Rank};

/// Above this many records, the scan is parallelized with rayon. Below it, the
/// thread-pool overhead outweighs the gain.
const PARALLEL_THRESHOLD: usize = 50_000;

/// The number of records each rayon task processes sequentially (F8). Chunking
/// amortizes rayon's per-item scheduling overhead over a contiguous run, which
/// keeps the hot matching loop cache-friendly.
const PARALLEL_CHUNK: usize = 4096;

/// The bounded number of leading matches a query collects: `offset + limit`,
/// capped at [`MAX_RESULT_WINDOW`]. Callers may pass an untrusted offset, so the
/// collector's heap must never be sized directly from it.
fn result_window(limit: usize, offset: usize) -> usize {
    offset.saturating_add(limit).min(MAX_RESULT_WINDOW)
}

/// Compact the owned index once it holds this many tombstones **and** at least
/// half of its records are dead. Larger than the delta's threshold because
/// [`Index::compact`] also rebuilds the candidate index and rehashes the path
/// map, so it is worth waiting for a bigger batch.
const COMPACT_MIN_TOMBSTONES: usize = 1024;

/// `flags` bit: the record is a directory.
pub const FLAG_DIR: u8 = 1 << 0;
/// `flags` bit: the record is a symlink.
pub const FLAG_SYMLINK: u8 = 1 << 1;
/// `flags` bit: the record has been removed (tombstone).
pub const FLAG_DELETED: u8 = 1 << 2;

/// The filesystem kind of an indexed root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsKind {
    Btrfs,
    Ext4,
    Xfs,
    F2fs,
    Vfat,
    Ntfs,
    Other,
}

/// An indexed mount point.
#[derive(Debug, Clone)]
pub struct Root {
    pub path: PathBuf,
    pub fs_kind: FsKind,
}

/// One indexed filesystem entry.
///
/// The basename is not stored: it is derived from the full path (the bytes after
/// the last `/`), so the record carries only the path arena offset. Fields are
/// sized to pack the struct into 20 bytes: `size` saturates at 4 GiB, `mtime` is
/// Unix seconds (valid to 2106), `path_len` covers paths under 64 KiB, and
/// `depth` saturates at 255.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct FileRecord {
    /// Size in bytes, saturating at `u32::MAX` (4 GiB). Zero for directories.
    pub size: u32,
    /// Last-modified time, Unix seconds. Zero when unavailable.
    pub mtime: u32,
    /// Index of the parent directory record, or `u32::MAX` for a root.
    pub parent: u32,
    /// Offset of the full path into the path arena.
    pub path_off: u32,
    /// Byte length of the full path (paths are under 64 KiB).
    pub path_len: u16,
    /// Path depth (number of `/` separators), saturating at 255.
    pub depth: u8,
    /// `FLAG_*` bits.
    pub flags: u8,
}

impl FileRecord {
    pub fn is_dir(&self) -> bool {
        self.flags & FLAG_DIR != 0
    }

    pub fn is_symlink(&self) -> bool {
        self.flags & FLAG_SYMLINK != 0
    }

    pub fn is_deleted(&self) -> bool {
        self.flags & FLAG_DELETED != 0
    }
}

/// The on-disk image casts the `RECORDS` section directly to `[FileRecord]`, so
/// the layout must be exactly 20 bytes with no padding. `#[repr(C)]` fixes the
/// field order; this assertion fails the build if the size ever drifts.
const _: () = assert!(std::mem::size_of::<FileRecord>() == 20);

/// A resolved search hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub mtime: i64,
    pub is_dir: bool,
}

/// The outcome of a query: the ranked page of hits plus the total match count.
#[derive(Debug, Default, Clone)]
pub struct SearchOutcome {
    pub hits: Vec<Hit>,
    pub total: usize,
}

/// One entry for a bulk insert (F5). The path is borrowed from the caller's
/// walk arena, so a batch insert allocates nothing per entry.
#[derive(Debug, Clone, Copy)]
pub struct BatchEntry<'a> {
    /// The full path bytes.
    pub path: &'a [u8],
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mtime: i64,
}

/// A per-query timing breakdown, for profiling.
///
/// Produced by [`Index::search_profiled`]. The stages are disjoint and sum to
/// roughly [`SearchTiming::total`] (the small remainder is bookkeeping):
///
/// - `parse`: splitting the query into terms and precompiling them.
/// - `scan`: the linear scan over every record, including the top-N heap
///   pushes. This dominates for large indexes.
/// - `sort`: ordering the collected top-N candidates.
/// - `materialize`: allocating the `String`s for the returned page of hits.
#[derive(Debug, Clone, Copy, Default)]
pub struct SearchTiming {
    pub parse: Duration,
    pub scan: Duration,
    pub sort: Duration,
    pub materialize: Duration,
    pub total: Duration,
    /// Number of records examined (live and tombstoned).
    pub scanned: usize,
    /// Number of records that matched the query.
    pub matched: usize,
    /// Whether the parallel (rayon) scan path was taken.
    pub parallel: bool,
}

impl SearchTiming {
    /// A one-line human-readable summary, e.g. for daemon logs.
    pub fn summary(&self) -> String {
        format!(
            "total={:.2}ms parse={:.2}ms scan={:.2}ms sort={:.2}ms materialize={:.2}ms \
             scanned={} matched={} {}",
            self.total.as_secs_f64() * 1e3,
            self.parse.as_secs_f64() * 1e3,
            self.scan.as_secs_f64() * 1e3,
            self.sort.as_secs_f64() * 1e3,
            self.materialize.as_secs_f64() * 1e3,
            self.scanned,
            self.matched,
            if self.parallel {
                "parallel"
            } else {
                "sequential"
            },
        )
    }
}

/// Maps full paths to record indices without duplicating the path bytes.
///
/// The primary map is keyed by a 32-bit hash of the path; the path arena is
/// consulted to confirm a match. A 32-bit key halves the map's per-entry cost.
/// A hash collision (two distinct paths with the same hash) is kept in
/// `collisions`, keyed by the full path bytes, so lookups stay correct.
#[derive(Debug, Default, Clone)]
pub struct PathIndex {
    main: HashMap<u32, u32>,
    collisions: HashMap<Vec<u8>, u32>,
}

impl PathIndex {
    fn with_capacity(n: usize) -> Self {
        Self {
            main: HashMap::with_capacity(n),
            collisions: HashMap::new(),
        }
    }

    /// Preallocate the primary map for `n` entries (F5).
    fn reserve(&mut self, n: usize) {
        self.main.reserve(n);
    }

    fn len(&self) -> usize {
        self.main.len() + self.collisions.len()
    }

    fn clear(&mut self) {
        self.main.clear();
        self.collisions.clear();
    }

    fn shrink_to_fit(&mut self) {
        self.main.shrink_to_fit();
        self.collisions.shrink_to_fit();
    }

    /// An estimate of the heap bytes held by the map, based on its capacity.
    fn capacity_bytes(&self) -> usize {
        // hashbrown stores `(K, V)` tuples plus one control byte per bucket, and
        // keeps the bucket count at a power of two with a 7/8 load factor.
        let per_bucket = std::mem::size_of::<u32>() + std::mem::size_of::<u32>() + 1;
        let buckets = self.main.capacity() * 8 / 7;
        buckets * per_bucket
    }

    /// The record index for `key`, or `None`. `records`/`paths` are the index's
    /// arenas, used to confirm the hash match.
    pub fn get(&self, key: impl AsRef<[u8]>, records: &[FileRecord], paths: &[u8]) -> Option<u32> {
        let key = key.as_ref();
        let h = fnv1a32(key);
        if let Some(&idx) = self.main.get(&h) {
            if records
                .get(idx as usize)
                .is_some_and(|rec| record_path_eq(rec, records, paths, key))
            {
                return Some(idx);
            }
        }
        if let Some(&idx) = self.collisions.get(key) {
            if records
                .get(idx as usize)
                .is_some_and(|rec| record_path_eq(rec, records, paths, key))
            {
                return Some(idx);
            }
        }
        None
    }

    /// Build the map from a record/path arena (e.g. a snapshot image).
    ///
    /// Used by the daemon's evicted state to keep a resident path -> index map
    /// alongside the mapping, so a live update can resolve a removed path to its
    /// base-image record index.
    pub fn build(records: &[FileRecord], paths: &[u8]) -> Self {
        let mut map = Self::with_capacity(records.len());
        let mut buf: Vec<u8> = Vec::new();
        for (i, rec) in records.iter().enumerate() {
            if rec.is_deleted() {
                continue;
            }
            buf.clear();
            if !write_full_path_bytes(rec, records, paths, &mut buf) {
                // A corrupted evicted image: skip the record rather than
                // indexing a partial path (issue 136).
                continue;
            }
            map.insert_bytes(&buf, i as u32, records, paths);
        }
        map
    }

    /// An estimate of the resident bytes held by the map.
    pub fn memory_bytes(&self) -> u64 {
        (self.len() * (std::mem::size_of::<u32>() + std::mem::size_of::<u32>() + 1)) as u64
    }

    /// Record `key` -> `idx`, keeping a colliding path in the fallback map.
    fn insert(&mut self, key: impl AsRef<[u8]>, idx: u32, records: &[FileRecord], paths: &[u8]) {
        self.insert_bytes(key.as_ref(), idx, records, paths);
    }

    /// Like [`PathIndex::insert`], but takes the key as raw bytes.
    fn insert_bytes(&mut self, key: &[u8], idx: u32, records: &[FileRecord], paths: &[u8]) {
        let h = fnv1a32(key);
        let collides = self.main.get(&h).copied().is_some_and(|existing| {
            !records
                .get(existing as usize)
                .is_some_and(|rec| record_path_eq(rec, records, paths, key))
        });
        if collides {
            self.collisions.insert(key.to_vec(), idx);
        } else {
            self.main.insert(h, idx);
            self.collisions.remove(key);
        }
    }

    /// Remove `key` from the index.
    fn remove(&mut self, key: impl AsRef<[u8]>, records: &[FileRecord], paths: &[u8]) {
        let key = key.as_ref();
        let h = fnv1a32(key);
        if let Some(&idx) = self.main.get(&h) {
            if records
                .get(idx as usize)
                .is_some_and(|rec| record_path_eq(rec, records, paths, key))
            {
                self.main.remove(&h);
                return;
            }
        }
        self.collisions.remove(key);
    }
}

/// A parent -> child adjacency map for the record tree.
///
/// Removal and rename need the descendants of a directory without scanning
/// every record. Record indices are stable and insertions are append-only, so
/// the map uses flat child-link arrays: each record's first child plus its next
/// (and, for mutable indexes, previous) sibling. A separate list holds records
/// with no indexed parent (scan roots and orphans), which a path-prefix check
/// covers during a subtree operation.
#[derive(Debug, Default, Clone)]
pub struct SubtreeIndex {
    first_child: Vec<u32>,
    next_sibling: Vec<u32>,
    prev_sibling: Vec<u32>,
    /// Records with no indexed parent: scan roots and orphans whose immediate
    /// parent was not in the index. Their own descendants are still linked.
    parentless: Vec<u32>,
}

impl SubtreeIndex {
    /// Build the map from an immutable record array (a snapshot image).
    pub fn build(records: &[FileRecord]) -> Self {
        Self::build_inner(records, true)
    }

    /// Build the map for a read-only image, omitting the previous-sibling links
    /// that only renames need. Saves one `u32` per record while evicted.
    pub fn build_image(records: &[FileRecord]) -> Self {
        Self::build_inner(records, false)
    }

    fn build_inner(records: &[FileRecord], track_prev: bool) -> Self {
        let mut index = Self {
            first_child: vec![u32::MAX; records.len()],
            next_sibling: vec![u32::MAX; records.len()],
            prev_sibling: if track_prev {
                vec![u32::MAX; records.len()]
            } else {
                Vec::new()
            },
            parentless: Vec::new(),
        };
        for (i, rec) in records.iter().enumerate() {
            let idx = i as u32;
            let parent = rec.parent;
            if parent == u32::MAX {
                index.parentless.push(idx);
            } else if (parent as usize) < records.len() {
                let p = parent as usize;
                let head = index.first_child[p];
                index.next_sibling[i] = head;
                if track_prev && head != u32::MAX {
                    index.prev_sibling[head as usize] = idx;
                }
                index.first_child[p] = idx;
            }
        }
        index
    }

    fn reserve(&mut self, n: usize) {
        self.first_child.reserve(n);
        self.next_sibling.reserve(n);
        self.prev_sibling.reserve(n);
    }

    /// Append a record, linking it into its parent's child list.
    fn push(&mut self, idx: u32, parent: u32) {
        self.first_child.push(u32::MAX);
        self.next_sibling.push(u32::MAX);
        self.prev_sibling.push(u32::MAX);
        if parent == u32::MAX {
            self.parentless.push(idx);
        } else {
            self.attach(idx, parent);
        }
    }

    /// Prepend `idx` to `parent`'s child list.
    fn attach(&mut self, idx: u32, parent: u32) {
        let i = idx as usize;
        if parent == u32::MAX {
            self.next_sibling[i] = u32::MAX;
            self.prev_sibling[i] = u32::MAX;
            self.parentless.push(idx);
            return;
        }
        let p = parent as usize;
        let head = self.first_child[p];
        self.next_sibling[i] = head;
        self.prev_sibling[i] = u32::MAX;
        if head != u32::MAX {
            self.prev_sibling[head as usize] = idx;
        }
        self.first_child[p] = idx;
    }

    /// Unlink `idx` from `parent`'s child list.
    fn detach(&mut self, idx: u32, parent: u32) {
        let i = idx as usize;
        if parent == u32::MAX {
            if let Some(pos) = self.parentless.iter().position(|&i| i == idx) {
                self.parentless.swap_remove(pos);
            }
            self.next_sibling[i] = u32::MAX;
            self.prev_sibling[i] = u32::MAX;
            return;
        }
        let prev = self.prev_sibling[i];
        let next = self.next_sibling[i];
        if prev != u32::MAX {
            self.next_sibling[prev as usize] = next;
        } else if self.first_child[parent as usize] == idx {
            self.first_child[parent as usize] = next;
        } else {
            // Corrupt link: the node claims to be a list head but the parent's
            // head points elsewhere. Clearing its links is the only safe move —
            // stitching it out would need a full-list scan, and leaving them
            // set lets a later re-attach create a sibling-chain cycle.
            self.next_sibling[i] = u32::MAX;
            self.prev_sibling[i] = u32::MAX;
            return;
        }
        if next != u32::MAX {
            self.prev_sibling[next as usize] = prev;
        }
        self.next_sibling[i] = u32::MAX;
        self.prev_sibling[i] = u32::MAX;
    }

    /// Move `old`'s live direct children onto `new`, preserving their parent
    /// links. A delta fold can replace a directory record in place while its
    /// children stay live; without this the children keep pointing at the
    /// tombstoned record and subtree operations starting from the replacement
    /// cannot reach them.
    fn adopt_children(&mut self, records: &mut [FileRecord], old: u32, new: u32) {
        let mut child = self
            .first_child
            .get(old as usize)
            .copied()
            .unwrap_or(u32::MAX);
        while child != u32::MAX {
            let next = self
                .next_sibling
                .get(child as usize)
                .copied()
                .unwrap_or(u32::MAX);
            if records[child as usize].parent == old && !records[child as usize].is_deleted() {
                records[child as usize].parent = new;
                self.detach(child, old);
                self.attach(child, new);
            }
            child = next;
        }
    }

    /// Append `root` and its live descendants to `out`.
    ///
    /// Traversal is iterative so a deeply nested tree cannot overflow the
    /// stack. A child whose `parent` no longer points at the directory is a
    /// stale link left by a rename and is skipped, along with its subtree.
    pub(crate) fn collect_subtree(&self, records: &[FileRecord], root: u32, out: &mut Vec<u32>) {
        // Walk only the records this call appends. `out` may already hold a
        // previous subtree, and starting the cursor at zero would revisit those
        // records and append their descendants again.
        let mut cursor = out.len();
        // Defence in depth against corrupt child links: every record can appear
        // at most once, so the total number of pushes is bounded by the arena
        // length. Without this bound a sibling-chain cycle (a stale link left
        // by a rename or a delta fold re-attaching a child) would push the same
        // record forever, doubling one Vec<u32> until it eats all memory.
        let push_budget = records.len().saturating_sub(cursor);
        let mut pushed = 0usize;
        if records.get(root as usize).is_none() {
            return;
        }
        out.push(root);
        while cursor < out.len() {
            let dir = out[cursor];
            cursor += 1;
            let mut child = self
                .first_child
                .get(dir as usize)
                .copied()
                .unwrap_or(u32::MAX);
            let mut hops = 0usize;
            while child != u32::MAX {
                // A sibling chain may not legitimately contain more hops than
                // there are records; a longer chain is a cycle.
                hops += 1;
                if hops > records.len() {
                    break;
                }
                if records
                    .get(child as usize)
                    .is_some_and(|rec| rec.parent == dir)
                {
                    out.push(child);
                    pushed += 1;
                    if pushed > push_budget {
                        return;
                    }
                }
                child = self
                    .next_sibling
                    .get(child as usize)
                    .copied()
                    .unwrap_or(u32::MAX);
            }
        }
    }

    /// Append the records under `(key, prefix)` starting from `root`.
    ///
    /// Besides the linked subtree, this covers parentless records whose path
    /// falls under the key: an orphan's immediate parent may be absent from the
    /// index (or the key is `/`, whose descendants include every rootless
    /// record), so it has no link from the directory record. `root` is `None`
    /// when the path has no indexed record of its own; the parentless scan then
    /// finds every matching subtree without walking the whole index.
    pub(crate) fn collect_under_path(
        &self,
        records: &[FileRecord],
        paths: &[u8],
        root: Option<u32>,
        key: &[u8],
        prefix: &[u8],
        out: &mut Vec<u32>,
    ) {
        if let Some(root) = root {
            self.collect_subtree(records, root, out);
        }
        let mut buf: Vec<u8> = Vec::new();
        for &i in &self.parentless {
            if Some(i) == root {
                continue;
            }
            let Some(rec) = records.get(i as usize) else {
                continue;
            };
            if rec.is_deleted() {
                continue;
            }
            buf.clear();
            if !write_full_path_bytes(rec, records, paths, &mut buf) {
                // Corrupt path range in an evicted image: drop this orphan
                // instead of matching a partial path (issue 136).
                continue;
            }
            if buf == key || buf.starts_with(prefix) {
                self.collect_subtree(records, i, out);
            }
        }
    }

    /// Estimated resident bytes of the child-link arrays.
    pub fn memory_bytes(&self) -> u64 {
        ((self.first_child.len() + self.next_sibling.len() + self.prev_sibling.len())
            * std::mem::size_of::<u32>()
            + self.parentless.len() * std::mem::size_of::<u32>()) as u64
    }

    fn capacity_bytes(&self) -> u64 {
        ((self.first_child.capacity()
            + self.next_sibling.capacity()
            + self.prev_sibling.capacity())
            * std::mem::size_of::<u32>()
            + self.parentless.capacity() * std::mem::size_of::<u32>()) as u64
    }

    fn shrink_to_fit(&mut self) {
        self.first_child.shrink_to_fit();
        self.next_sibling.shrink_to_fit();
        self.prev_sibling.shrink_to_fit();
        self.parentless.shrink_to_fit();
    }
}

/// FNV-1a 32-bit hash, used to key the path index without storing the path.
///
/// A 32-bit hash halves the map's per-entry cost. Collisions (two distinct paths
/// with the same hash) are resolved by confirming against the path arena and
/// falling back to `collisions`, so correctness is unaffected.
fn fnv1a32(data: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in data {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(unix)]
#[inline]
fn path_as_bytes(path: &Path) -> &[u8] {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes()
}

#[cfg(not(unix))]
#[inline]
fn path_as_bytes(path: &Path) -> &[u8] {
    // Non-Unix platforms encode paths as UTF-16/other; the index stores UTF-8
    // byte paths, so fall back to the lossy UTF-8 form there.
    // This allocates-free path is not available; callers that need owned bytes
    // should not use this on non-Unix. Kept for API symmetry.
    path.to_str().unwrap_or("").as_bytes()
}

/// Saturating conversion of a byte size to the record's `u32` field.
fn size_to_u32(size: u64) -> u32 {
    size.min(u32::MAX as u64) as u32
}

/// Clamp a Unix-seconds timestamp to the record's `u32` field.
fn mtime_to_u32(mtime: i64) -> u32 {
    mtime.clamp(0, u32::MAX as i64) as u32
}

/// The exclusive end of each directory's descendant range, derived from the
/// parent links. `ends[i]` is the index after the last record in `i`'s subtree
/// (only meaningful for directories). This is robust to records that are not
/// sorted by path, unlike the candidate index's incremental stack (E).
fn subtree_ends(records: &[FileRecord]) -> Vec<u32> {
    let mut ends = vec![0u32; records.len()];
    for (i, rec) in records.iter().enumerate() {
        let end = (i + 1) as u32;
        let mut p = rec.parent;
        // Bound the walk by the record count: a valid chain visits each record
        // at most once, so a longer walk means a corrupt parent cycle. Breaking
        // there leaves the affected ranges incomplete instead of hanging.
        let mut steps = 0usize;
        while p != u32::MAX && steps < records.len() {
            let pi = p as usize;
            if ends[pi] < end {
                ends[pi] = end;
            }
            p = records[pi].parent;
            steps += 1;
        }
    }
    ends
}

/// The parent path bytes of `path`, or `None` for the filesystem root. Mirrors
/// [`std::path::Path::parent`] for the absolute paths the scanner produces.
fn parent_bytes(path: &[u8]) -> Option<&[u8]> {
    // Ignore a trailing separator (except for the root "/").
    let trimmed = if path.len() > 1 && path.ends_with(b"/") {
        &path[..path.len() - 1]
    } else {
        path
    };
    if trimmed.len() <= 1 {
        return None;
    }
    let pos = trimmed.iter().rposition(|&b| b == b'/')?;
    Some(&trimmed[..pos.max(1)])
}

/// The basename bytes of `path`: the bytes after the last `/`.
fn basename_of(path: &[u8]) -> &[u8] {
    let start = path.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1);
    &path[start..]
}

/// Whether a record's stored bytes are its full path (directories and
/// parentless records) rather than a basename (files with a parent).
fn stores_full_path(rec: &FileRecord) -> bool {
    rec.is_dir() || rec.parent == u32::MAX
}

/// The stored bytes of a record: the full path for directories and parentless
/// records, the basename for files with a parent.
fn stored_bytes<'a>(rec: &FileRecord, paths: &'a [u8]) -> &'a [u8] {
    stored_bytes_checked(rec, paths).unwrap_or(&[])
}

/// A range-checked form of [`stored_bytes`].
///
/// The evicted fast path borrows records directly from the mmap without
/// re-validating them (issue 55). If the file is corrupted after the eviction
/// check, `path_off`/`path_len` can be out of range; an empty slice is the
/// sentinel callers use to drop that record instead of panicking the indexing
/// thread.
fn stored_bytes_checked<'a>(rec: &FileRecord, paths: &'a [u8]) -> Option<&'a [u8]> {
    let end = (rec.path_off as usize).checked_add(rec.path_len as usize)?;
    paths.get(rec.path_off as usize..end)
}

/// Write a record's full path into `out`. Returns `false` (leaving `out`
/// untouched) when the record references an out-of-range parent or path range.
pub(crate) fn write_full_path_bytes(
    rec: &FileRecord,
    records: &[FileRecord],
    paths: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    if stores_full_path(rec) {
        let Some(path) = stored_bytes_checked(rec, paths) else {
            return false;
        };
        out.extend_from_slice(path);
    } else {
        let Some(parent) = records.get(rec.parent as usize) else {
            return false;
        };
        let (Some(p), Some(name)) = (
            stored_bytes_checked(parent, paths),
            stored_bytes_checked(rec, paths),
        ) else {
            return false;
        };
        out.extend_from_slice(p);
        // The filesystem root "/" already ends with a separator.
        if !p.ends_with(b"/") {
            out.push(b'/');
        }
        out.extend_from_slice(name);
    }
    true
}

/// Whether `rec`'s full path equals `key` byte-for-byte.
fn record_path_eq(rec: &FileRecord, records: &[FileRecord], paths: &[u8], key: &[u8]) -> bool {
    let mut buf = Vec::new();
    write_full_path_bytes(rec, records, paths, &mut buf) && buf == key
}

/// Whether `rec`'s lossy-decoded full path equals `key`.
#[allow(dead_code)]
fn record_path_eq_lossy(rec: &FileRecord, records: &[FileRecord], paths: &[u8], key: &str) -> bool {
    let mut buf = String::new();
    write_full_path_lossy(rec, records, paths, &mut buf) && buf == key
}

/// Write a record's lossy-decoded full path into `out`. Returns `false` when the
/// record's parent or path range is corrupt.
#[allow(dead_code)]
fn write_full_path_lossy(
    rec: &FileRecord,
    records: &[FileRecord],
    paths: &[u8],
    out: &mut String,
) -> bool {
    if stores_full_path(rec) {
        let Some(path) = stored_bytes_checked(rec, paths) else {
            return false;
        };
        out.push_str(&String::from_utf8_lossy(path));
    } else {
        let Some(parent) = records.get(rec.parent as usize) else {
            return false;
        };
        let (Some(p), Some(name)) = (
            stored_bytes_checked(parent, paths),
            stored_bytes_checked(rec, paths),
        ) else {
            return false;
        };
        out.push_str(&String::from_utf8_lossy(p));
        if !p.ends_with(b"/") {
            out.push('/');
        }
        out.push_str(&String::from_utf8_lossy(name));
    }
    true
}

/// The basename bytes of a record, derived from its stored bytes.
///
/// Storage-agnostic: reads only `rec` and `paths`, so both the owned [`Index`]
/// and the borrowed [`IndexImage`] can use it.
fn name_bytes<'a>(rec: &FileRecord, paths: &'a [u8]) -> &'a [u8] {
    if stores_full_path(rec) {
        let path = stored_bytes(rec, paths);
        let start = path.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1);
        &path[start..]
    } else {
        stored_bytes(rec, paths)
    }
}

/// Score one record against the query using the original-case path, or `None`
/// if it does not match.
///
/// This is the storage-agnostic matcher: it reads only `records` and `paths`,
/// so both the owned [`Index`] and the borrowed [`IndexImage`] can use it. A
/// file's full path is reconstructed from its parent link and basename.
fn match_record_original(
    records: &[FileRecord],
    paths: &[u8],
    rec: &FileRecord,
    q: &Query,
) -> Option<u64> {
    if rec.is_deleted() {
        return None;
    }
    let mut first_pos = u32::MAX;
    let path_len = if stores_full_path(rec) {
        let path = stored_bytes(rec, paths);
        for term in q.terms() {
            let pos = term.find(path)?;
            first_pos = first_pos.min(pos as u32);
        }
        rec.path_len as u32
    } else {
        // Checked like the neighbors (write_full_path_bytes, collect_under_path):
        // the owned index and the snapshot loader both guarantee a valid
        // parent, but this free function takes arbitrary records — a future
        // caller with unvalidated data must get None, not a panic.
        let parent = records.get(rec.parent as usize)?;
        let parent_path = stored_bytes(parent, paths);
        let name = stored_bytes(rec, paths);
        let sep: &[u8] = if parent_path.ends_with(b"/") {
            b""
        } else {
            b"/"
        };
        for term in q.terms() {
            let pos = term.find_in_file_path(parent_path, name, sep)?;
            first_pos = first_pos.min(pos as u32);
        }
        parent.path_len as u32 + sep.len() as u32 + rec.path_len as u32
    };
    let name = name_bytes(rec, paths);
    let name_match = q.terms().iter().all(|t| t.find(name).is_some());
    Some(
        Rank {
            name_match,
            first_pos,
            path_len,
            depth: rec.depth as u16,
            mtime: rec.mtime as i64,
        }
        .key(),
    )
}

/// A full linear scan over `records` using the original-case matcher.
///
/// This is the storage-agnostic scan core: the owned [`Index`] (with the
/// candidate index disabled) and the borrowed [`IndexImage`] both delegate to
/// it. Returns the total match count and the top-`want` collector.
fn scan_image(records: &[FileRecord], paths: &[u8], q: &Query, want: usize) -> (usize, TopN) {
    let mut top = TopN::new(want);
    let mut total = 0usize;
    for (i, rec) in records.iter().enumerate() {
        if let Some(key) = match_record_original(records, paths, rec, q) {
            total += 1;
            top.push(i as u32, key);
        }
    }
    (total, top)
}

/// Parallel variant of [`scan_image`].
fn scan_image_parallel(
    records: &[FileRecord],
    paths: &[u8],
    q: &Query,
    want: usize,
) -> (usize, TopN) {
    records
        .par_chunks(PARALLEL_CHUNK)
        .enumerate()
        .fold(
            || (0usize, TopN::new(want)),
            |(count, mut top), (chunk_i, chunk)| {
                let base = chunk_i * PARALLEL_CHUNK;
                let mut count = count;
                for (j, rec) in chunk.iter().enumerate() {
                    let i = (base + j) as u32;
                    if let Some(key) = match_record_original(records, paths, rec, q) {
                        top.push(i, key);
                        count += 1;
                    }
                }
                (count, top)
            },
        )
        .reduce(
            || (0usize, TopN::new(want)),
            |(c1, mut t1), (c2, t2)| {
                t1.merge(t2);
                (c1 + c2, t1)
            },
        )
}

/// Run a query against a raw record/path arena, without a candidate index.
///
/// This is the storage-agnostic search entry point used by the snapshot
/// [`IndexImage`](crate::snapshot::IndexImage): it parses the query, runs the
/// linear scan (parallel above the threshold), and materializes the page of
/// hits. Results are identical to the owned [`Index`] with the candidate index
/// disabled.
pub(crate) fn search_image(
    records: &[FileRecord],
    paths: &[u8],
    query: &str,
    limit: usize,
    offset: usize,
) -> SearchOutcome {
    let q = Query::parse(query);
    if q.is_empty() || limit == 0 {
        return SearchOutcome::default();
    }
    let want = result_window(limit, offset);
    let (total, top) = if records.len() >= PARALLEL_THRESHOLD {
        scan_image_parallel(records, paths, &q, want)
    } else {
        scan_image(records, paths, &q, want)
    };
    let hits = top
        .into_sorted()
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|i| hit_image(records, paths, i))
        .collect();
    SearchOutcome { hits, total }
}

/// Materialize a hit from a raw record/path arena.
fn hit_image(records: &[FileRecord], paths: &[u8], idx: u32) -> Hit {
    let rec = &records[idx as usize];
    let mut buf: Vec<u8> = Vec::new();
    write_full_path_bytes(rec, records, paths, &mut buf);
    Hit {
        path: String::from_utf8_lossy(&buf).into_owned(),
        name: String::from_utf8_lossy(name_bytes(rec, paths)).into_owned(),
        size: rec.size as u64,
        mtime: rec.mtime as i64,
        is_dir: rec.is_dir(),
    }
}

/// A full linear scan over `records`, skipping the indices in `skip`.
///
/// Used to merge a [`DeltaIndex`]'s removals into a base-image scan: a removed
/// base record is neither matched nor counted, and neither is a base record
/// whose full path is `shadowed` by a live delta insert (issue 190 — the
/// delta-insert-without-remove shape `apply_delta` defends).
fn scan_image_filtered(
    records: &[FileRecord],
    paths: &[u8],
    q: &Query,
    want: usize,
    skip: &HashSet<u32>,
    shadowed: &HashSet<Box<[u8]>>,
) -> (usize, TopN) {
    let mut top = TopN::new(want);
    let mut total = 0usize;
    let mut path_buf: Vec<u8> = Vec::new();
    for (i, rec) in records.iter().enumerate() {
        if skip.contains(&(i as u32)) {
            continue;
        }
        if let Some(key) = match_record_original(records, paths, rec, q) {
            if !shadowed.is_empty() {
                path_buf.clear();
                if write_full_path_bytes(rec, records, paths, &mut path_buf)
                    && shadowed.contains(path_buf.as_slice())
                {
                    continue;
                }
            }
            total += 1;
            top.push(i as u32, key);
        }
    }
    (total, top)
}

/// Parallel variant of [`scan_image_filtered`].
fn scan_image_filtered_parallel(
    records: &[FileRecord],
    paths: &[u8],
    q: &Query,
    want: usize,
    skip: &HashSet<u32>,
    shadowed: &HashSet<Box<[u8]>>,
) -> (usize, TopN) {
    records
        .par_chunks(PARALLEL_CHUNK)
        .enumerate()
        .fold(
            || (0usize, TopN::new(want)),
            |(count, mut top), (chunk_i, chunk)| {
                let base = chunk_i * PARALLEL_CHUNK;
                let mut count = count;
                let mut path_buf: Vec<u8> = Vec::new();
                for (j, rec) in chunk.iter().enumerate() {
                    let i = (base + j) as u32;
                    if skip.contains(&i) {
                        continue;
                    }
                    if let Some(key) = match_record_original(records, paths, rec, q) {
                        if !shadowed.is_empty() {
                            path_buf.clear();
                            if write_full_path_bytes(rec, records, paths, &mut path_buf)
                                && shadowed.contains(path_buf.as_slice())
                            {
                                continue;
                            }
                        }
                        top.push(i, key);
                        count += 1;
                    }
                }
                (count, top)
            },
        )
        .reduce(
            || (0usize, TopN::new(want)),
            |(c1, mut t1), (c2, t2)| {
                t1.merge(t2);
                (c1 + c2, t1)
            },
        )
}

/// Search a base image merged with a [`DeltaIndex`] overlay.
///
/// The base image is scanned (skipping removed records AND base records
/// shadowed by a live delta insert at the same full path), the delta's inserts
/// are scanned, and the two top-N sets are merged. Delta indices are shifted
/// into the base's index space so a single collector can rank them together.
///
/// The shadowing matters because a delta insert does not necessarily carry an
/// explicit remove of the base record it replaces: [`Index::apply_delta`]
/// defends the missing-remove shape by tombstoning whatever `find_bytes` turns
/// up at the insert's path, so the merged owned index serves that path ONCE.
/// A search that only skipped `delta.removes()` would serve the same path
/// twice — once from the base, once from the delta (issue 190).
pub fn search_image_with_delta(
    records: &[FileRecord],
    paths: &[u8],
    delta: &DeltaIndex,
    query: &str,
    limit: usize,
    offset: usize,
) -> SearchOutcome {
    if delta.is_empty() {
        return search_image(records, paths, query, limit, offset);
    }
    let q = Query::parse(query);
    if q.is_empty() || limit == 0 {
        return SearchOutcome::default();
    }
    let want = result_window(limit, offset);
    let base_len = records.len() as u32;

    // Full paths of the delta's LIVE inserts. A delta record is parentless and
    // stores the full path (see DeltaIndex::insert), so its stored bytes are
    // the same key form `write_full_path_bytes` produces for the base — the
    // equivalence `apply_delta`'s find-by-path fallback already relies on.
    let inserted_paths: HashSet<Box<[u8]>> = delta
        .records()
        .iter()
        .filter(|rec| !rec.is_deleted())
        .map(|rec| Box::from(stored_bytes(rec, delta.paths())))
        .collect();

    let (base_total, base_top) = if records.len() >= PARALLEL_THRESHOLD {
        scan_image_filtered_parallel(records, paths, &q, want, delta.removes(), &inserted_paths)
    } else {
        scan_image_filtered(records, paths, &q, want, delta.removes(), &inserted_paths)
    };
    let (delta_total, delta_top) = scan_image(delta.records(), delta.paths(), &q, want);

    let mut top = base_top;
    top.merge(delta_top.shift(base_len));

    let total = base_total + delta_total;
    let hits = top
        .into_sorted()
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|i| {
            if i < base_len {
                hit_image(records, paths, i)
            } else {
                hit_image(delta.records(), delta.paths(), i - base_len)
            }
        })
        .collect();
    SearchOutcome { hits, total }
}

/// The maximum number of memoized query results (F7).
const QUERY_CACHE_CAPACITY: usize = 64;

/// A bounded, insertion-ordered memoization cache for repeated queries (F7).
///
/// Typing a query one character at a time re-issues every prefix, and a UI that
/// re-renders re-issues the same query; both hit this cache. It is cleared on
/// **any** index mutation, so a cached result can never outlive the records it
/// was computed from.
#[derive(Debug, Default)]
struct QueryCache {
    entries: HashMap<(String, usize, usize), SearchOutcome>,
    order: VecDeque<(String, usize, usize)>,
    /// The index generation these entries were computed from. A mismatch means
    /// the index was mutated and the entries are stale.
    generation: u64,
}

impl QueryCache {
    fn get(&self, key: &(String, usize, usize)) -> Option<SearchOutcome> {
        self.entries.get(key).cloned()
    }

    fn put(&mut self, key: (String, usize, usize), value: SearchOutcome) {
        if self.entries.contains_key(&key) {
            return;
        }
        if self.entries.len() >= QUERY_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

/// The in-memory index.
#[derive(Debug)]
pub struct Index {
    records: Vec<FileRecord>,
    paths: Vec<u8>,
    roots: Vec<Root>,
    by_path: PathIndex,
    /// Parent -> child links, so a directory subtree can be removed or renamed
    /// without walking every record. Kept in sync with the record vector.
    subtree: SubtreeIndex,
    live: usize,
    /// Derived candidate-narrowing index (trigram postings, lowercased path
    /// arena, and token table). Rebuilt on compaction and snapshot load; kept
    /// current on insert and rename.
    candidate: CandidateIndex,
    /// Whether the candidate index is built and consulted (F10). When false,
    /// search falls back to a linear scan over the reconstructed paths and the
    /// candidate index is not built, reclaiming its memory.
    candidate_enabled: bool,
    /// Whether repeated queries are served from the memoization cache (F7). The
    /// benchmark disables it to measure the cold path.
    query_cache: bool,
    /// Memoized query results (F7). Interior mutability so `search` can populate
    /// it through `&self`.
    cache: Mutex<QueryCache>,
    /// Bumped on every mutation. A cache entry is valid only while this matches
    /// the generation it was computed at, so invalidation is a single atomic
    /// store rather than a lock-and-clear on the hot insert path.
    cache_generation: AtomicU64,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            paths: Vec::new(),
            roots: Vec::new(),
            by_path: PathIndex::default(),
            subtree: SubtreeIndex::default(),
            live: 0,
            candidate: CandidateIndex::new(),
            candidate_enabled: true,
            query_cache: true,
            cache: Mutex::new(QueryCache::default()),
            cache_generation: AtomicU64::new(0),
        }
    }
}

impl Clone for Index {
    /// Clone the index data but **not** the query cache: a clone is a distinct
    /// index, so a cached result computed from the original must not be reused.
    fn clone(&self) -> Self {
        Self {
            records: self.records.clone(),
            paths: self.paths.clone(),
            roots: self.roots.clone(),
            by_path: self.by_path.clone(),
            subtree: self.subtree.clone(),
            live: self.live,
            candidate: self.candidate.clone(),
            candidate_enabled: self.candidate_enabled,
            query_cache: self.query_cache,
            cache: Mutex::new(QueryCache::default()),
            cache_generation: AtomicU64::new(0),
        }
    }
}

/// A per-component breakdown of the index's memory, for diagnostics.
#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryBreakdown {
    /// Live record count.
    pub records_len: usize,
    /// Record vector capacity.
    pub records_cap: usize,
    /// Path arena bytes used.
    pub paths_len: usize,
    /// Path arena capacity.
    pub paths_cap: usize,
    /// Path map entries.
    pub map_len: usize,
    /// Path map estimated bytes.
    pub map_cap_bytes: usize,
    /// Candidate-index estimated bytes (trigram postings, lowercased arena, and
    /// token table).
    pub candidate_bytes: u64,
    /// Candidate-index resident (capacity) bytes, including reclaimable slack
    /// (rc7).
    pub candidate_capacity_bytes: u64,
    /// Per-component breakdown of the candidate index (F11).
    pub candidate: CandidateMemory,
}

impl Index {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable the derived candidate index (F10). Disabling it drops
    /// the candidate index (reclaiming its memory) and makes search fall back to
    /// a linear scan over the reconstructed paths; enabling it rebuilds the
    /// index from the current records.
    pub fn set_candidate_enabled(&mut self, enabled: bool) {
        if self.candidate_enabled == enabled {
            return;
        }
        self.candidate_enabled = enabled;
        if enabled {
            self.rebuild_candidate();
        } else {
            self.candidate = CandidateIndex::new();
        }
        self.invalidate_cache();
    }

    /// Whether the candidate index is enabled (F10).
    pub fn candidate_enabled(&self) -> bool {
        self.candidate_enabled
    }

    /// Enable or disable the query-result memoization cache (F7). The benchmark
    /// disables it to measure the cold path.
    pub fn set_query_cache(&mut self, enabled: bool) {
        self.query_cache = enabled;
        self.invalidate_cache();
    }

    /// Whether the query-result cache is enabled (F7).
    pub fn query_cache(&self) -> bool {
        self.query_cache
    }

    /// The number of live (non-deleted) records.
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    pub fn roots(&self) -> &[Root] {
        &self.roots
    }

    /// Keep only the roots whose path is in `keep`.
    pub(crate) fn retain_roots(&mut self, keep: &HashSet<PathBuf>) {
        self.roots.retain(|r| keep.contains(&r.path));
        self.invalidate_cache();
    }

    /// The raw records, for snapshot serialization.
    pub(crate) fn records(&self) -> &[FileRecord] {
        &self.records
    }

    /// An estimate of the resident heap memory held by the index, in bytes.
    ///
    /// Counts the **used** bytes of the record vector, the path arena, and the
    /// path map. A `Vec`'s spare capacity is not resident, so this tracks RSS
    /// more closely than a capacity-based figure; the full breakdown (including
    /// capacity) is available from [`Index::memory_breakdown`]. Used for
    /// `GetStatus`.
    pub fn memory_bytes(&self) -> u64 {
        let records = self.records.len() * std::mem::size_of::<FileRecord>();
        let arenas = self.paths.len();
        let map =
            self.by_path.len() * (std::mem::size_of::<u32>() + std::mem::size_of::<u32>() + 1);
        (records + arenas + map) as u64
            + self.candidate.memory_bytes()
            + self.subtree.memory_bytes()
    }

    /// An estimate of the **resident** (capacity) heap memory held by the index,
    /// including the reclaimable slack that [`Index::memory_bytes`] omits. This
    /// is what RSS pays for; the gap to `memory_bytes` is the slack that
    /// [`Index::shrink`] releases (rc7).
    pub fn capacity_bytes(&self) -> u64 {
        let records = self.records.capacity() * std::mem::size_of::<FileRecord>();
        let arenas = self.paths.capacity();
        let map = self.by_path.capacity_bytes();
        (records + arenas + map) as u64
            + self.candidate.capacity_bytes()
            + self.subtree.capacity_bytes()
    }

    /// A per-component breakdown of the index's memory, for diagnostics.
    pub fn memory_breakdown(&self) -> MemoryBreakdown {
        MemoryBreakdown {
            records_len: self.records.len(),
            records_cap: self.records.capacity(),
            paths_len: self.paths.len(),
            paths_cap: self.paths.capacity(),
            map_len: self.by_path.len(),
            map_cap_bytes: self.by_path.capacity_bytes(),
            candidate_bytes: self.candidate.memory_bytes(),
            candidate_capacity_bytes: self.candidate.capacity_bytes(),
            candidate: self.candidate.memory_breakdown(),
        }
    }

    /// The number of tombstoned records: dead records still occupying the
    /// append-only arenas. Derived from `live`, which every mutation keeps
    /// current, so this is O(1).
    pub fn tombstones(&self) -> usize {
        self.records.len().saturating_sub(self.live)
    }

    /// Compact once tombstones are both numerous and at least half of the
    /// records.
    ///
    /// The arenas are append-only, so a create/remove cycle leaves a dead record
    /// and its path bytes behind. [`Index::compact`] is otherwise only reached on
    /// snapshot encode and after NTFS indexing, so with snapshots disabled
    /// (`snapshot_interval = 0` / `no_snapshot`) a long-running daemon under
    /// sustained churn would grow without bound — the same retention bug the
    /// evicted-index delta had. Compacting at the halfway point bounds retained
    /// records at roughly twice the live set, and the amortized cost is O(1) per
    /// tombstone. A no-op below the threshold, so it is cheap on the hot path.
    pub fn compact_if_needed(&mut self) {
        let tombstones = self.tombstones();
        if tombstones < COMPACT_MIN_TOMBSTONES {
            return;
        }
        if tombstones * 2 < self.records.len() {
            return;
        }
        self.compact();
    }

    /// Rebuild the arenas and record vector, dropping tombstones and reclaiming
    /// their bytes. Record indices change, so `parent` links and the path map are
    /// remapped. A no-op when there are no tombstones.
    pub fn compact(&mut self) {
        if !self.records.iter().any(|r| r.is_deleted()) {
            return;
        }
        self.invalidate_cache();

        // Compute the whole remap table before rewriting any record: a live
        // record may link to a parent with a greater index (a file moved into a
        // directory created after it), and that parent's new index is not known
        // until every tombstone before it has been counted.
        let mut remap = vec![u32::MAX; self.records.len()];
        let mut live = 0u32;
        for (i, rec) in self.records.iter().enumerate() {
            if !rec.is_deleted() {
                remap[i] = live;
                live += 1;
            }
        }

        let mut records = Vec::with_capacity(self.live);
        let mut paths = Vec::with_capacity(self.paths.len());
        let mut full: Vec<u8> = Vec::new();

        for rec in self.records.iter() {
            if rec.is_deleted() {
                continue;
            }

            let parent = if rec.parent == u32::MAX {
                u32::MAX
            } else {
                remap[rec.parent as usize]
            };
            // A live child can outlive its parent record: a delta fold replaces
            // (tombstones) a directory while its descendants stay live. Remapping
            // that parent to the sentinel makes the record parentless, so it must
            // store its full path; keeping the basename would make
            // `stores_full_path` reinterpret it as the whole path.
            let stored: &[u8] = if parent == u32::MAX && rec.parent != u32::MAX {
                full.clear();
                write_full_path_bytes(rec, &self.records, &self.paths, &mut full);
                &full
            } else {
                stored_bytes(rec, &self.paths)
            };
            let path_off = paths.len() as u32;
            let path_len = stored.len().min(u16::MAX as usize) as u16;
            paths.extend_from_slice(stored);

            records.push(FileRecord {
                size: rec.size,
                mtime: rec.mtime,
                parent,
                path_off,
                path_len,
                depth: rec.depth,
                flags: rec.flags,
            });
        }

        self.records = records;
        self.paths = paths;
        self.subtree = SubtreeIndex::build(&self.records);
        self.by_path.clear();
        let mut buf: Vec<u8> = Vec::new();
        for (i, rec) in self.records.iter().enumerate() {
            buf.clear();
            write_full_path_bytes(rec, &self.records, &self.paths, &mut buf);
            self.by_path
                .insert_bytes(&buf, i as u32, &self.records, &self.paths);
        }
        // Record indices changed, so the derived candidate index must be rebuilt
        // from scratch; this also reclaims the stale postings and tokens left by
        // removed and renamed records.
        self.rebuild_candidate();
        // The arena was pre-sized to its pre-compaction length, which still
        // includes the tombstones just dropped; release the excess capacity.
        self.records.shrink_to_fit();
        self.paths.shrink_to_fit();
        self.by_path.shrink_to_fit();
        self.subtree.shrink_to_fit();
    }

    /// Rebuild the candidate index from the current records, dropping stale
    /// postings and tokens. Used after compaction and snapshot load.
    fn rebuild_candidate(&mut self) {
        if !self.candidate_enabled {
            self.candidate = CandidateIndex::new();
            return;
        }
        let mut candidate = CandidateIndex::new();
        let mut buf: Vec<u8> = Vec::new();
        for (i, rec) in self.records.iter().enumerate() {
            if rec.is_deleted() {
                continue;
            }
            buf.clear();
            write_full_path_bytes(rec, &self.records, &self.paths, &mut buf);
            buf.make_ascii_lowercase();
            candidate.insert_append(i as u32, &buf, rec.is_dir(), rec.parent);
        }
        candidate.finish_bulk();
        candidate.set_subtree_end(subtree_ends(&self.records));
        self.candidate = candidate;
    }

    /// Release excess capacity in the record vector, path arena, and path map.
    ///
    /// Unlike [`Index::compact`], this does not require tombstones: it reclaims
    /// the doubling slack left by a fresh scan or a snapshot load. Call it once
    /// the index has settled (after the initial scan or a warm start).
    pub fn shrink(&mut self) {
        self.invalidate_cache();
        self.records.shrink_to_fit();
        self.paths.shrink_to_fit();
        self.by_path.shrink_to_fit();
        self.subtree.shrink_to_fit();
        // Merge any pending tokens before releasing capacity, so the token table
        // is fully sorted and the pending buffer does not hold a second copy.
        self.candidate.finish_bulk();
        self.candidate.shrink();
    }

    /// Reclaim the doubling slack in the record and path vectors, but only when
    /// it is large enough to be worth the reallocation (rc6 RSS spike). Returns
    /// whether a shrink happened, so the caller can trim the allocator.
    ///
    /// A `Vec` that grew past a power of two keeps 2x capacity until something
    /// calls `shrink_to_fit`; the live-update and rescan paths never did, so a
    /// long-running daemon held tens of MB of spare capacity (measured: the
    /// record and path vectors at exactly 2x their length on a 1.4 M index).
    ///
    /// This deliberately shrinks **only** the two big vectors, not the path map
    /// or the candidate index: a `Vec::shrink_to_fit` is a memcpy, whereas a
    /// `HashMap::shrink_to_fit` rehashes every entry, so this is cheap enough to
    /// run under the write lock on the live-update path. The path map and
    /// candidate slack are reclaimed by the full [`Index::shrink`] on a rescan
    /// or at startup. A no-op when the spare capacity is small, so a small
    /// inotify batch does not trigger a reallocation on every event.
    pub fn shrink_if_slack(&mut self) -> bool {
        let records_slack = self.records.capacity().saturating_sub(self.records.len());
        let paths_slack = self.paths.capacity().saturating_sub(self.paths.len());
        // Reclaim only when the capacity is at least double the used size (slack
        // >= used). A looser 25% threshold oscillates with appends: a `Vec` that
        // was just shrunk to `len` doubles its capacity on the next push, which
        // immediately satisfies a quarter-slack test again, so every following
        // batch would `shrink_to_fit` a multi-hundred-MB arena under the write
        // lock. Requiring slack >= len means a vec that is growing in use is
        // never shrink-churned; only genuine overshoot (a settled scan or a
        // shrink in length) is reclaimed, which still covers the 2x-capacity
        // case the rc6 RSS work targeted.
        let records_used = self.records.len().max(1);
        let paths_used = self.paths.len().max(1);
        let mut shrank = false;
        if records_slack >= records_used || paths_slack >= paths_used {
            self.invalidate_cache();
            self.records.shrink_to_fit();
            self.paths.shrink_to_fit();
            shrank = true;
        }
        // rc7: also reclaim the candidate index's `Vec` arenas. A `Vec` shrink is
        // a memcpy, so it is cheap enough for the live-update path; the candidate
        // `HashMap`s (the delta overlay and the stop-list) are left to the full
        // `shrink`, which rehashes.
        if self.candidate.shrink_arenas_if_slack() {
            self.invalidate_cache();
            shrank = true;
        }
        shrank
    }

    /// The path arena, for snapshot serialization.
    pub(crate) fn paths(&self) -> &[u8] {
        &self.paths
    }

    /// Rebuild an index from raw parts, reconstructing the derived path map and
    /// live count. Used by the snapshot loader.
    pub(crate) fn from_parts(records: Vec<FileRecord>, paths: Vec<u8>, roots: Vec<Root>) -> Self {
        let mut by_path = PathIndex::with_capacity(records.len());
        let mut candidate = CandidateIndex::new();
        let mut live = 0usize;
        let mut buf: Vec<u8> = Vec::new();
        for (i, rec) in records.iter().enumerate() {
            if rec.is_deleted() {
                continue;
            }
            live += 1;
            buf.clear();
            write_full_path_bytes(rec, &records, &paths, &mut buf);
            by_path.insert_bytes(&buf, i as u32, &records, &paths);
            buf.make_ascii_lowercase();
            candidate.insert_append(i as u32, &buf, rec.is_dir(), rec.parent);
        }
        candidate.finish_bulk();
        candidate.set_subtree_end(subtree_ends(&records));
        let subtree = SubtreeIndex::build(&records);
        Self {
            records,
            paths,
            roots,
            by_path,
            subtree,
            live,
            candidate,
            candidate_enabled: true,
            query_cache: true,
            cache: Mutex::new(QueryCache::default()),
            cache_generation: AtomicU64::new(0),
        }
    }

    /// Preallocate the record vector, path arena, path map, and candidate index
    /// for a bulk insert of `records` records totalling `path_bytes` of path
    /// bytes (F5). A no-op hint: correctness does not depend on it.
    pub fn reserve(&mut self, records: usize, path_bytes: usize) {
        self.records.reserve(records);
        self.paths.reserve(path_bytes);
        self.by_path.reserve(records);
        self.subtree.reserve(records);
        if self.candidate_enabled {
            self.candidate.reserve(records, path_bytes);
        }
    }

    /// Insert many records at once, reusing scratch buffers and avoiding the
    /// per-entry `String` allocations of [`Index::insert_with_flags`] (F5).
    ///
    /// `entries` must be sorted by path so a parent precedes its children (the
    /// scanner's walk buffer already is). Entries whose path is already indexed
    /// are skipped. Returns the number of records inserted.
    pub fn insert_batch<'a, I>(&mut self, entries: I) -> usize
    where
        I: IntoIterator<Item = BatchEntry<'a>>,
    {
        let mut inserted = 0usize;
        let mut lower: Vec<u8> = Vec::new();
        for e in entries {
            if self.find_bytes(e.path).is_some() {
                continue;
            }
            let parent = parent_bytes(e.path)
                .and_then(|p| self.find_bytes(p))
                .unwrap_or(u32::MAX);
            let depth = e
                .path
                .iter()
                .filter(|&&b| b == b'/')
                .count()
                .min(u8::MAX as usize) as u8;

            // Directories (and parentless records) store their full path; files
            // with a parent store only their basename.
            let stored: &[u8] = if e.is_dir || parent == u32::MAX {
                e.path
            } else {
                let start = e.path.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1);
                &e.path[start..]
            };

            let path_off = self.paths.len() as u32;
            self.paths.extend_from_slice(stored);
            let path_len = stored.len().min(u16::MAX as usize) as u16;

            let mut flags = 0u8;
            if e.is_dir {
                flags |= FLAG_DIR;
            }
            if e.is_symlink {
                flags |= FLAG_SYMLINK;
            }

            let idx = self.records.len() as u32;
            self.records.push(FileRecord {
                size: size_to_u32(e.size),
                mtime: mtime_to_u32(e.mtime),
                parent,
                path_off,
                path_len,
                depth,
                flags,
            });
            self.subtree.push(idx, parent);
            self.by_path
                .insert_bytes(e.path, idx, &self.records, &self.paths);

            // Index the full path, ASCII-lowercased, reusing one buffer.
            if self.candidate_enabled {
                lower.clear();
                lower.extend_from_slice(e.path);
                lower.make_ascii_lowercase();
                // Records are appended in increasing index order, so the posting
                // lists can be pushed to instead of binary-searched.
                self.candidate.insert_append(idx, &lower, e.is_dir, parent);
            }
            self.live += 1;
            inserted += 1;
        }
        if inserted > 0 {
            // Recompute subtree ranges from the parent links rather than trusting
            // the incremental stack. A scan inserts every root before any walk
            // entry, so the stack would close each root but the last long before
            // its own descendants are appended (issue #30).
            if self.candidate_enabled {
                self.candidate.set_subtree_end(subtree_ends(&self.records));
            }
            self.invalidate_cache();
        }
        inserted
    }

    /// Apply a [`DeltaIndex`] overlay to the index: tombstone the removed base
    /// records and insert the delta's records.
    ///
    /// Used when folding a delta into a new snapshot. The delta's inserts store
    /// full paths, so each is re-inserted through the normal path (which
    /// re-derives its parent link from the current index). A delta insert that
    /// updates a path already in the base tombstones the old record first, so
    /// the fold does not leave a duplicate. If that path was a directory, its
    /// live children move onto the replacement record rather than stay linked
    /// to the tombstone.
    pub fn apply_delta(&mut self, delta: &DeltaIndex) {
        let mut buf: Vec<u8> = Vec::new();
        // Remember which record each removal displaced. A later insert at the
        // same path (a directory metadata update) must adopt its live children.
        let mut removed: HashMap<Vec<u8>, u32> = HashMap::new();
        for &idx in delta.removes() {
            let i = idx as usize;
            if i < self.records.len() && !self.records[i].is_deleted() {
                buf.clear();
                write_full_path_bytes(&self.records[i], &self.records, &self.paths, &mut buf);
                self.map_remove(&buf);
                self.records[i].flags |= FLAG_DELETED;
                self.live -= 1;
                // Only a path the delta also re-inserts needs its old record
                // kept for child adoption; retaining every removed path would
                // double the memory a large subtree deletion already streams.
                let reinserted = delta
                    .index
                    .get(buf.as_slice())
                    .and_then(|&i| delta.records().get(i as usize))
                    .is_some_and(|rec| !rec.is_deleted());
                if reinserted {
                    removed.insert(buf.clone(), idx);
                }
            }
        }
        for rec in delta.records() {
            // A path created and then removed before the fold is tombstoned by
            // `DeltaIndex::remove_path`; re-inserting it here would resurrect a
            // path that no longer exists, because `insert_with_flags_bytes`
            // rebuilds the flags and drops the tombstone.
            if rec.is_deleted() {
                continue;
            }
            let bytes = stored_bytes(rec, delta.paths());
            let old = removed
                .get(bytes)
                .copied()
                .or_else(|| self.find_bytes(bytes));
            if let Some(existing) = old {
                let e = existing as usize;
                if !self.records[e].is_deleted() {
                    self.map_remove(bytes);
                    self.records[e].flags |= FLAG_DELETED;
                    self.live -= 1;
                }
            }
            let new_idx = self.insert_with_flags_bytes(
                bytes,
                rec.is_dir(),
                rec.is_symlink(),
                rec.size as u64,
                rec.mtime as i64,
            );
            if rec.is_dir() {
                if let Some(old) = old {
                    if self.records[old as usize].is_dir() {
                        self.subtree.adopt_children(&mut self.records, old, new_idx);
                    }
                }
            }
        }
        self.invalidate_cache();
    }

    /// The record index for a path given as raw bytes, if present.
    pub(crate) fn find_bytes(&self, key: &[u8]) -> Option<u32> {
        self.by_path.get(key, &self.records, &self.paths)
    }

    /// Invalidate every memoized query result. Called on any mutation (F7); a
    /// single atomic increment, so it does not slow the insert path.
    fn invalidate_cache(&self) {
        self.cache_generation.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// Iterate over live (non-deleted) records as `(record index, record)`.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &FileRecord)> {
        self.records
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.is_deleted())
            .map(|(i, r)| (i as u32, r))
    }

    /// Insert a root directory record and register the mount point.
    ///
    /// Idempotent: re-adding a root must not create a duplicate record, and the
    /// recorded filesystem kind is refreshed if it changed (e.g. a device was
    /// reformatted between runs).
    pub fn add_root(&mut self, path: &Path, fs_kind: FsKind) -> u32 {
        let idx = match self.find(path) {
            Some(idx) => idx,
            None => self.insert(path, true, 0, 0),
        };
        match self.roots.iter_mut().find(|r| r.path.as_path() == path) {
            Some(root) => root.fs_kind = fs_kind,
            None => self.roots.push(Root {
                path: path.to_path_buf(),
                fs_kind,
            }),
        }
        self.invalidate_cache();
        idx
    }

    /// Remove a root and its subtree from the index. Returns whether anything
    /// was removed.
    ///
    /// Used when a volume is unmounted: its records must stop being served and
    /// the root must no longer be reported by [`Index::roots`].
    pub fn remove_root(&mut self, path: &Path) -> bool {
        let had_root = self.roots.iter().any(|r| r.path.as_path() == path);
        self.roots.retain(|r| r.path.as_path() != path);
        let removed = self.remove(path);
        self.invalidate_cache();
        had_root || removed
    }

    /// Insert a file or directory record. Returns its record index.
    pub fn insert(&mut self, path: &Path, is_dir: bool, size: u64, mtime: i64) -> u32 {
        self.insert_with_flags(path, is_dir, false, size, mtime)
    }

    /// Insert a record with an explicit symlink flag.
    pub fn insert_with_flags(
        &mut self,
        path: &Path,
        is_dir: bool,
        is_symlink: bool,
        size: u64,
        mtime: i64,
    ) -> u32 {
        self.insert_with_flags_bytes(path_as_bytes(path), is_dir, is_symlink, size, mtime)
    }

    /// Insert a record from a byte path, preserving non-UTF-8 bytes.
    fn insert_with_flags_bytes(
        &mut self,
        path: &[u8],
        is_dir: bool,
        is_symlink: bool,
        size: u64,
        mtime: i64,
    ) -> u32 {
        let parent = parent_bytes(path)
            .and_then(|p| self.find_bytes(p))
            .unwrap_or(u32::MAX);
        let depth = path
            .iter()
            .filter(|&&b| b == b'/')
            .count()
            .min(u8::MAX as usize) as u8;

        // Directories (and parentless records) store their full path; files with
        // a parent store only their basename, so the parent's path is not
        // duplicated in every child.
        let stored: &[u8] = if is_dir || parent == u32::MAX {
            path
        } else {
            let start = path.iter().rposition(|&b| b == b'/').map_or(0, |p| p + 1);
            &path[start..]
        };

        let path_off = self.paths.len() as u32;
        self.paths.extend_from_slice(stored);
        let path_len = stored.len().min(u16::MAX as usize) as u16;

        let mut flags = 0u8;
        if is_dir {
            flags |= FLAG_DIR;
        }
        if is_symlink {
            flags |= FLAG_SYMLINK;
        }

        let idx = self.records.len() as u32;
        self.records.push(FileRecord {
            size: size_to_u32(size),
            mtime: mtime_to_u32(mtime),
            parent,
            path_off,
            path_len,
            depth,
            flags,
        });
        self.subtree.push(idx, parent);
        self.map_insert(path, idx);
        // Index the full path (not the stored basename) so a term can match the
        // parent components too. The candidate index stores it ASCII-lowercased.
        if self.candidate_enabled {
            let mut lower = path.to_vec();
            lower.make_ascii_lowercase();
            self.candidate.insert(idx, &lower, is_dir, parent);
        }
        self.live += 1;
        self.invalidate_cache();
        idx
    }

    /// The record index for `path`, if present.
    pub fn find(&self, path: &Path) -> Option<u32> {
        self.find_bytes(path_as_bytes(path))
    }

    /// Record `key` -> `idx` in the path index.
    fn map_insert(&mut self, key: impl AsRef<[u8]>, idx: u32) {
        self.by_path.insert(key, idx, &self.records, &self.paths);
    }

    /// Remove `key` from the path index.
    fn map_remove(&mut self, key: impl AsRef<[u8]>) {
        self.by_path.remove(key, &self.records, &self.paths);
    }

    /// Update the size and mtime of an existing record. Returns whether the
    /// record existed.
    pub fn update_metadata(&mut self, path: &Path, size: u64, mtime: i64) -> bool {
        let Some(idx) = self.find_bytes(path_as_bytes(path)) else {
            return false;
        };
        let rec = &mut self.records[idx as usize];
        rec.size = size_to_u32(size);
        rec.mtime = mtime_to_u32(mtime);
        self.invalidate_cache();
        true
    }

    pub fn record(&self, idx: u32) -> &FileRecord {
        &self.records[idx as usize]
    }

    /// The basename of a record, derived from its full path.
    pub fn name(&self, idx: u32) -> Cow<'_, str> {
        let rec = &self.records[idx as usize];
        String::from_utf8_lossy(name_bytes(rec, &self.paths))
    }

    /// The full path of a record.
    ///
    /// Borrowed for directories and parentless records; reconstructed (and thus
    /// owned) for files, whose stored bytes are only the basename.
    pub fn path(&self, idx: u32) -> Cow<'_, str> {
        let rec = &self.records[idx as usize];
        if stores_full_path(rec) {
            String::from_utf8_lossy(stored_bytes(rec, &self.paths))
        } else {
            let mut s = String::new();
            self.write_path(idx, &mut s);
            Cow::Owned(s)
        }
    }

    /// Write the raw byte form of a record's full path into `out`, reusing its
    /// capacity.
    ///
    /// Unlike [`Index::write_path`] this preserves non-UTF-8 components, so the
    /// result can be turned back into a `Path` that byte-matches the stored
    /// record (needed for `find`/`remove`).
    pub(crate) fn write_path_bytes(&self, idx: u32, out: &mut Vec<u8>) {
        write_full_path_bytes(&self.records[idx as usize], &self.records, &self.paths, out);
    }

    /// Write the full path of a record into `out`, reusing its capacity.
    pub fn write_path(&self, idx: u32, out: &mut String) {
        let rec = &self.records[idx as usize];
        if stores_full_path(rec) {
            out.push_str(&String::from_utf8_lossy(stored_bytes(rec, &self.paths)));
        } else {
            // Checked like the other parent walks (match_record_original,
            // collect_under_path): a corrupt parent reference truncates the
            // path instead of panicking.
            let Some(parent) = self.records.get(rec.parent as usize) else {
                return;
            };
            let p = String::from_utf8_lossy(stored_bytes(parent, &self.paths));
            out.push_str(&p);
            // The filesystem root "/" already ends with a separator.
            if !p.ends_with('/') {
                out.push('/');
            }
            out.push_str(&String::from_utf8_lossy(stored_bytes(rec, &self.paths)));
        }
    }

    /// Remove `path` and its subtree. Returns whether anything was removed.
    ///
    /// Records are tombstoned rather than physically removed, so the arenas stay
    /// append-only and record indices remain stable.
    pub fn remove(&mut self, path: &Path) -> bool {
        self.remove_inner(path).0
    }

    /// Implementation of [`Index::remove`]. Returns the change flag and the
    /// number of records visited, so tests can assert that an exact file
    /// removal does not scan the whole index.
    fn remove_inner(&mut self, path: &Path) -> (bool, usize) {
        let key_bytes = path_as_bytes(path);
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

        let exact = self.find_bytes(key_bytes);
        if let Some(idx) = exact {
            let rec = &self.records[idx as usize];
            if !rec.is_deleted() && !rec.is_dir() {
                // A file has no descendants, so the path map resolves the
                // entire removal in O(1) instead of scanning every record.
                self.records[idx as usize].flags |= FLAG_DELETED;
                self.map_remove(key_bytes);
                self.live -= 1;
                self.invalidate_cache();
                return (true, 1);
            }
            if !rec.is_deleted() && rec.is_dir() {
                // A directory's descendants are reachable through the
                // parent -> child links, so only that subtree is visited
                // instead of every record in the index.
                let mut candidates: Vec<u32> = Vec::new();
                self.subtree.collect_under_path(
                    &self.records,
                    &self.paths,
                    Some(idx),
                    key_bytes,
                    &prefix_bytes,
                    &mut candidates,
                );
                let mut to_delete: Vec<u32> = Vec::new();
                let mut buf: Vec<u8> = Vec::new();
                let mut visited = 0usize;
                for &i in &candidates {
                    visited += 1;
                    if self.records[i as usize].is_deleted() {
                        continue;
                    }
                    buf.clear();
                    write_full_path_bytes(
                        &self.records[i as usize],
                        &self.records,
                        &self.paths,
                        &mut buf,
                    );
                    if buf.as_slice() == key_bytes || buf.starts_with(&prefix_bytes) {
                        to_delete.push(i);
                    }
                }
                if !to_delete.is_empty() {
                    for &i in &to_delete {
                        self.records[i as usize].flags |= FLAG_DELETED;
                        buf.clear();
                        write_full_path_bytes(
                            &self.records[i as usize],
                            &self.records,
                            &self.paths,
                            &mut buf,
                        );
                        self.map_remove(&buf);
                    }
                    self.live -= to_delete.len();
                    self.invalidate_cache();
                    return (true, visited);
                }
            }
        }
        // A directory whose record was already tombstoned, or a path whose own
        // record is missing (e.g. a test or a partial scan), may still have
        // indexed children. Resolve them from the directory's stored subtree
        // when the record exists, otherwise from the parentless roots and
        // orphans, instead of scanning every record in the index.
        let mut candidates: Vec<u32> = Vec::new();
        self.subtree.collect_under_path(
            &self.records,
            &self.paths,
            exact,
            key_bytes,
            &prefix_bytes,
            &mut candidates,
        );
        let mut to_delete: Vec<u32> = Vec::new();
        let mut buf: Vec<u8> = Vec::new();
        let mut visited = 0usize;
        for &i in &candidates {
            visited += 1;
            if self.records[i as usize].is_deleted() {
                continue;
            }
            buf.clear();
            write_full_path_bytes(
                &self.records[i as usize],
                &self.records,
                &self.paths,
                &mut buf,
            );
            if buf.as_slice() == key_bytes || buf.starts_with(&prefix_bytes) {
                to_delete.push(i);
            }
        }
        if to_delete.is_empty() {
            return (false, visited);
        }

        for &i in &to_delete {
            self.records[i as usize].flags |= FLAG_DELETED;
            buf.clear();
            write_full_path_bytes(
                &self.records[i as usize],
                &self.records,
                &self.paths,
                &mut buf,
            );
            self.map_remove(&buf);
        }
        self.live -= to_delete.len();
        self.invalidate_cache();
        (true, visited)
    }

    /// Rename or move `old` to `new`, updating the record and its subtree.
    /// Returns whether anything was renamed.
    pub fn rename(&mut self, old: &Path, new: &Path) -> bool {
        // Reject a rename onto itself or into its own subtree. Renaming `/a` to
        // `/a/b/a` would make `/a` a child of `/a/b` while `/a/b` remains a
        // child of `/a`, forming a parent cycle that the subtree walks never
        // terminate on. Moving to an ancestor (`/a/b` -> `/a`) is legal.
        if new.starts_with(old) {
            return false;
        }
        let old_bytes = path_as_bytes(old);
        let new_bytes = path_as_bytes(new);
        let old_prefix_bytes: Vec<u8> = if old_bytes.ends_with(b"/") {
            old_bytes.to_vec()
        } else {
            let mut p = Vec::with_capacity(old_bytes.len() + 1);
            p.extend_from_slice(old_bytes);
            p.push(b'/');
            p
        };
        let new_prefix_bytes: Vec<u8> = if new_bytes.ends_with(b"/") {
            new_bytes.to_vec()
        } else {
            let mut p = Vec::with_capacity(new_bytes.len() + 1);
            p.extend_from_slice(new_bytes);
            p.push(b'/');
            p
        };

        // The renamed record itself, if it is indexed (a directory may be
        // renamed before its own record exists).
        let exact = self.find_bytes(old_bytes);

        let mut buf: Vec<u8> = Vec::new();
        // Capture each affected record's *old* full path now, before any record is
        // rewritten. Reconstructing it inside the mutation loop would observe the
        // already-updated ancestor paths and compute the wrong suffix. A file
        // rename resolves through the path map; a directory (or a missing exact
        // record) resolves through its stored subtree or the parentless roots.
        let affected: Vec<(u32, Vec<u8>)> = match exact {
            Some(i)
                if !self.records[i as usize].is_deleted() && !self.records[i as usize].is_dir() =>
            {
                vec![(i, old_bytes.to_vec())]
            }
            Some(i) if !self.records[i as usize].is_deleted() => {
                // A directory's descendants are reachable through the
                // parent -> child links, so only that subtree is visited.
                let mut candidates: Vec<u32> = Vec::new();
                self.subtree.collect_under_path(
                    &self.records,
                    &self.paths,
                    Some(i),
                    old_bytes,
                    &old_prefix_bytes,
                    &mut candidates,
                );
                let mut affected = Vec::new();
                for &j in &candidates {
                    if self.records[j as usize].is_deleted() {
                        continue;
                    }
                    buf.clear();
                    write_full_path_bytes(
                        &self.records[j as usize],
                        &self.records,
                        &self.paths,
                        &mut buf,
                    );
                    if buf.as_slice() == old_bytes || buf.starts_with(&old_prefix_bytes) {
                        affected.push((j, buf.clone()));
                    }
                }
                affected
            }
            _ => {
                // No usable exact record: descendants can still be parentless
                // orphans (or linked under an already-tombstoned directory), so
                // resolve them from the stored subtree or the parentless roots
                // instead of scanning every record.
                let mut candidates: Vec<u32> = Vec::new();
                self.subtree.collect_under_path(
                    &self.records,
                    &self.paths,
                    exact,
                    old_bytes,
                    &old_prefix_bytes,
                    &mut candidates,
                );
                let mut affected = Vec::new();
                for &j in &candidates {
                    if self.records[j as usize].is_deleted() {
                        continue;
                    }
                    buf.clear();
                    write_full_path_bytes(
                        &self.records[j as usize],
                        &self.records,
                        &self.paths,
                        &mut buf,
                    );
                    if buf.as_slice() == old_bytes || buf.starts_with(&old_prefix_bytes) {
                        affected.push((j, buf.clone()));
                    }
                }
                affected
            }
        };
        if affected.is_empty() {
            return false;
        }

        let new_parent = new
            .parent()
            .and_then(|p| self.find_bytes(path_as_bytes(p)))
            .unwrap_or(u32::MAX);

        for (i, old_path) in affected {
            let rec = self.records[i as usize];
            let new_path: Vec<u8> = if old_path.as_slice() == old_bytes {
                new_bytes.to_vec()
            } else {
                let suffix = &old_path[old_prefix_bytes.len()..];
                let mut np = Vec::with_capacity(new_prefix_bytes.len() + suffix.len());
                np.extend_from_slice(&new_prefix_bytes);
                np.extend_from_slice(suffix);
                np
            };

            let is_exact = exact == Some(i);

            self.map_remove(&old_path);
            // If the destination already exists (rename over an existing file
            // or empty directory), tombstone the displaced record so it does
            // not linger as a duplicate. When it is a directory, its
            // descendants are stale once the path is reused, so tombstone the
            // whole subtree like `remove` does; otherwise the children remain
            // searchable ghosts until the next rescan (issue 159).
            let existing = self.find_bytes(&new_path);
            if let Some(existing) = existing {
                if existing != i && !self.records[existing as usize].is_deleted() {
                    if self.records[existing as usize].is_dir() {
                        let mut prefix = Vec::with_capacity(new_path.len() + 1);
                        prefix.extend_from_slice(&new_path);
                        prefix.push(b'/');
                        let mut descendants: Vec<u32> = Vec::new();
                        self.subtree.collect_under_path(
                            &self.records,
                            &self.paths,
                            Some(existing),
                            &new_path,
                            &prefix,
                            &mut descendants,
                        );
                        let mut buf: Vec<u8> = Vec::new();
                        for &d in &descendants {
                            // `collect_subtree` includes the root; the
                            // displaced record itself is tombstoned below.
                            if d == existing || self.records[d as usize].is_deleted() {
                                continue;
                            }
                            buf.clear();
                            write_full_path_bytes(
                                &self.records[d as usize],
                                &self.records,
                                &self.paths,
                                &mut buf,
                            );
                            if buf == new_path || buf.starts_with(&prefix) {
                                self.records[d as usize].flags |= FLAG_DELETED;
                                self.map_remove(&buf);
                                self.live -= 1;
                            }
                        }
                    }
                    self.records[existing as usize].flags |= FLAG_DELETED;
                    self.live -= 1;
                }
            }

            // The storage form depends on the record's *post-rename* parent, not
            // its old one: a file moved into or out of the indexed tree switches
            // between a full path and a basename. Using the old form would leave
            // the arena bytes misinterpreted by `stores_full_path`.
            let record_parent = if is_exact { new_parent } else { rec.parent };
            let full_path = rec.is_dir() || record_parent == u32::MAX;
            let stored_new: &[u8] = if full_path {
                &new_path
            } else {
                basename_of(&new_path)
            };
            // The arena is append-only, so appending is safe. Rewrite when the
            // storage form changed (the same bytes now mean something different)
            // or when the bytes themselves changed (a file's basename, or a
            // directory's full path).
            let form_changed = stores_full_path(&rec) != full_path;
            let bytes_changed = stored_bytes(&rec, &self.paths) != stored_new;
            if form_changed || bytes_changed {
                let path_off = self.paths.len() as u32;
                self.paths.extend_from_slice(stored_new);
                let path_len = stored_new.len().min(u16::MAX as usize) as u16;
                let rec = &mut self.records[i as usize];
                rec.path_off = path_off;
                rec.path_len = path_len;
            }
            // Depth is derived from the full new path for every affected record,
            // including files whose basename did not change but whose ancestors
            // moved to a different depth.
            let depth = new_path
                .iter()
                .filter(|&&b| b == b'/')
                .count()
                .min(u8::MAX as usize) as u8;
            self.records[i as usize].depth = depth;
            if is_exact {
                self.records[i as usize].parent = new_parent;
                if rec.parent != new_parent {
                    // Keep the child list in sync. The old parent's link is
                    // removed before the record is linked under the new parent.
                    self.subtree.detach(i, rec.parent);
                    self.subtree.attach(i, new_parent);
                }
            }
            // Insert the new key only after the record's bytes, parent, and depth
            // are consistent, so the path map never observes a half-applied rename.
            self.map_insert(&new_path, i);

            // The candidate index stores the full path, which changed for every
            // affected record (including files, whose basename is unchanged but
            // whose parent path moved). Append the new lowercased path; the old
            // postings are filtered out at match time and reclaimed on compaction.
            if self.candidate_enabled {
                let mut lower = new_path.clone();
                lower.make_ascii_lowercase();
                let parent = self.records[i as usize].parent;
                self.candidate.insert(i, &lower, rec.is_dir(), parent);
            }
        }
        self.invalidate_cache();
        true
    }

    /// Search the index, returning the ranked page `[offset, offset + limit)`
    /// and the total number of matches.
    ///
    /// An empty query matches nothing. Repeated queries are served from a small
    /// memoization cache (F7) that is invalidated by any index mutation.
    pub fn search(&self, query: &str, limit: usize, offset: usize) -> SearchOutcome {
        // F7: the benchmark disables the cache to measure the cold path.
        if !self.query_cache {
            return self.search_uncached(query, limit, offset).0;
        }
        let key = (query.to_string(), limit, offset);
        let generation = self.cache_generation.load(AtomicOrdering::Relaxed);
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.generation != generation {
                cache.clear();
                cache.generation = generation;
            }
            if let Some(hit) = cache.get(&key) {
                return hit;
            }
        }
        let (outcome, _) = self.search_uncached(query, limit, offset);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        // Only memoize if the index was not mutated while we searched.
        if cache.generation == generation {
            cache.put(key, outcome.clone());
        }
        outcome
    }

    /// Like [`Index::search`], but also returns a [`SearchTiming`] breakdown of
    /// where the time went. Used by the profiling example and the daemon's
    /// opt-in query profiler. Bypasses the memoization cache so the timing is
    /// always a real measurement.
    pub fn search_profiled(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> (SearchOutcome, SearchTiming) {
        self.search_uncached(query, limit, offset)
    }

    /// The uncached search implementation.
    fn search_uncached(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> (SearchOutcome, SearchTiming) {
        let started = Instant::now();

        let parse_started = Instant::now();
        let q = Query::parse(query);
        let parse = parse_started.elapsed();

        if q.is_empty() || limit == 0 {
            return (
                SearchOutcome::default(),
                SearchTiming {
                    parse,
                    total: started.elapsed(),
                    scanned: self.records.len(),
                    ..SearchTiming::default()
                },
            );
        }

        let want = result_window(limit, offset);

        let scan_started = Instant::now();
        // Narrow the scan to a candidate set when the query allows it. The
        // candidate set is always a superset of the matches, so verifying each
        // candidate with `match_record` yields the same results as a full scan.
        let candidates = if self.candidate_enabled {
            self.candidate.candidates(&q)
        } else {
            None
        };
        let (total, top, scanned, parallel) = match candidates {
            Some(cands) => {
                let parallel = cands.len() >= PARALLEL_THRESHOLD;
                let (total, top) = if parallel {
                    self.scan_candidates_parallel(&q, &cands, want)
                } else {
                    self.scan_candidates(&q, &cands, want)
                };
                (total, top, cands.len(), parallel)
            }
            None => {
                let parallel = self.records.len() >= PARALLEL_THRESHOLD;
                let (total, top) = if parallel {
                    self.scan_parallel(&q, want)
                } else {
                    self.scan_sequential(&q, want)
                };
                (total, top, self.records.len(), parallel)
            }
        };
        let scan = scan_started.elapsed();

        let sort_started = Instant::now();
        let sorted = top.into_sorted();
        let sort = sort_started.elapsed();

        let materialize_started = Instant::now();
        let hits = sorted
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|i| self.hit(i))
            .collect();
        let materialize = materialize_started.elapsed();

        (
            SearchOutcome { hits, total },
            SearchTiming {
                parse,
                scan,
                sort,
                materialize,
                total: started.elapsed(),
                scanned,
                matched: total,
                parallel,
            },
        )
    }

    /// Score one record against the query, or `None` if it does not match.
    ///
    /// Matching runs over the candidate index's contiguous, ASCII-lowercased
    /// path arena (F2), so the hot loop touches far less memory than chasing the
    /// record vector and the parent link. The result is identical to matching
    /// the original-case path: ASCII-lowercasing is byte-preserving, and a
    /// non-ASCII term falls back to the Unicode-aware comparison.
    fn match_record(&self, idx: u32, rec: &FileRecord, q: &Query) -> Option<u64> {
        if rec.is_deleted() {
            return None;
        }
        // F10: with the candidate index disabled there is no lowercased arena,
        // so match the reconstructed path via the parent/name split.
        if !self.candidate_enabled {
            return self.match_record_original(rec, q);
        }
        // A (deduped lowercased arena): a directory stores its full lowercased
        // path; a file stores only its basename and references its parent, so
        // the full path is matched as parent + "/" + basename.
        let (first_pos, path_len, name_match) = if stores_full_path(rec) {
            let path = self.candidate.lower_stored(idx);
            let name = self.candidate.lower_name(idx);
            let mut first_pos = u32::MAX;
            for term in q.terms() {
                let pos = term.find_lower(path)?;
                first_pos = first_pos.min(pos as u32);
            }
            let name_match = q.terms().iter().all(|t| t.find_lower(name).is_some());
            (first_pos, path.len() as u32, name_match)
        } else {
            let parent = self.candidate.lower_parent(idx);
            let name = self.candidate.lower_stored(idx);
            let sep: &[u8] = if parent.ends_with(b"/") { b"" } else { b"/" };
            let mut first_pos = u32::MAX;
            let mut name_match = true;
            for term in q.terms() {
                let (pos, nm) = term.find_in_file_path_lower(parent, name, sep)?;
                first_pos = first_pos.min(pos as u32);
                if !nm {
                    name_match = false;
                }
            }
            (
                first_pos,
                (parent.len() + sep.len() + name.len()) as u32,
                name_match,
            )
        };
        // Return the packed sort key directly, so the scan does not build and
        // copy a `Rank` struct per record (J).
        Some(
            Rank {
                name_match,
                first_pos,
                path_len,
                depth: rec.depth as u16,
                mtime: rec.mtime as i64,
            }
            .key(),
        )
    }

    /// Full linear scan for a query the candidate index cannot narrow (a term
    /// shorter than three bytes).
    ///
    /// With the candidate index enabled, match through the contiguous,
    /// deduplicated, ASCII-lowercased candidate arena ([`Index::match_record`])
    /// rather than the storage-agnostic [`match_record_original`]. The latter
    /// reconstructs each path from its parent record and the original-case path
    /// arena, which is a cache miss per record and regressed the full scan ~1.7x
    /// when rc7 shared it with the evicted image. Matching the lowercased arena
    /// is byte-equivalent for ASCII and restores the pre-rc7 owned scan speed.
    /// With the candidate index disabled (F10) there is no lowercased arena, so
    /// fall back to the storage-agnostic original-case scan.
    fn scan_sequential(&self, q: &Query, want: usize) -> (usize, TopN) {
        if !self.candidate_enabled {
            return scan_image(&self.records, &self.paths, q, want);
        }
        let mut top = TopN::new(want);
        let mut total = 0usize;
        for (i, rec) in self.records.iter().enumerate() {
            if let Some(key) = self.match_record(i as u32, rec, q) {
                total += 1;
                top.push(i as u32, key);
            }
        }
        (total, top)
    }

    /// Parallel variant of [`Index::scan_sequential`].
    fn scan_parallel(&self, q: &Query, want: usize) -> (usize, TopN) {
        if !self.candidate_enabled {
            return scan_image_parallel(&self.records, &self.paths, q, want);
        }
        self.records
            .par_chunks(PARALLEL_CHUNK)
            .enumerate()
            .fold(
                || (0usize, TopN::new(want)),
                |(count, mut top), (chunk_i, chunk)| {
                    let base = chunk_i * PARALLEL_CHUNK;
                    let mut count = count;
                    for (j, rec) in chunk.iter().enumerate() {
                        let i = (base + j) as u32;
                        if let Some(key) = self.match_record(i, rec, q) {
                            top.push(i, key);
                            count += 1;
                        }
                    }
                    (count, top)
                },
            )
            .reduce(
                || (0usize, TopN::new(want)),
                |(c1, mut t1), (c2, t2)| {
                    t1.merge(t2);
                    (c1 + c2, t1)
                },
            )
    }

    /// Scan only the candidate records, verifying each with the exact matcher.
    fn scan_candidates(&self, q: &Query, cands: &[u32], want: usize) -> (usize, TopN) {
        let mut top = TopN::new(want);
        let mut total = 0usize;
        for &i in cands {
            if let Some(key) = self.match_record(i, &self.records[i as usize], q) {
                total += 1;
                top.push(i, key);
            }
        }
        (total, top)
    }

    /// Parallel variant of [`Index::scan_candidates`].
    fn scan_candidates_parallel(&self, q: &Query, cands: &[u32], want: usize) -> (usize, TopN) {
        cands
            .par_chunks(PARALLEL_CHUNK)
            .fold(
                || (0usize, TopN::new(want)),
                |(count, mut top), chunk| {
                    let mut count = count;
                    for &i in chunk {
                        if let Some(key) = self.match_record(i, &self.records[i as usize], q) {
                            top.push(i, key);
                            count += 1;
                        }
                    }
                    (count, top)
                },
            )
            .reduce(
                || (0usize, TopN::new(want)),
                |(c1, mut t1), (c2, t2)| {
                    t1.merge(t2);
                    (c1 + c2, t1)
                },
            )
    }

    fn hit(&self, idx: u32) -> Hit {
        let rec = &self.records[idx as usize];
        Hit {
            path: self.path(idx).into_owned(),
            name: self.name(idx).to_string(),
            size: rec.size as u64,
            mtime: rec.mtime as i64,
            is_dir: rec.is_dir(),
        }
    }

    /// The pre-M23 matcher: matches the original-case path via the parent/name
    /// split. Used as the test-only reference for the candidate index (F1) and
    /// the lowercased arena (F2), and as the production fallback when the
    /// candidate index is disabled (F10). Delegates to the storage-agnostic
    /// [`match_record_original`] free function.
    fn match_record_original(&self, rec: &FileRecord, q: &Query) -> Option<u64> {
        match_record_original(&self.records, &self.paths, rec, q)
    }

    /// A full linear scan using the pre-M23 matcher, for equivalence tests.
    #[cfg(test)]
    fn search_linear(&self, query: &str, limit: usize, offset: usize) -> SearchOutcome {
        let q = Query::parse(query);
        if q.is_empty() || limit == 0 {
            return SearchOutcome::default();
        }
        let want = result_window(limit, offset);
        let mut top = TopN::new(want);
        let mut total = 0usize;
        for (i, rec) in self.records.iter().enumerate() {
            if let Some(rank) = self.match_record_original(rec, &q) {
                total += 1;
                top.push(i as u32, rank);
            }
        }
        let hits = top
            .into_sorted()
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|i| self.hit(i))
            .collect();
        SearchOutcome { hits, total }
    }
}

/// A bounded overlay of live updates applied on top of an evicted base image.
///
/// While the base image is evicted, inotify events cannot be applied to it, so
/// they accumulate here. The daemon materializes the owned index by folding
/// the delta in (see `Index::apply_delta`) once eviction/reload hands the
/// base image back; `search_image_with_delta` exists for searching the base
/// and delta WITHOUT folding — serving the merged view directly
/// ([`search_image_with_delta`]). When the delta grows past a threshold the
/// daemon folds it into a new snapshot and evicts again.
///
/// Inserts store their **full path** as a parentless record, so the delta's
/// records can be scanned by the same storage-agnostic core as the base image.
/// A rename is a remove plus an insert.
#[derive(Debug, Default, Clone)]
pub struct DeltaIndex {
    records: Vec<FileRecord>,
    paths: Vec<u8>,
    removes: HashSet<u32>,
    /// Full path -> index into `records`, so a repeated insert of the same path
    /// replaces the earlier one instead of appending a duplicate. Sorted so a
    /// subtree removal can range-scan `path/` without walking every pending
    /// entry (issue #79).
    index: BTreeMap<Vec<u8>, u32>,
    /// Number of `records` entries tombstoned by [`DeltaIndex::remove_path`].
    /// Tracked so `len`/`is_empty` stay O(1) and a delta that holds only dead
    /// inserts is treated as empty: it is not scanned, and it does not count
    /// toward the delta-fold threshold.
    tombstones: usize,
}

/// Compact the delta once it holds this many tombstones **and** at least half of
/// its records are dead.
///
/// The arenas are append-only, so a create/remove cycle of an initially absent
/// path leaves a dead record plus its path bytes behind while the logical
/// `len()` returns to zero. Without compaction that retention is unbounded in
/// the number of processed events (only bounded by the fold gate, which consults
/// the *logical* length and therefore never fires). Compacting at the halfway
/// point bounds retained records at roughly twice the live set.
const DELTA_COMPACT_MIN_TOMBSTONES: usize = 32;

impl DeltaIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an insert (or an update) of `path`.
    pub fn insert(&mut self, path: &Path, is_dir: bool, is_symlink: bool, size: u64, mtime: i64) {
        self.insert_bytes(path_as_bytes(path), is_dir, is_symlink, size, mtime);
    }

    /// Record an insert (or an update) from a byte path.
    pub(crate) fn insert_bytes(
        &mut self,
        path: &[u8],
        is_dir: bool,
        is_symlink: bool,
        size: u64,
        mtime: i64,
    ) {
        let mut flags = 0u8;
        if is_dir {
            flags |= FLAG_DIR;
        }
        if is_symlink {
            flags |= FLAG_SYMLINK;
        }
        // Replace an existing insert for the same path in place.
        if let Some(&i) = self.index.get(path) {
            let rec = &mut self.records[i as usize];
            if rec.is_deleted() {
                // Re-inserting a path that was tombstoned makes it live again.
                self.tombstones -= 1;
            }
            rec.size = size_to_u32(size);
            rec.mtime = mtime_to_u32(mtime);
            rec.flags = flags;
            return;
        }
        let path_off = self.paths.len() as u32;
        self.paths.extend_from_slice(path);
        let depth = path
            .iter()
            .filter(|&&b| b == b'/')
            .count()
            .min(u8::MAX as usize) as u8;
        let idx = self.records.len() as u32;
        self.records.push(FileRecord {
            size: size_to_u32(size),
            mtime: mtime_to_u32(mtime),
            parent: u32::MAX,
            path_off,
            path_len: path.len().min(u16::MAX as usize) as u16,
            depth,
            flags,
        });
        self.index.insert(path.to_vec(), idx);
    }

    /// Record the removal of base-image record `idx`.
    pub fn remove(&mut self, idx: u32) {
        self.removes.insert(idx);
    }

    /// Drop a pending insert for `path`, if any. Used when a path created while
    /// evicted is removed again before the delta is folded.
    ///
    /// The record is kept (the arena is append-only) and flagged
    /// [`FLAG_DELETED`]. [`Index::apply_delta`] skips it, and `len`/`is_empty`
    /// do not count it.
    pub fn remove_path(&mut self, path: &Path) {
        self.remove_path_bytes(path_as_bytes(path));
    }

    fn remove_path_bytes(&mut self, key: &[u8]) {
        if let Some(i) = self.index.remove(key) {
            let rec = &mut self.records[i as usize];
            if !rec.is_deleted() {
                rec.flags |= FLAG_DELETED;
                self.tombstones += 1;
            }
        }
        self.compact_if_needed();
    }

    /// Drop pending inserts for `path` and every path beneath it. Used when a
    /// directory is removed or renamed while the base image is evicted, so the
    /// old subtree does not survive alongside its replacement. Returns whether
    /// anything was dropped.
    pub(crate) fn remove_subtree(&mut self, path: &Path) -> bool {
        self.remove_subtree_bytes(path_as_bytes(path))
    }

    fn remove_subtree_bytes(&mut self, key: &[u8]) -> bool {
        let prefix: Vec<u8> = if key.ends_with(b"/") {
            key.to_vec()
        } else {
            let mut p = Vec::with_capacity(key.len() + 1);
            p.extend_from_slice(key);
            p.push(b'/');
            p
        };

        // Range-scan the sorted map instead of filtering every pending entry:
        // all keys under `<key>/` are contiguous, so an unrelated removal costs
        // O(log n) rather than O(delta size) (issue #79).
        let mut doomed: Vec<u32> = Vec::new();
        if let Some(&i) = self.index.get(key) {
            doomed.push(i);
        }
        for (k, &i) in self
            .index
            .range::<[u8], _>((Bound::Included(prefix.as_slice()), Bound::Unbounded))
        {
            if !k.starts_with(prefix.as_slice()) {
                break;
            }
            if k.as_slice() != key {
                doomed.push(i);
            }
        }
        let mut changed = false;
        for i in doomed {
            let rec = self.records[i as usize];
            let start = rec.path_off as usize;
            let end = start + rec.path_len as usize;
            let k = &self.paths[start..end];
            if self.index.remove(k).is_some() {
                changed = true;
            }
            let rec = &mut self.records[i as usize];
            if !rec.is_deleted() {
                rec.flags |= FLAG_DELETED;
                self.tombstones += 1;
            }
        }
        self.compact_if_needed();
        changed
    }

    /// Compact when tombstones are both numerous and at least half the records.
    fn compact_if_needed(&mut self) {
        if self.tombstones < DELTA_COMPACT_MIN_TOMBSTONES {
            return;
        }
        if self.tombstones * 2 < self.records.len() {
            return;
        }
        self.compact();
    }

    /// Rebuild `records`/`paths` keeping only live inserts, and remap the
    /// `index` entries onto the new record positions. `removes` (base-image
    /// indices) and the logical length are unaffected.
    ///
    /// This releases the retained bytes of tombstoned inserts and their path
    /// bytes, so a create/remove cycle that nets zero live changes no longer
    /// grows the delta without bound.
    pub fn compact(&mut self) {
        if self.tombstones == 0 {
            return;
        }
        let mut records = Vec::with_capacity(self.records.len() - self.tombstones);
        let mut paths = Vec::with_capacity(self.paths.len());
        for rec in &self.records {
            if rec.is_deleted() {
                continue;
            }
            let start = rec.path_off as usize;
            let end = start + rec.path_len as usize;
            let new_off = paths.len() as u32;
            paths.extend_from_slice(&self.paths[start..end]);
            records.push(FileRecord {
                path_off: new_off,
                ..*rec
            });
        }
        // Rebuild the lookup map from the surviving records' full paths.
        let mut index = BTreeMap::new();
        for (i, rec) in records.iter().enumerate() {
            let start = rec.path_off as usize;
            let end = start + rec.path_len as usize;
            index.insert(paths[start..end].to_vec(), i as u32);
        }
        self.records = records;
        self.paths = paths;
        self.index = index;
        self.tombstones = 0;
    }

    /// Whether `path` has a pending insert.
    pub fn contains_path(&self, path: &Path) -> bool {
        self.index.contains_key(path_as_bytes(path))
    }

    /// The number of pending changes (live inserts + removes). Tombstoned
    /// inserts are not counted: they no longer describe a live path.
    pub fn len(&self) -> usize {
        self.records.len().saturating_sub(self.tombstones) + self.removes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.len() == self.tombstones && self.removes.is_empty()
    }

    /// Drop every pending change.
    pub fn clear(&mut self) {
        self.records.clear();
        self.paths.clear();
        self.removes.clear();
        self.index.clear();
        self.tombstones = 0;
    }

    /// The inserted records (each storing its full path).
    ///
    /// This includes tombstoned entries; callers that materialize hits must
    /// skip records where [`FileRecord::is_deleted`] is true.
    pub fn records(&self) -> &[FileRecord] {
        &self.records
    }

    /// The path arena for the inserted records.
    pub fn paths(&self) -> &[u8] {
        &self.paths
    }

    /// The base-image record indices that have been removed.
    pub fn removes(&self) -> &HashSet<u32> {
        &self.removes
    }

    /// An estimate of the resident bytes held by the delta.
    pub fn memory_bytes(&self) -> u64 {
        (self.records.len() * std::mem::size_of::<FileRecord>() + self.paths.len()) as u64
    }
}

/// A bounded top-N collector. Keeps the `limit` best-ranked records seen so far
/// in a min-heap keyed by `(Rank, Reverse<record index>)`, so the root is always
/// the worst of the set. The record index is part of the key so that ties are
/// broken deterministically (lower index wins), which keeps result ordering
/// stable across the parallel scan.
struct TopN {
    limit: usize,
    heap: BinaryHeap<Reverse<(u64, Reverse<u32>)>>,
}

impl TopN {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: BinaryHeap::with_capacity(limit.min(4096)),
        }
    }

    fn push(&mut self, idx: u32, key: u64) {
        if self.limit == 0 {
            return;
        }
        // The key is a single `u64` so the heap compares one integer instead of
        // a multi-field struct (J). This is the dominant cost of a broad query,
        // where every record matches and is pushed.
        if self.heap.len() < self.limit {
            self.heap.push(Reverse((key, Reverse(idx))));
            return;
        }
        if let Some(Reverse((worst_key, worst_idx))) = self.heap.peek() {
            if key > *worst_key || (key == *worst_key && idx < worst_idx.0) {
                self.heap.pop();
                self.heap.push(Reverse((key, Reverse(idx))));
            }
        }
    }

    /// Merge another collector's candidates into this one.
    ///
    /// When the union fits within the limit the heaps are simply concatenated
    /// (an O(n) heapify); otherwise the best `limit` of the union are selected
    /// in linear time, which is cheaper than pushing every element of `other`
    /// (F8).
    fn merge(&mut self, other: TopN) {
        if other.heap.is_empty() {
            return;
        }
        if self.heap.is_empty() {
            *self = other;
            return;
        }
        if self.heap.len() + other.heap.len() <= self.limit {
            self.heap.extend(other.heap);
            return;
        }
        let mut all: Vec<Reverse<(u64, Reverse<u32>)>> =
            self.heap.drain().chain(other.heap).collect();
        if all.len() > self.limit {
            // The smallest keys are the best (the heap is a min-heap of
            // `Reverse`), so partition the best `limit` to the front.
            all.select_nth_unstable(self.limit - 1);
            all.truncate(self.limit);
        }
        self.heap = BinaryHeap::from(all);
    }

    /// Consume the collector, returning the record indices best-first.
    fn into_sorted(self) -> Vec<u32> {
        let mut v: Vec<(u64, u32)> = self
            .heap
            .into_iter()
            .map(|Reverse((key, Reverse(idx)))| (key, idx))
            .collect();
        // Best first (larger key); ties broken by ascending record index for
        // determinism.
        v.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        v.into_iter().map(|(_, idx)| idx).collect()
    }

    /// Add `offset` to every record index, so a delta's indices can be merged
    /// into the base image's index space.
    fn shift(mut self, offset: u32) -> TopN {
        self.heap = self
            .heap
            .into_iter()
            .map(|Reverse((key, Reverse(idx)))| Reverse((key, Reverse(idx + offset))))
            .collect();
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx_of(index: &Index, path: &str) -> u32 {
        index.find(Path::new(path)).expect("path not indexed")
    }

    #[test]
    fn file_record_is_compact() {
        // The record packs into 20 bytes: size/mtime (8) + parent/path_off (8) +
        // path_len (2) + depth (1) + flags (1). The basename is derived from the
        // path, so no name offset/length is stored.
        assert_eq!(std::mem::size_of::<FileRecord>(), 20);
    }

    #[test]
    fn corrupt_evicted_records_do_not_panic_path_resolution() {
        // Issue 136: `SectionMap::view` borrows records from the mmap without
        // re-validating them. If those bytes are corrupted after eviction, an
        // event must be dropped, not panic the indexing thread.
        let rec = |parent, path_off, path_len, flags| FileRecord {
            size: 0,
            mtime: 0,
            parent,
            path_off,
            path_len,
            depth: 1,
            flags,
        };
        let records = [
            rec(u32::MAX, 0, 1, FLAG_DIR), // "/"
            rec(99, 0, 1, 0),              // parent out of range
            rec(0, u32::MAX, 9, 0),        // path offset beyond the arena
            rec(0, 64, 9, 0),              // path range beyond the arena
        ];
        let paths = b"/";

        // Building the resident path map skips corrupt records.
        let by_path = PathIndex::build(&records, paths);
        assert!(by_path.get(b"/x", &records, paths).is_none());

        // Subtree collection still finds the valid root but never links a
        // record whose parent is out of range.
        let subtree = SubtreeIndex::build_image(&records);
        let mut descendants = Vec::new();
        subtree.collect_under_path(&records, paths, None, b"/", b"/", &mut descendants);
        assert!(descendants.contains(&0));
        assert!(!descendants.contains(&1));

        // Direct path writes report failure without leaving a partial path.
        for bad in [&records[1], &records[2], &records[3]] {
            let mut buf = Vec::new();
            assert!(!write_full_path_bytes(bad, &records, paths, &mut buf));
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn size_and_mtime_saturate() {
        let mut index = Index::new();
        let big = index.insert(Path::new("/big.bin"), false, u64::MAX, i64::MAX);
        assert_eq!(index.record(big).size, u32::MAX);
        assert_eq!(index.record(big).mtime, u32::MAX);
        // A negative timestamp clamps to zero rather than wrapping.
        let neg = index.insert(Path::new("/neg.bin"), false, 0, -5);
        assert_eq!(index.record(neg).mtime, 0);
    }

    #[test]
    fn shrink_keeps_the_index_intact() {
        let mut index = Index::new();
        for i in 0..1000 {
            index.insert(Path::new(&format!("/home/file-{i}.txt")), false, 1, 0);
        }
        let before = index.memory_bytes();
        index.shrink();
        let after = index.memory_bytes();
        assert!(after <= before, "shrink must not grow the index");
        assert_eq!(index.len(), 1000);
        assert_eq!(index.search("file-500", 10, 0).hits.len(), 1);
    }

    #[test]
    fn insert_stores_name_path_and_metadata() {
        let mut index = Index::new();
        let i = index.insert(Path::new("/home/sam/report.pdf"), false, 1234, 42);
        assert_eq!(index.len(), 1);
        assert_eq!(index.name(i), "report.pdf");
        assert_eq!(index.path(i), "/home/sam/report.pdf");
        assert_eq!(index.record(i).size, 1234);
        assert_eq!(index.record(i).mtime, 42);
        assert!(!index.record(i).is_dir());
    }

    #[test]
    fn insert_links_parent_and_depth() {
        let mut index = Index::new();
        let root = index.add_root(Path::new("/"), FsKind::Other);
        let home = index.insert(Path::new("/home"), true, 0, 0);
        let file = index.insert(Path::new("/home/sam.txt"), false, 1, 0);
        assert_eq!(index.record(home).parent, root);
        assert_eq!(index.record(file).parent, home);
        assert_eq!(index.record(root).depth, 1);
        assert_eq!(index.record(file).depth, 2);
    }

    #[test]
    fn empty_query_matches_nothing() {
        let mut index = Index::new();
        index.insert(Path::new("/a.txt"), false, 1, 0);
        assert!(index.search("", 10, 0).hits.is_empty());
        assert!(index.search("   ", 10, 0).hits.is_empty());
    }

    #[test]
    fn search_is_case_insensitive_and_ands_terms() {
        let mut index = Index::new();
        index.insert(
            Path::new("/home/sam/Documents/report-2024.pdf"),
            false,
            1,
            0,
        );
        index.insert(Path::new("/home/sam/Documents/notes.md"), false, 1, 0);
        index.insert(Path::new("/home/sam/Pictures"), true, 0, 0);

        assert_eq!(index.search("REPORT", 10, 0).hits.len(), 1);
        assert_eq!(index.search("documents report", 10, 0).hits.len(), 1);
        assert_eq!(index.search("documents pictures", 10, 0).hits.len(), 0);
    }

    #[test]
    fn search_ranks_name_matches_over_path_only() {
        let mut index = Index::new();
        index.insert(Path::new("/docs/report/notes.txt"), false, 1, 0);
        index.insert(Path::new("/docs/notes/report.txt"), false, 1, 0);

        let out = index.search("report", 10, 0);
        assert_eq!(out.hits.len(), 2);
        assert_eq!(out.hits[0].name, "report.txt");
    }

    #[test]
    fn search_prefers_shorter_and_shallower_paths() {
        let mut index = Index::new();
        index.insert(Path::new("/deep/deep/deep/report.txt"), false, 1, 0);
        index.insert(Path::new("/a/b/report.txt"), false, 1, 0);
        index.insert(Path::new("/x/report.txt"), false, 1, 0);

        let out = index.search("report", 10, 0);
        let paths: Vec<&str> = out.hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/x/report.txt",
                "/a/b/report.txt",
                "/deep/deep/deep/report.txt"
            ]
        );
    }

    #[test]
    fn search_total_counts_all_matches_and_offset_pages() {
        let mut index = Index::new();
        for i in 0..5 {
            index.insert(Path::new(&format!("/home/report-{i}.txt")), false, 1, 0);
        }
        let first = index.search("report", 2, 0);
        assert_eq!(first.hits.len(), 2);
        assert_eq!(first.total, 5);

        let second = index.search("report", 2, 2);
        assert_eq!(second.hits.len(), 2);
        assert_eq!(second.total, 5);

        let last = index.search("report", 2, 4);
        assert_eq!(last.hits.len(), 1);
        assert_eq!(last.total, 5);

        let past = index.search("report", 2, 99);
        assert!(past.hits.is_empty());
        assert_eq!(past.total, 5);
    }

    #[test]
    fn enormous_offset_returns_an_empty_page_without_unbounding_the_collector() {
        let mut index = Index::new();
        for i in 0..20 {
            index.insert(Path::new(&format!("/home/report-{i}.txt")), false, 1, 0);
        }

        for offset in [MAX_RESULT_WINDOW, MAX_RESULT_WINDOW + 1, usize::MAX] {
            let out = index.search("report", 10, offset);
            assert!(out.hits.is_empty(), "offset {offset} must return no hits");
            assert_eq!(out.total, 20, "offset must not change the total count");
        }
    }

    #[test]
    fn unicode_terms_match_case_insensitively() {
        let mut index = Index::new();
        index.insert(Path::new("/tmp/Ünïcode.txt"), false, 1, 0);
        assert_eq!(index.search("ünïcode", 10, 0).hits.len(), 1);
        assert_eq!(index.search("ÜNÏCODE", 10, 0).hits.len(), 1);
    }

    #[test]
    fn remove_tombstones_the_subtree() {
        let mut index = Index::new();
        index.insert(Path::new("/home/sam/a.txt"), false, 1, 0);
        index.insert(Path::new("/home/sam/sub/b.txt"), false, 1, 0);
        index.insert(Path::new("/home/other.txt"), false, 1, 0);
        assert_eq!(index.len(), 3);

        assert!(index.remove(Path::new("/home/sam")));
        assert_eq!(index.len(), 1);
        assert!(index.find(Path::new("/home/sam/a.txt")).is_none());
        assert!(index.find(Path::new("/home/sam/sub/b.txt")).is_none());
        assert!(index.find(Path::new("/home/other.txt")).is_some());

        // Removed records are not returned by search.
        assert_eq!(index.search("a.txt", 10, 0).hits.len(), 0);
        assert_eq!(index.search("other", 10, 0).hits.len(), 1);
    }

    #[test]
    fn remove_missing_path_is_a_noop() {
        let mut index = Index::new();
        index.insert(Path::new("/a.txt"), false, 1, 0);
        assert!(!index.remove(Path::new("/nope.txt")));
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn removing_one_file_does_not_scan_the_whole_index() {
        let mut index = Index::new();
        for i in 0..10_000 {
            index.insert(Path::new(&format!("/data/file-{i:05}.txt")), false, 1, 0);
        }

        let (changed, visited) = index.remove_inner(Path::new("/data/file-05000.txt"));
        assert!(changed);
        assert_eq!(visited, 1, "an exact file removal must not scan records");
        assert_eq!(index.len(), 9_999);
        assert!(index.find(Path::new("/data/file-05000.txt")).is_none());

        let (changed, _) = index.remove_inner(Path::new("/data/not-indexed.txt"));
        assert!(!changed);
    }

    #[test]
    fn removing_a_missing_path_visits_only_parentless_roots() {
        let mut index = Index::new();
        index.insert(Path::new("/data"), true, 0, 0);
        for i in 0..10_000 {
            index.insert(Path::new(&format!("/data/file-{i:05}.txt")), false, 1, 0);
        }

        let (changed, visited) = index.remove_inner(Path::new("/data/not-indexed.txt"));
        assert!(!changed);
        assert!(
            visited <= 1,
            "a missing-path removal visited {visited} records"
        );
    }

    #[test]
    fn removing_a_directory_visits_only_its_subtree() {
        let mut index = Index::new();
        index.insert(Path::new("/data"), true, 0, 0);
        index.insert(Path::new("/other"), true, 0, 0);
        for i in 0..10_000 {
            index.insert(Path::new(&format!("/other/file-{i:05}.txt")), false, 1, 0);
        }
        // Interleave inserts under /data with unrelated records so a directory
        // subtree cannot be found with a contiguous index range.
        index.insert(Path::new("/data/a.txt"), false, 1, 0);
        index.insert(Path::new("/data/sub"), true, 0, 0);
        index.insert(Path::new("/other/late.txt"), false, 1, 0);
        index.insert(Path::new("/data/sub/b.txt"), false, 1, 0);

        let (changed, visited) = index.remove_inner(Path::new("/data"));
        assert!(changed);
        assert!(
            visited <= 4,
            "a directory removal visited {visited} records"
        );
        assert!(index.find(Path::new("/data/sub/b.txt")).is_none());
        assert!(index.find(Path::new("/other/file-05000.txt")).is_some());
        assert!(index.find(Path::new("/other/late.txt")).is_some());
    }

    #[test]
    fn removing_a_directory_includes_orphaned_descendants() {
        let mut index = Index::new();
        index.insert(Path::new("/home"), true, 0, 0);
        // The intermediate directory is not indexed, so the file has no parent
        // link; the path prefix still places it under /home.
        index.insert(Path::new("/home/sam/a.txt"), false, 1, 0);
        assert!(index.remove(Path::new("/home")));
        assert_eq!(index.len(), 0);
        assert!(index.find(Path::new("/home/sam/a.txt")).is_none());
    }

    #[test]
    fn removing_a_directory_does_not_duplicate_parentless_subtree_records() {
        let mut index = Index::new();
        // Inserting /home/sam before /home leaves it parentless, so its linked
        // child is collected from the parentless scan rather than /home's
        // child links. /home/bob/b.txt is a second, separate parentless
        // orphan under the same prefix.
        index.insert(Path::new("/home/sam"), true, 0, 0);
        index.insert(Path::new("/home"), true, 0, 0);
        index.insert(Path::new("/home/sam/a.txt"), false, 1, 0);
        index.insert(Path::new("/home/bob/b.txt"), false, 1, 0);
        assert_eq!(index.len(), 4);

        assert!(index.remove(Path::new("/home")));
        assert_eq!(index.len(), 0);
        assert!(index.find(Path::new("/home/sam/a.txt")).is_none());
        assert!(index.find(Path::new("/home/bob/b.txt")).is_none());
    }

    #[test]
    fn renaming_a_directory_does_not_affect_interleaved_siblings() {
        let mut index = Index::new();
        index.insert(Path::new("/a"), true, 0, 0);
        index.insert(Path::new("/b"), true, 0, 0);
        index.insert(Path::new("/a/one.txt"), false, 1, 0);
        index.insert(Path::new("/b/two.txt"), false, 1, 0);
        index.insert(Path::new("/a/sub"), true, 0, 0);
        index.insert(Path::new("/b/late.txt"), false, 1, 0);
        index.insert(Path::new("/a/sub/three.txt"), false, 1, 0);

        assert!(index.rename(Path::new("/a"), Path::new("/c")));
        assert!(index.find(Path::new("/c/one.txt")).is_some());
        assert!(index.find(Path::new("/c/sub/three.txt")).is_some());
        assert!(index.find(Path::new("/a/one.txt")).is_none());
        assert!(index.find(Path::new("/b/two.txt")).is_some());
        assert!(index.find(Path::new("/b/late.txt")).is_some());

        // Move a child out and back, then remove the remaining subtree: the
        // moved child must survive even though it was linked under /b.
        assert!(index.rename(Path::new("/c/one.txt"), Path::new("/b/one.txt")));
        assert!(index.rename(Path::new("/b/one.txt"), Path::new("/c/one.txt")));
        assert!(index.rename(Path::new("/c/one.txt"), Path::new("/b/one.txt")));
        assert!(index.remove(Path::new("/c")));
        assert!(index.find(Path::new("/b/one.txt")).is_some());
        assert!(index.find(Path::new("/b/two.txt")).is_some());
        assert!(index.find(Path::new("/c/sub/three.txt")).is_none());
    }

    #[test]
    fn rename_updates_the_record_and_subtree() {
        let mut index = Index::new();
        index.insert(Path::new("/home/sam/a.txt"), false, 1, 0);
        index.insert(Path::new("/home/sam/sub/b.txt"), false, 1, 0);

        assert!(index.rename(Path::new("/home/sam"), Path::new("/home/bob")));
        assert!(index.find(Path::new("/home/sam")).is_none());
        assert!(index.find(Path::new("/home/sam/sub/b.txt")).is_none());

        let a = idx_of(&index, "/home/bob/a.txt");
        assert_eq!(index.name(a), "a.txt");
        let b = idx_of(&index, "/home/bob/sub/b.txt");
        assert_eq!(index.name(b), "b.txt");
        assert_eq!(index.path(b), "/home/bob/sub/b.txt");

        // Search sees the new paths, not the old ones.
        assert_eq!(index.search("bob", 10, 0).hits.len(), 2);
        assert_eq!(index.search("sam", 10, 0).hits.len(), 0);
    }

    #[test]
    fn rename_missing_path_is_a_noop() {
        let mut index = Index::new();
        index.insert(Path::new("/a.txt"), false, 1, 0);
        assert!(!index.rename(Path::new("/nope.txt"), Path::new("/x.txt")));
    }

    #[test]
    fn rename_into_own_descendant_is_rejected_and_leaves_index_usable() {
        let mut index = Index::new();
        index.insert(Path::new("/a"), true, 0, 0);
        index.insert(Path::new("/a/b"), true, 0, 0);
        index.insert(Path::new("/a/b/c.txt"), false, 1, 0);

        let a = idx_of(&index, "/a");
        let b = idx_of(&index, "/a/b");

        // Moving `/a` below `/a/b` would make `/a` its own ancestor and leave
        // `subtree_ends` walking `0 -> 1 -> 0` forever.
        assert!(!index.rename(Path::new("/a"), Path::new("/a/b/a")));
        // A rename onto the same path must also be rejected.
        assert!(!index.rename(Path::new("/a"), Path::new("/a")));
        assert_eq!(index.record(a).parent, u32::MAX);
        assert_eq!(index.record(b).parent, a);
        assert!(index.find(Path::new("/a/b/a")).is_none());
        assert_eq!(index.search("c.txt", 10, 0).hits.len(), 1);

        // A destination outside the old subtree, even one sharing its prefix,
        // is still a legal move.
        assert!(index.rename(Path::new("/a/b"), Path::new("/a/c")));
        assert!(index.find(Path::new("/a/c/c.txt")).is_some());

        // Compaction and scan batches rebuild the subtree ranges; the rejected
        // rename must not make either walk hang.
        index.insert(Path::new("/a/c/gone.txt"), false, 1, 0);
        assert!(index.remove(Path::new("/a/c/gone.txt")));
        index.compact();
        assert_eq!(index.search("c.txt", 10, 0).hits.len(), 1);

        index.insert_batch([BatchEntry {
            path: b"/a/d.txt",
            is_dir: false,
            is_symlink: false,
            size: 1,
            mtime: 0,
        }]);
        assert!(index.find(Path::new("/a/d.txt")).is_some());
    }

    #[test]
    fn subtree_ends_terminates_on_a_parent_cycle() {
        // Defence in depth: even if a corrupt chain slips in, the ancestry walk
        // must terminate rather than spin forever.
        let records: Vec<FileRecord> = [1, 0]
            .into_iter()
            .map(|parent| FileRecord {
                size: 0,
                mtime: 0,
                parent,
                path_off: 0,
                path_len: 0,
                depth: 1,
                flags: FLAG_DIR,
            })
            .collect();
        assert_eq!(subtree_ends(&records), vec![2, 2]);
    }

    #[test]
    fn collect_subtree_terminates_on_a_sibling_chain_cycle() {
        // Corrupt state: a child link points back into its own chain, so the
        // sibling walk would push the same records forever. The hop budget must
        // break the loop and the result must stay a valid subtree.
        let mut index = Index::new();
        index.add_root(Path::new("/data"), FsKind::Other);
        let dir = index.insert(Path::new("/data/dir"), true, 0, 0);
        let a = index.insert(Path::new("/data/dir/a"), true, 0, 0);
        let b = index.insert(Path::new("/data/dir/b"), true, 0, 0);
        // Forge a sibling cycle among dir's children: a -> b -> a.
        index.subtree.next_sibling[b as usize] = a;
        let mut out = Vec::new();
        index.subtree.collect_subtree(&index.records, dir, &mut out);
        assert!(out.contains(&dir) && out.contains(&a) && out.contains(&b));
        assert!(out.len() <= index.records.len());
    }

    #[test]
    fn detach_clears_links_when_the_head_slot_was_overwritten() {
        // A rename/delta fold can leave a node whose prev_sibling is MAX but
        // whose parent's head slot points at a different child. Detaching it
        // must clear its links (not leave them set), or a later re-attach wires
        // a cycle that collect_subtree then walks forever.
        let mut index = Index::new();
        index.add_root(Path::new("/data"), FsKind::Other);
        let a = index.insert(Path::new("/data/a"), true, 0, 0);
        let b = index.insert(Path::new("/data/b"), true, 0, 0);
        // b claims head position (prev == MAX) but a actually owns it.
        index.subtree.prev_sibling[b as usize] = u32::MAX;
        index.subtree.detach(b, a);
        assert_eq!(index.subtree.next_sibling[b as usize], u32::MAX);
        assert_eq!(index.subtree.prev_sibling[b as usize], u32::MAX);
    }

    #[test]
    fn roots_are_recorded() {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Btrfs);
        index.add_root(Path::new("/mnt/data"), FsKind::Ntfs);
        assert_eq!(index.roots().len(), 2);
        assert_eq!(index.roots()[1].fs_kind, FsKind::Ntfs);
    }

    #[test]
    fn add_root_is_idempotent() {
        let mut index = Index::new();
        let a = index.add_root(Path::new("/mnt/data"), FsKind::Ntfs);
        let b = index.add_root(Path::new("/mnt/data"), FsKind::Ntfs);
        assert_eq!(a, b);
        assert_eq!(index.len(), 1);
        assert_eq!(index.roots().len(), 1);
    }

    #[test]
    fn remove_root_slash_tombstones_the_whole_tree() {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home/sam/a.txt"), false, 1, 0);
        index.insert(Path::new("/etc/hosts"), false, 1, 0);
        assert!(index.remove(Path::new("/")));
        assert_eq!(index.len(), 0);
        assert!(index.search("a.txt", 10, 0).hits.is_empty());
    }

    #[test]
    fn rename_over_existing_does_not_leave_a_duplicate() {
        let mut index = Index::new();
        index.insert(Path::new("/home/sam/old.txt"), false, 1, 0);
        index.insert(Path::new("/home/sam/new.txt"), false, 2, 0);

        assert!(index.rename(
            Path::new("/home/sam/old.txt"),
            Path::new("/home/sam/new.txt")
        ));
        assert_eq!(index.len(), 1);
        let out = index.search("new.txt", 10, 0);
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].size, 1);
    }

    #[test]
    fn rename_over_existing_directory_tombstones_its_subtree() {
        // Regression (issue #159): a rename onto an existing directory
        // tombstoned only the displaced record itself, leaving its
        // descendants searchable ghosts until the next rescan.
        let mut index = Index::new();
        index.insert(Path::new("/home/sam/moved"), true, 0, 0);
        index.insert(Path::new("/home/sam/moved/a.txt"), false, 1, 0);
        index.insert(Path::new("/home/sam/moved/sub"), true, 0, 0);
        index.insert(Path::new("/home/sam/moved/sub/b.txt"), false, 2, 0);
        index.insert(Path::new("/home/sam/dest"), true, 0, 0);
        index.insert(Path::new("/home/sam/dest/keep.txt"), false, 3, 0);
        index.insert(Path::new("/home/sam/unrelated.txt"), false, 4, 0);
        assert_eq!(index.len(), 7);

        assert!(index.rename(Path::new("/home/sam/moved"), Path::new("/home/sam/dest")));
        // The moved subtree (4 records) is now under dest; the displaced
        // subtree (dest + keep.txt) is tombstoned.
        assert_eq!(index.len(), 5);
        assert!(index.find(Path::new("/home/sam/dest")).is_some());
        assert!(index.find(Path::new("/home/sam/dest/a.txt")).is_some());
        assert!(index.find(Path::new("/home/sam/dest/sub/b.txt")).is_some());
        assert!(index.find(Path::new("/home/sam/dest/keep.txt")).is_none());
        assert!(index.find(Path::new("/home/sam/unrelated.txt")).is_some());
        assert_eq!(index.search("keep.txt", 10, 0).hits.len(), 0);
        assert_eq!(index.search("a.txt", 10, 0).hits.len(), 1);
    }

    #[test]
    fn rename_file_with_indexed_parent_rewrites_the_basename() {
        // Regression: a file with an indexed parent stores only its basename,
        // which a direct rename changes. The arena must be rewritten too.
        let mut index = Index::new();
        index.insert(Path::new("/home"), true, 0, 0);
        index.insert(Path::new("/home/sam"), true, 0, 0);
        let old = Path::new("/home/sam/old.txt");
        let new = Path::new("/home/sam/new.txt");
        let idx = index.insert(old, false, 5, 0);
        assert_eq!(index.record(idx).parent, idx_of(&index, "/home/sam"));

        assert!(index.rename(old, new));
        assert!(index.find(old).is_none());
        assert_eq!(index.find(new), Some(idx));
        assert_eq!(index.path(idx), "/home/sam/new.txt");
        assert_eq!(index.name(idx), "new.txt");
        assert_eq!(index.record(idx).depth, 3);

        let hit = &index.search("new.txt", 10, 0).hits[0];
        assert_eq!(hit.path, "/home/sam/new.txt");
        assert_eq!(hit.name, "new.txt");
        assert_eq!(index.search("old.txt", 10, 0).hits.len(), 0);

        // The arena is persisted verbatim, so the rewrite must survive a
        // snapshot round trip rather than resurrecting the old basename.
        let bytes = crate::snapshot::encode(&index, &[]);
        let (back, _) = crate::snapshot::decode(&bytes).unwrap();
        let back_idx = back.find(new).expect("renamed path missing after decode");
        assert_eq!(back.path(back_idx), "/home/sam/new.txt");
        assert_eq!(back.name(back_idx), "new.txt");
    }

    #[test]
    fn rename_file_across_depths_updates_parent_and_depth() {
        let mut index = Index::new();
        index.insert(Path::new("/a"), true, 0, 0);
        index.insert(Path::new("/a/b"), true, 0, 0);
        let old = Path::new("/a/b/f.txt");
        let new = Path::new("/a/f.txt");
        let idx = index.insert(old, false, 1, 0);
        assert_eq!(index.record(idx).depth, 3);

        assert!(index.rename(old, new));
        assert!(index.find(old).is_none());
        assert_eq!(index.find(new), Some(idx));
        assert_eq!(index.path(idx), "/a/f.txt");
        assert_eq!(index.record(idx).parent, idx_of(&index, "/a"));
        assert_eq!(index.record(idx).depth, 2);
    }

    #[test]
    fn rename_directory_updates_descendant_file_depth() {
        // A child file's basename does not change, but its depth does when an
        // ancestor directory moves deeper.
        let mut index = Index::new();
        index.insert(Path::new("/a"), true, 0, 0);
        index.insert(Path::new("/a/b"), true, 0, 0);
        index.insert(Path::new("/a/b/f.txt"), false, 1, 0);
        index.insert(Path::new("/x"), true, 0, 0);
        index.insert(Path::new("/x/y"), true, 0, 0);

        assert!(index.rename(Path::new("/a/b"), Path::new("/x/y/b")));
        assert!(index.find(Path::new("/a/b/f.txt")).is_none());
        let f = idx_of(&index, "/x/y/b/f.txt");
        assert_eq!(index.path(f), "/x/y/b/f.txt");
        assert_eq!(index.record(f).depth, 4);
    }

    #[test]
    fn rename_file_into_an_indexed_parent_switches_to_a_basename() {
        // Inserted before its parent, the file stores its full path. The rename
        // must switch it to basename storage because the new parent is indexed.
        let mut index = Index::new();
        let idx = index.insert(Path::new("/data/f.txt"), false, 1, 0);
        assert_eq!(index.record(idx).parent, u32::MAX);
        index.insert(Path::new("/data"), true, 0, 0);

        let new = Path::new("/data/g.txt");
        assert!(index.rename(Path::new("/data/f.txt"), new));
        assert_eq!(index.find(new), Some(idx));
        assert_eq!(index.path(idx), "/data/g.txt");
        assert_eq!(index.name(idx), "g.txt");
        assert_eq!(index.record(idx).parent, idx_of(&index, "/data"));
    }

    #[test]
    fn rename_file_out_of_the_indexed_tree_switches_to_a_full_path() {
        // A file with an indexed parent stores its basename; moving it under an
        // unindexed parent must store the full path instead.
        let mut index = Index::new();
        index.insert(Path::new("/home"), true, 0, 0);
        let idx = index.insert(Path::new("/home/f.txt"), false, 1, 0);
        assert_eq!(index.record(idx).parent, idx_of(&index, "/home"));

        let new = Path::new("/elsewhere/g.txt");
        assert!(index.rename(Path::new("/home/f.txt"), new));
        assert_eq!(index.find(new), Some(idx));
        assert_eq!(index.path(idx), "/elsewhere/g.txt");
        assert_eq!(index.name(idx), "g.txt");
        assert_eq!(index.record(idx).parent, u32::MAX);
    }

    #[test]
    fn non_utf8_path_resolves_on_hash_collision() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home"), true, 0, 0);
        index.insert(Path::new("/home/a.txt"), false, 1, 0);

        let bad = b"/home/\xFF.txt";
        let h = fnv1a32(String::from_utf8_lossy(bad).as_bytes());
        let occupant = index.find(Path::new("/home/a.txt")).unwrap();
        // Force the colliding path into the overflow map while a different
        // record occupies the primary slot for the same hash.
        index.by_path.main.insert(h, occupant);

        let inserted = index.insert_batch([BatchEntry {
            path: bad,
            is_dir: false,
            is_symlink: false,
            size: 7,
            mtime: 0,
        }]);
        assert_eq!(inserted, 1);

        let idx = index
            .find_bytes(bad)
            .expect("non-UTF8 path must resolve after a hash collision");
        assert_eq!(index.name(idx), String::from_utf8_lossy(b"\xFF.txt"));
        assert_eq!(index.path(idx), String::from_utf8_lossy(b"/home/\xFF.txt"));

        let hit = index
            .search("\u{FFFD}.txt", 10, 0)
            .hits
            .into_iter()
            .find(|h| h.path == String::from_utf8_lossy(b"/home/\xFF.txt"));
        assert!(hit.is_some(), "lossy search must find the non-UTF8 path");

        let path = Path::new(OsStr::from_bytes(bad));
        assert!(index.remove(path));
        assert!(index.find_bytes(bad).is_none());
    }

    #[test]
    fn remove_of_non_utf8_path_drops_the_record_and_map_entry() {
        // Regression (issue 127): `remove_inner` used to derive its lookup key,
        // subtree prefix, and path-map removal keys from lossy UTF-8 strings,
        // so deleting a file (or directory) with invalid UTF-8 in its path was
        // a silent no-op: the record stayed searchable and its byte-keyed
        // `PathIndex` entry leaked, blocking re-insertion on the next rescan.
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let mut index = Index::new();
        index.insert(Path::new("/home"), true, 0, 0);
        index.insert(Path::new("/home/a.txt"), false, 1, 0);

        // A file with invalid UTF-8 bytes in its basename.
        let bad_file = Path::new(OsStr::from_bytes(b"/home/\xFF.txt"));
        index.insert(bad_file, false, 3, 0);
        assert!(index.find_bytes(b"/home/\xFF.txt").is_some());

        assert!(index.remove(bad_file), "non-UTF8 file must be removed");
        assert!(
            index.find_bytes(b"/home/\xFF.txt").is_none(),
            "record gone after removal"
        );
        assert_eq!(index.search("\u{FFFD}.txt", 10, 0).hits.len(), 0);
        assert_eq!(index.len(), 2, "no leaked tombstone changes the live count");

        // A directory with invalid UTF-8 in its path: the whole subtree must be
        // tombstoned, and every descendant's map entry must be dropped.
        let bad_dir = Path::new(OsStr::from_bytes(b"/home/d\xFFir"));
        index.insert(bad_dir, true, 0, 0);
        index.insert(
            Path::new(OsStr::from_bytes(b"/home/d\xFFir/f.txt")),
            false,
            1,
            0,
        );
        assert!(index.find_bytes(b"/home/d\xFFir/f.txt").is_some());

        assert!(index.remove(bad_dir), "non-UTF8 directory must be removed");
        assert!(index.find_bytes(b"/home/d\xFFir").is_none());
        assert!(index.find_bytes(b"/home/d\xFFir/f.txt").is_none());
        assert_eq!(index.search("f.txt", 10, 0).hits.len(), 0);
        assert_eq!(index.len(), 2, "root + a.txt only");
        assert!(index.find(Path::new("/home/a.txt")).is_some());
    }

    #[test]
    fn rename_of_non_utf8_path_rekeys_the_map_by_raw_bytes() {
        // Regression (issue 124): `rename` resolved the affected record through
        // byte-reconstructed paths but rekeyed the path map through lossy
        // UTF-8 strings. For a non-UTF-8 path the old key was never removed and
        // the new key was stored as replacement-character bytes, so later
        // `find`/`remove`/`update_metadata` on the real path missed the record
        // and it stayed in the index after the file was gone.
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let mut index = Index::new();
        index.insert(Path::new("/home"), true, 0, 0);

        // Rename a file whose basename has invalid UTF-8 bytes.
        let old = Path::new(OsStr::from_bytes(b"/home/old\xFF.txt"));
        let new = Path::new(OsStr::from_bytes(b"/home/new\xFF.txt"));
        let idx = index.insert(old, false, 5, 0);

        assert!(index.rename(old, new), "non-UTF8 rename must succeed");
        assert!(index.find_bytes(b"/home/old\xFF.txt").is_none());
        assert_eq!(
            index.find_bytes(b"/home/new\xFF.txt"),
            Some(idx),
            "renamed record must resolve by raw bytes"
        );
        assert_eq!(
            index.path(idx),
            String::from_utf8_lossy(b"/home/new\xFF.txt")
        );

        // The renamed record stays fully functional by raw path.
        assert!(index.update_metadata(new, 9, 42));
        assert_eq!(index.record(idx).size, 9);
        assert!(index.remove(new));
        assert!(index.find_bytes(b"/home/new\xFF.txt").is_none());
        assert_eq!(index.len(), 1, "parent directory only");
    }

    #[test]
    fn rename_non_utf8_directory_rekeys_descendants_by_raw_bytes() {
        // The descendant suffix path must be preserved byte-for-byte, not
        // round-tripped through a lossy string.
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let mut index = Index::new();
        index.insert(Path::new("/home"), true, 0, 0);
        let dir = Path::new(OsStr::from_bytes(b"/home/bad\xFF"));
        index.insert(dir, true, 0, 0);
        let child = Path::new(OsStr::from_bytes(b"/home/bad\xFF/f.txt"));
        let child_idx = index.insert(child, false, 2, 0);

        let moved = Path::new(OsStr::from_bytes(b"/home/moved\xFF"));
        assert!(index.rename(dir, moved));
        assert!(index.find_bytes(b"/home/bad\xFF").is_none());
        assert!(index.find_bytes(b"/home/bad\xFF/f.txt").is_none());
        assert_eq!(index.find_bytes(b"/home/moved\xFF/f.txt"), Some(child_idx));
        assert_eq!(
            index.path(child_idx),
            String::from_utf8_lossy(b"/home/moved\xFF/f.txt")
        );
        assert_eq!(index.search("f.txt", 10, 0).hits.len(), 1);
    }

    #[test]
    fn rename_over_existing_with_indexed_parent_keeps_one_record() {
        let mut index = Index::new();
        index.insert(Path::new("/home/sam"), true, 0, 0);
        let old_idx = index.insert(Path::new("/home/sam/old.txt"), false, 1, 0);
        index.insert(Path::new("/home/sam/new.txt"), false, 2, 0);

        assert!(index.rename(
            Path::new("/home/sam/old.txt"),
            Path::new("/home/sam/new.txt")
        ));
        assert_eq!(index.len(), 2); // the parent directory plus one file
        let idx = index.find(Path::new("/home/sam/new.txt")).unwrap();
        assert_eq!(idx, old_idx);
        assert_eq!(index.path(idx), "/home/sam/new.txt");
        assert_eq!(index.name(idx), "new.txt");
        assert_eq!(index.record(idx).size, 1);
    }

    #[test]
    fn compact_reclaims_tombstones_and_remaps_parents() {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home"), true, 0, 0);
        index.insert(Path::new("/home/a.txt"), false, 1, 0);
        index.insert(Path::new("/home/b.txt"), false, 2, 0);
        assert!(index.remove(Path::new("/home/a.txt")));
        assert_eq!(index.len(), 3); // root, home, b.txt

        index.compact();
        assert_eq!(index.len(), 3);
        assert_eq!(index.records().len(), 3);
        assert!(index.find(Path::new("/home/a.txt")).is_none());

        let home = index.find(Path::new("/home")).unwrap();
        let b = index.find(Path::new("/home/b.txt")).unwrap();
        assert_eq!(index.path(b), "/home/b.txt");
        // Parent links are remapped to the compacted record indices.
        assert_eq!(index.record(b).parent, home);
        assert_eq!(index.search("b.txt", 10, 0).hits.len(), 1);
    }

    #[test]
    fn compact_preserves_forward_parent_links() {
        // Renaming a file into a directory created after it produces a child
        // whose parent index is greater than its own. Compaction must still
        // remap that parent instead of rewriting the child as parentless.
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home"), true, 0, 0);
        let file = index.insert(Path::new("/home/file.txt"), false, 1, 0);
        index.insert(Path::new("/home/newdir"), true, 0, 0);
        assert!(index.rename(
            Path::new("/home/file.txt"),
            Path::new("/home/newdir/file.txt")
        ));
        let newdir = idx_of(&index, "/home/newdir");
        assert_eq!(index.record(file).parent, newdir);
        assert!(index.record(file).parent > file);

        // Any tombstone triggers compaction.
        index.insert(Path::new("/home/dead.txt"), false, 0, 0);
        assert!(index.remove(Path::new("/home/dead.txt")));
        index.compact();

        assert_eq!(index.find(Path::new("/home/newdir/file.txt")), Some(file));
        assert_eq!(index.path(file), "/home/newdir/file.txt");
        assert_eq!(index.record(file).parent, newdir);
        let out = index.search("file", 10, 0);
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].path, "/home/newdir/file.txt");
    }

    #[test]
    fn compact_and_snapshot_include_lower_index_descendants_in_ancestor_queries() {
        // Renaming a file into a directory created after it leaves the child
        // with a lower record index than its parent. The candidate index's
        // ancestor-name postings must still expand to that child after a
        // compaction or snapshot reload (issue #78).
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home"), true, 0, 0);
        let file = index.insert(Path::new("/home/file.txt"), false, 1, 0);
        index.insert(Path::new("/home/newdir"), true, 0, 0);
        assert!(index.rename(
            Path::new("/home/file.txt"),
            Path::new("/home/newdir/file.txt")
        ));
        let newdir = idx_of(&index, "/home/newdir");
        assert!(file < newdir, "the child must keep its lower record index");

        // Any tombstone triggers compaction, which rebuilds the candidate
        // subtree ranges from the parent links.
        index.insert(Path::new("/home/dead.txt"), false, 0, 0);
        assert!(index.remove(Path::new("/home/dead.txt")));
        index.compact();

        let out = index.search("newdir", 10, 0);
        assert_eq!(
            out.total,
            2,
            "ancestor query after compaction must return the moved child: {:?}",
            out.hits.iter().map(|h| &h.path).collect::<Vec<_>>()
        );
        assert!(out.hits.iter().any(|h| h.path == "/home/newdir/file.txt"));

        // A snapshot load rebuilds the ranges through `Index::from_parts` and
        // must not reintroduce the false negative.
        let bytes = crate::snapshot::encode(&index, &[]);
        let (back, _) = crate::snapshot::decode(&bytes).unwrap();
        let out = back.search("newdir", 10, 0);
        assert_eq!(
            out.total, 2,
            "ancestor query after a snapshot reload must return the moved child"
        );
        assert!(out.hits.iter().any(|h| h.path == "/home/newdir/file.txt"));
    }

    #[test]
    fn compact_keeps_full_paths_when_a_parent_is_tombstoned() {
        // A directory record can be tombstoned while its children stay live
        // (e.g. an older fold left this split state). Compaction remaps that
        // link to the sentinel; a basename-stored child must then switch to
        // full-path storage or its basename is reinterpreted as a whole path.
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home"), true, 0, 0);
        let dir = index.insert(Path::new("/home/dir"), true, 0, 0);
        index.insert(Path::new("/home/dir/file.txt"), false, 1, 0);

        let mut delta = DeltaIndex::new();
        delta.remove(dir);
        index.apply_delta(&delta);
        assert!(index.record(dir).is_deleted());
        index.compact();

        let file = index
            .find(Path::new("/home/dir/file.txt"))
            .expect("the live child must still resolve by its full path");
        assert_eq!(index.path(file), "/home/dir/file.txt");
        assert_eq!(index.name(file), "file.txt");
        let out = index.search("file.txt", 10, 0);
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].path, "/home/dir/file.txt");
    }

    #[test]
    fn compact_is_a_noop_without_tombstones() {
        let mut index = Index::new();
        index.insert(Path::new("/a.txt"), false, 1, 0);
        let before = index.records().len();
        index.compact();
        assert_eq!(index.records().len(), before);
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn repeated_create_remove_cycles_do_not_grow_the_owned_index() {
        // The owned index has the same append-only retention as the delta: a
        // create followed by a removal leaves a tombstone and its path bytes.
        // `compact_if_needed` must bound retained records independently of the
        // number of cycles, so a daemon with snapshots disabled does not grow
        // without bound under churn.
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        let path = Path::new("/churn/tmp-file-with-a-reasonably-long-name.txt");

        for _ in 0..5000 {
            index.insert(path, false, 42, 0);
            index.remove(path);
            index.compact_if_needed();
            // The logical state stays empty after every complete cycle.
            assert_eq!(index.len(), 1, "only the root stays live");
            // Retained records stay bounded: never more than one batch of
            // tombstones accumulated between compactions.
            assert!(
                index.records().len() <= COMPACT_MIN_TOMBSTONES * 2 + 1,
                "retained records grew to {} after 5000 create/remove cycles",
                index.records().len()
            );
        }
        // Tombstones oscillate between 0 and the threshold: compaction fires
        // once they reach it, so retention never exceeds one batch.
        assert!(
            index.tombstones() < COMPACT_MIN_TOMBSTONES,
            "tombstones must stay below the compaction threshold, got {}",
            index.tombstones()
        );
    }

    #[test]
    fn compact_if_needed_is_a_noop_below_the_threshold() {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        for i in 0..(COMPACT_MIN_TOMBSTONES / 2) {
            let p = format!("/gone/{i}.tmp");
            index.insert(Path::new(&p), false, 0, 0);
            index.remove(Path::new(&p));
        }
        let before = index.records().len();
        index.compact_if_needed();
        assert_eq!(
            index.records().len(),
            before,
            "below the threshold nothing is reclaimed"
        );
        assert!(index.tombstones() > 0);
    }

    #[test]
    fn parallel_scan_is_correct_and_bounded() {
        // Above PARALLEL_THRESHOLD so the rayon path is exercised.
        let mut index = Index::new();
        let n = PARALLEL_THRESHOLD + 1_000;
        for i in 0..n {
            index.insert(
                Path::new(&format!("/data/dir{:03}/file-{i:06}.txt", i % 100)),
                false,
                i as u64,
                0,
            );
        }
        let started = std::time::Instant::now();
        let out = index.search("file-000123", 100, 0);
        let elapsed = started.elapsed();
        assert_eq!(out.total, 1);
        assert_eq!(out.hits.len(), 1);
        // A coarse regression gate: a linear scan of ~51k records must be far
        // under this bound even in a debug build.
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "search took {elapsed:?}"
        );
    }

    #[test]
    fn search_profiled_matches_search_and_reports_timing() {
        let mut index = Index::new();
        for i in 0..100 {
            index.insert(Path::new(&format!("/home/report-{i}.txt")), false, 1, 0);
        }

        let plain = index.search("report", 10, 0);
        let (profiled, timing) = index.search_profiled("report", 10, 0);

        // The profiled path must return exactly the same results.
        assert_eq!(profiled.total, plain.total);
        assert_eq!(profiled.hits, plain.hits);

        // The breakdown is populated and internally consistent.
        assert_eq!(timing.scanned, index.records().len());
        assert_eq!(timing.matched, plain.total);
        assert!(
            !timing.parallel,
            "100 records is below the parallel threshold"
        );
        assert!(timing.total >= timing.scan);
        assert!(timing.total >= timing.parse);
        assert!(timing.summary().contains("scanned=100"));
    }

    #[test]
    fn search_profiled_empty_query_is_zero_cost() {
        let mut index = Index::new();
        index.insert(Path::new("/a.txt"), false, 1, 0);
        let (outcome, timing) = index.search_profiled("", 10, 0);
        assert!(outcome.hits.is_empty());
        assert_eq!(outcome.total, 0);
        assert_eq!(timing.matched, 0);
    }

    #[test]
    fn candidate_narrowing_matches_the_linear_scan() {
        // F1/F2 acceptance: the candidate index and the lowercased arena must
        // return exactly the same results as the pre-M23 linear scan.
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        for p in [
            "/home/sam/Documents/report-2024.pdf",
            "/home/sam/Documents/notes.md",
            "/home/sam/Pictures/holiday.jpg",
            "/etc/config.toml",
            "/var/log/syslog",
            "/usr/share/doc/README",
            "/home/bob/report.txt",
            "/tmp/Report.TXT",
            "/opt/app/config.yaml",
            "/home/sam/.config/app/settings.json",
            "/tmp/Ünïcode.txt",
        ] {
            index.insert(Path::new(p), false, 1, 0);
        }

        // Selective, broad, short, slash-containing, multi-term, non-ASCII, and
        // no-match queries.
        for q in [
            "report",
            "config",
            "re",
            "sam/report",
            "documents report",
            "zzz-no-such-file",
            "REPORT",
            "readme",
            "app",
            "settings.json",
            "ünïcode",
            "documents pictures",
        ] {
            let narrowed = index.search(q, 100, 0);
            let linear = index.search_linear(q, 100, 0);
            assert_eq!(narrowed.total, linear.total, "total differs for {q:?}");
            assert_eq!(narrowed.hits, linear.hits, "hits differ for {q:?}");
        }
    }

    #[test]
    fn disabling_the_candidate_index_falls_back_to_a_linear_scan() {
        // F10: disabling the candidate index must return the same results (via
        // the reconstructed-path matcher) and reclaim its memory.
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        // Directory records are included because the two-level candidate index
        // indexes directory names per directory record (E).
        for p in [
            "/home",
            "/home/sam",
            "/home/sam/Documents",
            "/etc",
            "/tmp",
            "/opt",
            "/opt/app",
        ] {
            index.insert(Path::new(p), true, 0, 0);
        }
        for p in [
            "/home/sam/Documents/report-2024.pdf",
            "/home/sam/Documents/notes.md",
            "/etc/config.toml",
            "/tmp/Report.TXT",
            "/opt/app/config.yaml",
            "/tmp/Ünïcode.txt",
        ] {
            index.insert(Path::new(p), false, 1, 0);
        }
        let queries = [
            "report",
            "config",
            "re",
            "documents report",
            "zzz-no-such-file",
            "ünïcode",
        ];
        let enabled: Vec<_> = queries.iter().map(|q| index.search(q, 100, 0)).collect();

        index.set_candidate_enabled(false);
        assert!(!index.candidate_enabled());
        assert_eq!(index.memory_breakdown().candidate_bytes, 0);
        for (q, want) in queries.iter().zip(&enabled) {
            let got = index.search(q, 100, 0);
            assert_eq!(got.total, want.total, "total differs for {q:?}");
            assert_eq!(got.hits, want.hits, "hits differ for {q:?}");
        }

        index.set_candidate_enabled(true);
        assert!(index.candidate_enabled());
        assert!(index.memory_breakdown().candidate_bytes > 0);
        for (q, want) in queries.iter().zip(&enabled) {
            assert_eq!(
                index.search(q, 100, 0).hits,
                want.hits,
                "hits differ after re-enable for {q:?}"
            );
        }
    }

    #[test]
    fn selective_query_scans_a_small_fraction() {
        // F1 acceptance: a selective query on a large index scans only a small
        // fraction of the records.
        let mut index = Index::new();
        let n = 20_000;
        for i in 0..n {
            index.insert(
                Path::new(&format!("/data/dir{:04}/file-{i:06}.txt", i % 500)),
                false,
                1,
                0,
            );
        }
        let (out, timing) = index.search_profiled("file-000123", 100, 0);
        assert_eq!(out.total, 1);
        assert!(
            timing.scanned < n / 10,
            "selective query scanned {} of {n}",
            timing.scanned
        );
    }

    #[test]
    fn ngram_index_stays_consistent_after_live_updates() {
        // F4 acceptance: the candidate index tracks insert/remove/rename and
        // survives a compaction rebuild.
        let mut index = Index::new();
        index.insert(Path::new("/home/sam/alpha.txt"), false, 1, 0);
        index.insert(Path::new("/home/sam/beta.txt"), false, 1, 0);

        assert!(index.rename(
            Path::new("/home/sam/alpha.txt"),
            Path::new("/home/sam/gamma.txt")
        ));
        assert_eq!(index.search("alpha", 10, 0).hits.len(), 0);
        assert_eq!(index.search("gamma", 10, 0).hits.len(), 1);

        assert!(index.remove(Path::new("/home/sam/beta.txt")));
        assert_eq!(index.search("beta", 10, 0).hits.len(), 0);

        index.insert(Path::new("/home/sam/delta.txt"), false, 1, 0);
        assert_eq!(index.search("delta", 10, 0).hits.len(), 1);

        // Compaction rebuilds the candidate index; results must be unchanged.
        index.compact();
        assert_eq!(index.search("gamma", 10, 0).hits.len(), 1);
        assert_eq!(index.search("delta", 10, 0).hits.len(), 1);
        assert_eq!(index.search("beta", 10, 0).hits.len(), 0);
        assert_eq!(index.search("alpha", 10, 0).hits.len(), 0);
    }

    #[test]
    fn token_prefix_query_is_narrowed() {
        // F3: a single-token prefix query is answered from the candidate index
        // without scanning every record.
        let mut index = Index::new();
        for i in 0..1000 {
            index.insert(Path::new(&format!("/data/other-{i}.txt")), false, 1, 0);
        }
        index.insert(Path::new("/data/configuration.toml"), false, 1, 0);
        let (out, timing) = index.search_profiled("conf", 10, 0);
        assert_eq!(out.total, 1);
        assert!(timing.scanned < 1000, "scanned {}", timing.scanned);
    }

    #[test]
    fn candidate_index_survives_a_snapshot_round_trip() {
        // The candidate index is derived, so a snapshot load must rebuild it and
        // return the same results.
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home/sam/report.pdf"), false, 1, 0);
        index.insert(Path::new("/home/sam/notes.md"), false, 1, 0);

        let bytes = crate::snapshot::encode(&index, &[]);
        let (back, _) = crate::snapshot::decode(&bytes).unwrap();
        assert_eq!(back.search("report", 10, 0).hits.len(), 1);
        assert_eq!(back.search("notes", 10, 0).hits.len(), 1);
        assert_eq!(back.search("zzz", 10, 0).hits.len(), 0);
    }

    fn rank_with_pos(first_pos: u32) -> u64 {
        Rank {
            name_match: true,
            first_pos,
            path_len: 10,
            depth: 1,
            mtime: 0,
        }
        .key()
    }

    #[test]
    fn insert_batch_matches_individual_inserts() {
        // F5: a batch insert must produce exactly the same index as inserting
        // each record one at a time. The paths are sorted and include a
        // directory record per directory (the scanner's contract), so the
        // two-level candidate index can use subtree ranges (E).
        let mut paths: Vec<(String, bool)> = vec![("/data".to_string(), true)];
        for d in 0..20 {
            paths.push((format!("/data/dir{d:03}"), true));
        }
        for i in 0..500 {
            paths.push((format!("/data/dir{:03}/file-{i:04}.txt", i % 20), false));
        }
        paths.sort_by(|a, b| a.0.cmp(&b.0));

        let mut batched = Index::new();
        batched.add_root(Path::new("/"), FsKind::Other);
        batched.reserve(paths.len(), paths.iter().map(|(p, _)| p.len()).sum());
        let entries: Vec<BatchEntry> = paths
            .iter()
            .map(|(p, is_dir)| BatchEntry {
                path: p.as_bytes(),
                is_dir: *is_dir,
                is_symlink: false,
                size: 1,
                mtime: 0,
            })
            .collect();
        assert_eq!(batched.insert_batch(entries), paths.len());

        let mut one_by_one = Index::new();
        one_by_one.add_root(Path::new("/"), FsKind::Other);
        for (p, is_dir) in &paths {
            one_by_one.insert(Path::new(p), *is_dir, 1, 0);
        }

        assert_eq!(batched.len(), one_by_one.len());
        for q in ["file-0001", "dir003", "file-0499", "zzz"] {
            assert_eq!(
                batched.search(q, 100, 0).hits,
                one_by_one.search(q, 100, 0).hits,
                "results differ for {q:?}"
            );
        }
    }

    #[test]
    fn insert_batch_skips_existing_paths() {
        let mut index = Index::new();
        index.insert(Path::new("/a.txt"), false, 1, 0);
        let entries = [
            BatchEntry {
                path: b"/a.txt",
                is_dir: false,
                is_symlink: false,
                size: 9,
                mtime: 0,
            },
            BatchEntry {
                path: b"/b.txt",
                is_dir: false,
                is_symlink: false,
                size: 2,
                mtime: 0,
            },
        ];
        assert_eq!(index.insert_batch(entries), 1);
        assert_eq!(index.len(), 2);
        // The pre-existing record is untouched.
        assert_eq!(index.search("a.txt", 10, 0).hits[0].size, 1);
    }

    #[test]
    fn insert_batch_links_parents_from_sorted_paths() {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        let entries = [
            BatchEntry {
                path: b"/home",
                is_dir: true,
                is_symlink: false,
                size: 0,
                mtime: 0,
            },
            BatchEntry {
                path: b"/home/sam",
                is_dir: true,
                is_symlink: false,
                size: 0,
                mtime: 0,
            },
            BatchEntry {
                path: b"/home/sam/a.txt",
                is_dir: false,
                is_symlink: false,
                size: 1,
                mtime: 0,
            },
        ];
        assert_eq!(index.insert_batch(entries), 3);
        let root = index.find(Path::new("/")).unwrap();
        let home = index.find(Path::new("/home")).unwrap();
        let sam = index.find(Path::new("/home/sam")).unwrap();
        let a = index.find(Path::new("/home/sam/a.txt")).unwrap();
        assert_eq!(index.record(home).parent, root);
        assert_eq!(index.record(sam).parent, home);
        assert_eq!(index.record(a).parent, sam);
        assert_eq!(index.path(a), "/home/sam/a.txt");
    }

    #[test]
    fn query_cache_returns_identical_results_and_invalidates_on_mutation() {
        // F7: a repeated query is served from the cache, and any mutation
        // invalidates it.
        let mut index = Index::new();
        index.insert(Path::new("/home/report-1.txt"), false, 1, 0);
        let first = index.search("report", 10, 0);
        let second = index.search("report", 10, 0);
        assert_eq!(first.hits, second.hits);
        assert_eq!(first.total, second.total);

        // A new matching record must appear after the mutation clears the cache.
        index.insert(Path::new("/home/report-2.txt"), false, 1, 0);
        assert_eq!(index.search("report", 10, 0).total, 2);

        // A removal is reflected too.
        assert!(index.remove(Path::new("/home/report-1.txt")));
        assert_eq!(index.search("report", 10, 0).total, 1);
    }

    #[test]
    fn query_cache_is_bounded() {
        let mut index = Index::new();
        for i in 0..200 {
            index.insert(Path::new(&format!("/f{i}.txt")), false, 1, 0);
        }
        for i in 0..200 {
            let _ = index.search(&format!("f{i}"), 10, 0);
        }
        let cache = index.cache.lock().unwrap();
        assert!(cache.entries.len() <= QUERY_CACHE_CAPACITY);
    }

    #[test]
    fn chunked_parallel_scan_matches_sequential() {
        // F8: the chunked rayon scan must return the same page as the
        // sequential scan.
        let mut index = Index::new();
        let n = PARALLEL_THRESHOLD + 5_000;
        for i in 0..n {
            index.insert(
                Path::new(&format!("/data/dir{:03}/file-{i:06}.txt", i % 100)),
                false,
                i as u64,
                0,
            );
        }
        let q = Query::parse("file-000123");
        let want = 100;
        let (seq_total, seq_top) = index.scan_sequential(&q, want);
        let (par_total, par_top) = index.scan_parallel(&q, want);
        assert_eq!(seq_total, par_total);
        assert_eq!(seq_top.into_sorted(), par_top.into_sorted());
    }

    #[test]
    fn topn_merge_keeps_the_best() {
        let mut a = TopN::new(3);
        let mut b = TopN::new(3);
        for (i, pos) in [(0u32, 5u32), (1, 3), (2, 9)] {
            a.push(i, rank_with_pos(pos));
        }
        for (i, pos) in [(3u32, 1u32), (4, 7), (5, 2)] {
            b.push(i, rank_with_pos(pos));
        }
        a.merge(b);
        let sorted = a.into_sorted();
        assert_eq!(sorted.len(), 3);
        // Best three by earliest position: pos 1 (idx 3), 2 (idx 5), 3 (idx 1).
        assert_eq!(sorted, vec![3, 5, 1]);
    }

    #[test]
    fn delta_search_matches_merged_owned_index() {
        // A base image plus a delta overlay must rank identically to an owned
        // index with the same delta folded in.
        let mut base = Index::new();
        base.add_root(Path::new("/"), FsKind::Other);
        for i in 0..200 {
            base.insert(
                Path::new(&format!("/home/dir-{}/file-{i}.txt", i % 5)),
                false,
                i as u64,
                i as i64,
            );
        }
        base.set_candidate_enabled(false);
        let bytes = crate::snapshot::encode(&base, &[]);
        let image = crate::snapshot::IndexImage::from_bytes(&bytes).unwrap();

        let mut delta = DeltaIndex::new();
        let removed = base.find(Path::new("/home/dir-0/file-0.txt")).unwrap();
        delta.remove(removed);
        delta.insert(Path::new("/home/new/alpha.txt"), false, false, 10, 1);
        delta.insert(Path::new("/home/new/beta.txt"), false, false, 20, 2);

        let mut merged = base.clone();
        merged.apply_delta(&delta);
        merged.set_candidate_enabled(false);

        for q in ["file-0", "alpha", "beta", "txt", "new", "dir-3"] {
            let expected = merged.search(q, 20, 0);
            let got = search_image_with_delta(image.records(), image.paths(), &delta, q, 20, 0);
            assert_eq!(expected.total, got.total, "total mismatch for {q:?}");
            assert_eq!(expected.hits, got.hits, "hits mismatch for {q:?}");
        }
    }

    #[test]
    fn delta_insert_without_remove_shadows_the_base_record() {
        // Issue 190: a delta insert whose path already exists in the base
        // image does not necessarily carry an explicit remove (apply_delta's
        // find-by-path fallback is what tombstones the base record on fold).
        // The search must serve the path ONCE — from the delta — like the
        // merged owned index does.
        let mut base = Index::new();
        base.add_root(Path::new("/"), FsKind::Other);
        base.insert(Path::new("/docs/readme.txt"), false, 7, 100);
        base.set_candidate_enabled(false);
        let bytes = crate::snapshot::encode(&base, &[]);
        let image = crate::snapshot::IndexImage::from_bytes(&bytes).unwrap();

        let mut delta = DeltaIndex::new();
        // NO delta.remove(...) for the base record: the missing-remove shape.
        delta.insert(Path::new("/docs/readme.txt"), false, false, 9, 200);
        delta.insert(Path::new("/docs/other.txt"), false, false, 1, 300);

        let got = search_image_with_delta(image.records(), image.paths(), &delta, "readme", 20, 0);
        assert_eq!(
            got.total, 1,
            "base record shadowed by the delta insert must not be counted"
        );
        assert_eq!(got.hits.len(), 1);
        assert_eq!(got.hits[0].path, "/docs/readme.txt");
        // The served record is the delta's (the newer size), not the base's.
        assert_eq!(got.hits[0].size, 9);

        // Parity with the merged owned index.
        let mut merged = base.clone();
        merged.apply_delta(&delta);
        merged.set_candidate_enabled(false);
        let expected = merged.search("readme", 20, 0);
        assert_eq!(expected.total, got.total);
        assert_eq!(expected.hits, got.hits);
    }

    #[test]
    fn apply_delta_folds_removes_and_inserts() {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/a.txt"), false, 1, 0);
        index.insert(Path::new("/b.txt"), false, 2, 0);
        let a = index.find(Path::new("/a.txt")).unwrap();

        let mut delta = DeltaIndex::new();
        delta.remove(a);
        delta.insert(Path::new("/c.txt"), false, false, 3, 0);
        index.apply_delta(&delta);

        assert!(index.find(Path::new("/a.txt")).is_none());
        assert!(index.find(Path::new("/b.txt")).is_some());
        assert!(index.find(Path::new("/c.txt")).is_some());
        // Live: the root, /b.txt, and /c.txt.
        assert_eq!(index.len(), 3);
    }

    #[test]
    fn apply_delta_replacing_a_directory_keeps_its_children_live() {
        // A metadata event on an evicted directory queues a removal of the base
        // record plus an insert at the same path. The replacement must adopt the
        // still-live children, or later subtree operations miss them.
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home"), true, 0, 0);
        let dir = index.insert(Path::new("/home/dir"), true, 0, 0);
        index.insert(Path::new("/home/dir/file.txt"), false, 1, 0);
        let sub = index.insert(Path::new("/home/dir/sub"), true, 0, 0);
        index.insert(Path::new("/home/dir/sub/nested.txt"), false, 2, 0);

        let mut delta = DeltaIndex::new();
        delta.remove(dir);
        delta.insert(Path::new("/home/dir"), true, false, 0, 0);
        index.apply_delta(&delta);

        let replacement = index.find(Path::new("/home/dir")).unwrap();
        assert!(!index.record(replacement).is_deleted());
        let file = index.find(Path::new("/home/dir/file.txt")).unwrap();
        assert_eq!(index.record(file).parent, replacement);
        assert_eq!(index.path(file), "/home/dir/file.txt");
        assert_eq!(
            index
                .record(index.find(Path::new("/home/dir/sub")).unwrap())
                .parent,
            replacement
        );
        assert_eq!(
            index
                .record(index.find(Path::new("/home/dir/sub/nested.txt")).unwrap())
                .parent,
            sub
        );

        assert!(index.rename(Path::new("/home/dir"), Path::new("/home/other")));
        assert!(index.find(Path::new("/home/dir/file.txt")).is_none());
        let moved = index.find(Path::new("/home/other/file.txt")).unwrap();
        assert_eq!(index.path(moved), "/home/other/file.txt");
        let nested = index.find(Path::new("/home/other/sub/nested.txt")).unwrap();
        assert_eq!(index.path(nested), "/home/other/sub/nested.txt");
        assert_eq!(index.search("nested", 10, 0).total, 1);
    }

    #[test]
    fn removing_a_replaced_directory_drops_its_live_children() {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home"), true, 0, 0);
        let dir = index.insert(Path::new("/home/dir"), true, 0, 0);
        index.insert(Path::new("/home/dir/file.txt"), false, 1, 0);

        let mut delta = DeltaIndex::new();
        delta.remove(dir);
        delta.insert(Path::new("/home/dir"), true, false, 0, 0);
        index.apply_delta(&delta);

        assert!(index.remove(Path::new("/home/dir")));
        assert!(index.find(Path::new("/home/dir/file.txt")).is_none());
        assert_eq!(index.search("file.txt", 10, 0).total, 0);
    }

    #[test]
    fn apply_delta_skips_tombstoned_inserts() {
        // A path created and removed before the fold must not be resurrected
        // (the bug: `insert_with_flags` rebuilt the flags and lost the
        // tombstone, leaving a search hit for a nonexistent path).
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/keep.txt"), false, 1, 0);

        let mut delta = DeltaIndex::new();
        delta.insert(
            Path::new("/tmp/omavry-created-then-deleted.txt"),
            false,
            false,
            9,
            0,
        );
        delta.remove_path(Path::new("/tmp/omavry-created-then-deleted.txt"));
        assert!(delta.is_empty(), "only a dead insert is pending");

        index.apply_delta(&delta);

        assert!(
            index
                .find(Path::new("/tmp/omavry-created-then-deleted.txt"))
                .is_none()
        );
        assert_eq!(
            index.search("created-then-deleted", 10, 0).hits.len(),
            0,
            "the tombstoned path must not be searchable"
        );
        // Live: the root and /keep.txt.
        assert_eq!(index.len(), 2);
    }

    #[test]
    fn repeated_create_remove_cycles_do_not_grow_the_delta() {
        // The retained-memory finding: a create followed by a removal of an
        // initially absent path nets zero live changes, but the append-only
        // arenas would otherwise keep one record and its path bytes per cycle
        // forever. Compaction must bound retained records/bytes independently of
        // the logical (live) length.
        let mut delta = DeltaIndex::new();
        let path = Path::new("/churn/tmp-file-with-a-reasonably-long-name.txt");

        for _ in 0..500 {
            delta.insert(path, false, false, 42, 0);
            delta.remove_path(path);
            // The logical state stays empty after every complete cycle.
            assert_eq!(delta.len(), 0);
            assert!(delta.is_empty());
            // Retained records stay bounded: never more than one batch of
            // tombstones accumulated between compactions.
            assert!(
                delta.records().len() <= DELTA_COMPACT_MIN_TOMBSTONES * 2,
                "retained records grew to {} after 500 create/remove cycles",
                delta.records().len()
            );
            assert!(
                delta.paths().len() <= DELTA_COMPACT_MIN_TOMBSTONES * 2 * path.as_os_str().len(),
                "retained path bytes grew to {} after 500 create/remove cycles",
                delta.paths().len()
            );
        }

        // Memory accounting reflects the bounded retention, not the cycle count.
        assert!(delta.memory_bytes() < 4096);
    }

    #[test]
    fn compaction_keeps_live_inserts_and_their_paths() {
        // Compaction must not corrupt live inserts: their full paths (used for
        // search) and metadata survive, and they remain findable.
        let mut delta = DeltaIndex::new();
        let live = Path::new("/keep/alive.txt");
        delta.insert(live, false, false, 7, 123);

        // Generate enough tombstones to trigger compaction.
        for i in 0..(DELTA_COMPACT_MIN_TOMBSTONES + 4) {
            let p = format!("/gone/{i}.tmp");
            delta.insert(Path::new(&p), false, false, 0, 0);
            delta.remove_path(Path::new(&p));
        }

        assert!(delta.contains_path(live));
        assert_eq!(delta.len(), 1);
        let live_recs = delta.records().iter().filter(|r| !r.is_deleted()).count();
        assert_eq!(live_recs, 1);
        // Compaction fired at the halfway point; only the dead records created
        // after the last compaction may remain, so retention is a bounded batch
        // rather than every record ever inserted.
        assert!(
            delta.records().len() <= DELTA_COMPACT_MIN_TOMBSTONES + 1,
            "retained records not bounded: {}",
            delta.records().len()
        );
        let live_rec = delta.records().iter().find(|r| !r.is_deleted()).unwrap();
        let start = live_rec.path_off as usize;
        let end = start + live_rec.path_len as usize;
        assert_eq!(
            &delta.paths()[start..end],
            live.as_os_str().as_encoded_bytes(),
            "the live insert must keep its full path"
        );

        // Re-inserting after compaction still updates the existing live record
        // in place instead of appending a duplicate.
        let before = delta.records().len();
        delta.insert(live, false, false, 99, 456);
        assert_eq!(delta.records().len(), before, "re-insert must not append");
        assert_eq!(delta.len(), 1);
        let live_rec = delta.records().iter().find(|r| !r.is_deleted()).unwrap();
        assert_eq!(live_rec.size, 99);
    }

    #[test]
    fn delta_remove_subtree_matches_only_the_path_prefix() {
        // The prefix range must drop the exact path and everything below it,
        // without touching siblings that merely share the text prefix.
        let mut delta = DeltaIndex::new();
        delta.insert(Path::new("/a"), true, false, 0, 0);
        delta.insert(Path::new("/a/b"), false, false, 1, 0);
        delta.insert(Path::new("/a/b/c"), false, false, 1, 0);
        delta.insert(Path::new("/ab"), false, false, 1, 0);
        delta.insert(Path::new("/a.b"), false, false, 1, 0);

        assert!(delta.remove_subtree(Path::new("/a")));
        assert!(!delta.contains_path(Path::new("/a")));
        assert!(!delta.contains_path(Path::new("/a/b")));
        assert!(!delta.contains_path(Path::new("/a/b/c")));
        assert!(delta.contains_path(Path::new("/ab")));
        assert!(delta.contains_path(Path::new("/a.b")));
        assert_eq!(delta.len(), 2);

        // Removing an absent subtree changes nothing.
        assert!(!delta.remove_subtree(Path::new("/a")));
        assert_eq!(delta.len(), 2);
    }

    #[test]
    fn delta_remove_subtree_of_an_unrelated_path_leaves_large_delta_intact() {
        // A removal only needs to look at the matching key range; this must
        // stay correct with many pending entries (the full-scan regression).
        let mut delta = DeltaIndex::new();
        for i in 0..5_000 {
            delta.insert(
                Path::new(&format!("/data/file-{i:05}.txt")),
                false,
                false,
                1,
                0,
            );
        }
        assert!(!delta.remove_subtree(Path::new("/unrelated/file.txt")));
        assert_eq!(delta.len(), 5_000);
        assert!(delta.contains_path(Path::new("/data/file-04999.txt")));
    }

    #[test]
    fn delta_len_ignores_tombstoned_inserts() {
        let mut delta = DeltaIndex::new();
        delta.insert(Path::new("/a.txt"), false, false, 1, 0);
        delta.insert(Path::new("/b.txt"), false, false, 2, 0);
        assert_eq!(delta.len(), 2);
        assert!(!delta.is_empty());

        delta.remove_path(Path::new("/a.txt"));
        assert_eq!(delta.len(), 1, "a dead insert must not count");
        assert!(!delta.is_empty());

        delta.remove_path(Path::new("/b.txt"));
        assert_eq!(delta.len(), 0);
        assert!(delta.is_empty());

        // Re-inserting a tombstoned path makes it live again and counts once.
        delta.insert(Path::new("/a.txt"), false, false, 3, 1);
        assert_eq!(delta.len(), 1);
        assert!(!delta.is_empty());
        let live = delta.records().iter().filter(|r| !r.is_deleted()).count();
        assert_eq!(live, 1);
        let rec = delta.records().iter().find(|r| !r.is_deleted()).unwrap();
        assert_eq!(rec.size, 3);
    }

    #[test]
    fn delta_search_skips_tombstoned_inserts() {
        let mut base = Index::new();
        base.add_root(Path::new("/"), FsKind::Other);
        base.insert(Path::new("/keep.txt"), false, 1, 0);
        let bytes = crate::snapshot::encode(&base, &[]);
        let image = crate::snapshot::IndexImage::from_bytes(&bytes).unwrap();

        let mut delta = DeltaIndex::new();
        delta.insert(Path::new("/tmp/ghost.txt"), false, false, 5, 0);
        delta.remove_path(Path::new("/tmp/ghost.txt"));

        let got = search_image_with_delta(image.records(), image.paths(), &delta, "ghost", 10, 0);
        assert_eq!(got.total, 0);
        assert!(got.hits.is_empty());
    }

    #[test]
    fn apply_delta_updates_an_existing_path_without_duplicating() {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/a.txt"), false, 1, 0);

        let mut delta = DeltaIndex::new();
        delta.insert(Path::new("/a.txt"), false, false, 99, 7);
        index.apply_delta(&delta);

        // Live: the root and the updated /a.txt (the old record is tombstoned).
        assert_eq!(index.len(), 2);
        let idx = index.find(Path::new("/a.txt")).unwrap();
        assert_eq!(index.record(idx).size, 99);
        assert_eq!(index.record(idx).mtime, 7);
    }
}
