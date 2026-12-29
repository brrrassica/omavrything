//! The daemon's index manager: an owned index that can be evicted to a
//! memory-mapped snapshot image and reloaded on demand.
//!
//! While evicted, only the mapping, a resident path -> index map, and compact
//! parent -> child links remain resident; queries scan the image (merged with a
//! small delta of live updates) and the watcher records changes in the delta.
//! The owned index is materialized again when a mutation needs it, and evicted
//! again when idle.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use memmap2::Mmap;
use omavrything_core::index::{
    DeltaIndex, Index, MemoryBreakdown, PathIndex, Root, SearchOutcome, SubtreeIndex,
};
use omavrything_core::live::{self, FsEvent};
use omavrything_core::scan::ScanConfig;
use omavrything_core::snapshot::{self, RootIdentity, SectionMap};
use tracing::warn;

use crate::SNAPSHOT_LOCK;

/// Fold the delta into the owned index once it holds this many changes, so it
/// stays bounded under heavy filesystem churn.
const DELTA_FOLD_THRESHOLD: usize = 50_000;

/// How many watch events one state write lock covers in
/// [`IndexManager::apply_events`].
///
/// A sync wave drains thousands of events; taking the lock once per event
/// makes a queued search race every handoff, while taking it once for the
/// whole batch would hold it across hundreds. A sub-batch bounds the hold
/// (64 cheap mutations) while cutting the handoffs ~64x (issue 154).
const EVENT_SUB_BATCH: usize = 64;

/// The resident index state.
enum State {
    /// The owned index is resident and mutable. Boxed so the enum stays small
    /// (the `Image` variant is a mapping plus a map).
    Owned(Box<Index>),
    /// The index is evicted: only the mapping and the resident path map remain.
    ///
    /// `sections` caches the section layout from the checksum-validated
    /// parse at eviction time. `IndexImage::from_bytes` verifies an FNV-1a
    /// checksum over the whole snapshot body, so re-parsing per call would
    /// let an event (or an unauthenticated local caller) force repeated
    /// O(snapshot) hashing; with the layout cached, `apply_events`' evicted
    /// branch uses `image_from_sections`, which borrows the arenas from the
    /// mapping with no copy and no re-hash, and `GetStatus`/`ListRoots`
    /// read the `roots`/`len` caches and stay O(1). The mmap is never
    /// mutated in place, so the cached layout cannot go stale.
    Image {
        mmap: Arc<Mmap>,
        /// Boxed: the two hash maps are by far the largest fields, and keeping
        /// them inline would make this variant ~216 bytes against the 8-byte
        /// `Owned(Box<Index>)` (clippy::large_enum_variant). Neither the
        /// `RwLock<State>` nor a moved state should carry that size.
        by_path: Box<PathIndex>,
        /// Base-image parent -> child links, so an evicted directory removal
        /// resolves its descendants without scanning the whole image.
        subtree: Box<SubtreeIndex>,
        sections: SectionMap,
        roots: Vec<Root>,
        len: usize,
    },
}

/// RAII guard for `searches_in_flight`: decrements the counter on drop, so a
/// panic unwinding out of the search path (the daemon contains panics per
/// request) cannot leak the count — compaction is gated on the count being
/// zero, and a leaked count would permanently disable it.
struct SearchInFlight<'a>(&'a AtomicUsize);

impl Drop for SearchInFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Owns the index and its eviction lifecycle.
pub struct IndexManager {
    state: RwLock<State>,
    delta: RwLock<DeltaIndex>,
    snapshot_path: Option<PathBuf>,
    identities: RwLock<Vec<RootIdentity>>,
    /// Millis since `start` of the last query or mutation, for idle eviction.
    last_activity: AtomicU64,
    /// Whether the initial index is still being built in the background. While
    /// set, searches return an empty page with the `loading` flag so clients
    /// can show a warming-up state instead of a silently empty index.
    loading: AtomicBool,
    /// Whether a background materialization of an evicted index is in flight,
    /// so concurrent queries start at most one.
    materializing: AtomicBool,
    /// Incremented by every mutation that changes the owned index (an event,
    /// a rescan apply, a root add/remove, a delta fold, a replace). Eviction
    /// drops the state write lock across the snapshot I/O and afterwards
    /// checks this counter: if it moved, the encoded bytes are stale and the
    /// eviction is discarded (issue 117).
    mutations: AtomicU64,
    /// Queries currently between their read-lock attempt and its release.
    /// The mutation path defers compaction while this is non-zero (issue 154):
    /// compaction is a threshold-gated optimization, so skipping it while a
    /// search is queued keeps the lock cheap to acquire for that search.
    searches_in_flight: AtomicUsize,
    start: Instant,
}

impl IndexManager {
    pub fn new(
        index: Index,
        identities: Vec<RootIdentity>,
        snapshot_path: Option<PathBuf>,
    ) -> Self {
        Self {
            state: RwLock::new(State::Owned(Box::new(index))),
            delta: RwLock::new(DeltaIndex::new()),
            snapshot_path,
            identities: RwLock::new(identities),
            last_activity: AtomicU64::new(0),
            loading: AtomicBool::new(false),
            materializing: AtomicBool::new(false),
            mutations: AtomicU64::new(0),
            searches_in_flight: AtomicUsize::new(0),
            start: Instant::now(),
        }
    }

    /// Set the initial-load flag.
    pub fn set_loading(&self, loading: bool) {
        self.loading.store(loading, Ordering::Relaxed);
    }

    /// Whether the initial index is still being built in the background.
    pub fn is_loading(&self) -> bool {
        self.loading.load(Ordering::Relaxed)
    }

    /// Swap a fully built index into the manager, replacing the (empty)
    /// warming-up index, and clear the loading flag.
    ///
    /// This is the hand-off point of the non-blocking startup: the socket and
    /// D-Bus serve an empty index while the scan runs; when it lands, every
    /// subsequent query sees the real index.
    pub fn replace_index(&self, index: Index, identities: Vec<RootIdentity>) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        *state = State::Owned(Box::new(index));
        *self.identities.write().unwrap_or_else(|e| e.into_inner()) = identities;
        // The index changed; a concurrent eviction's encoded bytes are stale
        // after this point.
        self.mutations.fetch_add(1, Ordering::Relaxed);
        self.loading.store(false, Ordering::Relaxed);
    }

    /// Record user activity, resetting the idle-eviction timer.
    ///
    /// Only user-driven work should call this: a query, or a mutation the user
    /// requested through the control interface. Background indexing, snapshot
    /// writes, and materialization must not, because they are not user
    /// activity and touching on them starves the evictor exactly like
    /// filesystem events did before rc8.
    pub fn touch(&self) {
        self.last_activity
            .store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// Run a query. Returns the outcome and whether the index is still loading.
    ///
    /// When the index is evicted, this returns an empty page with `loading` set
    /// and does **not** scan the image: a linear scan of a multi-million-record
    /// image takes seconds (measured 8–16 s at 1.38 M), which is far too slow
    /// for an interactive query. The caller should start a background
    /// materialization with [`IndexManager::ensure_resident`]; the next query
    /// is then served from the owned index at full speed.
    pub fn search(&self, query: &str, limit: usize, offset: usize) -> (SearchOutcome, bool) {
        self.touch();
        // Counted before the read-lock attempt so the mutation path sees a
        // search that is still *waiting* for the lock, not just one already
        // holding it (issue 154). The decrement is RAII: the daemon contains
        // panics, so a panic unwinding out of the search path would skip a
        // bare fetch_sub and leak the count — compaction (gated on the count
        // being zero) would then never run again.
        self.searches_in_flight.fetch_add(1, Ordering::Relaxed);
        let _in_flight = SearchInFlight(&self.searches_in_flight);
        let loading = self.is_loading();
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        let outcome = match &*state {
            State::Owned(index) => (index.search(query, limit, offset), loading),
            State::Image { .. } => (SearchOutcome::default(), true),
        };
        drop(state);
        outcome
    }

    /// If the index is evicted, start a background materialization and return
    /// `true` (the caller should report `loading`). Returns `false` when the
    /// index is resident; returns `true` when a materialization is already in
    /// flight, so concurrent queries start at most one.
    ///
    /// The materialization folds the delta in and swaps the owned index back
    /// in, so the next query is served at full speed. It runs on its own thread
    /// because it takes ~1–2 s at 1.38 M records; the query that triggered it
    /// returns immediately with `loading` instead of blocking.
    pub fn ensure_resident(self: &Arc<Self>) -> bool {
        if !self.is_evicted() {
            return false;
        }
        if self.materializing.swap(true, Ordering::AcqRel) {
            return true;
        }
        let this = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("omavry-materialize".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    this.with_index_mut(|_| {});
                }));
                this.materializing.store(false, Ordering::Release);
                if let Err(payload) = result {
                    std::panic::resume_unwind(payload);
                }
            });
        if spawned.is_err() {
            self.materializing.store(false, Ordering::Release);
        }
        true
    }

    /// Apply a filesystem event to the index (owned) or the delta (evicted).
    ///
    /// Filesystem events never count as activity: "idle" means the user is
    /// not searching, not that the filesystem is quiet. A desktop fires
    /// inotify events (real changes, excluded paths, metadata noise) far more
    /// often than a typical idle period, and touching on any of them starves
    /// the idle evictor so the index never evicts and the resident set never
    /// falls. While evicted, events accumulate in the delta (folded
    /// back when it grows past [`DELTA_FOLD_THRESHOLD`]), so eviction under
    /// churn is safe.
    ///
    /// Apply a drained watch batch. Events are applied in sub-batches of
    /// [`EVENT_SUB_BATCH`] under one state write lock each (issue 154).
    /// Taking the lock per event makes a search queued during a sync wave
    /// race every handoff; taking it once for the whole batch would hold it
    /// across hundreds of events. Each sub-batch is dispatched on the state
    /// *as of the lock*, so a batch straddling an eviction or fold is handled
    /// exactly as the per-event path would.
    pub fn apply_events(&self, events: &[FsEvent], config: &ScanConfig) -> bool {
        let mut changed = false;
        for chunk in events.chunks(EVENT_SUB_BATCH) {
            changed |= self.apply_events_locked(chunk, config);
        }
        changed
    }

    /// Apply events under one state write lock. See [`Self::apply_events`].
    fn apply_events_locked(&self, events: &[FsEvent], config: &ScanConfig) -> bool {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        // Fold the delta into the owned index when it grows past the threshold,
        // so it stays bounded under heavy churn. The idle timer evicts again.
        // Checked once per sub-batch: the delta may exceed the threshold by up
        // to the sub-batch size first, which is bounded and harmless.
        let mut fold = false;
        for event in events {
            match &mut *state {
                State::Owned(index) => {
                    changed |= live::apply(index, event, config);
                    // The arenas are append-only, so sustained create/remove
                    // churn leaves tombstones behind. Compact once they
                    // dominate, so the owned index stays bounded even when
                    // snapshots are disabled (the same retention bug the
                    // evicted delta had) — but not while a search is queued
                    // behind this very lock (issue 154): compaction is
                    // threshold-gated, so deferring it to the next sub-batch
                    // or the next save is safe.
                    if self.searches_in_flight.load(Ordering::Relaxed) == 0 {
                        index.compact_if_needed();
                    }
                    // The index changed; a concurrent eviction's encoded bytes
                    // are stale after this point.
                    self.mutations.fetch_add(1, Ordering::Relaxed);
                }
                State::Image {
                    mmap,
                    by_path,
                    subtree,
                    sections,
                    ..
                } => {
                    // Reuse the layout validated at eviction: borrowing the arenas
                    // from the mapping is O(1) and does not re-hash the snapshot per
                    // event (issue 55).
                    let Ok(view) = sections.view(&mmap[..]) else {
                        continue;
                    };
                    let delta_changed = {
                        let mut delta = self.delta.write().unwrap_or_else(|e| e.into_inner());
                        live::apply_delta_with_subtree(
                            &mut delta,
                            by_path,
                            subtree,
                            view.records(),
                            view.paths(),
                            event,
                            config,
                        )
                    };
                    changed |= delta_changed;
                    fold |= self.delta.read().unwrap_or_else(|e| e.into_inner()).len()
                        >= DELTA_FOLD_THRESHOLD;
                }
            }
        }
        if fold {
            let owned = self.materialize(&state);
            *state = State::Owned(Box::new(owned));
            // The index changed; a concurrent eviction's encoded bytes are
            // stale after this point.
            self.mutations.fetch_add(1, Ordering::Relaxed);
        }
        changed
    }

    /// Run `f` with mutable access to the owned index, materializing it (and
    /// folding the delta) if the index is evicted.
    ///
    /// This does **not** reset the idle-eviction timer: it is used by
    /// background indexing, snapshot encoding, and materialization, none of
    /// which are user activity. User-driven callers must call [`touch`] at
    /// their entry point.
    pub fn with_index_mut<R>(&self, f: impl FnOnce(&mut Index) -> R) -> R {
        self.with_index_mut_generation(f).0
    }

    /// As [`Self::with_index_mut`], but also return the generation after `f`.
    ///
    /// The generation is read while the state write lock is still held, so an
    /// event cannot land between the mutation and the read and make bytes that
    /// omit it look current (issue 133). Snapshot writers use this to pair
    /// encoded bytes with the generation they must re-check before publishing.
    pub fn with_index_mut_generation<R>(&self, f: impl FnOnce(&mut Index) -> R) -> (R, u64) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if matches!(&*state, State::Image { .. }) {
            let owned = self.materialize(&state);
            *state = State::Owned(Box::new(owned));
        }
        let result = match &mut *state {
            State::Owned(index) => {
                let result = f(index);
                // The index may have changed under `f`; a concurrent
                // eviction's encoded bytes are stale after this point.
                self.mutations.fetch_add(1, Ordering::Relaxed);
                result
            }
            State::Image { .. } => unreachable!("materialized above"),
        };
        let generation = self.mutations.load(Ordering::Relaxed);
        (result, generation)
    }

    /// Build an owned index from the evicted image, folding the delta in.
    ///
    /// The layout was validated at eviction, but the mapping is a file another
    /// process (or bit rot) can corrupt afterwards. A failed re-parse must not
    /// panic the daemon: recover from the snapshot file's `.prev` fallback, or
    /// start from an empty index while keeping the pending delta (issue 129).
    fn materialize(&self, state: &State) -> Index {
        let State::Image { mmap, sections, .. } = state else {
            unreachable!("materialize called on an owned index");
        };
        // The checksum was verified when `sections` was built at eviction;
        // re-parse from the cached layout instead of re-hashing (issue 55).
        let mut index = match sections.image(&mmap[..]) {
            Ok(image) => image.to_index(),
            Err(err) => {
                warn!(
                    error = %err,
                    "evicted snapshot image is corrupt; recovering"
                );
                self.recover_evicted_index()
            }
        };
        let delta = self.delta.read().unwrap_or_else(|e| e.into_inner());
        index.apply_delta(&delta);
        drop(delta);
        self.delta
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        index
    }

    /// Last-resort recovery when the evicted mapping can no longer be parsed.
    /// `snapshot::load` tries the primary file and then its `.prev` copy, so a
    /// good previous generation is preferred over losing the index entirely.
    fn recover_evicted_index(&self) -> Index {
        if let Some(path) = &self.snapshot_path {
            match snapshot::load(path) {
                Ok((index, _)) => {
                    warn!(path = %path.display(), "recovered index from the snapshot fallback");
                    return index;
                }
                Err(err) => warn!(
                    error = %err,
                    path = %path.display(),
                    "snapshot fallback could not be loaded"
                ),
            }
        }
        warn!("evicted image could not be recovered; starting from an empty index");
        Index::new()
    }

    /// Evict the owned index to a memory-mapped snapshot. Returns whether the
    /// index is now evicted. A no-op returning `false` when already evicted,
    /// when there is no snapshot path, or when the snapshot cannot be written.
    pub fn evict(&self) -> bool {
        // The snapshot I/O (`write_atomic`'s temp file + two `fsync`s, the
        // mapping, and the whole-snapshot checksum) must not run under the
        // state write lock: every socket search takes that lock reading, so
        // a million-record evict would freeze all interactive queries for
        // the duration (issue 117). Only the encode and the final swap take
        // the write lock.
        //
        // The I/O still serializes on SNAPSHOT_LOCK: `write_atomic` uses a
        // fixed temp path and requires concurrent writers to serialize, and
        // holding the lock across the encode prevents a periodic or shutdown
        // save from overwriting this newer snapshot on disk (issue 54). Every
        // snapshot writer follows this one lock order (snapshot lock before
        // state lock) so there is no deadlock cycle.
        let _snapshot_guard = SNAPSHOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Encode under the write lock: the encode borrows the arenas, and
        // encoding from a moved-out index would need a placeholder state that
        // mutations could reach. The I/O below runs without the state lock.
        let state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let State::Owned(index) = &*state else {
            return false;
        };
        let Some(path) = &self.snapshot_path else {
            return false;
        };
        let ids = self
            .identities
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let bytes = snapshot::encode(index, &ids);
        // The generation after the encode: if any mutation lands while the
        // lock is dropped below, the encoded bytes are stale and the eviction
        // is discarded rather than swapping in an out-of-date image.
        let generation = self.mutations.load(Ordering::Relaxed);
        drop(state);
        if snapshot::write_atomic(&bytes, path).is_err() {
            return false;
        }
        drop(bytes);
        let Ok(file) = File::open(path) else {
            return false;
        };
        // SAFETY: the snapshot is written atomically (temp file + rename), so a
        // mapped file is never mutated in place.
        let Ok(mmap) = (unsafe { Mmap::map(&file) }) else {
            return false;
        };
        // Validate the mapping once: `sections_from_bytes` verifies the header
        // and the whole-snapshot checksum and returns the section layout;
        // `image` materializes the arenas and metadata from it without
        // re-hashing. The layout is cached in the state so per-event reads are
        // O(1) (issue 55).
        let Ok(sections) = snapshot::sections_from_bytes(&mmap[..]) else {
            return false;
        };
        let Ok(image) = sections.image(&mmap[..]) else {
            return false;
        };
        let by_path = PathIndex::build(image.records(), image.paths());
        let subtree = SubtreeIndex::build_image(image.records());
        // Cache the metadata the unauthenticated status methods need, so they
        // do not re-parse (and re-checksum) the mapping on every call.
        let roots = image.roots().to_vec();
        let len = image.len();
        // Re-verify before the swap: the state must still be the owned index
        // the bytes were encoded from, and nothing may have mutated it while
        // the lock was dropped (an event, a rescan, or a materialization).
        // Otherwise keep the owned index and report no eviction; the evictor
        // retries and the next encode picks up the newer state.
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if self.mutations.load(Ordering::Relaxed) != generation {
            return false;
        }
        if !matches!(&*state, State::Owned(_)) {
            return false;
        }
        // Dropping the replaced index here frees the arenas; the write lock is
        // held for the swap itself, as before.
        let State::Owned(index) = std::mem::replace(
            &mut *state,
            State::Image {
                mmap: Arc::new(mmap),
                by_path: Box::new(by_path),
                subtree: Box::new(subtree),
                sections,
                roots,
                len,
            },
        ) else {
            unreachable!("checked State::Owned above");
        };
        drop(index);
        true
    }

    /// Seconds since the last query or mutation, capped at `cap`. Used by the
    /// evictor to sleep until the idle deadline instead of polling blindly.
    pub fn idle_secs(&self, cap: u64) -> u64 {
        let last = self.last_activity.load(Ordering::Relaxed);
        let now = self.start.elapsed().as_millis() as u64;
        now.saturating_sub(last).min(cap.saturating_mul(1000)) / 1000
    }

    /// Evict the index if no user activity has occurred for `idle_secs`.
    /// Returns whether the index is now evicted. A no-op returning `false` when
    /// `idle_secs` is 0, the index is already evicted, the idle deadline has
    /// not passed, or the snapshot cannot be written.
    pub fn evict_if_idle(&self, idle_secs: u64) -> bool {
        if idle_secs == 0 || self.is_evicted() {
            return false;
        }
        let last = self.last_activity.load(Ordering::Relaxed);
        let now = self.start.elapsed().as_millis() as u64;
        if now.saturating_sub(last) < idle_secs.saturating_mul(1000) {
            return false;
        }
        self.evict()
    }

    /// Reclaim slack in the owned index, if it is resident. A no-op when the
    /// index is evicted (the mapping has no reclaimable slack).
    pub fn shrink_if_owned(&self) -> bool {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        match &mut *state {
            State::Owned(index) => index.shrink_if_slack(),
            State::Image { .. } => false,
        }
    }

    /// Whether the delta holds any pending change.
    pub fn has_pending_delta(&self) -> bool {
        !self
            .delta
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Test-only view of the delta's retained size: `(records, memory_bytes)`.
    /// Retained records include tombstones, so this is what the retained-memory
    /// bound is asserted against.
    #[cfg(test)]
    pub fn delta_retained(&self) -> (usize, u64) {
        let delta = self.delta.read().unwrap_or_else(|e| e.into_inner());
        (delta.records().len(), delta.memory_bytes())
    }

    /// Whether the index is currently evicted.
    pub fn is_evicted(&self) -> bool {
        matches!(
            &*self.state.read().unwrap_or_else(|e| e.into_inner()),
            State::Image { .. }
        )
    }

    /// The roots.
    pub fn roots(&self) -> Vec<Root> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        match &*state {
            State::Owned(index) => index.roots().to_vec(),
            // Cached at eviction time: no re-parse (and no O(snapshot) checksum)
            // on this unauthenticated path.
            State::Image { roots, .. } => roots.clone(),
        }
    }

    /// The number of live records.
    pub fn len(&self) -> usize {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        match &*state {
            State::Owned(index) => index.len(),
            // Cached at eviction time (see `roots`).
            State::Image { len, .. } => *len,
        }
    }

    /// An estimate of the resident bytes held by the index.
    pub fn memory_bytes(&self) -> u64 {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        match &*state {
            State::Owned(index) => index.memory_bytes(),
            State::Image {
                mmap,
                by_path,
                subtree,
                ..
            } => {
                let delta = self.delta.read().unwrap_or_else(|e| e.into_inner());
                mmap.len() as u64
                    + by_path.memory_bytes()
                    + subtree.memory_bytes()
                    + delta.memory_bytes()
            }
        }
    }

    /// An estimate of the resident (capacity) bytes held by the index.
    pub fn capacity_bytes(&self) -> u64 {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        match &*state {
            State::Owned(index) => index.capacity_bytes(),
            State::Image {
                mmap,
                by_path,
                subtree,
                ..
            } => mmap.len() as u64 + by_path.memory_bytes() + subtree.memory_bytes(),
        }
    }

    /// A per-component memory breakdown. Zeroed when the index is evicted (the
    /// owned arenas are not resident).
    pub fn memory_breakdown(&self) -> MemoryBreakdown {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        match &*state {
            State::Owned(index) => index.memory_breakdown(),
            State::Image { .. } => MemoryBreakdown::default(),
        }
    }

    /// Publish `bytes` only if no mutation landed after `generation`.
    ///
    /// Holds `SNAPSHOT_LOCK` across the write so an eviction cannot interleave
    /// on the fixed temp path, then re-checks the generation immediately before
    /// writing. A stale snapshot is checksum-valid but permanently omits the
    /// newer event, and its `.prev` rename hides the better copy (issue 133), so
    /// discarding it is the only safe outcome.
    pub fn write_snapshot_if_current(
        &self,
        bytes: &[u8],
        generation: u64,
        path: &Path,
    ) -> io::Result<bool> {
        let _snapshot_guard = SNAPSHOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if self.mutations.load(Ordering::Relaxed) != generation {
            return Ok(false);
        }
        snapshot::write_atomic(bytes, path)?;
        Ok(true)
    }

    /// Encode the snapshot and return it with the generation it reflects.
    pub fn encode_with_generation(&self) -> (Vec<u8>, u64) {
        let ids = self
            .identities
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.with_index_mut_generation(|index| snapshot::encode(index, &ids))
    }

    /// The root identities.
    pub fn identities(&self) -> Vec<RootIdentity> {
        self.identities
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omavrything_core::index::FsKind;
    use std::path::Path;

    fn temp_dir(tag: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("omavrything-mgr-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    fn sample() -> Index {
        let mut index = Index::new();
        index.add_root(Path::new("/"), FsKind::Other);
        index.insert(Path::new("/home/report.pdf"), false, 10, 1);
        index.insert(Path::new("/home/notes.md"), false, 20, 2);
        index
    }

    // The snapshot section table layout, mirrored here so the test can corrupt
    // a record in the mmap the same way bit rot would (parent = out of range).
    fn set_record_parent(bytes: &mut [u8], record: usize, parent: u32) {
        const HEADER_FIXED: usize = 20;
        const SECTION_ENTRY: usize = 24;
        const SECTION_RECORDS: u32 = 2;
        const RECORD_BYTES: usize = 20;
        let count = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        for i in 0..count {
            let base = HEADER_FIXED + i * SECTION_ENTRY;
            let kind = u32::from_le_bytes(bytes[base..base + 4].try_into().unwrap());
            if kind != SECTION_RECORDS {
                continue;
            }
            let offset =
                u64::from_le_bytes(bytes[base + 8..base + 16].try_into().unwrap()) as usize;
            let field = offset + 8 + record * RECORD_BYTES + 8;
            bytes[field..field + 4].copy_from_slice(&parent.to_le_bytes());
            return;
        }
        panic!("snapshot has no records section");
    }

    #[test]
    fn evicted_roots_and_len_are_served_from_the_cache() {
        // `GetStatus` and `ListRoots` are callable by every local UID without
        // polkit. When evicted, they must read the metadata cached at eviction
        // time rather than re-parsing (and re-checksumming) the whole snapshot
        // on every call.
        let dir = temp_dir("evict-meta");
        let snap = dir.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap));

        let roots_before = manager.roots();
        let len_before = manager.len();
        assert_eq!(len_before, 3); // root + report.pdf + notes.md

        manager.evict();
        assert!(manager.is_evicted());

        // The cached metadata matches the owned index exactly, and repeated
        // calls are stable.
        assert_eq!(manager.roots().len(), roots_before.len());
        assert_eq!(manager.roots()[0].path, roots_before[0].path);
        assert_eq!(manager.len(), len_before);
        assert_eq!(manager.len(), len_before);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evict_then_search_reports_loading_and_materializes() {
        let dir = temp_dir("evict");
        let snap = dir.join("index.snapshot");
        let manager = Arc::new(IndexManager::new(sample(), Vec::new(), Some(snap.clone())));

        assert!(!manager.is_evicted());
        manager.evict();
        assert!(manager.is_evicted());

        // An evicted query reports `loading` and does not scan the image (a
        // linear scan of a multi-million-record image takes seconds).
        let (outcome, loading) = manager.search("report", 10, 0);
        assert!(loading);
        assert_eq!(outcome.hits.len(), 0);

        // `ensure_resident` starts a background materialization; wait for it.
        assert!(manager.ensure_resident());
        for _ in 0..200 {
            if !manager.is_evicted() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!manager.is_evicted(), "the index must be materialized");

        // The next query is served from the owned index at full speed.
        let (outcome, loading) = manager.search("report", 10, 0);
        assert!(!loading);
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(outcome.hits[0].path, "/home/report.pdf");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_index_mut_materializes_and_folds_the_delta() {
        let dir = temp_dir("materialize");
        let snap = dir.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap.clone()));
        manager.evict();

        // A live update while evicted goes to the delta.
        let config = ScanConfig::with_roots(vec![PathBuf::from("/")]);
        manager.apply_events(
            &[FsEvent::Removed(PathBuf::from("/home/notes.md"))],
            &config,
        );

        // An evicted query reports `loading`; the delta is folded on
        // materialization, not scanned here.
        let (outcome, loading) = manager.search("notes", 10, 0);
        assert!(loading);
        assert_eq!(outcome.total, 0);

        // Materializing folds the delta into the owned index.
        let len = manager.with_index_mut(|index| index.len());
        assert!(!manager.is_evicted());
        assert_eq!(len, 2); // root + report.pdf
        assert!(
            manager
                .with_index_mut(|index| index.find(Path::new("/home/notes.md")))
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_filesystem_event_never_resets_the_idle_timer() {
        // "Idle" means the user is not searching, not that the filesystem is
        // quiet: the desktop fires inotify events far more often than the
        // idle period, and touching on any of them starves the evictor
        // (twelfth E2E run).
        let dir = temp_dir("event-touch");
        let snap = dir.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap));
        let config = ScanConfig::with_roots(vec![PathBuf::from("/")]);

        // An ignored event (the path does not exist).
        assert!(!manager.apply_events(
            &[FsEvent::Modified(PathBuf::from("/home/does-not-exist"))],
            &config
        ));

        // A real change.
        let file = dir.join("real.txt");
        std::fs::write(&file, b"contents").unwrap();
        assert!(manager.apply_events(&[FsEvent::Created(file)], &config));

        assert_eq!(
            manager.last_activity.load(Ordering::Relaxed),
            0,
            "a filesystem event must not count as activity"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_index_mut_does_not_reset_the_idle_timer() {
        // Background indexing, snapshot encoding, and materialization all go
        // through `with_index_mut`; none of them are user activity, so none of
        // them may starve the evictor.
        let dir = temp_dir("mut-touch");
        let snap = dir.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap));

        manager.with_index_mut(|index| index.len());

        assert_eq!(
            manager.last_activity.load(Ordering::Relaxed),
            0,
            "a background mutation must not count as activity"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evict_reports_failure_when_the_snapshot_cannot_be_written() {
        let dir = temp_dir("evict-fail");
        // Make the snapshot's parent a regular file so `create_dir_all` fails.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let snap = blocker.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap));

        assert!(!manager.evict(), "a failed write must not report eviction");
        assert!(!manager.is_evicted());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_evicted_manager_bounds_delta_retention_under_create_remove_churn() {
        // The retained-memory finding: while the index is evicted, a processed
        // create followed by a deletion of an initially absent path nets zero
        // live changes but must not grow the delta without bound.
        let dir = temp_dir("delta-retention");
        let snap = dir.join("index.snapshot");
        let manager = Arc::new(IndexManager::new(sample(), Vec::new(), Some(snap)));
        manager.evict();
        assert!(manager.is_evicted(), "the manager must start evicted");

        let config = ScanConfig::with_roots(vec![PathBuf::from("/")]);
        let root = dir.join("churn");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("tmp-file-with-a-reasonably-long-name.txt");

        for _ in 0..300 {
            // Create the file so `symlink_metadata` succeeds, then process the
            // event and remove it again.
            std::fs::write(&file, b"x").unwrap();
            manager.apply_events(&[FsEvent::Created(file.clone())], &config);
            std::fs::remove_file(&file).unwrap();
            manager.apply_events(&[FsEvent::Removed(file.clone())], &config);

            // The logical delta stays empty after each complete cycle...
            assert!(
                !manager.has_pending_delta(),
                "a create/remove cycle must net zero live changes"
            );
            // ...and the retained records/bytes stay bounded regardless of how
            // many cycles have run.
            let (records, bytes) = manager.delta_retained();
            assert!(
                records <= 128,
                "retained delta records grew to {records} after churn"
            );
            assert!(bytes < 16 * 1024, "retained delta bytes grew to {bytes}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_evict_and_save_serialize_on_the_snapshot_lock() {
        // Issue 54: eviction's snapshot write and the periodic save share the
        // fixed `<snapshot>.tmp` path, so concurrent writers must serialize.
        // Without serialization one of the `write_atomic` calls fails on the
        // `O_EXCL` in `open_private`. Run evictors and savers together and
        // require every save to succeed and the final snapshot to decode.
        let dir = temp_dir("evict-save-race");
        let snap = dir.join("index.snapshot");
        let manager = Arc::new(IndexManager::new(sample(), Vec::new(), Some(snap.clone())));

        let mut handles = Vec::new();
        for i in 0..4 {
            let m = Arc::clone(&manager);
            let path = snap.clone();
            handles.push(std::thread::spawn(move || {
                if i % 2 == 0 {
                    // A saver: the `run_snapshot` pattern (lock, encode, write).
                    let mut failures = 0usize;
                    for _ in 0..30 {
                        let _guard = SNAPSHOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                        let ids = m.identities();
                        let bytes = m.with_index_mut(|idx| snapshot::encode(idx, &ids));
                        if snapshot::write_atomic(&bytes, &path).is_err() {
                            failures += 1;
                        }
                    }
                    failures
                } else {
                    // An evictor: materialize (as a query would), then evict.
                    for _ in 0..30 {
                        m.with_index_mut(|_| {});
                        let _ = m.evict();
                    }
                    0
                }
            }));
        }
        let failures: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(
            failures, 0,
            "a serialized snapshot writer must never fail on the shared temp path"
        );

        // The on-disk snapshot is a complete, valid image either way.
        assert!(
            snapshot::load(&snap).is_ok(),
            "the final snapshot must decode"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evict_if_idle_returns_the_real_eviction_result() {
        let dir = temp_dir("evict-result");
        let snap = dir.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap));

        // The manager starts with `last_activity = 0`; wait past the deadline.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(manager.evict_if_idle(1));
        assert!(manager.is_evicted());

        // A second call is a no-op: the index is already evicted.
        assert!(!manager.evict_if_idle(1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_evicted_image_materializes_without_panicking() {
        // Issue 129: the checksum was checked at eviction, but the mapped file
        // can be corrupted afterwards. `expect("evicted image is valid")` used
        // to panic the daemon thread on the next mutation.
        let dir = temp_dir("corrupt-evict");
        let snap = dir.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap.clone()));
        manager.evict();
        assert!(manager.is_evicted());

        // Break parent links in the mapping without changing the file length.
        let mut bytes = std::fs::read(&snap).unwrap();
        set_record_parent(&mut bytes, 1, u32::MAX - 1);
        set_record_parent(&mut bytes, 2, u32::MAX - 2);
        std::fs::write(&snap, &bytes).unwrap();

        // The O(1) evicted event path must drop the corrupt record, not panic
        // while rebuilding its full path (issue 136).
        let config = ScanConfig::with_roots(vec![PathBuf::from("/")]);
        manager.apply_events(
            &[FsEvent::Removed(PathBuf::from("/home/notes.md"))],
            &config,
        );
        assert!(
            manager.is_evicted(),
            "a dropped corrupt event leaves the image"
        );

        // Materialization must also recover instead of panicking (issue 129).
        let len = manager.with_index_mut(|index| index.len());
        assert!(!manager.is_evicted(), "the bad image must be dropped");
        assert!(
            len <= 3,
            "recovery may be empty or from .prev, never larger"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_snapshot_bytes_are_not_published() {
        // Issue 133: an event between encode and write used to be lost in a
        // checksum-valid snapshot, whose .prev rename also hid the better copy.
        let dir = temp_dir("stale-snapshot");
        let snap = dir.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap.clone()));

        let ids = manager.identities();
        let (stale, generation) =
            manager.with_index_mut_generation(|index| snapshot::encode(index, &ids));

        // A mutation lands after the encode.
        let config = ScanConfig::with_roots(vec![PathBuf::from("/")]);
        assert!(manager.apply_events(
            &[FsEvent::Removed(PathBuf::from("/home/notes.md"))],
            &config
        ));

        assert!(
            !manager
                .write_snapshot_if_current(&stale, generation, &snap)
                .unwrap(),
            "stale bytes must be discarded"
        );
        assert!(
            snapshot::load(&snap).is_err(),
            "no snapshot should have been published"
        );

        // A fresh encode with the current generation is published normally.
        let ids = manager.identities();
        let (fresh, generation) =
            manager.with_index_mut_generation(|index| snapshot::encode(index, &ids));
        assert!(
            manager
                .write_snapshot_if_current(&fresh, generation, &snap)
                .unwrap()
        );
        assert!(snapshot::load(&snap).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_events_matches_per_event_application() {
        // A batch containing creates and a removal must end in the same state
        // as applying the events one by one (issue 154).
        let dir = temp_dir("batch-per-event");
        let config = ScanConfig::with_roots(vec![PathBuf::from("/")]);
        let alpha = dir.join("alpha.txt");
        let beta = dir.join("beta.txt");
        std::fs::write(&alpha, b"alpha").unwrap();
        std::fs::write(&beta, b"beta").unwrap();
        let batch = vec![
            FsEvent::Created(alpha),
            FsEvent::Created(beta),
            FsEvent::Removed(PathBuf::from("/home/notes.md")),
        ];

        let mut one_by_one = sample();
        for event in &batch {
            live::apply(&mut one_by_one, event, &config);
        }

        let manager = IndexManager::new(sample(), Vec::new(), None);
        assert!(manager.apply_events(&batch, &config));

        // Same live set either way: the removed record is gone, the created
        // ones are searchable, and the counts agree.
        assert_eq!(manager.len(), one_by_one.len());
        let (hits_one, _) = IndexManager::new(one_by_one, Vec::new(), None).search("alpha", 10, 0);
        let (hits_batch, _) = manager.search("alpha", 10, 0);
        assert_eq!(hits_one.hits.len(), 1);
        assert_eq!(hits_batch.hits.len(), hits_one.hits.len());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_events_straddling_an_eviction_lands_in_the_delta() {
        // A sub-batch boundary mid-batch, or an eviction racing the batch,
        // must not lose events: while evicted, they go to the delta and are
        // folded back on materialization.
        let dir = temp_dir("batch-evicted");
        let snap = dir.join("index.snapshot");
        let manager = IndexManager::new(sample(), Vec::new(), Some(snap.clone()));
        manager.evict();
        assert!(manager.is_evicted());

        let config = ScanConfig::with_roots(vec![PathBuf::from("/")]);
        let gamma = dir.join("gamma.txt");
        std::fs::write(&gamma, b"gamma").unwrap();
        let batch = vec![
            FsEvent::Created(gamma),
            FsEvent::Created(PathBuf::from("/home/never-created.txt")),
            FsEvent::Removed(PathBuf::from("/home/report.pdf")),
        ];
        assert!(manager.apply_events(&batch, &config));

        // Materialize synchronously and check every event landed: the created
        // record is searchable, the nonexistent create was a no-op, and the
        // removal is gone.
        manager.with_index_mut(|_| {});
        let (outcome, loading) = manager.search("gamma", 10, 0);
        assert!(!loading);
        assert_eq!(outcome.hits.len(), 1);
        assert!(manager.search("report", 10, 0).0.hits.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn searches_in_flight_returns_to_zero_and_events_still_apply() {
        // The in-flight counter must not leak (it gates compaction deferral,
        // issue 154), and events must apply while a search is counted.
        let dir = temp_dir("in-flight");
        let manager = IndexManager::new(sample(), Vec::new(), None);
        assert_eq!(manager.searches_in_flight.load(Ordering::Relaxed), 0);

        let (outcome, _) = manager.search("report", 10, 0);
        assert_eq!(outcome.hits.len(), 1);
        assert_eq!(manager.searches_in_flight.load(Ordering::Relaxed), 0);

        // While a search is counted, events still apply; compaction is merely
        // deferred to the next save or sub-batch.
        let config = ScanConfig::with_roots(vec![PathBuf::from("/")]);
        let file = dir.join("eps.txt");
        std::fs::write(&file, b"eps").unwrap();
        manager.searches_in_flight.store(1, Ordering::Relaxed);
        assert!(manager.apply_events(&[FsEvent::Created(file)], &config));
        assert_eq!(manager.search("eps", 10, 0).0.hits.len(), 1);
        manager.searches_in_flight.store(0, Ordering::Relaxed);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
