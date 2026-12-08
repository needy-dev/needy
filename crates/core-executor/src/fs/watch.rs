//! Cross-platform host filesystem watcher pushing debounced [`v1::FsEventBatch`]
//! notifications over an active `FsService.Session` stream.
//!
//! # Architecture (inspired by OrbStack FSEvents, `rclone` ChangeNotify, and e2b `envd`)
//!
//! - Uses `notify::RecommendedWatcher` (macOS FSEvents, Linux inotify, Windows
//!   ReadDirectoryChanges) on the mounted directory root.
//! - Debounces bursty OS events over a short window (default 25 ms) and
//!   collapses massive bursts (>256 distinct paths, e.g. `git checkout` or
//!   `pnpm install`) into a single `FS_EVENT_KIND_OVERFLOW` event so WAN
//!   tunnels are never flooded.
//! - Suppresses self-echoes: mutations executed by `HostFs` itself over FUSE
//!   are recorded in [`SelfEchoFilter`] for 200 ms so the OS watcher does not
//!   bounce the guest's own writes back as invalidations.
//! - Resolves each changed relative path to `(ino, parent_ino, name)` using
//!   `HostFs`'s authoritative inode table so the FUSE3 client can invalidate
//!   entries in O(1) without maintaining a separate reverse path tree.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use needy_api_proto::v1;
use notify::event::{CreateKind, MetadataKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use super::HostFs;

/// Default debounce coalescing window before flushing an [`v1::FsEventBatch`].
pub const DEFAULT_DEBOUNCE_MS: u32 = 25;
/// Maximum distinct events in a single flushed batch before collapsing into
/// `FS_EVENT_KIND_OVERFLOW`.
pub const MAX_BATCH_EVENTS: usize = 256;
/// Window during which OS watcher events matching a recent `HostFs` RPC
/// mutation are treated as self-echoes and suppressed.
const SELF_ECHO_WINDOW: Duration = Duration::from_millis(200);
/// Maximum entries kept in [`SelfEchoFilter`] before pruning expired records.
const MAX_SELF_ECHO_ENTRIES: usize = 512;

/// Bounded capacity for the raw OS watcher -> debounce task channel.
const MAX_RAW_EVENTS: usize = 1024;

/// Metadata fingerprint of a host path right after `HostFs` mutated it.
///
/// Comparing against current `symlink_metadata` prevents suppressing a real
/// external host write (e.g. `rustfmt`, `prettier`, `git checkout`) that lands
/// on the same path within [`SELF_ECHO_WINDOW`] of a guest write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
  exists: bool,
  size: u64,
  mtime: Option<std::time::SystemTime>,
}

impl FileFingerprint {
  fn capture(abs_path: &Path) -> Self {
    match std::fs::symlink_metadata(abs_path) {
      Ok(meta) => Self {
        exists: true,
        size: meta.len(),
        mtime: meta.modified().ok(),
      },
      Err(_) => Self {
        exists: false,
        size: 0,
        mtime: None,
      },
    }
  }
}

/// Tracks recent mutations initiated through `HostFs` RPCs so the OS watcher
/// does not echo the guest's own writes back as remote invalidations, without
/// swallowing external host edits that change the file afterwards.
#[derive(Default)]
pub(crate) struct SelfEchoFilter {
  recent: Mutex<HashMap<String, (Instant, FileFingerprint)>>,
}

impl SelfEchoFilter {
  /// Records a completed mutation performed by `HostFs` at relative path
  /// `rel_path`, capturing the post-mutation host metadata fingerprint.
  pub(crate) fn record(&self, root: &Path, rel_path: &str, case_insensitive: bool) {
    let key = normalize_key(rel_path, case_insensitive);
    let abs = root.join(rel_path.trim_matches('/'));
    let fp = FileFingerprint::capture(&abs);
    let now = Instant::now();
    let mut guard = self.recent.lock().expect("self_echo lock poisoned");
    if guard.len() >= MAX_SELF_ECHO_ENTRIES {
      guard.retain(|_, (ts, _)| now.duration_since(*ts) < SELF_ECHO_WINDOW);
    }
    guard.insert(key, (now, fp));
  }

  /// Returns `true` ONLY when `rel_path` was mutated by `HostFs` within
  /// [`SELF_ECHO_WINDOW`] AND the host file's current metadata still matches
  /// the post-mutation fingerprint.
  pub(crate) fn is_recent(&self, root: &Path, rel_path: &str, case_insensitive: bool) -> bool {
    let key = normalize_key(rel_path, case_insensitive);
    let now = Instant::now();
    let entry = {
      let mut guard = self.recent.lock().expect("self_echo lock poisoned");
      match guard.get(&key).copied() {
        Some((ts, fp)) if now.duration_since(ts) < SELF_ECHO_WINDOW => Some(fp),
        Some(_) => {
          guard.remove(&key);
          None
        }
        None => None,
      }
    };
    let Some(recorded_fp) = entry else {
      return false;
    };
    let abs = root.join(rel_path.trim_matches('/'));
    let current_fp = FileFingerprint::capture(&abs);
    if current_fp == recorded_fp {
      true
    } else {
      let mut guard = self.recent.lock().expect("self_echo lock poisoned");
      guard.remove(&key);
      false
    }
  }
}

fn normalize_key(rel_path: &str, case_insensitive: bool) -> String {
  let trimmed = rel_path.trim_matches('/');
  if case_insensitive {
    trimmed.to_lowercase()
  } else {
    trimmed.to_string()
  }
}

/// Live control handle for a running host watcher attached to a session.
pub(crate) struct WatchHandle {
  enabled: Arc<AtomicBool>,
  debounce_ms: Arc<AtomicU64>,
  _watcher: RecommendedWatcher,
  task: tokio::task::JoinHandle<()>,
}

impl WatchHandle {
  /// Updates runtime watch parameters from a client [`v1::FsWatchControl`].
  pub(crate) fn apply_control(&self, ctrl: &v1::FsWatchControl) {
    self.enabled.store(ctrl.enabled, Ordering::Release);
    if ctrl.debounce_ms > 0 {
      self.debounce_ms.store(u64::from(ctrl.debounce_ms), Ordering::Release);
    }
  }
}

impl Drop for WatchHandle {
  fn drop(&mut self) {
    self.task.abort();
  }
}

/// Starts a recursive host filesystem watcher on `fs.root_path()` that pushes
/// debounced [`v1::FsEventBatch`] frames onto `outbound` (`id = 0`) once
/// `ready` is notified (guaranteeing `FsMounted` precedes any `FsEvents`).
///
/// Returns `None` if the OS watcher cannot be initialized (e.g., inotify watch
/// limit exhausted), allowing the mount to proceed without crashing.
pub(crate) fn start_watch(fs: HostFs, outbound: mpsc::Sender<v1::SessionResponse>, ready: Arc<tokio::sync::Notify>) -> Option<WatchHandle> {
  let root = fs.root_path().to_path_buf();
  let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());

  let (raw_tx, mut raw_rx) = mpsc::channel::<notify::Result<Event>>(MAX_RAW_EVENTS);
  let raw_overflow = Arc::new(AtomicBool::new(false));
  let raw_overflow_cb = Arc::clone(&raw_overflow);
  let mut watcher = notify::recommended_watcher(move |res| {
    if raw_tx.try_send(res).is_err() {
      raw_overflow_cb.store(true, Ordering::Release);
    }
  })
  .ok()?;

  if let Err(err) = watcher.watch(&root, RecursiveMode::Recursive) {
    tracing::debug!("host fs watcher unavailable for {}: {err}", root.display());
    return None;
  }

  let enabled = Arc::new(AtomicBool::new(true));
  let debounce_ms = Arc::new(AtomicU64::new(u64::from(DEFAULT_DEBOUNCE_MS)));
  let enabled_for_task = Arc::clone(&enabled);
  let debounce_for_task = Arc::clone(&debounce_ms);

  let task = tokio::spawn(async move {
    ready.notified().await;
    let mut seq = 0u64;
    let mut pending: HashMap<String, v1::FsEvent> = HashMap::new();
    let mut overflowed = false;

    loop {
      let first = match raw_rx.recv().await {
        Some(ev) => ev,
        None => break,
      };
      if raw_overflow.swap(false, Ordering::AcqRel) {
        overflowed = true;
      }
      if enabled_for_task.load(Ordering::Acquire) {
        ingest_notify_result(&fs, &root, &canon_root, first, &mut pending, &mut overflowed);
      }

      // Coalesce additional OS events arriving within the debounce window.
      let window = Duration::from_millis(debounce_for_task.load(Ordering::Acquire).max(1));
      let deadline = tokio::time::Instant::now() + window;
      loop {
        match tokio::time::timeout_at(deadline, raw_rx.recv()).await {
          Ok(Some(ev)) => {
            if raw_overflow.swap(false, Ordering::AcqRel) {
              overflowed = true;
            }
            if enabled_for_task.load(Ordering::Acquire) {
              ingest_notify_result(&fs, &root, &canon_root, ev, &mut pending, &mut overflowed);
            }
          }
          Ok(None) => return,
          Err(_) => break,
        }
      }

      if !enabled_for_task.load(Ordering::Acquire) {
        pending.clear();
        overflowed = false;
        continue;
      }

      let events = if overflowed {
        pending.clear();
        vec![v1::FsEvent {
          kind: v1::FsEventKind::Overflow as i32,
          path: String::new(),
          old_path: String::new(),
          ino: 0,
          parent_ino: 0,
          name: String::new(),
        }]
      } else if pending.is_empty() {
        continue;
      } else {
        pending.drain().map(|(_, ev)| ev).collect()
      };

      seq = seq.saturating_add(1);
      let resp = v1::SessionResponse {
        id: 0,
        body: Some(v1::session_response::Body::FsEvents(v1::FsEventBatch { seq, events })),
      };
      match outbound.try_send(resp) {
        Ok(()) => {
          overflowed = false;
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
          overflowed = true;
        }
        Err(mpsc::error::TrySendError::Closed(_)) => break,
      }
    }
  });

  Some(WatchHandle {
    enabled,
    debounce_ms,
    _watcher: watcher,
    task,
  })
}

fn ingest_notify_result(
  fs: &HostFs,
  root: &Path,
  canon_root: &Path,
  res: notify::Result<Event>,
  pending: &mut HashMap<String, v1::FsEvent>,
  overflowed: &mut bool,
) {
  if *overflowed {
    return;
  }
  let Ok(ev) = res else {
    *overflowed = true;
    return;
  };
  // Check `need_rescan()` BEFORE `map_event_kind`: notify 8.2.2 tags Linux
  // `IN_Q_OVERFLOW` and macOS `MustScanSubDirs` with `EventKind::Other` + `Flag::Rescan`.
  if ev.need_rescan() {
    *overflowed = true;
    return;
  }
  let Some(kind) = map_event_kind(&ev.kind) else {
    return;
  };

  for abs_path in &ev.paths {
    let Some(rel) = relative_posix_path(abs_path, root, canon_root) else {
      continue;
    };
    if fs.is_watch_excluded(&rel) {
      continue;
    }
    if fs.is_recent_self_echo(&rel) {
      continue;
    }
    if pending.len() >= MAX_BATCH_EVENTS && !pending.contains_key(&rel) {
      *overflowed = true;
      return;
    }
    let (ino, parent_ino, name) = fs.resolve_watch_inodes(&rel);
    let merged_kind = match pending.get(&rel).and_then(|prev| v1::FsEventKind::try_from(prev.kind).ok()) {
      // Preserve directory-mutating kinds when a follow-up Write/Chmod arrives
      // in the same debounce window (e.g. Linux inotify Create -> Write, or
      // macOS FSEvents Remove -> Metadata/Write).
      Some(prev @ (v1::FsEventKind::Create | v1::FsEventKind::Remove | v1::FsEventKind::Rename))
        if matches!(kind, v1::FsEventKind::Write | v1::FsEventKind::Chmod) =>
      {
        prev
      }
      _ => kind,
    };
    pending.insert(
      rel.clone(),
      v1::FsEvent {
        kind: merged_kind as i32,
        path: rel,
        old_path: String::new(),
        ino,
        parent_ino,
        name,
      },
    );
  }
}

fn map_event_kind(kind: &EventKind) -> Option<v1::FsEventKind> {
  match kind {
    EventKind::Create(CreateKind::Any | CreateKind::File | CreateKind::Folder | CreateKind::Other) => Some(v1::FsEventKind::Create),
    EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Any | ModifyKind::Other) => Some(v1::FsEventKind::Write),
    EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => None,
    EventKind::Modify(ModifyKind::Metadata(_)) => Some(v1::FsEventKind::Chmod),
    EventKind::Modify(ModifyKind::Name(RenameMode::Any | RenameMode::Both | RenameMode::From | RenameMode::To | RenameMode::Other)) => {
      Some(v1::FsEventKind::Rename)
    }
    EventKind::Remove(RemoveKind::Any | RemoveKind::File | RemoveKind::Folder | RemoveKind::Other) => Some(v1::FsEventKind::Remove),
    // Ignore pure access-time reads and untyped catch-alls.
    EventKind::Access(_) | EventKind::Any | EventKind::Other => None,
  }
}

fn relative_posix_path(abs: &Path, root: &Path, canon_root: &Path) -> Option<String> {
  let rel = abs.strip_prefix(canon_root).or_else(|_| abs.strip_prefix(root)).ok()?;
  let mut parts = Vec::new();
  for comp in rel.components() {
    if let std::path::Component::Normal(seg) = comp {
      parts.push(seg.to_string_lossy().into_owned());
    }
  }
  Some(parts.join("/"))
}

/// Pure helper exposed for unit-testing burst overflow folding without OS
/// filesystem timing variance.
#[cfg(test)]
pub(crate) fn fold_events_for_test(events: Vec<v1::FsEvent>) -> Vec<v1::FsEvent> {
  if events.len() > MAX_BATCH_EVENTS {
    return vec![v1::FsEvent {
      kind: v1::FsEventKind::Overflow as i32,
      path: String::new(),
      old_path: String::new(),
      ino: 0,
      parent_ino: 0,
      name: String::new(),
    }];
  }
  events
}

#[cfg(test)]
mod tests {
  use super::*;
  use notify::event::{EventAttributes, Flag, MetadataKind, ModifyKind, RemoveKind};

  #[test]
  fn repro_f2_rescan_flag_on_other_event_triggers_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let fs = HostFs::open(dir.path(), true, v1::FsLockMode::Local).unwrap();
    let canon = std::fs::canonicalize(dir.path()).unwrap();
    let mut pending = HashMap::new();
    let mut overflowed = false;

    let ev = Event {
      kind: EventKind::Other,
      paths: Vec::new(),
      attrs: EventAttributes::new(),
    }
    .set_flag(Flag::Rescan);

    ingest_notify_result(&fs, dir.path(), &canon, Ok(ev), &mut pending, &mut overflowed);
    assert!(overflowed, "Flag::Rescan on EventKind::Other must trigger overflow");
  }

  #[test]
  fn repro_f9_debounce_preserves_remove_followed_by_chmod_or_write() {
    let dir = tempfile::tempdir().unwrap();
    let fs = HostFs::open(dir.path(), true, v1::FsLockMode::Local).unwrap();
    let canon = std::fs::canonicalize(dir.path()).unwrap();
    let target = canon.join("deleted.txt");
    let mut pending = HashMap::new();
    let mut overflowed = false;

    ingest_notify_result(
      &fs,
      dir.path(),
      &canon,
      Ok(Event::new(EventKind::Remove(RemoveKind::File)).add_path(target.clone())),
      &mut pending,
      &mut overflowed,
    );
    ingest_notify_result(
      &fs,
      dir.path(),
      &canon,
      Ok(Event::new(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any))).add_path(target)),
      &mut pending,
      &mut overflowed,
    );

    let ev = pending.get("deleted.txt").expect("event present");
    assert_eq!(ev.kind, v1::FsEventKind::Remove as i32, "Remove must not be downgraded to Chmod");
  }

  #[test]
  fn repro_f15a_maps_ownership_and_writetime_metadata_events() {
    assert_eq!(
      map_event_kind(&EventKind::Modify(ModifyKind::Metadata(MetadataKind::Ownership))),
      Some(v1::FsEventKind::Chmod),
      "macOS chown (Ownership) must not be dropped"
    );
    assert_eq!(
      map_event_kind(&EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime))),
      Some(v1::FsEventKind::Chmod),
      "WriteTime metadata event must not be dropped"
    );
    assert_eq!(
      map_event_kind(&EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))),
      None,
      "pure AccessTime reads should still be ignored"
    );
  }
}
