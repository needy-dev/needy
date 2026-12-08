//! Linux FUSE3 [`fuser::Filesystem`] implementation backed by [`FsRpcClient`].
//!
//! Uses `fuser` 0.19 as the kernel ABI and [`Notifier`] layer while dispatching
//! every filesystem request asynchronously onto the Tokio runtime so the
//! `/dev/fuse` reader loop never blocks on network RPCs.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use bytes::Bytes;
use fuser::{
  Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig, LockOwner,
  MountOption, Notifier, OpenAccMode, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus,
  ReplyEmpty, ReplyEntry, ReplyLock, ReplyOpen, ReplyStatfs, ReplyWrite, Request, Session, SessionACL, TimeOrNow, WriteFlags,
};
use needy_api_proto::v1::{
  FsAttr, FsCreate, FsDirEntry, FsEventKind, FsFileType, FsForgetItem, FsGetLock, FsLockMode, FsLockRange, FsLockType, FsMount, FsRename,
  FsSetAttr, FsSetLock, SessionRequest, SessionResponse,
};
use tokio::sync::{Mutex, Notify, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::client::FsRpcClient;
use super::exec_epoch::{EXEC_EPOCH_PATH, ExecEpochCursor};
use super::hybrid_tmp::{DEFAULT_BACKING_DIR, HybridTmpOverlay, LocalAttr, LocalKind, RenameOutcome, S_IFIFO, S_IFMT, S_IFSOCK};
use super::meta_cache::{DEFAULT_ATTR_CAPACITY, DEFAULT_LOOKUP_CAPACITY, MetadataCache};
use super::neg_cache::{DEFAULT_CAPACITY, NegativeCache};
use super::prefetch::Prefetcher;
use super::write_behind::WriteBehind;
use super::{MountConfig, detach};

/// Result type for internal async filesystem operations (raw Linux errno).
type FsResult<T> = std::result::Result<T, i32>;

/// Maximum write size advertised in `FUSE_INIT` (1 MiB).
const MAX_WRITE_BYTES: u32 = 1024 * 1024;
/// Maximum concurrent background FUSE requests (readahead, async writes).
const MAX_BACKGROUND_REQUESTS: u16 = 64;
/// Congestion threshold (75% of `MAX_BACKGROUND_REQUESTS`).
const CONGESTION_THRESHOLD: u16 = 48;
/// Page size used when fetching `ReadDirPlus` batches from the executor.
const READDIRPLUS_BATCH_SIZE: u32 = 512;
/// Maximum directory depth requested in a single batched `PrefetchTree` RPC.
const PREFETCH_TREE_MAX_DEPTH: u32 = 5;
/// Maximum directories requested in a single batched `PrefetchTree` RPC.
const PREFETCH_TREE_MAX_DIRS: u32 = 3500;
/// Maximum individual file size inlined in `PrefetchTree` (32 KiB).
const PREFETCH_INLINE_FILE_BYTES: u32 = 32 * 1024;
/// Maximum total inlined bytes across one `PrefetchTree` reply (4 MiB).
const PREFETCH_INLINE_TOTAL_BYTES: u32 = 4 * 1024 * 1024;
/// Fallback depth when the executor does not support `PrefetchTree`.
const PREFETCH_FALLBACK_MAX_DEPTH: usize = 2;
/// Maximum concurrent `ReadDirPlus` RPCs during fallback metadata prefetch.
const PREFETCH_CONCURRENCY: usize = 16;
/// Maximum number of directories warmed during fallback prefetch.
const PREFETCH_FALLBACK_MAX_DIRS: usize = 256;

/// High bit marking a local-only read handle served from [`SmallFileCache`]
/// with zero remote `open`/`read`/`release` round trips.
const LOCAL_CACHE_FH_BIT: u64 = 1 << 63;

/// Directory names skipped during background metadata prefetch to avoid
/// warming huge dependency trees. (`.git` top-level is allowed and its heavy
/// internal subtrees are filtered on the executor.)
const PREFETCH_SKIP_DIRS: &[&str] = &[
  "node_modules",
  "target",
  "dist",
  "build",
  ".next",
  ".cache",
  "__pycache__",
  ".venv",
  "vendor",
];

fn to_fuser_errno(errno: i32) -> Errno {
  if errno > 0 {
    Errno::from_i32(errno)
  } else {
    Errno::EIO
  }
}

fn system_time_from_unix(sec: i64, nsec: u32) -> SystemTime {
  if sec >= 0 {
    UNIX_EPOCH.checked_add(Duration::new(sec as u64, nsec)).unwrap_or(UNIX_EPOCH)
  } else {
    UNIX_EPOCH
      .checked_sub(Duration::new(sec.unsigned_abs(), 0))
      .and_then(|t| t.checked_add(Duration::from_nanos(u64::from(nsec))))
      .unwrap_or(UNIX_EPOCH)
  }
}

fn system_time_to_unix(time: SystemTime) -> (i64, u32) {
  match time.duration_since(UNIX_EPOCH) {
    Ok(d) => (d.as_secs().min(i64::MAX as u64) as i64, d.subsec_nanos()),
    Err(e) => {
      let d = e.duration();
      let secs = d.as_secs().min(i64::MAX as u64) as i64;
      let nanos = d.subsec_nanos();
      if nanos == 0 {
        (-secs, 0)
      } else {
        (-secs - 1, 1_000_000_000 - nanos)
      }
    }
  }
}

fn time_or_now_to_unix(t: TimeOrNow) -> (i64, u32) {
  match t {
    TimeOrNow::SpecificTime(st) => system_time_to_unix(st),
    TimeOrNow::Now => system_time_to_unix(SystemTime::now()),
  }
}

struct SmallFileEntry {
  data: Bytes,
  fetched_at: Instant,
}

/// Maximum file size cached on read-through in [`SmallFileCache`].
const SMALL_FILE_CACHE_MAX_BYTES: usize = 256 * 1024;
/// Maximum number of inodes kept in [`SmallFileCache`].
const SMALL_FILE_CACHE_MAX_ENTRIES: usize = 2048;

/// Bounded TTL cache of inlined read-only small files populated by
/// `PrefetchTree` and on-demand full reads, invalidated on any local write or
/// attribute mutation.
struct SmallFileCache {
  files: Mutex<HashMap<u64, SmallFileEntry>>,
  handles: Mutex<HashMap<u64, Bytes>>,
  next_fh: AtomicU64,
  /// Monotonic invalidation fence preventing in-flight reads/prefetches from
  /// re-populating stale bytes after a concurrent write or host event.
  inval_seq: AtomicU64,
}

impl SmallFileCache {
  fn new() -> Self {
    Self {
      files: Mutex::new(HashMap::new()),
      handles: Mutex::new(HashMap::new()),
      next_fh: AtomicU64::new(1),
      inval_seq: AtomicU64::new(0),
    }
  }

  fn current_seq(&self) -> u64 {
    self.inval_seq.load(Ordering::Acquire)
  }

  fn is_local_fh(fh: u64) -> bool {
    (fh & LOCAL_CACHE_FH_BIT) != 0
  }

  async fn insert_batch_fenced(&self, items: Vec<needy_api_proto::v1::FsPrefetchFileData>, start_seq: u64) {
    if items.is_empty() {
      return;
    }
    let mut files = self.files.lock().await;
    if self.inval_seq.load(Ordering::Acquire) != start_seq {
      return;
    }
    let now = Instant::now();
    for item in items {
      if files.len() >= SMALL_FILE_CACHE_MAX_ENTRIES && !files.contains_key(&item.ino) {
        break;
      }
      files.insert(
        item.ino,
        SmallFileEntry {
          data: Bytes::from(item.data),
          fetched_at: now,
        },
      );
    }
  }

  async fn insert_read_through_fenced(&self, ino: u64, data: Bytes, start_seq: u64) {
    if data.len() > SMALL_FILE_CACHE_MAX_BYTES {
      return;
    }
    let mut files = self.files.lock().await;
    if self.inval_seq.load(Ordering::Acquire) != start_seq {
      return;
    }
    if files.len() >= SMALL_FILE_CACHE_MAX_ENTRIES && !files.contains_key(&ino) {
      let cutoff = Instant::now();
      files.retain(|_, e| cutoff.duration_since(e.fetched_at) < Duration::from_secs(30));
      if files.len() >= SMALL_FILE_CACHE_MAX_ENTRIES
        && let Some(&evict) = files.keys().next()
      {
        files.remove(&evict);
      }
    }
    files.insert(
      ino,
      SmallFileEntry {
        data,
        fetched_at: Instant::now(),
      },
    );
  }

  async fn try_open_readonly(&self, ino: u64, ttl: Duration) -> Option<u64> {
    let data = {
      let mut files = self.files.lock().await;
      let entry = files.get(&ino)?;
      if entry.fetched_at.elapsed() >= ttl {
        files.remove(&ino);
        return None;
      }
      entry.data.clone()
    };
    let fh = LOCAL_CACHE_FH_BIT | self.next_fh.fetch_add(1, Ordering::Relaxed);
    self.handles.lock().await.insert(fh, data);
    Some(fh)
  }

  async fn read(&self, fh: u64, offset: u64, size: u32) -> Option<Bytes> {
    let handles = self.handles.lock().await;
    let data = handles.get(&fh)?;
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    if start >= data.len() {
      return Some(Bytes::new());
    }
    let end = start.saturating_add(size as usize).min(data.len());
    Some(data.slice(start..end))
  }

  async fn release(&self, fh: u64) {
    self.handles.lock().await.remove(&fh);
  }

  async fn invalidate(&self, ino: u64) {
    self.inval_seq.fetch_add(1, Ordering::AcqRel);
    self.files.lock().await.remove(&ino);
  }

  /// Clears cached file contents while keeping already-open local read handles
  /// intact until `release(fh)` (preventing `EBADF` on active FDs).
  async fn clear(&self) {
    self.inval_seq.fetch_add(1, Ordering::AcqRel);
    self.files.lock().await.clear();
  }

  /// Tears down both cached files and open handles on mount `destroy()`.
  async fn clear_all(&self) {
    self.inval_seq.fetch_add(1, Ordering::AcqRel);
    self.files.lock().await.clear();
    self.handles.lock().await.clear();
  }
}

#[derive(Debug, Clone, Copy)]
struct InodeRefState {
  session_epoch: u64,
  kernel_nlookup: u64,
  server_refs: u64,
}

/// Decouples Linux FUSE kernel `nlookup` refcounts from remote `HostFs`
/// refcounts so `MetadataCache`, singleflight coalescing, `PrefetchTree`,
/// `readdir`, and partial `readdirplus` can never under-count (premature
/// `ENOENT`) or over-count (permanent server leaks), and never forward
/// old-session `FORGET`s across transparent reconnects.
struct InodeLedger {
  state: std::sync::Mutex<HashMap<u64, InodeRefState>>,
}

impl InodeLedger {
  fn new() -> Self {
    Self {
      state: std::sync::Mutex::new(HashMap::new()),
    }
  }

  /// Records `1` newly acquired server ref for `ino` in `session_epoch`.
  /// Returns any excess server refs (`> 1`) that should be shed immediately via
  /// `client.forget` so the actor holds at most 1 server ref per live inode.
  fn record_server_ref(&self, session_epoch: u64, ino: u64) -> u64 {
    if ino <= 1 || HybridTmpOverlay::is_local_ino(ino) {
      return 0;
    }
    let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(ino).or_insert(InodeRefState {
      session_epoch,
      kernel_nlookup: 0,
      server_refs: 0,
    });
    if entry.session_epoch != session_epoch {
      *entry = InodeRefState {
        session_epoch,
        kernel_nlookup: 0,
        server_refs: 1,
      };
      return 0;
    }
    entry.server_refs = entry.server_refs.saturating_add(1);
    if entry.server_refs > 1 {
      let excess = entry.server_refs - 1;
      entry.server_refs = 1;
      excess
    } else {
      0
    }
  }

  /// Records a batch of newly acquired server refs (e.g. from `PrefetchTree` or
  /// `readdirplus`) and returns any excess `FsForgetItem`s to shed.
  fn record_server_refs_batch(&self, session_epoch: u64, inos: impl IntoIterator<Item = u64>) -> Vec<FsForgetItem> {
    let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
    let mut shed = Vec::new();
    for ino in inos {
      if ino <= 1 || HybridTmpOverlay::is_local_ino(ino) {
        continue;
      }
      let entry = map.entry(ino).or_insert(InodeRefState {
        session_epoch,
        kernel_nlookup: 0,
        server_refs: 0,
      });
      if entry.session_epoch != session_epoch {
        *entry = InodeRefState {
          session_epoch,
          kernel_nlookup: 0,
          server_refs: 1,
        };
        continue;
      }
      entry.server_refs = entry.server_refs.saturating_add(1);
      if entry.server_refs > 1 {
        let excess = entry.server_refs - 1;
        entry.server_refs = 1;
        shed.push(FsForgetItem {
          ino,
          nlookup: excess,
        });
      }
    }
    shed
  }

  /// Returns `true` when `ino` is pinned on the server in `session_epoch`
  /// (safe to serve from `MetadataCache` without risking dead-inode resurrection).
  fn is_live(&self, session_epoch: u64, ino: u64) -> bool {
    if ino <= 1 || HybridTmpOverlay::is_local_ino(ino) {
      return true;
    }
    let map = self.state.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&ino).is_some_and(|e| e.session_epoch == session_epoch && e.server_refs > 0)
  }

  /// Increments `kernel_nlookup` when the actor hands an inode reference to
  /// the Linux FUSE kernel (`lookup`, `create`, `mkdir`, `symlink`, `link`,
  /// `readdirplus`).
  fn add_kernel_ref(&self, session_epoch: u64, ino: u64) {
    if ino <= 1 || HybridTmpOverlay::is_local_ino(ino) {
      return;
    }
    let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(ino).or_insert(InodeRefState {
      session_epoch,
      kernel_nlookup: 0,
      server_refs: 0,
    });
    if entry.session_epoch != session_epoch {
      *entry = InodeRefState {
        session_epoch,
        kernel_nlookup: 1,
        server_refs: 0,
      };
      return;
    }
    entry.kernel_nlookup = entry.kernel_nlookup.saturating_add(1);
  }

  /// Applies a kernel `FUSE_FORGET(ino, nlookup)`. Only when `kernel_nlookup`
  /// reaches 0 AND the entry belongs to `current_epoch` does it remove the
  /// entry and return `Some(server_refs)` to send to `HostFs::forget`.
  fn on_kernel_forget(&self, current_epoch: u64, ino: u64, nlookup: u64) -> Option<u64> {
    if ino <= 1 || HybridTmpOverlay::is_local_ino(ino) {
      return None;
    }
    let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.get_mut(&ino)?;
    entry.kernel_nlookup = entry.kernel_nlookup.saturating_sub(nlookup);
    if entry.kernel_nlookup == 0 {
      let removed = map.remove(&ino)?;
      if removed.session_epoch == current_epoch && removed.server_refs > 0 {
        return Some(removed.server_refs);
      }
    }
    None
  }

  /// Snapshots all tracked inode numbers (for `OVERFLOW` / reconnect kernel
  /// `inval_inode` invalidation).
  fn snapshot_inodes(&self) -> Vec<u64> {
    let map = self.state.lock().unwrap_or_else(|e| e.into_inner());
    map.keys().copied().collect()
  }

  /// Clears all entries on session reconnect without emitting stale `FORGET`s.
  fn reset(&self) {
    self.state.lock().unwrap_or_else(|e| e.into_inner()).clear();
  }
}

/// Coordinates initial `PrefetchTree` completion so early `lookup`/`readdirplus`
/// calls briefly coalesce onto the single batched prefetch instead of racing
/// ahead with serial WAN RPCs.
struct PrefetchGate {
  pending: AtomicBool,
  notify: Notify,
}

impl PrefetchGate {
  fn new() -> Self {
    Self {
      pending: AtomicBool::new(false),
      notify: Notify::new(),
    }
  }

  fn begin(&self) {
    self.pending.store(true, Ordering::Release);
  }

  fn finish(&self) {
    self.pending.store(false, Ordering::Release);
    self.notify.notify_waiters();
  }

  async fn wait_briefly(&self) {
    if !self.pending.load(Ordering::Acquire) {
      return;
    }
    let notified = self.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if !self.pending.load(Ordering::Acquire) {
      return;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), notified).await;
  }
}

struct DirCacheEntry {
  entries: Vec<FsDirEntry>,
  fetched_at: Instant,
}

struct DirNamesEntry {
  names: HashSet<String>,
  fetched_at: Instant,
}

#[derive(Default)]
struct DirCacheInner {
  entries: HashMap<u64, DirCacheEntry>,
  names: HashMap<u64, DirNamesEntry>,
  in_flight: HashMap<u64, Arc<Notify>>,
}

struct DirCache {
  inner: Mutex<DirCacheInner>,
  /// Monotonic invalidation fence preventing in-flight `readdirplus` /
  /// `PrefetchTree` RPCs from re-inserting stale directory listings.
  inval_seq: AtomicU64,
}

impl DirCache {
  fn new() -> Self {
    Self {
      inner: Mutex::new(DirCacheInner::default()),
      inval_seq: AtomicU64::new(0),
    }
  }

  fn current_seq(&self) -> u64 {
    self.inval_seq.load(Ordering::Acquire)
  }

  fn normalize_name(name: &str, case_insensitive: bool) -> String {
    if case_insensitive {
      name.to_lowercase()
    } else {
      name.to_owned()
    }
  }

  async fn insert_prefetched_tree_fenced(&self, dirs: Vec<needy_api_proto::v1::FsPrefetchDir>, case_insensitive: bool, start_seq: u64) {
    let mut inner = self.inner.lock().await;
    if self.inval_seq.load(Ordering::Acquire) != start_seq {
      return;
    }
    let now = Instant::now();
    for dir in dirs {
      let names: HashSet<String> = dir.entries.iter().map(|e| Self::normalize_name(&e.name, case_insensitive)).collect();
      inner.names.insert(
        dir.ino,
        DirNamesEntry {
          names,
          fetched_at: now,
        },
      );
      inner.entries.insert(
        dir.ino,
        DirCacheEntry {
          entries: dir.entries,
          fetched_at: now,
        },
      );
    }
  }

  async fn definitely_missing(&self, parent: u64, name: &str, case_insensitive: bool, ttl: Duration) -> bool {
    let inner = self.inner.lock().await;
    let Some(entry) = inner.names.get(&parent) else {
      return false;
    };
    if entry.fetched_at.elapsed() >= ttl {
      return false;
    }
    let key = Self::normalize_name(name, case_insensitive);
    !entry.names.contains(&key)
  }

  async fn invalidate_dir(&self, parent: u64) {
    self.inval_seq.fetch_add(1, Ordering::AcqRel);
    let mut inner = self.inner.lock().await;
    inner.names.remove(&parent);
    inner.entries.remove(&parent);
  }

  async fn release_dir(&self, _parent: u64) {
    // Entries stay cached up to `ttl` (or until `invalidate_dir`/`clear_local`)
    // because server inode refs are managed by `InodeLedger`, not `DirCache`.
  }

  async fn clear_local(&self) {
    self.inval_seq.fetch_add(1, Ordering::AcqRel);
    let mut inner = self.inner.lock().await;
    inner.names.clear();
    inner.entries.clear();
  }

  async fn load_entries(
    &self,
    client: &FsRpcClient,
    ledger: &InodeLedger,
    parent: u64,
    case_insensitive: bool,
    ttl: Duration,
  ) -> FsResult<Vec<FsDirEntry>> {
    loop {
      let wait_notify = {
        let mut inner = self.inner.lock().await;
        if let Some(existing) = inner.entries.get(&parent)
          && existing.fetched_at.elapsed() < ttl
        {
          return Ok(existing.entries.clone());
        }
        if let Some(notify) = inner.in_flight.get(&parent) {
          Some(Arc::clone(notify))
        } else {
          let notify = Arc::new(Notify::new());
          inner.in_flight.insert(parent, notify);
          None
        }
      };

      if let Some(notify) = wait_notify {
        notify.notified().await;
        continue;
      }

      let start_seq = self.inval_seq.load(Ordering::Acquire);
      let fetch_epoch = client.session_epoch();
      let fetch_result: FsResult<Vec<FsDirEntry>> = async {
        let mut all_entries = Vec::new();
        let mut cursor = 0u64;
        loop {
          let reply = client.readdirplus(parent, cursor, READDIRPLUS_BATCH_SIZE).await?;
          let last_offset = reply.entries.last().map(|e| e.offset);
          all_entries.extend(reply.entries);
          if reply.eof {
            break;
          }
          match last_offset {
            Some(next) if next > cursor => cursor = next,
            _ => break,
          }
        }
        Ok(all_entries)
      }
      .await;

      let shed_items = match &fetch_result {
        Ok(all_entries) => ledger.record_server_refs_batch(fetch_epoch, all_entries.iter().map(|e| e.ino)),
        Err(_) => Vec::new(),
      };

      let notify = {
        let mut inner = self.inner.lock().await;
        let notify = inner.in_flight.remove(&parent);
        if let Ok(all_entries) = &fetch_result
          && self.inval_seq.load(Ordering::Acquire) == start_seq
        {
          let now = Instant::now();
          let names: HashSet<String> = all_entries.iter().map(|e| Self::normalize_name(&e.name, case_insensitive)).collect();
          inner.names.insert(
            parent,
            DirNamesEntry {
              names,
              fetched_at: now,
            },
          );
          inner.entries.insert(
            parent,
            DirCacheEntry {
              entries: all_entries.clone(),
              fetched_at: now,
            },
          );
        }
        notify
      };

      if let Some(notify) = notify {
        notify.notify_waiters();
      }
      if !shed_items.is_empty() && client.session_epoch() == fetch_epoch {
        let _ = client.forget(shed_items).await;
      }
      return fetch_result;
    }
  }
}

/// Spawns a bounded metadata prefetcher right after mount initialization.
#[allow(clippy::too_many_arguments)]
fn spawn_metadata_prefetch(
  runtime: &tokio::runtime::Handle,
  client: Arc<FsRpcClient>,
  ledger: Arc<InodeLedger>,
  dir_cache: Arc<DirCache>,
  small_files: Arc<SmallFileCache>,
  meta_cache: Arc<MetadataCache>,
  prefetch_gate: Arc<PrefetchGate>,
  case_insensitive: bool,
  ttl: Duration,
) {
  let cancel = client.cancelled();
  prefetch_gate.begin();
  runtime.spawn(async move {
    if cancel.is_cancelled() {
      prefetch_gate.finish();
      return;
    }
    let meta_seq = meta_cache.current_seq();
    let dir_seq = dir_cache.current_seq();
    let file_seq = small_files.current_seq();
    let fetch_epoch = client.session_epoch();
    let skip_names: Vec<String> = PREFETCH_SKIP_DIRS.iter().map(|&s| s.to_owned()).collect();
    match client
      .prefetch_tree(1, PREFETCH_TREE_MAX_DEPTH, PREFETCH_TREE_MAX_DIRS, skip_names, PREFETCH_INLINE_FILE_BYTES, PREFETCH_INLINE_TOTAL_BYTES)
      .await
    {
      Ok(reply) => {
        if !cancel.is_cancelled() {
          let shed = ledger.record_server_refs_batch(fetch_epoch, reply.dirs.iter().flat_map(|d| d.entries.iter().map(|e| e.ino)));
          if !shed.is_empty() && client.session_epoch() == fetch_epoch {
            let _ = client.forget(shed).await;
          }
          meta_cache.insert_from_dirs_fenced(&reply.dirs, meta_seq);
          dir_cache.insert_prefetched_tree_fenced(reply.dirs, case_insensitive, dir_seq).await;
          small_files.insert_batch_fenced(reply.files, file_seq).await;
        }
        prefetch_gate.finish();
        return;
      }
      Err(errno) => {
        prefetch_gate.finish();
        tracing::debug!("PrefetchTree unavailable (errno {errno}); falling back to shallow per-dir prefetch");
      }
    }

    let sem = Arc::new(Semaphore::new(PREFETCH_CONCURRENCY));
    let fetched = Arc::new(AtomicUsize::new(0));
    let mut frontier: Vec<u64> = vec![1];

    for depth in 0..=PREFETCH_FALLBACK_MAX_DEPTH {
      if frontier.is_empty() || cancel.is_cancelled() || fetched.load(Ordering::Relaxed) >= PREFETCH_FALLBACK_MAX_DIRS {
        break;
      }
      let mut handles = Vec::with_capacity(frontier.len());
      for dir_ino in frontier.drain(..) {
        if cancel.is_cancelled() || fetched.fetch_add(1, Ordering::Relaxed) >= PREFETCH_FALLBACK_MAX_DIRS {
          break;
        }
        let sem = Arc::clone(&sem);
        let client = Arc::clone(&client);
        let ledger = Arc::clone(&ledger);
        let dir_cache = Arc::clone(&dir_cache);
        let cancel = cancel.clone();
        handles.push(tokio::spawn(async move {
          let Ok(_permit) = sem.acquire_owned().await else {
            return Vec::new();
          };
          if cancel.is_cancelled() {
            return Vec::new();
          }
          let Ok(entries) = dir_cache.load_entries(&client, &ledger, dir_ino, case_insensitive, ttl).await else {
            return Vec::new();
          };
          if depth >= PREFETCH_FALLBACK_MAX_DEPTH {
            return Vec::new();
          }
          entries
            .into_iter()
            .filter_map(|e| {
              let kind = e.attr.as_ref().and_then(|a| FsFileType::try_from(a.kind).ok())?;
              if kind == FsFileType::Directory && e.ino > 1 && !PREFETCH_SKIP_DIRS.contains(&e.name.as_str()) {
                Some(e.ino)
              } else {
                None
              }
            })
            .collect::<Vec<u64>>()
        }));
      }

      let mut next_frontier = Vec::new();
      for handle in handles {
        if let Ok(children) = handle.await {
          next_frontier.extend(children);
        }
      }
      frontier = next_frontier;
    }
  });
}

#[derive(Debug, Clone, Copy)]
struct LocalLock {
  owner: u64,
  start: u64,
  end: u64,
  kind: i32,
  pid: u32,
}

#[derive(Debug, Clone, Copy)]
struct LockInfo {
  start: u64,
  end: u64,
  typ: i32,
  pid: u32,
}

fn ranges_overlap(s1: u64, e1: u64, s2: u64, e2: u64) -> bool {
  s1 <= e2 && s2 <= e1
}

fn remove_owner_range(entries: &mut Vec<LocalLock>, owner: u64, start: u64, end: u64) -> bool {
  let mut changed = false;
  let mut updated = Vec::with_capacity(entries.len());
  for lock in entries.drain(..) {
    if lock.owner != owner || !ranges_overlap(lock.start, lock.end, start, end) {
      updated.push(lock);
      continue;
    }
    changed = true;
    if lock.start < start {
      updated.push(LocalLock {
        end: start - 1,
        ..lock
      });
    }
    if lock.end > end {
      updated.push(LocalLock {
        start: end + 1,
        ..lock
      });
    }
  }
  *entries = updated;
  changed
}

/// Fallback in-process POSIX advisory byte-range lock table.
///
/// With `fuser` 0.19, `FUSE_POSIX_LOCKS` is only negotiated when
/// `config.lock_mode == FsLockMode::Remote`, so the Linux VFS handles local
/// POSIX locks natively in-kernel with zero FUSE round-trips. This table
/// remains as a safe fallback if `getlk`/`setlk` are ever invoked locally.
#[derive(Default)]
struct LocalLockTable {
  locks: std::sync::Mutex<HashMap<u64, Vec<LocalLock>>>,
  notify: Notify,
}

impl LocalLockTable {
  fn getlk(&self, inode: u64, owner: u64, start: u64, end: u64, kind: i32) -> LockInfo {
    let map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entries) = map.get(&inode)
      && let Some(conflict) = entries
        .iter()
        .find(|l| l.owner != owner && ranges_overlap(l.start, l.end, start, end) && (l.kind == libc::F_WRLCK || kind == libc::F_WRLCK))
    {
      return LockInfo {
        start: conflict.start,
        end: conflict.end,
        typ: conflict.kind,
        pid: conflict.pid,
      };
    }
    LockInfo {
      start,
      end,
      typ: libc::F_UNLCK,
      pid: 0,
    }
  }

  async fn setlk(&self, inode: u64, lock: LocalLock, block: bool) -> FsResult<()> {
    let LocalLock {
      owner,
      start,
      end,
      kind,
      pid,
    } = lock;
    if kind == libc::F_UNLCK {
      let changed = {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entries) = map.get_mut(&inode) {
          let c = remove_owner_range(entries, owner, start, end);
          if entries.is_empty() {
            map.remove(&inode);
          }
          c
        } else {
          false
        }
      };
      if changed {
        self.notify.notify_waiters();
      }
      return Ok(());
    }

    loop {
      let notified = self.notify.notified();
      tokio::pin!(notified);
      notified.as_mut().enable();
      {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        let entries = map.entry(inode).or_default();
        let conflict = entries
          .iter()
          .any(|l| l.owner != owner && ranges_overlap(l.start, l.end, start, end) && (l.kind == libc::F_WRLCK || kind == libc::F_WRLCK));
        if !conflict {
          let changed = remove_owner_range(entries, owner, start, end);
          entries.push(LocalLock {
            owner,
            start,
            end,
            kind,
            pid,
          });
          drop(map);
          if changed {
            self.notify.notify_waiters();
          }
          return Ok(());
        }
      }
      if !block {
        return Err(libc::EAGAIN);
      }
      notified.await;
    }
  }

  fn unlock_owner(&self, inode: u64, owner: u64) {
    let changed = {
      let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
      if let Some(entries) = map.get_mut(&inode) {
        let before = entries.len();
        entries.retain(|l| l.owner != owner);
        let removed = entries.len() != before;
        if entries.is_empty() {
          map.remove(&inode);
        }
        removed
      } else {
        false
      }
    };
    if changed {
      self.notify.notify_waiters();
    }
  }
}

#[derive(Debug, Clone, Copy)]
struct StatFsInfo {
  blocks: u64,
  bfree: u64,
  bavail: u64,
  files: u64,
  ffree: u64,
  bsize: u32,
  namelen: u32,
  frsize: u32,
}

#[derive(Debug, Clone, Copy)]
struct EntryReply {
  ttl: Duration,
  attr: FileAttr,
  generation: u64,
  session_epoch: u64,
}

#[derive(Debug, Clone, Copy)]
struct OpenReply {
  fh: u64,
  flags: FopenFlags,
}

#[derive(Debug, Clone, Copy)]
struct CreateReply {
  ttl: Duration,
  attr: FileAttr,
  generation: u64,
  fh: u64,
  flags: FopenFlags,
  session_epoch: u64,
}

struct DirItem {
  ino: u64,
  generation: u64,
  offset: u64,
  name: OsString,
  attr: FileAttr,
  session_epoch: u64,
}

/// Maximum cached symlink targets per mount.
const READLINK_CACHE_MAX_ENTRIES: usize = 8192;

/// Async FUSE3 filesystem state backed by an [`FsRpcClient`] session.
pub struct NeedyFs {
  client: Arc<FsRpcClient>,
  config: MountConfig,
  last_epoch: AtomicU64,
  exec_epoch: ExecEpochCursor,
  neg_cache: Arc<NegativeCache>,
  prefetcher: Arc<Prefetcher<FsRpcClient>>,
  write_behind: WriteBehind<FsRpcClient>,
  dir_cache: Arc<DirCache>,
  small_files: Arc<SmallFileCache>,
  meta_cache: Arc<MetadataCache>,
  ledger: Arc<InodeLedger>,
  notifier: std::sync::OnceLock<Arc<Notifier>>,
  readlink_cache: Arc<std::sync::Mutex<HashMap<u64, (Instant, Bytes)>>>,
  statfs_cache: Arc<std::sync::Mutex<Option<(Instant, StatFsInfo)>>>,
  prefetch_gate: Arc<PrefetchGate>,
  local_locks: LocalLockTable,
  hybrid_tmp: Option<HybridTmpOverlay>,
  file_root: bool,
}

impl NeedyFs {
  /// Constructs a [`NeedyFs`] instance from an already-mounted [`FsRpcClient`].
  pub fn new(client: Arc<FsRpcClient>, config: MountConfig) -> Self {
    let last_epoch = AtomicU64::new(client.session_epoch());
    let exec_epoch =
      ExecEpochCursor::with_source(EXEC_EPOCH_PATH, &config.executor, &config.target, Some(&config.source), config.case_insensitive);
    let prefetcher = Arc::new(Prefetcher::new(Arc::clone(&client)));
    let write_behind = WriteBehind::new(Arc::clone(&client));
    let neg_cache = Arc::new(NegativeCache::with_case_sensitivity(DEFAULT_CAPACITY, config.entry_ttl, config.case_insensitive));
    let meta_cache = Arc::new(MetadataCache::new(DEFAULT_LOOKUP_CAPACITY, DEFAULT_ATTR_CAPACITY, config.case_insensitive));
    let hybrid_tmp = config.hybrid_tmp.then(|| {
      let backing_dir = config.hybrid_tmp_dir.clone().unwrap_or_else(|| PathBuf::from(DEFAULT_BACKING_DIR));
      HybridTmpOverlay::new(backing_dir, config.uid, config.gid)
    });
    Self {
      client,
      config,
      last_epoch,
      exec_epoch,
      neg_cache,
      prefetcher,
      write_behind,
      dir_cache: Arc::new(DirCache::new()),
      small_files: Arc::new(SmallFileCache::new()),
      meta_cache,
      ledger: Arc::new(InodeLedger::new()),
      notifier: std::sync::OnceLock::new(),
      readlink_cache: Arc::new(std::sync::Mutex::new(HashMap::new())),
      statfs_cache: Arc::new(std::sync::Mutex::new(None)),
      prefetch_gate: Arc::new(PrefetchGate::new()),
      local_locks: LocalLockTable::default(),
      hybrid_tmp,
      file_root: false,
    }
  }

  /// Records a server-side inode reference in [`InodeLedger`] and sheds any
  /// excess reference immediately so the actor holds at most 1 server ref per
  /// live inode.
  async fn record_server_ref_and_shed(&self, epoch: u64, ino: u64) {
    let excess = self.ledger.record_server_ref(epoch, ino);
    if excess > 0 {
      let _ = self
        .client
        .forget(vec![FsForgetItem {
          ino,
          nlookup: excess,
        }])
        .await;
    }
  }

  /// Collects all currently known remote inode numbers from both the ledger and
  /// metadata cache so `OVERFLOW` / reconnect can explicitly invalidate their
  /// kernel attributes and `FOPEN_KEEP_CACHE` pages on every Linux kernel.
  fn snapshot_known_inodes(ledger: &InodeLedger, meta_cache: &MetadataCache) -> Vec<u64> {
    let mut set: HashSet<u64> = ledger.snapshot_inodes().into_iter().collect();
    set.extend(meta_cache.snapshot_inodes());
    set.insert(1);
    set.into_iter().collect()
  }

  /// Spawns the host-event consumer task that applies live [`FsEventBatch`]
  /// invalidations to both user-space caches and the Linux kernel FUSE cache
  /// via [`Notifier`].
  fn spawn_event_consumer(&self, runtime: &tokio::runtime::Handle, notifier: Notifier) {
    let notifier = Arc::new(notifier);
    let _ = self.notifier.set(Arc::clone(&notifier));
    if !self.config.watch_supported {
      return;
    }
    let Some(mut events_rx) = self.client.take_events_rx() else {
      return;
    };
    let cancel = self.client.cancelled();
    let meta_cache = Arc::clone(&self.meta_cache);
    let neg_cache = Arc::clone(&self.neg_cache);
    let dir_cache = Arc::clone(&self.dir_cache);
    let small_files = Arc::clone(&self.small_files);
    let prefetcher = Arc::clone(&self.prefetcher);
    let ledger = Arc::clone(&self.ledger);
    let readlink_cache = Arc::clone(&self.readlink_cache);
    let statfs_cache = Arc::clone(&self.statfs_cache);

    runtime.spawn(async move {
      let mut inc_epoch_logged = false;
      loop {
        let batch = tokio::select! {
          b = events_rx.recv() => match b {
            Some(batch) => batch,
            None => break,
          },
          () = cancel.cancelled() => break,
        };
        let has_overflow = batch.events.iter().any(|ev| ev.kind == FsEventKind::Overflow as i32);
        let known_inodes = if has_overflow {
          Self::snapshot_known_inodes(&ledger, &meta_cache)
        } else {
          Vec::new()
        };
        // Recover missing `ev.ino == 0` from `meta_cache` BEFORE `apply_event_batch`
        // evicts the lookup entry, so `small_files`, `prefetcher`, and the kernel
        // `Notifier` can still invalidate the file's data cache.
        let resolved_inos: Vec<u64> = if has_overflow {
          Vec::new()
        } else {
          batch
            .events
            .iter()
            .map(|ev| {
              if ev.ino != 0 {
                ev.ino
              } else if ev.parent_ino != 0 && !ev.name.is_empty() {
                meta_cache.lookup_cached_ino(ev.parent_ino, &ev.name).unwrap_or(0)
              } else {
                0
              }
            })
            .collect()
        };

        if meta_cache.apply_event_batch(&batch) {
          neg_cache.clear();
          dir_cache.clear_local().await;
          small_files.clear().await;
          prefetcher.clear().await;
          needy_common::sync::lock(&readlink_cache).clear();
          *needy_common::sync::lock(&statfs_cache) = None;
          let notifier = Arc::clone(&notifier);
          let res = tokio::task::spawn_blocking(move || {
            let inc_res = notifier.inc_epoch();
            // `FUSE_NOTIFY_INC_EPOCH` requires Linux 6.17+ (FUSE ABI 7.44) and
            // only invalidates dentries, NOT `FOPEN_KEEP_CACHE` file page caches.
            // Explicitly invalidate every tracked inode's attrs + page cache so
            // `OVERFLOW` is sound on all Linux kernels.
            for ino in known_inodes {
              let _ = notifier.inval_inode(INodeNo(ino), 0, 0);
            }
            inc_res
          })
          .await;
          if let Ok(Err(err)) = res
            && !inc_epoch_logged
          {
            inc_epoch_logged = true;
            tracing::debug!("FUSE_NOTIFY_INC_EPOCH unavailable on this kernel ({err}); using explicit inval_inode sweep");
          }
          continue;
        }
        let mut kernel_ops: Vec<(FsEventKind, u64, u64, String)> = Vec::with_capacity(batch.events.len());
        for (ev, &ino) in batch.events.iter().zip(resolved_inos.iter()) {
          let kind = FsEventKind::try_from(ev.kind).unwrap_or(FsEventKind::Unspecified);
          if ino != 0 {
            small_files.invalidate(ino).await;
            prefetcher.invalidate_inode(ino).await;
            needy_common::sync::lock(&readlink_cache).remove(&ino);
          }
          if ev.parent_ino != 0 && !ev.name.is_empty() {
            neg_cache.invalidate(ev.parent_ino, &ev.name);
          }
          let dir_changed = matches!(kind, FsEventKind::Create | FsEventKind::Remove | FsEventKind::Rename) || ino == 0;
          if dir_changed && ev.parent_ino != 0 {
            dir_cache.invalidate_dir(ev.parent_ino).await;
          }
          kernel_ops.push((kind, ino, ev.parent_ino, ev.name.clone()));
        }
        if !kernel_ops.is_empty() {
          let notifier = Arc::clone(&notifier);
          let _ = tokio::task::spawn_blocking(move || {
            let mut invalidated_parents = HashSet::new();
            for (kind, ino, parent_ino, name) in kernel_ops {
              if ino != 0 {
                // offset = 0, len = 0 invalidates both attributes and all
                // cached page-cache data for this inode.
                let _ = notifier.inval_inode(INodeNo(ino), 0, 0);
              }
              if parent_ino != 0 && !name.is_empty() {
                let name_os = OsStr::new(&name);
                if kind == FsEventKind::Remove && ino != 0 {
                  let _ = notifier.delete(INodeNo(parent_ino), INodeNo(ino), name_os);
                } else {
                  let _ = notifier.inval_entry(INodeNo(parent_ino), name_os);
                }
              }
              if (matches!(kind, FsEventKind::Create | FsEventKind::Remove | FsEventKind::Rename) || ino == 0)
                && parent_ino != 0
                && invalidated_parents.insert(parent_ino)
              {
                // Invalidate parent dir attributes + FOPEN_CACHE_DIR pages.
                let _ = notifier.inval_inode(INodeNo(parent_ino), 0, 0);
              }
            }
          })
          .await;
        }
      }
    });
  }

  async fn sync_epoch(&self) {
    let epoch = self.client.session_epoch();
    let prev = self.last_epoch.load(Ordering::Acquire);
    if epoch != prev && self.last_epoch.compare_exchange(prev, epoch, Ordering::AcqRel, Ordering::Acquire).is_ok() {
      let known_inodes = Self::snapshot_known_inodes(&self.ledger, &self.meta_cache);
      self.ledger.reset();
      self.neg_cache.clear();
      self.prefetcher.clear().await;
      self.dir_cache.clear_local().await;
      self.small_files.clear().await;
      self.meta_cache.clear();
      needy_common::sync::lock(&self.readlink_cache).clear();
      *needy_common::sync::lock(&self.statfs_cache) = None;
      if let Some(notifier) = self.notifier.get().cloned() {
        let _ = tokio::task::spawn_blocking(move || {
          let _ = notifier.inc_epoch();
          for ino in known_inodes {
            let _ = notifier.inval_inode(INodeNo(ino), 0, 0);
          }
        })
        .await;
      }
      return;
    }
    // When the executor pushes live `FsEventBatch` invalidations
    // (`watch_supported`), we do NOT need to speculatively clear caches on
    // every routed command exit — only real host writes invalidate affected
    // entries. Otherwise fall back to mount-scoped `ExecEpochCursor`.
    if self.config.writable && !self.config.watch_supported && self.exec_epoch.poll_should_invalidate() {
      self.neg_cache.clear();
      self.prefetcher.clear().await;
      self.small_files.clear().await;
      self.meta_cache.clear();
    }
  }

  fn to_file_attr(&self, attr: &FsAttr) -> FileAttr {
    let kind = match FsFileType::try_from(attr.kind).unwrap_or(FsFileType::Regular) {
      FsFileType::Directory => FileType::Directory,
      FsFileType::Symlink => FileType::Symlink,
      FsFileType::Regular | FsFileType::Unspecified => FileType::RegularFile,
    };
    let atime = system_time_from_unix(attr.atime_sec, attr.atime_nsec);
    let mtime = system_time_from_unix(attr.mtime_sec, attr.mtime_nsec);
    let ctime = system_time_from_unix(attr.ctime_sec, attr.ctime_nsec);
    FileAttr {
      ino: INodeNo(attr.ino),
      size: attr.size,
      blocks: attr.blocks,
      atime,
      mtime,
      ctime,
      crtime: ctime,
      kind,
      perm: (attr.perm & 0o7777) as u16,
      nlink: attr.nlink,
      uid: self.config.uid,
      gid: self.config.gid,
      rdev: 0,
      blksize: if attr.blksize != 0 {
        attr.blksize
      } else {
        4096
      },
      flags: 0,
    }
  }

  fn local_to_file_attr(&self, attr: &LocalAttr) -> FileAttr {
    let kind = match attr.kind {
      LocalKind::Regular => FileType::RegularFile,
      LocalKind::Directory => FileType::Directory,
      LocalKind::Symlink => FileType::Symlink,
      LocalKind::Socket => FileType::Socket,
      LocalKind::NamedPipe => FileType::NamedPipe,
    };
    let atime = system_time_from_unix(attr.atime_sec, attr.atime_nsec);
    let mtime = system_time_from_unix(attr.mtime_sec, attr.mtime_nsec);
    let ctime = system_time_from_unix(attr.ctime_sec, attr.ctime_nsec);
    FileAttr {
      ino: INodeNo(attr.ino),
      size: attr.size,
      blocks: attr.blocks,
      atime,
      mtime,
      ctime,
      crtime: ctime,
      kind,
      perm: attr.perm,
      nlink: attr.nlink,
      uid: attr.uid,
      gid: attr.gid,
      rdev: 0,
      blksize: attr.blksize,
      flags: 0,
    }
  }

  async fn invalidate_dir(&self, parent: u64) {
    self.dir_cache.invalidate_dir(parent).await;
    self.meta_cache.invalidate_parent(parent);
  }

  async fn load_dir_items(&self, parent: u64, offset: u64) -> FsResult<Vec<DirItem>> {
    if HybridTmpOverlay::is_local_ino(parent)
      && let Some(hybrid) = &self.hybrid_tmp
    {
      let items = hybrid
        .local_children(parent)
        .into_iter()
        .enumerate()
        .filter_map(|(idx, child)| {
          let entry_offset = (idx + 1) as u64;
          if entry_offset <= offset {
            return None;
          }
          let attr = self.local_to_file_attr(&child.attr);
          Some(DirItem {
            ino: child.ino,
            generation: 0,
            offset: entry_offset,
            name: OsString::from(child.name),
            attr,
            session_epoch: 0,
          })
        })
        .collect();
      return Ok(items);
    }

    self.prefetch_gate.wait_briefly().await;
    self.sync_epoch().await;
    let session_epoch = self.client.session_epoch();
    let entries =
      self.dir_cache.load_entries(&self.client, &self.ledger, parent, self.config.case_insensitive, self.config.entry_ttl).await?;
    let local_children = self.hybrid_tmp.as_ref().map(|h| h.local_children(parent)).unwrap_or_default();
    let local_names: HashSet<&str> = local_children.iter().map(|c| c.name.as_str()).collect();
    let max_remote_offset = entries.iter().map(|e| e.offset).max().unwrap_or(0);

    let mut items: Vec<DirItem> = entries
      .into_iter()
      .filter(|e| e.offset > offset && !local_names.contains(e.name.as_str()))
      .filter_map(|e| {
        let raw_attr = e.attr?;
        let attr = self.to_file_attr(&raw_attr);
        Some(DirItem {
          ino: e.ino,
          generation: e.generation,
          offset: e.offset,
          name: OsString::from(e.name),
          attr,
          session_epoch,
        })
      })
      .collect();

    for (idx, child) in local_children.into_iter().enumerate() {
      let entry_offset = max_remote_offset.saturating_add((idx + 1) as u64);
      if entry_offset <= offset {
        continue;
      }
      let attr = self.local_to_file_attr(&child.attr);
      items.push(DirItem {
        ino: child.ino,
        generation: 0,
        offset: entry_offset,
        name: OsString::from(child.name),
        attr,
        session_epoch: 0,
      });
    }

    Ok(items)
  }

  async fn migrate_rename_remote_to_local(
    &self,
    hybrid: &HybridTmpOverlay,
    parent: u64,
    name: &str,
    new_parent: u64,
    new_name: &str,
    noreplace: bool,
  ) -> FsResult<()> {
    let entry = self.client.lookup(parent, name.to_string()).await?;
    let attr = entry.attr.ok_or(libc::EIO)?;
    let res: FsResult<()> = async {
      if FsFileType::try_from(attr.kind) != Ok(FsFileType::Regular) {
        return Err(libc::EXDEV);
      }
      let opened = self.client.open(attr.ino, needy_core_executor::fs::linux_flags::O_RDONLY, false).await?;
      let mut data = Vec::with_capacity(usize::try_from(attr.size).unwrap_or(0).min(4 * 1024 * 1024));
      let mut offset = 0u64;
      let read_res: FsResult<()> = loop {
        match self.client.read(attr.ino, opened.fh, offset, 256 * 1024).await {
          Ok(chunk) if chunk.data.is_empty() => break Ok(()),
          Ok(chunk) => {
            offset = offset.saturating_add(chunk.data.len() as u64);
            data.extend_from_slice(&chunk.data);
            if chunk.eof {
              break Ok(());
            }
          }
          Err(e) => break Err(e),
        }
      };
      let _ = self.client.release(attr.ino, opened.fh, 0).await;
      read_res?;
      let perm = (attr.perm & 0o7777) as u16;
      hybrid.import_regular(new_parent, new_name, perm, &data, noreplace)?;
      self.client.unlink(parent, name.to_string()).await?;
      Ok(())
    }
    .await;
    // Release the server ref acquired by the internal `client.lookup` above.
    let _ = self
      .client
      .forget(vec![FsForgetItem {
        ino: attr.ino,
        nlookup: 1,
      }])
      .await;
    res
  }

  #[allow(clippy::too_many_arguments)]
  async fn migrate_rename_local_to_remote(
    &self,
    hybrid: &HybridTmpOverlay,
    parent: u64,
    name: &str,
    src_path: &Path,
    perm: u16,
    new_parent: u64,
    new_name: &str,
    noreplace: bool,
  ) -> FsResult<()> {
    let data = tokio::fs::read(src_path).await.map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))?;
    let mut create_flags = needy_core_executor::fs::linux_flags::O_WRONLY
      | needy_core_executor::fs::linux_flags::O_CREAT
      | needy_core_executor::fs::linux_flags::O_TRUNC;
    if noreplace {
      create_flags |= needy_core_executor::fs::linux_flags::O_EXCL;
    }
    let created = self
      .client
      .create(FsCreate {
        parent: new_parent,
        name: new_name.to_string(),
        mode: u32::from(perm & 0o7777),
        flags: create_flags,
        writeback: self.config.writable,
      })
      .await?;
    let dst_ino = created.attr.as_ref().map(|a| a.ino).ok_or(libc::EIO)?;
    let mut offset = 0u64;
    let mut write_err = None;
    for chunk in data.chunks(256 * 1024) {
      if let Err(e) = self.client.write(dst_ino, created.fh, offset, chunk.to_vec()).await {
        write_err = Some(e);
        break;
      }
      offset = offset.saturating_add(chunk.len() as u64);
    }
    let _ = self.client.release(dst_ino, created.fh, 0).await;
    // Release the server ref acquired by the internal `client.create` above;
    // the kernel never received an `EntryReply` for `dst_ino` from `rename`.
    let _ = self
      .client
      .forget(vec![FsForgetItem {
        ino: dst_ino,
        nlookup: 1,
      }])
      .await;
    if let Some(e) = write_err {
      let _ = self.client.unlink(new_parent, new_name.to_string()).await;
      return Err(e);
    }
    hybrid.unlink(parent, name)?;
    Ok(())
  }

  async fn do_lookup(&self, parent: u64, name: &OsStr) -> FsResult<EntryReply> {
    self.sync_epoch().await;
    self.prefetch_gate.wait_briefly().await;
    let name = os_str_to_string(name)?;
    if let Some(hybrid) = &self.hybrid_tmp {
      match hybrid.lookup(parent, &name) {
        Ok(Some(attr)) => {
          return Ok(EntryReply {
            ttl: self.config.entry_ttl,
            attr: self.local_to_file_attr(&attr),
            generation: 0,
            session_epoch: 0,
          });
        }
        Err(errno) => return Err(errno),
        Ok(None) => {}
      }
    }
    if self.neg_cache.contains(parent, &name)
      || self.dir_cache.definitely_missing(parent, &name, self.config.case_insensitive, self.config.entry_ttl).await
    {
      return Err(libc::ENOENT);
    }

    let lookup_name = name.clone();
    let fetch_epoch = self.client.session_epoch();
    let res = self
      .meta_cache
      .lookup_or_fetch(parent, &name, self.config.entry_ttl, || async move {
        let entry = self.client.lookup(parent, lookup_name).await?;
        if let Some(attr) = entry.attr.as_ref() {
          self.record_server_ref_and_shed(fetch_epoch, attr.ino).await;
        }
        Ok(entry)
      })
      .await;
    match res {
      Ok(entry) => {
        let attr = entry.attr.ok_or(libc::EIO)?;
        let current_epoch = self.client.session_epoch();
        // Guard against resurrecting an inode that was already forgotten on the
        // server (e.g. kernel evicted it while `meta_cache` still had an entry).
        if !self.ledger.is_live(current_epoch, attr.ino) {
          self.meta_cache.evict_inode_everywhere(attr.ino);
          let fresh = self.client.lookup(parent, name).await?;
          let fresh_attr = fresh.attr.ok_or(libc::EIO)?;
          let fresh_epoch = self.client.session_epoch();
          self.record_server_ref_and_shed(fresh_epoch, fresh_attr.ino).await;
          return Ok(EntryReply {
            ttl: self.config.entry_ttl,
            attr: self.to_file_attr(&fresh_attr),
            generation: fresh.generation,
            session_epoch: fresh_epoch,
          });
        }
        Ok(EntryReply {
          ttl: self.config.entry_ttl,
          attr: self.to_file_attr(&attr),
          generation: entry.generation,
          session_epoch: current_epoch,
        })
      }
      Err(errno) => {
        if errno == libc::ENOENT {
          self.neg_cache.insert(parent, name);
        }
        Err(errno)
      }
    }
  }

  async fn do_getattr(&self, inode: u64, fh: Option<u64>) -> FsResult<(Duration, FileAttr)> {
    if HybridTmpOverlay::is_local_ino(inode)
      && let Some(hybrid) = &self.hybrid_tmp
    {
      let attr = hybrid.getattr(inode)?;
      return Ok((self.config.attr_ttl, self.local_to_file_attr(&attr)));
    }
    self.sync_epoch().await;
    let remote_fh = fh.filter(|&h| !SmallFileCache::is_local_fh(h) && !HybridTmpOverlay::is_local_fh(h));
    let flushed = if let Some(fh) = remote_fh {
      if self.write_behind.has_written(fh).await {
        self.write_behind.flush(fh).await?;
        true
      } else {
        false
      }
    } else {
      self.write_behind.flush_inode(inode).await
    };
    let attr = if flushed {
      let attr = self.client.getattr(inode, remote_fh).await?;
      self.meta_cache.insert_attr(attr);
      attr
    } else {
      self.meta_cache.getattr_or_fetch(inode, self.config.attr_ttl, || async move { self.client.getattr(inode, remote_fh).await }).await?
    };
    Ok((self.config.attr_ttl, self.to_file_attr(&attr)))
  }

  async fn do_setattr(
    &self,
    inode: u64,
    fh: Option<u64>,
    mode: Option<u32>,
    size: Option<u64>,
    atime: Option<TimeOrNow>,
    mtime: Option<TimeOrNow>,
  ) -> FsResult<(Duration, FileAttr)> {
    let atime = atime.map(time_or_now_to_unix);
    let mtime = mtime.map(time_or_now_to_unix);
    if HybridTmpOverlay::is_local_ino(inode)
      && let Some(hybrid) = &self.hybrid_tmp
    {
      let attr = hybrid.setattr(inode, mode, size, atime, mtime)?;
      return Ok((self.config.attr_ttl, self.local_to_file_attr(&attr)));
    }
    let remote_fh = fh.filter(|&h| !SmallFileCache::is_local_fh(h) && !HybridTmpOverlay::is_local_fh(h));
    self.meta_cache.invalidate_inode(inode);
    if size.is_some() {
      if let Some(fh) = remote_fh {
        self.write_behind.flush(fh).await?;
      } else {
        self.write_behind.flush_inode(inode).await;
      }
      self.prefetcher.invalidate_inode(inode).await;
      self.small_files.invalidate(inode).await;
    }

    let req = FsSetAttr {
      ino: inode,
      fh: remote_fh,
      mode,
      size,
      atime_sec: atime.map(|(s, _)| s),
      atime_nsec: atime.map(|(_, ns)| ns),
      mtime_sec: mtime.map(|(s, _)| s),
      mtime_nsec: mtime.map(|(_, ns)| ns),
    };
    let attr = self.client.setattr(req).await?;
    self.meta_cache.insert_attr(attr);
    Ok((self.config.attr_ttl, self.to_file_attr(&attr)))
  }

  async fn do_open(&self, inode: u64, flags: OpenFlags) -> FsResult<OpenReply> {
    if HybridTmpOverlay::is_local_ino(inode)
      && let Some(hybrid) = &self.hybrid_tmp
    {
      let fh = hybrid.open(inode, flags.0 as u32)?;
      return Ok(OpenReply {
        fh,
        flags: FopenFlags::empty(),
      });
    }
    self.sync_epoch().await;
    let is_readonly = flags.acc_mode() == OpenAccMode::O_RDONLY && (flags.0 & libc::O_TRUNC) == 0;
    let noflush = if is_readonly && self.config.lock_mode != FsLockMode::Remote {
      FopenFlags::FOPEN_NOFLUSH
    } else {
      FopenFlags::empty()
    };
    // In `FsLockMode::Remote`, every open must allocate a real server `fh` so
    // POSIX `fcntl` locks on read-only handles can be forwarded to the host.
    if is_readonly && self.config.lock_mode != FsLockMode::Remote {
      let small_file_ttl = if self.config.writable && !self.config.watch_supported {
        Duration::from_secs(5).min(self.config.attr_ttl)
      } else {
        self.config.attr_ttl
      };
      if let Some(local_fh) = self.small_files.try_open_readonly(inode, small_file_ttl).await {
        let keep = if !self.file_root && (!self.config.writable || self.config.watch_supported) {
          FopenFlags::FOPEN_KEEP_CACHE
        } else {
          FopenFlags::empty()
        };
        return Ok(OpenReply {
          fh: local_fh,
          flags: keep | noflush,
        });
      }
    } else {
      self.small_files.invalidate(inode).await;
      self.meta_cache.invalidate_inode(inode);
      if (flags.0 & libc::O_TRUNC) != 0 {
        self.prefetcher.invalidate_inode(inode).await;
      }
    }

    let opened = self.client.open(inode, flags.0 as u32, self.config.writable && !self.file_root).await?;
    // NOTICE: `ReplyOpen` carries FUSE kernel `FOPEN_*` flags, NOT POSIX `O_*`
    // open(2) flags. Never forward `opened.open_flags` verbatim.
    let open_flags = if self.file_root {
      FopenFlags::FOPEN_DIRECT_IO
    } else if !self.config.writable || self.config.watch_supported {
      FopenFlags::FOPEN_KEEP_CACHE | noflush
    } else {
      noflush
    };
    Ok(OpenReply {
      fh: opened.fh,
      flags: open_flags,
    })
  }

  async fn do_read(&self, inode: u64, fh: u64, offset: u64, size: u32) -> FsResult<Bytes> {
    if HybridTmpOverlay::is_local_fh(fh)
      && let Some(hybrid) = &self.hybrid_tmp
    {
      let data = hybrid.read(fh, offset, size)?;
      return Ok(Bytes::from(data));
    }
    if SmallFileCache::is_local_fh(fh) {
      let data = self.small_files.read(fh, offset, size).await.ok_or(libc::EBADF)?;
      return Ok(data);
    }
    self.sync_epoch().await;
    let flushed = self.write_behind.flush_inode(inode).await;
    let file_seq = self.small_files.current_seq();
    let data = self.prefetcher.read(inode, fh, offset, size).await?;
    if !self.file_root
      && offset == 0
      && data.len() <= SMALL_FILE_CACHE_MAX_BYTES
      && (data.len() < size as usize || self.meta_cache.get_attr(inode, self.config.attr_ttl).is_some_and(|a| a.size as usize == data.len()))
      && !flushed
      && !self.write_behind.has_written(fh).await
    {
      self.small_files.insert_read_through_fenced(inode, data.clone(), file_seq).await;
    }
    Ok(data)
  }

  async fn do_write(&self, inode: u64, fh: u64, offset: u64, data: Vec<u8>) -> FsResult<u32> {
    if HybridTmpOverlay::is_local_fh(fh)
      && let Some(hybrid) = &self.hybrid_tmp
    {
      return hybrid.write(fh, offset, &data);
    }
    self.prefetcher.invalidate_inode(inode).await;
    self.small_files.invalidate(inode).await;
    self.meta_cache.invalidate_inode(inode);
    self.write_behind.write(inode, fh, offset, data).await
  }

  async fn do_flush(&self, inode: u64, fh: u64, lock_owner: u64) -> FsResult<()> {
    if HybridTmpOverlay::is_local_fh(fh) || SmallFileCache::is_local_fh(fh) {
      if self.config.lock_mode != FsLockMode::Remote {
        self.local_locks.unlock_owner(inode, lock_owner);
      }
      return Ok(());
    }
    let had_writes = self.write_behind.has_written(fh).await;
    self.write_behind.flush(fh).await?;
    if had_writes {
      self.meta_cache.invalidate_inode(inode);
    }
    if self.config.lock_mode != FsLockMode::Remote {
      self.local_locks.unlock_owner(inode, lock_owner);
    }
    if self.config.lock_mode == FsLockMode::Remote {
      self.client.flush(inode, fh, lock_owner).await?;
    }
    Ok(())
  }

  async fn do_fsync(&self, inode: u64, fh: u64, datasync: bool) -> FsResult<()> {
    if HybridTmpOverlay::is_local_fh(fh) || SmallFileCache::is_local_fh(fh) {
      return Ok(());
    }
    let had_writes = self.write_behind.has_written(fh).await;
    self.write_behind.flush(fh).await?;
    if had_writes {
      self.meta_cache.invalidate_inode(inode);
    }
    self.client.fsync(inode, fh, datasync).await
  }

  async fn do_release(&self, inode: u64, fh: u64, lock_owner: u64) -> FsResult<()> {
    if HybridTmpOverlay::is_local_fh(fh)
      && let Some(hybrid) = &self.hybrid_tmp
    {
      hybrid.release(fh);
      if self.config.lock_mode != FsLockMode::Remote {
        self.local_locks.unlock_owner(inode, lock_owner);
      }
      return Ok(());
    }
    if SmallFileCache::is_local_fh(fh) {
      self.small_files.release(fh).await;
      if self.config.lock_mode != FsLockMode::Remote {
        self.local_locks.unlock_owner(inode, lock_owner);
      }
      return Ok(());
    }
    let had_writes = self.write_behind.has_written(fh).await;
    let wb_res = self.write_behind.release(fh).await;
    if had_writes {
      self.meta_cache.invalidate_inode(inode);
    }
    self.prefetcher.release_handle(fh).await;
    if self.config.lock_mode != FsLockMode::Remote {
      self.local_locks.unlock_owner(inode, lock_owner);
      let client = Arc::clone(&self.client);
      tokio::spawn(async move {
        let _ = client.release(inode, fh, lock_owner).await;
      });
      return wb_res;
    }
    let rel_res = self.client.release(inode, fh, lock_owner).await;
    wb_res?;
    rel_res
  }

  async fn do_mknod(&self, parent: u64, name: &OsStr, mode: u32) -> FsResult<EntryReply> {
    let Some(hybrid) = &self.hybrid_tmp else {
      return Err(libc::ENOSYS);
    };
    let name = os_str_to_string(name)?;
    let ftype = mode & S_IFMT;
    if ftype != S_IFSOCK && ftype != S_IFIFO && !hybrid.should_route_local(parent, &name) {
      return Err(libc::ENOSYS);
    }
    self.neg_cache.invalidate(parent, &name);
    let attr = hybrid.mknod(parent, &name, mode)?;
    Ok(EntryReply {
      ttl: self.config.entry_ttl,
      attr: self.local_to_file_attr(&attr),
      generation: 0,
      session_epoch: 0,
    })
  }

  async fn do_create(&self, parent: u64, name: &OsStr, mode: u32, flags: i32) -> FsResult<CreateReply> {
    let name = os_str_to_string(name)?;
    if let Some(hybrid) = &self.hybrid_tmp
      && hybrid.should_route_local(parent, &name)
    {
      self.neg_cache.invalidate(parent, &name);
      let (attr, fh) = hybrid.create(parent, &name, mode, flags as u32)?;
      return Ok(CreateReply {
        ttl: self.config.entry_ttl,
        attr: self.local_to_file_attr(&attr),
        generation: 0,
        fh,
        flags: FopenFlags::empty(),
        session_epoch: 0,
      });
    }
    self.neg_cache.invalidate(parent, &name);
    self.invalidate_dir(parent).await;
    let epoch = self.client.session_epoch();
    let created = self
      .client
      .create(FsCreate {
        parent,
        name,
        mode,
        flags: flags as u32,
        writeback: self.config.writable,
      })
      .await?;
    let attr = created.attr.ok_or(libc::EIO)?;
    self.record_server_ref_and_shed(epoch, attr.ino).await;
    // NOTICE: `ReplyCreate` expects FUSE `FOPEN_*` flags, not POSIX `O_*` flags.
    Ok(CreateReply {
      ttl: self.config.entry_ttl,
      attr: self.to_file_attr(&attr),
      generation: created.generation,
      fh: created.fh,
      flags: FopenFlags::empty(),
      session_epoch: epoch,
    })
  }

  async fn do_mkdir(&self, parent: u64, name: &OsStr, mode: u32) -> FsResult<EntryReply> {
    let name = os_str_to_string(name)?;
    if let Some(hybrid) = &self.hybrid_tmp
      && hybrid.should_route_local(parent, &name)
    {
      self.neg_cache.invalidate(parent, &name);
      let attr = hybrid.mkdir(parent, &name, mode)?;
      return Ok(EntryReply {
        ttl: self.config.entry_ttl,
        attr: self.local_to_file_attr(&attr),
        generation: 0,
        session_epoch: 0,
      });
    }
    self.neg_cache.invalidate(parent, &name);
    self.invalidate_dir(parent).await;
    let epoch = self.client.session_epoch();
    let entry = self.client.mkdir(parent, name, mode).await?;
    let attr = entry.attr.ok_or(libc::EIO)?;
    self.record_server_ref_and_shed(epoch, attr.ino).await;
    Ok(EntryReply {
      ttl: self.config.entry_ttl,
      attr: self.to_file_attr(&attr),
      generation: entry.generation,
      session_epoch: epoch,
    })
  }

  async fn do_unlink(&self, parent: u64, name: &OsStr) -> FsResult<()> {
    let name = os_str_to_string(name)?;
    self.neg_cache.invalidate(parent, &name);
    if let Some(hybrid) = &self.hybrid_tmp
      && hybrid.unlink(parent, &name)?
    {
      return Ok(());
    }
    self.invalidate_dir(parent).await;
    self.client.unlink(parent, name).await
  }

  async fn do_rmdir(&self, parent: u64, name: &OsStr) -> FsResult<()> {
    let name = os_str_to_string(name)?;
    self.neg_cache.invalidate(parent, &name);
    if let Some(hybrid) = &self.hybrid_tmp
      && hybrid.rmdir(parent, &name)?
    {
      return Ok(());
    }
    self.invalidate_dir(parent).await;
    self.client.rmdir(parent, name).await
  }

  async fn do_rename(&self, parent: u64, name: &OsStr, new_parent: u64, new_name: &OsStr, flags: RenameFlags) -> FsResult<()> {
    let name = os_str_to_string(name)?;
    let new_name = os_str_to_string(new_name)?;
    self.neg_cache.invalidate(parent, &name);
    self.neg_cache.invalidate(new_parent, &new_name);
    let noreplace = flags.contains(RenameFlags::RENAME_NOREPLACE);
    let exchange = flags.contains(RenameFlags::RENAME_EXCHANGE);
    if let Some(hybrid) = &self.hybrid_tmp {
      match hybrid.rename(parent, &name, new_parent, &new_name)? {
        RenameOutcome::Local => return Ok(()),
        RenameOutcome::Remote => {}
        RenameOutcome::RemoteToLocal => {
          if exchange {
            return Err(libc::EXDEV);
          }
          self.invalidate_dir(parent).await;
          if new_parent != parent {
            self.invalidate_dir(new_parent).await;
          }
          return self.migrate_rename_remote_to_local(hybrid, parent, &name, new_parent, &new_name, noreplace).await;
        }
        RenameOutcome::LocalToRemote { src_path, perm } => {
          if exchange {
            return Err(libc::EXDEV);
          }
          self.invalidate_dir(parent).await;
          if new_parent != parent {
            self.invalidate_dir(new_parent).await;
          }
          return self.migrate_rename_local_to_remote(hybrid, parent, &name, &src_path, perm, new_parent, &new_name, noreplace).await;
        }
      }
    }
    self.invalidate_dir(parent).await;
    if new_parent != parent {
      self.invalidate_dir(new_parent).await;
    }
    self
      .client
      .rename(FsRename {
        parent,
        name,
        new_parent,
        new_name,
        flags: flags.bits(),
      })
      .await
  }

  async fn do_symlink(&self, parent: u64, name: &OsStr, link: &OsStr) -> FsResult<EntryReply> {
    let name = os_str_to_string(name)?;
    let link_target = os_str_to_string(link)?;
    if let Some(hybrid) = &self.hybrid_tmp
      && hybrid.should_route_local(parent, &name)
    {
      self.neg_cache.invalidate(parent, &name);
      let attr = hybrid.symlink(parent, &name, &link_target)?;
      return Ok(EntryReply {
        ttl: self.config.entry_ttl,
        attr: self.local_to_file_attr(&attr),
        generation: 0,
        session_epoch: 0,
      });
    }
    self.neg_cache.invalidate(parent, &name);
    self.invalidate_dir(parent).await;
    let epoch = self.client.session_epoch();
    let entry = self.client.symlink(parent, name, link_target).await?;
    let attr = entry.attr.ok_or(libc::EIO)?;
    self.record_server_ref_and_shed(epoch, attr.ino).await;
    Ok(EntryReply {
      ttl: self.config.entry_ttl,
      attr: self.to_file_attr(&attr),
      generation: entry.generation,
      session_epoch: epoch,
    })
  }

  async fn do_readlink(&self, inode: u64) -> FsResult<Bytes> {
    if HybridTmpOverlay::is_local_ino(inode)
      && let Some(hybrid) = &self.hybrid_tmp
    {
      let data = hybrid.readlink(inode)?;
      return Ok(Bytes::from(data));
    }
    self.sync_epoch().await;
    let now = Instant::now();
    if let Some((expires, data)) = needy_common::sync::lock(&self.readlink_cache).get(&inode).cloned()
      && now < expires
    {
      return Ok(data);
    }
    let target = self.client.readlink(inode).await?;
    let data = Bytes::from(target.into_bytes());
    {
      let mut cache = needy_common::sync::lock(&self.readlink_cache);
      if cache.len() >= READLINK_CACHE_MAX_ENTRIES && !cache.contains_key(&inode) {
        cache.clear();
      }
      cache.insert(inode, (now + self.config.entry_ttl, data.clone()));
    }
    Ok(data)
  }

  async fn do_link(&self, inode: u64, new_parent: u64, new_name: &OsStr) -> FsResult<EntryReply> {
    let new_name = os_str_to_string(new_name)?;
    self.neg_cache.invalidate(new_parent, &new_name);
    self.invalidate_dir(new_parent).await;
    let epoch = self.client.session_epoch();
    let entry = self.client.link(inode, new_parent, new_name).await?;
    let attr = entry.attr.ok_or(libc::EIO)?;
    self.record_server_ref_and_shed(epoch, attr.ino).await;
    Ok(EntryReply {
      ttl: self.config.entry_ttl,
      attr: self.to_file_attr(&attr),
      generation: entry.generation,
      session_epoch: epoch,
    })
  }

  async fn do_statfs(&self, inode: u64) -> FsResult<StatFsInfo> {
    self.sync_epoch().await;
    let now = Instant::now();
    if let Some((expires, cached)) = *needy_common::sync::lock(&self.statfs_cache)
      && now < expires
    {
      return Ok(cached);
    }
    let st = self.client.statfs(inode).await?;
    let info = StatFsInfo {
      blocks: st.blocks,
      bfree: st.bfree,
      bavail: st.bavail,
      files: st.files,
      ffree: st.ffree,
      bsize: st.bsize,
      namelen: st.namelen,
      frsize: st.frsize,
    };
    *needy_common::sync::lock(&self.statfs_cache) = Some((now + self.config.attr_ttl, info));
    Ok(info)
  }

  #[allow(clippy::too_many_arguments)]
  async fn do_getlk(&self, inode: u64, fh: u64, lock_owner: u64, start: u64, end: u64, typ: i32, pid: u32) -> FsResult<LockInfo> {
    if self.config.lock_mode != FsLockMode::Remote || HybridTmpOverlay::is_local_fh(fh) || SmallFileCache::is_local_fh(fh) {
      return Ok(self.local_locks.getlk(inode, lock_owner, start, end, typ));
    }
    let range = self
      .client
      .getlock(FsGetLock {
        ino: inode,
        fh,
        lock_owner,
        range: Some(FsLockRange {
          start,
          end,
          kind: posix_lock_type_to_proto(typ).into(),
          pid,
        }),
      })
      .await?;
    Ok(LockInfo {
      start: range.start,
      end: range.end,
      typ: proto_lock_type_to_posix(range.kind),
      pid: range.pid,
    })
  }

  #[allow(clippy::too_many_arguments)]
  async fn do_setlk(&self, inode: u64, fh: u64, lock_owner: u64, start: u64, end: u64, typ: i32, pid: u32, block: bool) -> FsResult<()> {
    if self.config.lock_mode != FsLockMode::Remote || HybridTmpOverlay::is_local_fh(fh) || SmallFileCache::is_local_fh(fh) {
      return self
        .local_locks
        .setlk(
          inode,
          LocalLock {
            owner: lock_owner,
            start,
            end,
            kind: typ,
            pid,
          },
          block,
        )
        .await;
    }
    self
      .client
      .setlock(FsSetLock {
        ino: inode,
        fh,
        lock_owner,
        range: Some(FsLockRange {
          start,
          end,
          kind: posix_lock_type_to_proto(typ).into(),
          pid,
        }),
        sleep: block,
      })
      .await
  }
}

fn os_str_to_string(s: &OsStr) -> FsResult<String> {
  s.to_str().map(ToOwned::to_owned).ok_or(libc::EINVAL)
}

fn posix_lock_type_to_proto(kind: i32) -> FsLockType {
  match kind {
    libc::F_RDLCK => FsLockType::Read,
    libc::F_WRLCK => FsLockType::Write,
    _ => FsLockType::Unlock,
  }
}

fn proto_lock_type_to_posix(kind: i32) -> i32 {
  match FsLockType::try_from(kind).unwrap_or(FsLockType::Unlock) {
    FsLockType::Read => libc::F_RDLCK,
    FsLockType::Write => libc::F_WRLCK,
    FsLockType::Unlock | FsLockType::Unspecified => libc::F_UNLCK,
  }
}

/// Thin synchronous [`fuser::Filesystem`] adapter that dispatches all requests
/// onto the Tokio runtime without blocking the `/dev/fuse` reader thread.
struct FuserBridge {
  fs: Arc<NeedyFs>,
  runtime: tokio::runtime::Handle,
}

impl Filesystem for FuserBridge {
  fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
    let _ = config.set_max_write(MAX_WRITE_BYTES);
    let _ = config.set_max_background(MAX_BACKGROUND_REQUESTS);
    let _ = config.set_congestion_threshold(CONGESTION_THRESHOLD);

    let mut desired = InitFlags::FUSE_ASYNC_READ
      | InitFlags::FUSE_BIG_WRITES
      | InitFlags::FUSE_DO_READDIRPLUS
      | InitFlags::FUSE_READDIRPLUS_AUTO
      | InitFlags::FUSE_PARALLEL_DIROPS
      | InitFlags::FUSE_MAX_PAGES
      | InitFlags::FUSE_CACHE_SYMLINKS
      | InitFlags::FUSE_AUTO_INVAL_DATA
      | InitFlags::FUSE_ABORT_ERROR;
    if self.fs.config.writable && !self.fs.file_root {
      desired |= InitFlags::FUSE_WRITEBACK_CACHE;
    }
    if self.fs.config.lock_mode == FsLockMode::Remote {
      desired |= InitFlags::FUSE_POSIX_LOCKS;
    }
    let supported = config.capabilities();
    let _ = config.add_capabilities(desired & supported);

    if self.fs.file_root || self.fs.config.lazy {
      self.fs.prefetch_gate.finish();
    } else {
      spawn_metadata_prefetch(
        &self.runtime,
        Arc::clone(&self.fs.client),
        Arc::clone(&self.fs.ledger),
        Arc::clone(&self.fs.dir_cache),
        Arc::clone(&self.fs.small_files),
        Arc::clone(&self.fs.meta_cache),
        Arc::clone(&self.fs.prefetch_gate),
        self.fs.config.case_insensitive,
        self.fs.config.entry_ttl,
      );
    }
    Ok(())
  }

  fn destroy(&mut self) {
    self.fs.prefetch_gate.finish();
    self.fs.neg_cache.clear();
    self.fs.meta_cache.clear();
    self.fs.ledger.reset();
    needy_common::sync::lock(&self.fs.readlink_cache).clear();
    *needy_common::sync::lock(&self.fs.statfs_cache) = None;
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      fs.prefetcher.clear().await;
      fs.dir_cache.clear_local().await;
      fs.small_files.clear_all().await;
    });
  }

  fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
    let fs = Arc::clone(&self.fs);
    let name = name.to_os_string();
    self.runtime.spawn(async move {
      match fs.do_lookup(parent.0, &name).await {
        Ok(e) => {
          fs.ledger.add_kernel_ref(e.session_epoch, e.attr.ino.0);
          reply.entry(&e.ttl, &e.attr, Generation(e.generation));
        }
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
    if HybridTmpOverlay::is_local_ino(ino.0) {
      return;
    }
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      let current_epoch = fs.client.session_epoch();
      if let Some(server_refs) = fs.ledger.on_kernel_forget(current_epoch, ino.0, nlookup) {
        fs.meta_cache.evict_inode_everywhere(ino.0);
        let _ = fs
          .client
          .forget(vec![FsForgetItem {
            ino: ino.0,
            nlookup: server_refs,
          }])
          .await;
      }
    });
  }

  fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_getattr(ino.0, fh.map(|h| h.0)).await {
        Ok((ttl, attr)) => reply.attr(&ttl, &attr),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn setattr(
    &self,
    _req: &Request,
    ino: INodeNo,
    mode: Option<u32>,
    _uid: Option<u32>,
    _gid: Option<u32>,
    size: Option<u64>,
    atime: Option<TimeOrNow>,
    mtime: Option<TimeOrNow>,
    _ctime: Option<SystemTime>,
    fh: Option<FileHandle>,
    _crtime: Option<SystemTime>,
    _chgtime: Option<SystemTime>,
    _bkuptime: Option<SystemTime>,
    _flags: Option<fuser::BsdFileFlags>,
    _kill_suid_gid: bool,
    reply: ReplyAttr,
  ) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_setattr(ino.0, fh.map(|h| h.0), mode, size, atime, mtime).await {
        Ok((ttl, attr)) => reply.attr(&ttl, &attr),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
    let flags = if !HybridTmpOverlay::is_local_ino(ino.0) && (!self.fs.config.writable || self.fs.config.watch_supported) {
      // Linux FUSE requires BOTH `FOPEN_CACHE_DIR` and `FOPEN_KEEP_CACHE` to
      // retain cached directory pages across subsequent `opendir(3)` calls.
      FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE
    } else {
      FopenFlags::empty()
    };
    reply.opened(FileHandle(ino.0), flags);
  }

  fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.load_dir_items(ino.0, offset).await {
        Ok(items) => {
          for item in items {
            if reply.add(INodeNo(item.ino), item.offset, item.attr.kind, &item.name) {
              break;
            }
          }
          reply.ok();
        }
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn readdirplus(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      let ttl = fs.config.entry_ttl;
      match fs.load_dir_items(ino.0, offset).await {
        Ok(items) => {
          for item in items {
            if reply.add(INodeNo(item.ino), item.offset, &item.name, &ttl, &item.attr, Generation(item.generation)) {
              break;
            }
            fs.ledger.add_kernel_ref(item.session_epoch, item.ino);
          }
          reply.ok();
        }
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn releasedir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
    if HybridTmpOverlay::is_local_ino(ino.0) {
      reply.ok();
      return;
    }
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      fs.dir_cache.release_dir(ino.0).await;
      reply.ok();
    });
  }

  fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_open(ino.0, flags).await {
        Ok(o) => reply.opened(FileHandle(o.fh), o.flags),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn read(
    &self,
    _req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    offset: u64,
    size: u32,
    _flags: OpenFlags,
    _lock_owner: Option<LockOwner>,
    reply: ReplyData,
  ) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_read(ino.0, fh.0, offset, size).await {
        Ok(data) => reply.data(&data),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn write(
    &self,
    _req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    offset: u64,
    data: &[u8],
    _write_flags: WriteFlags,
    _flags: OpenFlags,
    _lock_owner: Option<LockOwner>,
    reply: ReplyWrite,
  ) {
    let fs = Arc::clone(&self.fs);
    let data = data.to_vec();
    self.runtime.spawn(async move {
      match fs.do_write(ino.0, fh.0, offset, data).await {
        Ok(written) => reply.written(written),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn flush(&self, _req: &Request, ino: INodeNo, fh: FileHandle, lock_owner: LockOwner, reply: ReplyEmpty) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_flush(ino.0, fh.0, lock_owner.0).await {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn fsync(&self, _req: &Request, ino: INodeNo, fh: FileHandle, datasync: bool, reply: ReplyEmpty) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_fsync(ino.0, fh.0, datasync).await {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn release(
    &self,
    _req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    _flags: OpenFlags,
    lock_owner: Option<LockOwner>,
    _flush: bool,
    reply: ReplyEmpty,
  ) {
    let fs = Arc::clone(&self.fs);
    let owner = lock_owner.map_or(0, |o| o.0);
    self.runtime.spawn(async move {
      match fs.do_release(ino.0, fh.0, owner).await {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn mknod(&self, _req: &Request, parent: INodeNo, name: &OsStr, mode: u32, _umask: u32, _rdev: u32, _owner: Owner, reply: ReplyEntry) {
    let fs = Arc::clone(&self.fs);
    let name = name.to_os_string();
    self.runtime.spawn(async move {
      match fs.do_mknod(parent.0, &name, mode).await {
        Ok(e) => reply.entry(&e.ttl, &e.attr, Generation(e.generation)),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn create(
    &self,
    _req: &Request,
    parent: INodeNo,
    name: &OsStr,
    mode: u32,
    _umask: u32,
    flags: i32,
    _kill_suid_gid: bool,
    _owner: Owner,
    reply: ReplyCreate,
  ) {
    let fs = Arc::clone(&self.fs);
    let name = name.to_os_string();
    self.runtime.spawn(async move {
      match fs.do_create(parent.0, &name, mode, flags).await {
        Ok(c) => {
          fs.ledger.add_kernel_ref(c.session_epoch, c.attr.ino.0);
          reply.created(&c.ttl, &c.attr, Generation(c.generation), FileHandle(c.fh), c.flags);
        }
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, mode: u32, _umask: u32, _owner: Owner, reply: ReplyEntry) {
    let fs = Arc::clone(&self.fs);
    let name = name.to_os_string();
    self.runtime.spawn(async move {
      match fs.do_mkdir(parent.0, &name, mode).await {
        Ok(e) => {
          fs.ledger.add_kernel_ref(e.session_epoch, e.attr.ino.0);
          reply.entry(&e.ttl, &e.attr, Generation(e.generation));
        }
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
    let fs = Arc::clone(&self.fs);
    let name = name.to_os_string();
    self.runtime.spawn(async move {
      match fs.do_unlink(parent.0, &name).await {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
    let fs = Arc::clone(&self.fs);
    let name = name.to_os_string();
    self.runtime.spawn(async move {
      match fs.do_rmdir(parent.0, &name).await {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn rename(
    &self,
    _req: &Request,
    parent: INodeNo,
    name: &OsStr,
    newparent: INodeNo,
    newname: &OsStr,
    flags: RenameFlags,
    _owner: Option<Owner>,
    reply: ReplyEmpty,
  ) {
    let fs = Arc::clone(&self.fs);
    let name = name.to_os_string();
    let newname = newname.to_os_string();
    self.runtime.spawn(async move {
      match fs.do_rename(parent.0, &name, newparent.0, &newname, flags).await {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn symlink(&self, _req: &Request, parent: INodeNo, link_name: &OsStr, target: &Path, _owner: Owner, reply: ReplyEntry) {
    let fs = Arc::clone(&self.fs);
    let link_name = link_name.to_os_string();
    let target = target.as_os_str().to_os_string();
    self.runtime.spawn(async move {
      match fs.do_symlink(parent.0, &link_name, &target).await {
        Ok(e) => {
          fs.ledger.add_kernel_ref(e.session_epoch, e.attr.ino.0);
          reply.entry(&e.ttl, &e.attr, Generation(e.generation));
        }
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_readlink(ino.0).await {
        Ok(data) => reply.data(&data),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn link(&self, _req: &Request, ino: INodeNo, newparent: INodeNo, newname: &OsStr, reply: ReplyEntry) {
    let fs = Arc::clone(&self.fs);
    let newname = newname.to_os_string();
    self.runtime.spawn(async move {
      match fs.do_link(ino.0, newparent.0, &newname).await {
        Ok(e) => {
          fs.ledger.add_kernel_ref(e.session_epoch, e.attr.ino.0);
          reply.entry(&e.ttl, &e.attr, Generation(e.generation));
        }
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn statfs(&self, _req: &Request, ino: INodeNo, reply: ReplyStatfs) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_statfs(ino.0).await {
        Ok(st) => reply.statfs(st.blocks, st.bfree, st.bavail, st.files, st.ffree, st.bsize, st.namelen, st.frsize),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn getlk(
    &self,
    _req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    lock_owner: LockOwner,
    start: u64,
    end: u64,
    typ: i32,
    pid: u32,
    reply: ReplyLock,
  ) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_getlk(ino.0, fh.0, lock_owner.0, start, end, typ, pid).await {
        Ok(lock) => reply.locked(lock.start, lock.end, lock.typ, lock.pid),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }

  fn setlk(
    &self,
    _req: &Request,
    ino: INodeNo,
    fh: FileHandle,
    lock_owner: LockOwner,
    start: u64,
    end: u64,
    typ: i32,
    pid: u32,
    sleep: bool,
    reply: ReplyEmpty,
  ) {
    let fs = Arc::clone(&self.fs);
    self.runtime.spawn(async move {
      match fs.do_setlk(ino.0, fh.0, lock_owner.0, start, end, typ, pid, sleep).await {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(to_fuser_errno(errno)),
      }
    });
  }
}

/// Handle to a running FUSE3 mount.
pub struct MountGuard {
  target: String,
  cancel: CancellationToken,
  task: JoinHandle<()>,
}

impl MountGuard {
  /// Returns the mount target path.
  pub fn target(&self) -> &str {
    &self.target
  }

  /// Triggers an orderly unmount and waits for the FUSE session task to exit.
  pub async fn unmount(mut self) -> Result<()> {
    self.cancel.cancel();
    let _ = (&mut self.task).await;
    Ok(())
  }

  /// Waits for the FUSE session task to exit (either because the mount was
  /// detached externally or because the underlying stream was cancelled).
  pub async fn wait(mut self) {
    let _ = (&mut self.task).await;
  }
}

impl Drop for MountGuard {
  fn drop(&mut self) {
    self.cancel.cancel();
  }
}

fn build_mount_config(config: &MountConfig, allow_other: bool) -> Config {
  let mut cfg = Config::default();
  cfg.mount_options = vec![
    MountOption::FSName("needy-fs".to_owned()),
    MountOption::DefaultPermissions,
    if config.writable {
      MountOption::RW
    } else {
      MountOption::RO
    },
  ];
  cfg.acl = if allow_other {
    SessionACL::All
  } else {
    SessionACL::Owner
  };
  cfg
}

/// Mounts a workspace over an existing [`FsRpcClient`], performing the initial
/// `FsMount` handshake and monitoring `client.cancelled()` for automatic
/// unmount on disconnect or `FsForceUnmount`.
pub async fn spawn_mount(client: Arc<FsRpcClient>, mut config: MountConfig) -> Result<MountGuard> {
  let mounted = client
    .mount(FsMount {
      executor: config.executor.clone(),
      source: config.source.clone(),
      target: config.target.clone(),
      writable: config.writable,
      lock_mode: config.lock_mode.into(),
      exclude: Vec::new(),
      read_only: Vec::new(),
    })
    .await
    .map_err(|errno| anyhow::anyhow!("FsMount failed with errno {errno}"))?;

  let root = mounted.root.as_ref().context("FsMount did not return root attributes")?;
  let kind = FsFileType::try_from(root.kind).context("FsMount returned an unknown root type")?;
  super::target::prepare(Path::new(&config.target), kind, config.uid, config.gid)?;
  if kind == FsFileType::Regular {
    config.attr_ttl = Duration::ZERO;
    config.entry_ttl = Duration::ZERO;
  }

  config.writable = mounted.writable;
  config.case_insensitive = mounted.case_insensitive;
  config.watch_supported = mounted.watch_supported;
  if config.watch_supported && kind != FsFileType::Regular && config.attr_ttl == MountConfig::DEFAULT_ATTR_TTL {
    config.attr_ttl = MountConfig::DEFAULT_WATCHED_TTL;
    config.entry_ttl = MountConfig::DEFAULT_WATCHED_TTL;
  }
  if let Ok(mode) = FsLockMode::try_from(mounted.lock_mode)
    && mode != FsLockMode::Unspecified
  {
    config.lock_mode = mode;
  }

  let target = config.target.clone();
  let runtime = tokio::runtime::Handle::current();
  let mount_client = Arc::clone(&client);
  let mount_config = config.clone();
  let mount_target = target.clone();
  let mount_runtime = runtime.clone();

  let (fs, mut session) = tokio::task::spawn_blocking(move || -> Result<(Arc<NeedyFs>, Session<FuserBridge>)> {
    let make_fs = || {
      let mut fs = NeedyFs::new(Arc::clone(&mount_client), mount_config.clone());
      fs.file_root = kind == FsFileType::Regular;
      Arc::new(fs)
    };

    let fs = make_fs();
    let bridge = FuserBridge {
      fs: Arc::clone(&fs),
      runtime: mount_runtime.clone(),
    };
    let cfg = build_mount_config(&mount_config, true);
    match Session::new(bridge, Path::new(&mount_target), &cfg) {
      Ok(session) => Ok((fs, session)),
      Err(err) if !nix::unistd::geteuid().is_root() => {
        tracing::warn!("unprivileged FUSE3 mount with allow_other failed at {mount_target} ({err}); retrying without allow_other");
        let fs = make_fs();
        let bridge = FuserBridge {
          fs: Arc::clone(&fs),
          runtime: mount_runtime,
        };
        let cfg = build_mount_config(&mount_config, false);
        let session = Session::new(bridge, Path::new(&mount_target), &cfg)
          .with_context(|| format!("failed to mount unprivileged FUSE3 at {mount_target}"))?;
        Ok((fs, session))
      }
      Err(err) => Err(err).with_context(|| format!("failed to mount FUSE3 at {mount_target}")),
    }
  })
  .await
  .context("FUSE3 mount task panicked")??;

  let notifier = session.notifier();
  let unmounter = session.unmount_callable();
  fs.spawn_event_consumer(&runtime, notifier);

  let (done_tx, done_rx) = oneshot::channel::<std::io::Result<()>>();
  std::thread::Builder::new()
    .name("needy-fuser".to_owned())
    .spawn(move || {
      let res = session.run();
      let _ = done_tx.send(res);
    })
    .context("failed to spawn FUSE3 session thread")?;

  let client_cancel = client.cancelled();
  // Separate token for orderly `MountGuard::unmount()` so we unmount the kernel
  // FUSE session FIRST while `FsRpcClient` is still alive to flush dirty
  // writeback pages, and only cancel `client_cancel` afterward.
  let unmount_cancel = CancellationToken::new();
  let guard_cancel = unmount_cancel.clone();
  let target_for_task = target.clone();
  let task = tokio::spawn(async move {
    let mut done_rx = done_rx;
    let run_unmount = |mut unmounter: fuser::SessionUnmounter, target_path: String| async move {
      let umount_res = tokio::time::timeout(Duration::from_secs(5), tokio::task::spawn_blocking(move || unmounter.unmount())).await;
      let needs_detach = match umount_res {
        Ok(Ok(Ok(()))) => false,
        Ok(Ok(Err(err))) => {
          tracing::warn!("FUSE3 unmount at {target_path} failed ({err}); detaching");
          true
        }
        Ok(Err(err)) => {
          tracing::warn!("FUSE3 unmount task at {target_path} panicked ({err}); detaching");
          true
        }
        Err(_) => {
          tracing::warn!("FUSE3 unmount at {target_path} timed out; detaching");
          true
        }
      };
      if needs_detach {
        let _ = tokio::task::spawn_blocking(move || detach(&target_path)).await;
      }
    };

    tokio::select! {
      res = &mut done_rx => {
        match res {
          Ok(Ok(())) => tracing::debug!("FUSE3 session at {target_for_task} exited"),
          Ok(Err(err)) => tracing::warn!("FUSE3 session at {target_for_task} exited with error: {err}"),
          Err(_) => tracing::warn!("FUSE3 session thread at {target_for_task} terminated unexpectedly"),
        }
        client_cancel.cancel();
      }
      _ = unmount_cancel.cancelled() => {
        tracing::info!("unmounting FUSE3 at {target_for_task} (orderly unmount)");
        run_unmount(unmounter, target_for_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), done_rx).await;
        client_cancel.cancel();
      }
      _ = client_cancel.cancelled() => {
        tracing::info!("unmounting FUSE3 at {target_for_task} after session cancellation");
        run_unmount(unmounter, target_for_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), done_rx).await;
      }
    }
  });

  Ok(MountGuard {
    target,
    cancel: guard_cancel,
    task,
  })
}

/// Convenience entry point that constructs an [`FsRpcClient`] from a raw
/// bidirectional `FsService::Session` stream and mounts it at `config.target`.
pub async fn mount_with_stream<S>(tx: mpsc::Sender<SessionRequest>, rx: S, config: MountConfig) -> Result<MountGuard>
where
  S: futures_util::Stream<Item = std::result::Result<SessionResponse, tonic::Status>> + Send + 'static,
{
  let client = FsRpcClient::from_stream(tx, rx);
  spawn_mount(client, config).await
}

#[cfg(test)]
mod tests {
  use super::*;
  use needy_api_proto::v1::{FsCreated, FsOpened, session_request, session_response};
  use tokio_stream::wrappers::ReceiverStream;

  // ROOT CAUSE:
  //
  // If a guest opened or created a file with POSIX `O_*` flags (such as
  // `O_WRONLY | O_CREAT | O_EXCL` used for atomic temp-file writes), the
  // executor returned adjusted POSIX `O_*` bits in `FsOpened.open_flags` /
  // `FsCreated.open_flags` and `NeedyFs` forwarded them verbatim into FUSE's
  // `ReplyOpen.flags` / `ReplyCreate.flags` (`FOPEN_*` bitmask). On Linux 6.9+
  // kernels, `O_EXCL` (0x80) collided with `FOPEN_PASSTHROUGH` (1 << 7) without
  // a backing_id and caused the kernel to fail the syscall with `EIO`, leaving
  // behind a 0-byte file on the executor.
  //
  // Before the fix, `ReplyOpen.flags` and `ReplyCreate.flags` carried POSIX `O_*` bits.
  // The fix returns valid `FopenFlags` for both `open` and `create`.
  #[tokio::test]
  async fn open_and_create_do_not_forward_posix_o_flags_as_fopen_flags() {
    let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(8);
    let (resp_tx, resp_rx) = mpsc::channel::<std::result::Result<SessionResponse, tonic::Status>>(8);

    let server = tokio::spawn(async move {
      let posix_flags = (libc::O_RDWR | libc::O_CREAT | libc::O_EXCL) as u32;
      while let Some(req) = req_rx.recv().await {
        let body = match req.body {
          Some(session_request::Body::Create(_)) => session_response::Body::Created(FsCreated {
            attr: Some(FsAttr {
              ino: 2,
              size: 0,
              blocks: 0,
              atime_sec: 0,
              atime_nsec: 0,
              mtime_sec: 0,
              mtime_nsec: 0,
              ctime_sec: 0,
              ctime_nsec: 0,
              kind: FsFileType::Regular as i32,
              perm: 0o600,
              nlink: 1,
              uid: 1000,
              gid: 1000,
              blksize: 4096,
            }),
            generation: 1,
            fh: 11,
            open_flags: posix_flags,
          }),
          Some(session_request::Body::Open(_)) => session_response::Body::Opened(FsOpened {
            fh: 12,
            open_flags: posix_flags,
          }),
          _ => continue,
        };
        let _ = resp_tx
          .send(Ok(SessionResponse {
            id: req.id,
            body: Some(body),
          }))
          .await;
      }
    });

    let client = FsRpcClient::from_stream(req_tx, ReceiverStream::new(resp_rx));
    let config = MountConfig::new("/tmp/mnt", "build", "/src", true, 1000, 1000);
    let mut fs = NeedyFs::new(client, config);

    let created = fs
      .do_create(1, OsStr::new(".credentials.json.tmp"), 0o600, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
      .await
      .expect("create should succeed");
    assert_eq!(created.fh, 11);
    assert_eq!(created.flags, FopenFlags::empty());

    let opened = fs.do_open(2, OpenFlags(libc::O_RDWR | libc::O_EXCL)).await.expect("open should succeed");
    assert_eq!(opened.fh, 12);
    assert_eq!(opened.flags, FopenFlags::empty());

    fs.file_root = true;
    let opened = fs.do_open(1, OpenFlags(libc::O_RDONLY)).await.expect("open file root should succeed");
    assert_eq!(opened.fh, 12);
    assert_eq!(opened.flags, FopenFlags::FOPEN_DIRECT_IO, "a regular root must bypass the kernel's initially zero/stale size");

    drop(fs);
    let _ = server.await;
  }

  #[tokio::test]
  async fn live_fuser_mount_kernel_cache_and_host_notify_invalidation() {
    if !Path::new("/dev/fuse").exists() {
      eprintln!("skipping live FUSE test: /dev/fuse not available");
      return;
    }

    let host_dir = tempfile::tempdir().expect("host tempdir");
    let mnt_dir = tempfile::tempdir().expect("mount tempdir");
    std::fs::write(host_dir.path().join("hello.txt"), "v1-initial-content").expect("seed hello.txt");
    std::fs::create_dir_all(host_dir.path().join("sub/dir")).expect("seed sub/dir");
    std::fs::write(host_dir.path().join("sub/dir/nested.txt"), "nested-v1").expect("seed nested.txt");

    let rpc_count = Arc::new(AtomicU64::new(0));
    let (client_req_tx, mut client_req_rx) = mpsc::channel::<SessionRequest>(128);
    let (server_req_tx, server_req_rx) = mpsc::channel::<std::result::Result<SessionRequest, tonic::Status>>(128);
    let (raw_resp_tx, mut raw_resp_rx) = mpsc::channel::<SessionResponse>(128);
    let (client_resp_tx, client_resp_rx) = mpsc::channel::<std::result::Result<SessionResponse, tonic::Status>>(128);

    let rpc_count_fwd = Arc::clone(&rpc_count);
    let forwarder = tokio::spawn(async move {
      while let Some(req) = client_req_rx.recv().await {
        rpc_count_fwd.fetch_add(1, Ordering::Relaxed);
        if server_req_tx.send(Ok(req)).await.is_err() {
          break;
        }
      }
    });
    let resp_forwarder = tokio::spawn(async move {
      while let Some(resp) = raw_resp_rx.recv().await {
        if client_resp_tx.send(Ok(resp)).await.is_err() {
          break;
        }
      }
    });

    let server = tokio::spawn(async move {
      needy_core_executor::fs::HostFs::serve_stream(
        ReceiverStream::new(server_req_rx),
        raw_resp_tx,
        needy_core_executor::fs::HostFs::open_mount,
      )
      .await;
    });

    let uid = nix::unistd::geteuid().as_raw();
    let gid = nix::unistd::getegid().as_raw();
    let config = MountConfig::new(
      mnt_dir.path().to_string_lossy().into_owned(),
      "local",
      host_dir.path().to_string_lossy().into_owned(),
      true,
      uid,
      gid,
    );
    let guard = match mount_with_stream(client_req_tx, ReceiverStream::new(client_resp_rx), config).await {
      Ok(g) => g,
      Err(err) => {
        eprintln!("skipping live FUSE test: mount failed ({err:#})");
        return;
      }
    };

    let mnt_hello = mnt_dir.path().join("hello.txt");
    let mnt_nested = mnt_dir.path().join("sub/dir/nested.txt");

    // First read warms kernel dcache + attr cache + page cache (FOPEN_KEEP_CACHE).
    let initial = tokio::task::spawn_blocking({
      let p = mnt_hello.clone();
      move || std::fs::read_to_string(&p)
    })
    .await
    .unwrap()
    .expect("read initial hello.txt");
    assert_eq!(initial, "v1-initial-content");

    let rpcs_after_warm = rpc_count.load(Ordering::Relaxed);

    // 1) Benchmark 1000x stat() + 100x open()+read() against the live Linux kernel cache.
    let (stat_elapsed, read_elapsed) = tokio::task::spawn_blocking({
      let p_hello = mnt_hello.clone();
      let p_nested = mnt_nested.clone();
      move || {
        let t0 = Instant::now();
        for _ in 0..1000 {
          let meta = std::fs::metadata(&p_nested).expect("stat nested");
          assert_eq!(meta.len(), 9);
        }
        let stat_elapsed = t0.elapsed();

        let t1 = Instant::now();
        for _ in 0..100 {
          let content = std::fs::read_to_string(&p_hello).expect("read cached hello");
          assert_eq!(content, "v1-initial-content");
        }
        let read_elapsed = t1.elapsed();
        (stat_elapsed, read_elapsed)
      }
    })
    .await
    .unwrap();
    let rpcs_during_hot = rpc_count.load(Ordering::Relaxed) - rpcs_after_warm;
    eprintln!(
      "[live fuser 0.19 bench] 1000x stat={:?} ({:.2}µs/op), 100x open+read={:?} ({:.2}µs/op), extra_rpcs={}",
      stat_elapsed,
      stat_elapsed.as_secs_f64() * 1e6 / 1000.0,
      read_elapsed,
      read_elapsed.as_secs_f64() * 1e6 / 100.0,
      rpcs_during_hot,
    );

    // 2) External host write must invalidate Linux kernel page cache + attr cache
    //    via FsEventBatch -> fuser::Notifier::inval_inode well before the 300s TTL.
    let modify_start = Instant::now();
    std::fs::write(host_dir.path().join("hello.txt"), "v2-updated-on-host-12345").expect("host modify");
    let mut saw_v2 = false;
    for _ in 0..40 {
      tokio::time::sleep(Duration::from_millis(25)).await;
      let content = tokio::task::spawn_blocking({
        let p = mnt_hello.clone();
        move || std::fs::read_to_string(&p)
      })
      .await
      .unwrap()
      .expect("read after host modify");
      if content == "v2-updated-on-host-12345" {
        saw_v2 = true;
        break;
      }
    }
    let inval_latency = modify_start.elapsed();
    eprintln!("[live fuser 0.19 notify] host modify -> kernel cache invalidated in {:?}", inval_latency);
    assert!(saw_v2, "guest did not observe host modification via FUSE_NOTIFY_INVAL_INODE");

    // 3) Prime negative dcache for a missing file, then create it on host and verify visibility.
    let mnt_created = mnt_dir.path().join("created_on_host.txt");
    let missing_err = tokio::task::spawn_blocking({
      let p = mnt_created.clone();
      move || std::fs::metadata(&p)
    })
    .await
    .unwrap();
    assert!(missing_err.is_err());

    std::fs::write(host_dir.path().join("created_on_host.txt"), "brand-new").expect("host create");
    let mut saw_created = false;
    for _ in 0..40 {
      tokio::time::sleep(Duration::from_millis(25)).await;
      let res = tokio::task::spawn_blocking({
        let p = mnt_created.clone();
        move || std::fs::read_to_string(&p)
      })
      .await
      .unwrap();
      if res.ok().as_deref() == Some("brand-new") {
        saw_created = true;
        break;
      }
    }
    assert!(saw_created, "guest did not observe host file creation via FUSE_NOTIFY_INVAL_ENTRY");

    // 4) Delete the file on host and verify kernel dcache drops it via FUSE_NOTIFY_DELETE.
    std::fs::remove_file(host_dir.path().join("created_on_host.txt")).expect("host remove");
    let mut saw_deleted = false;
    for _ in 0..40 {
      tokio::time::sleep(Duration::from_millis(25)).await;
      let res = tokio::task::spawn_blocking({
        let p = mnt_created.clone();
        move || std::fs::metadata(&p)
      })
      .await
      .unwrap();
      if res.is_err() {
        saw_deleted = true;
        break;
      }
    }
    assert!(saw_deleted, "guest did not observe host file deletion via FUSE_NOTIFY_DELETE");

    guard.unmount().await.expect("unmount");
    forwarder.abort();
    resp_forwarder.abort();
    server.abort();
  }

  /// Empirical repro for F3: `InodeLedger` decouples kernel `nlookup` from
  /// server refs, sheds duplicate server refs immediately, refuses to send
  /// `FORGET` until kernel `nlookup == 0`, and ignores cross-epoch forgets.
  #[test]
  fn repro_f3_inode_ledger_prevents_dead_inode_resurrection_and_excess_ref_leak() {
    let ledger = InodeLedger::new();

    // First server lookup acquires 1 server ref (0 excess).
    assert_eq!(ledger.record_server_ref(1, 42), 0);
    assert!(ledger.is_live(1, 42));

    // A second server ref (e.g. readdirplus / prefetch) sheds 1 immediately so
    // the actor never leaks unbounded server nlookup refs.
    assert_eq!(ledger.record_server_ref(1, 42), 1);

    // Kernel receives 2 lookups (1 from lookup, 1 from readdirplus).
    ledger.add_kernel_ref(1, 42);
    ledger.add_kernel_ref(1, 42);

    // Kernel forgets 1 -> inode must stay live (1 ref still in kernel).
    assert_eq!(ledger.on_kernel_forget(1, 42, 1), None);
    assert!(ledger.is_live(1, 42));

    // Kernel forgets the last 1 -> ledger releases the single server ref and
    // marks the inode no longer live so `meta_cache` cannot resurrect it.
    assert_eq!(ledger.on_kernel_forget(1, 42, 1), Some(1));
    assert!(!ledger.is_live(1, 42));

    // Cross-epoch forget (after reconnect) must NOT emit a server FORGET.
    assert_eq!(ledger.record_server_ref(1, 99), 0);
    ledger.add_kernel_ref(1, 99);
    assert_eq!(ledger.on_kernel_forget(2, 99, 1), None);
  }

  /// Empirical repro for F10: `SmallFileCache::clear()` (triggered by
  /// `OVERFLOW` / reconnect) must clear the file-content cache while preserving
  /// already-open local read handles so active readers never see `EBADF`.
  #[tokio::test]
  async fn repro_f10_small_file_cache_clear_preserves_open_handles() {
    let cache = SmallFileCache::new();
    let seq = cache.current_seq();
    cache.insert_read_through_fenced(10, Bytes::from_static(b"hello-world"), seq).await;

    let fh = cache.try_open_readonly(10, Duration::from_secs(60)).await.expect("cached small file should open locally");
    assert!(SmallFileCache::is_local_fh(fh));

    // Simulate `OVERFLOW` / reconnect cache clear while `fh` is still open.
    cache.clear().await;

    // New opens must miss the cleared cache...
    assert!(cache.try_open_readonly(10, Duration::from_secs(60)).await.is_none());
    // ...but the already-open handle must still read cleanly without EBADF.
    let data = cache.read(fh, 0, 64).await.expect("open handle must survive clear()");
    assert_eq!(data.as_ref(), b"hello-world");

    cache.release(fh).await;
    assert!(cache.read(fh, 0, 64).await.is_none());
  }

  /// Empirical repro for F18a: in `FsLockMode::Remote`, `do_open` must NOT
  /// hand out a synthetic local `SmallFileCache` fh (which would fail `fcntl`
  /// with `EBADF` on the server), and `do_getlk`/`do_setlk` on a local overlay
  /// fh must route to `LocalLockTable` instead of the server.
  #[tokio::test]
  async fn repro_f18_remote_lock_handles_local_fh_without_ebadf() {
    let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(8);
    let (resp_tx, resp_rx) = mpsc::channel::<std::result::Result<SessionResponse, tonic::Status>>(8);
    let server = tokio::spawn(async move {
      while let Some(req) = req_rx.recv().await {
        if let Some(session_request::Body::Open(_)) = req.body {
          let _ = resp_tx
            .send(Ok(SessionResponse {
              id: req.id,
              body: Some(session_response::Body::Opened(FsOpened {
                fh: 77,
                open_flags: 0,
              })),
            }))
            .await;
        }
      }
    });

    let client = FsRpcClient::from_stream(req_tx, ReceiverStream::new(resp_rx));
    let mut config = MountConfig::new("/tmp/mnt", "build", "/src", true, 1000, 1000);
    config.lock_mode = FsLockMode::Remote;
    let fs = NeedyFs::new(client, config);

    // Seed small_files cache for inode 5.
    let seq = fs.small_files.current_seq();
    fs.small_files.insert_read_through_fenced(5, Bytes::from_static(b"abc"), seq).await;

    // Even though inode 5 is in `small_files`, `FsLockMode::Remote` must open
    // on the server so `fh` is valid for remote locks.
    let opened = fs.do_open(5, OpenFlags(libc::O_RDONLY)).await.expect("remote open");
    assert_eq!(opened.fh, 77);
    assert!(!SmallFileCache::is_local_fh(opened.fh));

    // And if a local handle (e.g. from `HybridTmpOverlay`) ever receives
    // `getlk`/`setlk` under `FsLockMode::Remote`, it must use `local_locks`
    // rather than failing with EBADF on the server.
    let local_fh = 1u64 << 63;
    fs.do_setlk(5, local_fh, 1, 0, 10, libc::F_WRLCK, 100, false).await.expect("local lock on local fh should succeed");
    let conflict = fs.do_getlk(5, local_fh, 2, 0, 10, libc::F_WRLCK, 200).await.expect("getlk on local fh should succeed");
    assert_eq!(conflict.typ, libc::F_WRLCK);
    assert_eq!(conflict.pid, 100);

    drop(fs);
    let _ = server.await;
  }
}
