//! Bounded TTL metadata cache (`lookup` + `getattr`) with async singleflight.
//!
//! # Why this exists (lessons from `rclone mount`, OrbStack, Lima/VirtioFS, and JuiceFS)
//!
//! Over a WAN or cross-VM FUSE3 mount (`FsService`), deep path validation
//! (such as a 9-level plugin path like `$CLAUDE_CONFIG_DIR/plugins/cache/...`
//! checked by `stat()` before spawning a hook) executes serial `lookup` and
//! `getattr` round trips whenever kernel dentry/inode caches miss or get
//! invalidated:
//!
//! - Without a user-space positive lookup cache, `lazy: true` mounts (like
//!   `host_fs` roots that skip `PrefetchTree`) hit the remote executor on
//!   every kernel `entry_ttl` expiry or epoch invalidation.
//! - Without in-flight singleflight deduplication, concurrent `stat()` /
//!   `PreToolUse` bursts for the same path send N duplicate WAN RPCs instead
//!   of coalescing onto a single round trip (as `gcsfuse` and `moka`/`quick_cache`
//!   do).
//!
//! [`MetadataCache`] keeps bounded TTL caches for both `(parent_ino, name) ->
//! FsEntry` and `ino -> FsAttr`, folds lookup names on case-insensitive
//! executors (macOS APFS, Windows NTFS), and deduplicates concurrent misses
//! per key using cancellation-safe `tokio::sync::watch` channels.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use needy_api_proto::v1::{FsAttr, FsEntry, FsEventBatch, FsEventKind, FsPrefetchDir};
use tokio::sync::watch;

/// Default maximum number of positive `(parent, name) -> FsEntry` entries kept.
pub const DEFAULT_LOOKUP_CAPACITY: usize = 8192;
/// Default maximum number of `ino -> FsAttr` entries kept.
pub const DEFAULT_ATTR_CAPACITY: usize = 8192;

/// Diagnostic counters for verifying cache hit rates and singleflight
/// coalescing in unit/integration tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MetadataCacheStats {
  pub lookup_hits: u64,
  pub lookup_misses: u64,
  pub lookup_coalesced: u64,
  pub attr_hits: u64,
  pub attr_misses: u64,
  pub attr_coalesced: u64,
}

#[derive(Default)]
struct AtomicStats {
  lookup_hits: AtomicU64,
  lookup_misses: AtomicU64,
  lookup_coalesced: AtomicU64,
  attr_hits: AtomicU64,
  attr_misses: AtomicU64,
  attr_coalesced: AtomicU64,
}

impl AtomicStats {
  fn snapshot(&self) -> MetadataCacheStats {
    MetadataCacheStats {
      lookup_hits: self.lookup_hits.load(Ordering::Relaxed),
      lookup_misses: self.lookup_misses.load(Ordering::Relaxed),
      lookup_coalesced: self.lookup_coalesced.load(Ordering::Relaxed),
      attr_hits: self.attr_hits.load(Ordering::Relaxed),
      attr_misses: self.attr_misses.load(Ordering::Relaxed),
      attr_coalesced: self.attr_coalesced.load(Ordering::Relaxed),
    }
  }
}

struct CachedLookup {
  entry: FsEntry,
  fetched_at: Instant,
}

struct CachedAttr {
  attr: FsAttr,
  fetched_at: Instant,
}

type LookupKey = (u64, String);
type LookupResult = Result<FsEntry, i32>;
type AttrResult = Result<FsAttr, i32>;

struct CacheState {
  lookups: HashMap<LookupKey, CachedLookup>,
  lookup_order: VecDeque<(LookupKey, Instant)>,
  lookup_capacity: usize,

  attrs: HashMap<u64, CachedAttr>,
  attr_order: VecDeque<(u64, Instant)>,
  attr_capacity: usize,

  // NOTICE: Case-insensitive executors (Windows NTFS, macOS APFS) report
  // `FsMounted.case_insensitive = true`. Folding lookup names to lowercase
  // ensures `invalidate_entry(parent, "foo.txt")` evicts a prior lookup cached
  // under `"FOO.TXT"` and coalesces concurrent mixed-case lookups.
  case_insensitive: bool,
  next_leader_id: u64,
  lookup_inflight: HashMap<LookupKey, (u64, watch::Sender<Option<LookupResult>>)>,
  attr_inflight: HashMap<u64, (u64, watch::Sender<Option<AttrResult>>)>,
}

impl CacheState {
  fn next_id(&mut self) -> u64 {
    self.next_leader_id = self.next_leader_id.wrapping_add(1);
    self.next_leader_id
  }

  fn normalize_name(&self, name: &str) -> String {
    if self.case_insensitive {
      name.to_lowercase()
    } else {
      name.to_string()
    }
  }

  fn insert_lookup(&mut self, parent: u64, name: &str, entry: FsEntry, now: Instant) {
    if let Some(attr) = entry.attr {
      self.insert_attr(attr, now);
    }
    if self.lookup_capacity == 0 {
      return;
    }
    let key = (parent, self.normalize_name(name));
    if !self.lookups.contains_key(&key) {
      while self.lookups.len() >= self.lookup_capacity {
        let Some((old_key, old_ts)) = self.lookup_order.pop_front() else {
          break;
        };
        if self.lookups.get(&old_key).is_some_and(|e| e.fetched_at == old_ts) {
          self.lookups.remove(&old_key);
        }
      }
    }
    self.lookups.insert(
      key.clone(),
      CachedLookup {
        entry,
        fetched_at: now,
      },
    );
    self.lookup_order.push_back((key, now));
    if self.lookup_order.len() > self.lookup_capacity.saturating_mul(2) {
      self.lookup_order.retain(|(k, ts)| self.lookups.get(k).is_some_and(|e| e.fetched_at == *ts));
    }
  }

  fn insert_attr(&mut self, attr: FsAttr, now: Instant) {
    if self.attr_capacity == 0 {
      return;
    }
    let ino = attr.ino;
    if !self.attrs.contains_key(&ino) {
      while self.attrs.len() >= self.attr_capacity {
        let Some((old_ino, old_ts)) = self.attr_order.pop_front() else {
          break;
        };
        if self.attrs.get(&old_ino).is_some_and(|e| e.fetched_at == old_ts) {
          self.attrs.remove(&old_ino);
        }
      }
    }
    self.attrs.insert(
      ino,
      CachedAttr {
        attr,
        fetched_at: now,
      },
    );
    self.attr_order.push_back((ino, now));
    if self.attr_order.len() > self.attr_capacity.saturating_mul(2) {
      self.attr_order.retain(|(k, ts)| self.attrs.get(k).is_some_and(|e| e.fetched_at == *ts));
    }
  }
}

/// Removes an in-flight lookup entry if the leader future is dropped before
/// completing (e.g., cancelled by a FUSE interrupt or timeout), preventing
/// waiting callers from hanging.
struct LookupInflightGuard<'a> {
  state: &'a Mutex<CacheState>,
  key: Option<LookupKey>,
  leader_id: u64,
}

impl Drop for LookupInflightGuard<'_> {
  fn drop(&mut self) {
    if let Some(key) = self.key.take() {
      let mut guard = self.state.lock().expect("meta_cache lock poisoned");
      if guard.lookup_inflight.get(&key).is_some_and(|(id, _)| *id == self.leader_id) {
        guard.lookup_inflight.remove(&key);
      }
    }
  }
}

/// Removes an in-flight getattr entry if the leader future is dropped before
/// completing.
struct AttrInflightGuard<'a> {
  state: &'a Mutex<CacheState>,
  ino: Option<u64>,
  leader_id: u64,
}

impl Drop for AttrInflightGuard<'_> {
  fn drop(&mut self) {
    if let Some(ino) = self.ino.take() {
      let mut guard = self.state.lock().expect("meta_cache lock poisoned");
      if guard.attr_inflight.get(&ino).is_some_and(|(id, _)| *id == self.leader_id) {
        guard.attr_inflight.remove(&ino);
      }
    }
  }
}

/// Bounded TTL cache for `lookup` and `getattr` results with per-key async
/// singleflight coalescing.
pub struct MetadataCache {
  state: Mutex<CacheState>,
  stats: AtomicStats,
  /// Monotonic fence incremented whenever a server-pushed [`FsEventBatch`] is
  /// applied; prevents an in-flight RPC that started before the event from
  /// writing stale metadata back into the cache.
  event_seq: AtomicU64,
}

impl Default for MetadataCache {
  fn default() -> Self {
    Self::new(DEFAULT_LOOKUP_CAPACITY, DEFAULT_ATTR_CAPACITY, false)
  }
}

impl MetadataCache {
  /// Creates a metadata cache with the given capacities and case-sensitivity.
  pub fn new(lookup_capacity: usize, attr_capacity: usize, case_insensitive: bool) -> Self {
    Self {
      state: Mutex::new(CacheState {
        lookups: HashMap::new(),
        lookup_order: VecDeque::new(),
        lookup_capacity,
        attrs: HashMap::new(),
        attr_order: VecDeque::new(),
        attr_capacity,
        case_insensitive,
        next_leader_id: 0,
        lookup_inflight: HashMap::new(),
        attr_inflight: HashMap::new(),
      }),
      stats: AtomicStats::default(),
      event_seq: AtomicU64::new(0),
    }
  }

  /// Returns a snapshot of hit/miss/coalesce counters.
  pub fn stats(&self) -> MetadataCacheStats {
    self.stats.snapshot()
  }

  /// Looks up `(parent, name)` in the TTL cache, coalescing concurrent misses
  /// for the same key onto a single `fetch` invocation.
  ///
  /// The caller's `fetch` closure is invoked at most once per concurrent miss
  /// wave; successful results populate both the lookup cache and the inode
  /// attribute cache.
  pub async fn lookup_or_fetch<F, Fut>(&self, parent: u64, name: &str, ttl: Duration, fetch: F) -> LookupResult
  where
    F: FnOnce() -> Fut,
    Fut: Future<Output = LookupResult>,
  {
    let mut fetch_opt = Some(fetch);
    loop {
      let key;
      let leader_tx;
      let mut waiter_rx = None;

      {
        let mut state = self.state.lock().expect("meta_cache lock poisoned");
        key = (parent, state.normalize_name(name));
        if !ttl.is_zero()
          && let Some(cached) = state.lookups.get(&key)
        {
          if cached.fetched_at.elapsed() < ttl {
            let entry = cached.entry;
            self.stats.lookup_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(entry);
          }
          state.lookups.remove(&key);
        }

        if let Some((_, existing_tx)) = state.lookup_inflight.get(&key) {
          waiter_rx = Some(existing_tx.subscribe());
          leader_tx = None;
        } else {
          let (tx, _rx) = watch::channel(None);
          let leader_id = state.next_id();
          state.lookup_inflight.insert(key.clone(), (leader_id, tx.clone()));
          leader_tx = Some((leader_id, tx));
        }
      }

      if let Some(mut rx) = waiter_rx {
        let result = loop {
          if let Some(res) = *rx.borrow() {
            break Some(res);
          }
          if rx.changed().await.is_err() {
            break None;
          }
        };
        if let Some(res) = result {
          self.stats.lookup_coalesced.fetch_add(1, Ordering::Relaxed);
          return res;
        }
        continue;
      }

      let (leader_id, tx) = leader_tx.expect("leader branch must hold watch sender");
      let mut guard = LookupInflightGuard {
        state: &self.state,
        key: Some(key.clone()),
        leader_id,
      };
      self.stats.lookup_misses.fetch_add(1, Ordering::Relaxed);
      let start_seq = self.event_seq.load(Ordering::Acquire);

      let fetch_fn = fetch_opt.take().expect("fetch closure invoked at most once");
      let res = fetch_fn().await;

      {
        let mut state = self.state.lock().expect("meta_cache lock poisoned");
        if state.lookup_inflight.get(&key).is_some_and(|(id, _)| *id == leader_id) {
          state.lookup_inflight.remove(&key);
        }
        guard.key = None;
        if let Ok(entry) = res
          && self.event_seq.load(Ordering::Acquire) == start_seq
        {
          state.insert_lookup(parent, name, entry, Instant::now());
        }
      }
      let _ = tx.send(Some(res));
      return res;
    }
  }

  /// Looks up `ino` in the attribute TTL cache, coalescing concurrent misses
  /// onto a single `fetch` invocation.
  pub async fn getattr_or_fetch<F, Fut>(&self, ino: u64, ttl: Duration, fetch: F) -> AttrResult
  where
    F: FnOnce() -> Fut,
    Fut: Future<Output = AttrResult>,
  {
    let mut fetch_opt = Some(fetch);
    loop {
      let leader_tx;
      let mut waiter_rx = None;

      {
        let mut state = self.state.lock().expect("meta_cache lock poisoned");
        if !ttl.is_zero()
          && let Some(cached) = state.attrs.get(&ino)
        {
          if cached.fetched_at.elapsed() < ttl {
            let attr = cached.attr;
            self.stats.attr_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(attr);
          }
          state.attrs.remove(&ino);
        }

        if let Some((_, existing_tx)) = state.attr_inflight.get(&ino) {
          waiter_rx = Some(existing_tx.subscribe());
          leader_tx = None;
        } else {
          let (tx, _rx) = watch::channel(None);
          let leader_id = state.next_id();
          state.attr_inflight.insert(ino, (leader_id, tx.clone()));
          leader_tx = Some((leader_id, tx));
        }
      }

      if let Some(mut rx) = waiter_rx {
        let result = loop {
          if let Some(res) = *rx.borrow() {
            break Some(res);
          }
          if rx.changed().await.is_err() {
            break None;
          }
        };
        if let Some(res) = result {
          self.stats.attr_coalesced.fetch_add(1, Ordering::Relaxed);
          return res;
        }
        continue;
      }

      let (leader_id, tx) = leader_tx.expect("leader branch must hold watch sender");
      let mut guard = AttrInflightGuard {
        state: &self.state,
        ino: Some(ino),
        leader_id,
      };
      self.stats.attr_misses.fetch_add(1, Ordering::Relaxed);
      let start_seq = self.event_seq.load(Ordering::Acquire);

      let fetch_fn = fetch_opt.take().expect("fetch closure invoked at most once");
      let res = fetch_fn().await;

      {
        let mut state = self.state.lock().expect("meta_cache lock poisoned");
        if state.attr_inflight.get(&ino).is_some_and(|(id, _)| *id == leader_id) {
          state.attr_inflight.remove(&ino);
        }
        guard.ino = None;
        if let Ok(attr) = res
          && self.event_seq.load(Ordering::Acquire) == start_seq
        {
          state.insert_attr(attr, Instant::now());
        }
      }
      let _ = tx.send(Some(res));
      return res;
    }
  }

  /// Returns a cached `FsAttr` if present and younger than `ttl` without
  /// triggering a remote fetch.
  pub fn get_attr(&self, ino: u64, ttl: Duration) -> Option<FsAttr> {
    if ttl.is_zero() {
      return None;
    }
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    if let Some(cached) = state.attrs.get(&ino) {
      if cached.fetched_at.elapsed() < ttl {
        return Some(cached.attr);
      }
      state.attrs.remove(&ino);
    }
    None
  }

  /// Inserts or refreshes a single `FsAttr` entry.
  pub fn insert_attr(&self, attr: FsAttr) {
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    state.insert_attr(attr, Instant::now());
  }

  /// Inserts or refreshes a positive `(parent, name) -> FsEntry` entry (and
  /// its embedded `FsAttr`, if present).
  pub fn insert_lookup(&self, parent: u64, name: &str, entry: FsEntry) {
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    state.insert_lookup(parent, name, entry, Instant::now());
  }

  /// Bulk-populates both lookup and attribute caches from a `PrefetchTree`
  /// Current monotonic invalidation sequence fence.
  pub fn current_seq(&self) -> u64 {
    self.event_seq.load(Ordering::Acquire)
  }

  /// Looks up a cached inode number for `(parent, name)` without touching stats
  /// or TTL eviction (used by `spawn_event_consumer` to recover `ino` when a
  /// host event arrives with `ev.ino == 0`).
  pub fn lookup_cached_ino(&self, parent: u64, name: &str) -> Option<u64> {
    let state = self.state.lock().expect("meta_cache lock poisoned");
    let key = (parent, state.normalize_name(name));
    state.lookups.get(&key).and_then(|c| c.entry.attr.map(|a| a.ino))
  }

  /// Snapshots all currently cached inode numbers (for fallback kernel
  /// invalidation on `OVERFLOW` or reconnect).
  pub fn snapshot_inodes(&self) -> Vec<u64> {
    let state = self.state.lock().expect("meta_cache lock poisoned");
    state.attrs.keys().copied().collect()
  }

  /// Inserts entries from a `PrefetchTree` reply unconditionally.
  pub fn insert_from_dirs(&self, dirs: &[FsPrefetchDir]) {
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    let now = Instant::now();
    for dir in dirs {
      for item in &dir.entries {
        if let Some(attr) = item.attr {
          state.insert_lookup(
            dir.ino,
            &item.name,
            FsEntry {
              attr: Some(attr),
              generation: item.generation,
            },
            now,
          );
        }
      }
    }
  }

  /// Inserts entries from a `PrefetchTree` reply only if no invalidation
  /// occurred since `start_seq` was captured.
  pub fn insert_from_dirs_fenced(&self, dirs: &[FsPrefetchDir], start_seq: u64) {
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    if self.event_seq.load(Ordering::Acquire) != start_seq {
      return;
    }
    let now = Instant::now();
    for dir in dirs {
      for item in &dir.entries {
        if let Some(attr) = item.attr {
          state.insert_lookup(
            dir.ino,
            &item.name,
            FsEntry {
              attr: Some(attr),
              generation: item.generation,
            },
            now,
          );
        }
      }
    }
  }

  /// Invalidates cached attributes for a single inode, bumping the fence and
  /// detaching any pre-invalidation singleflight leader.
  pub fn invalidate_inode(&self, ino: u64) {
    self.event_seq.fetch_add(1, Ordering::AcqRel);
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    state.attrs.remove(&ino);
    state.attr_inflight.remove(&ino);
  }

  /// Evicts `ino` from both `attrs` and `lookups` (used when the kernel forgets
  /// an inode so dead inodes cannot be resurrected from `MetadataCache`).
  pub fn evict_inode_everywhere(&self, ino: u64) {
    self.event_seq.fetch_add(1, Ordering::AcqRel);
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    state.attrs.remove(&ino);
    state.attr_inflight.remove(&ino);
    state.lookups.retain(|_, v| v.entry.attr.map(|a| a.ino) != Some(ino));
  }

  /// Invalidates a single `(parent, name)` lookup entry and, if cached, its
  /// target inode's attribute entry.
  pub fn invalidate_entry(&self, parent: u64, name: &str) {
    self.event_seq.fetch_add(1, Ordering::AcqRel);
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    let key = (parent, state.normalize_name(name));
    state.lookup_inflight.remove(&key);
    if let Some(removed) = state.lookups.remove(&key)
      && let Some(attr) = removed.entry.attr
    {
      state.attrs.remove(&attr.ino);
      state.attr_inflight.remove(&attr.ino);
    }
  }

  /// Invalidates all cached lookup entries directly under `parent`.
  pub fn invalidate_parent(&self, parent: u64) {
    self.event_seq.fetch_add(1, Ordering::AcqRel);
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    state.lookups.retain(|(p, _), _| *p != parent);
    state.lookup_inflight.retain(|(p, _), _| *p != parent);
  }

  /// Clears all cached lookup and attribute entries and detaches all
  /// pre-clear singleflight leaders.
  pub fn clear(&self) {
    self.event_seq.fetch_add(1, Ordering::AcqRel);
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    state.lookups.clear();
    state.lookup_order.clear();
    state.attrs.clear();
    state.attr_order.clear();
    state.lookup_inflight.clear();
    state.attr_inflight.clear();
  }

  /// Applies a server-pushed [`FsEventBatch`] with fine-grained invalidation,
  /// advances the sequence fence, and detaches affected singleflight leaders so
  /// post-invalidation callers never coalesce onto stale pre-invalidation RPCs.
  ///
  /// Returns `true` if the batch contained an `OVERFLOW` event requiring a
  /// full mount cache clear.
  pub fn apply_event_batch(&self, batch: &FsEventBatch) -> bool {
    self.event_seq.fetch_add(1, Ordering::AcqRel);
    let mut state = self.state.lock().expect("meta_cache lock poisoned");
    for ev in &batch.events {
      let kind = FsEventKind::try_from(ev.kind).unwrap_or(FsEventKind::Unspecified);
      match kind {
        FsEventKind::Overflow => {
          state.lookups.clear();
          state.lookup_order.clear();
          state.attrs.clear();
          state.attr_order.clear();
          state.lookup_inflight.clear();
          state.attr_inflight.clear();
          return true;
        }
        FsEventKind::Write | FsEventKind::Chmod => {
          if ev.ino != 0 {
            state.attrs.remove(&ev.ino);
            state.attr_inflight.remove(&ev.ino);
          }
          if ev.parent_ino != 0 && !ev.name.is_empty() {
            let key = (ev.parent_ino, state.normalize_name(&ev.name));
            state.lookup_inflight.remove(&key);
            if let Some(removed) = state.lookups.remove(&key)
              && let Some(attr) = removed.entry.attr
            {
              state.attrs.remove(&attr.ino);
              state.attr_inflight.remove(&attr.ino);
            }
          } else if ev.ino != 0 {
            // Also drop embedded stale `FsAttr` inside `lookups` when parent/name is unknown.
            state.lookups.retain(|_, v| v.entry.attr.map(|a| a.ino) != Some(ev.ino));
          }
        }
        FsEventKind::Create | FsEventKind::Remove | FsEventKind::Rename | FsEventKind::Unspecified => {
          if ev.ino != 0 {
            state.attrs.remove(&ev.ino);
            state.attr_inflight.remove(&ev.ino);
          }
          if ev.parent_ino != 0 {
            if !ev.name.is_empty() {
              let key = (ev.parent_ino, state.normalize_name(&ev.name));
              state.lookup_inflight.remove(&key);
              if let Some(removed) = state.lookups.remove(&key)
                && let Some(attr) = removed.entry.attr
              {
                state.attrs.remove(&attr.ino);
                state.attr_inflight.remove(&attr.ino);
              }
            } else {
              state.lookups.retain(|(p, _), _| *p != ev.parent_ino);
              state.lookup_inflight.retain(|(p, _), _| *p != ev.parent_ino);
            }
            // Directory mtime/nlink changed when children are added/removed/renamed.
            state.attrs.remove(&ev.parent_ino);
            state.attr_inflight.remove(&ev.parent_ino);
          }
        }
      }
    }
    false
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use needy_api_proto::v1::{FsAttr, FsEntry, FsEvent};
  use std::sync::Arc;
  use tokio::sync::Notify;

  #[test]
  fn repro_f12a_order_deques_stay_bounded_on_repeated_overwrites() {
    let cache = MetadataCache::new(64, 64, false);
    for round in 0..2000u64 {
      let ino = (round % 10) + 2;
      cache.insert_lookup(
        1,
        &format!("f{ino}"),
        FsEntry {
          attr: Some(FsAttr {
            ino,
            size: round,
            ..Default::default()
          }),
          generation: 1,
        },
      );
      cache.insert_attr(FsAttr {
        ino,
        size: round,
        ..Default::default()
      });
    }
    let state = cache.state.lock().unwrap();
    assert!(state.lookup_order.len() <= 128, "lookup_order leaked unboundedly: len={}", state.lookup_order.len());
    assert!(state.attr_order.len() <= 128, "attr_order leaked unboundedly: len={}", state.attr_order.len());
  }

  #[tokio::test]
  async fn repro_f12bc_singleflight_waiter_after_invalidation_does_not_receive_stale_v1() {
    let cache = Arc::new(MetadataCache::new(64, 64, false));
    let ttl = Duration::from_secs(60);
    let leader_entered = Arc::new(Notify::new());
    let release_leader = Arc::new(Notify::new());

    // Leader A starts lookup_or_fetch("a") and pauses mid-RPC.
    let c1 = Arc::clone(&cache);
    let entered = Arc::clone(&leader_entered);
    let release = Arc::clone(&release_leader);
    let leader = tokio::spawn(async move {
      c1.lookup_or_fetch(1, "a", ttl, || async move {
        entered.notify_one();
        release.notified().await;
        Ok(FsEntry {
          attr: Some(FsAttr {
            ino: 10,
            size: 100, // stale V1
            ..Default::default()
          }),
          generation: 1,
        })
      })
      .await
    });

    leader_entered.notified().await;

    // Host modifies "a" -> invalidation arrives while Leader A is still in flight.
    cache.apply_event_batch(&FsEventBatch {
      seq: 1,
      events: vec![FsEvent {
        kind: FsEventKind::Write as i32,
        path: "a".into(),
        old_path: String::new(),
        ino: 10,
        parent_ino: 1,
        name: "a".into(),
      }],
    });

    // Waiter B arrives AFTER invalidation and must NOT coalesce onto stale Leader A.
    let c2 = Arc::clone(&cache);
    let waiter = tokio::spawn(async move {
      c2.lookup_or_fetch(1, "a", ttl, || async move {
        Ok(FsEntry {
          attr: Some(FsAttr {
            ino: 10,
            size: 200, // fresh V2
            ..Default::default()
          }),
          generation: 1,
        })
      })
      .await
    });

    // Give waiter a chance to either run fresh or attach to Leader A, then release Leader A.
    tokio::time::sleep(Duration::from_millis(20)).await;
    release_leader.notify_one();

    let _ = leader.await.unwrap();
    let waiter_res = waiter.await.unwrap().expect("waiter ok");
    assert_eq!(waiter_res.attr.unwrap().size, 200, "post-invalidation waiter coalesced onto pre-invalidation leader and received stale V1!");
  }
}
