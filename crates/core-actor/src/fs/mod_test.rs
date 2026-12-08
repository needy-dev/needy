use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use needy_api_proto::v1::{
  FsAttr, FsAttrReply, FsData, FsError, FsForceUnmount, FsLockMode, FsMount, FsMounted, FsPong, SessionRequest, SessionResponse,
  session_request, session_response,
};
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use super::client::{EIO, FsRpcClient, SessionConnector, SessionResponseStream};
use super::neg_cache::NegativeCache;
use super::prefetch::{BACKWARD_SEEK_WINDOW, FORWARD_SKIP_TOLERANCE, INITIAL_REQUEST_SIZE, MAX_REQUEST_SIZE, Prefetcher, ReadSource};
use super::write_behind::{WriteBehind, WriteSink};

// ---------------------------------------------------------------------------
// NegativeCache tests
// ---------------------------------------------------------------------------

#[test]
fn fs_ttl_env_parses_positive_seconds_only() {
  assert_eq!(super::parse_ttl_secs(None), None);
  assert_eq!(super::parse_ttl_secs(Some("")), None);
  assert_eq!(super::parse_ttl_secs(Some("0")), None);
  assert_eq!(super::parse_ttl_secs(Some("abc")), None);
  assert_eq!(super::parse_ttl_secs(Some("15")), Some(Duration::from_secs(15)));
  assert_eq!(super::parse_ttl_secs(Some(" 30 ")), Some(Duration::from_secs(30)));
}

#[test]
fn neg_cache_expiry_and_invalidation() {
  let cache = NegativeCache::new(16, Duration::from_millis(40));
  cache.insert(1, "missing.txt");
  cache.insert(1, "other.txt");
  cache.insert(2, "sibling.txt");

  assert!(cache.contains(1, "missing.txt"));
  assert!(cache.contains(1, "other.txt"));
  assert!(cache.contains(2, "sibling.txt"));

  cache.invalidate(1, "missing.txt");
  assert!(!cache.contains(1, "missing.txt"));
  assert!(cache.contains(1, "other.txt"));

  cache.invalidate_parent(1);
  assert!(!cache.contains(1, "other.txt"));
  assert!(cache.contains(2, "sibling.txt"));

  std::thread::sleep(Duration::from_millis(60));
  assert!(!cache.contains(2, "sibling.txt"));
}

#[test]
fn neg_cache_fifo_eviction() {
  let cache = NegativeCache::new(3, Duration::from_secs(60));
  cache.insert(1, "a");
  cache.insert(1, "b");
  cache.insert(1, "c");
  assert_eq!(cache.len(), 3);

  cache.insert(1, "d");
  assert_eq!(cache.len(), 3);
  assert!(!cache.contains(1, "a"));
  assert!(cache.contains(1, "b"));
  assert!(cache.contains(1, "c"));
  assert!(cache.contains(1, "d"));

  cache.clear();
  assert!(cache.is_empty());
}

// ROOT CAUSE:
//
// On case-insensitive executors (Windows NTFS, macOS APFS) where
// `FsMounted.case_insensitive == true`, a negative lookup for `"FOO.TXT"`
// followed by creating `"foo.txt"` invalidated only the exact key `"foo.txt"`.
//
// Before the fix, `"FOO.TXT"` remained in `NegativeCache` and an immediate
// `open("FOO.TXT")` failed with stale `ENOENT` until the 1s TTL expired.
// The fix folds keys to lowercase when `case_insensitive` is true while
// keeping case-sensitive caches distinct.
#[test]
fn neg_cache_case_insensitivity_evicts_across_casing() {
  let insensitive = NegativeCache::with_case_sensitivity(16, Duration::from_secs(60), true);
  insensitive.insert(1, "FOO.TXT");
  assert!(insensitive.contains(1, "FOO.TXT"));
  assert!(insensitive.contains(1, "foo.txt"));
  assert!(insensitive.contains(1, "Foo.Txt"));

  insensitive.invalidate(1, "foo.txt");
  assert!(!insensitive.contains(1, "FOO.TXT"));
  assert!(!insensitive.contains(1, "foo.txt"));
  assert!(insensitive.is_empty());

  let sensitive = NegativeCache::with_case_sensitivity(16, Duration::from_secs(60), false);
  sensitive.insert(1, "FOO.TXT");
  assert!(sensitive.contains(1, "FOO.TXT"));
  assert!(!sensitive.contains(1, "foo.txt"));

  sensitive.invalidate(1, "foo.txt");
  assert!(sensitive.contains(1, "FOO.TXT"));
  sensitive.invalidate(1, "FOO.TXT");
  assert!(!sensitive.contains(1, "FOO.TXT"));
}

// ---------------------------------------------------------------------------
// Prefetcher tests
// ---------------------------------------------------------------------------

struct MockReadSource {
  file_size: u64,
  requests: Mutex<Vec<(u64, u32)>>,
}

impl MockReadSource {
  fn new(file_size: u64) -> Arc<Self> {
    Arc::new(Self {
      file_size,
      requests: Mutex::new(Vec::new()),
    })
  }

  fn recorded(&self) -> Vec<(u64, u32)> {
    self.requests.lock().unwrap().clone()
  }

  fn byte_at(offset: u64) -> u8 {
    ((offset / 4096) ^ (offset & 0xff)) as u8
  }
}

#[async_trait::async_trait]
impl ReadSource for MockReadSource {
  async fn read_range(&self, _ino: u64, _fh: u64, offset: u64, size: u32) -> Result<FsData, i32> {
    self.requests.lock().unwrap().push((offset, size));
    if offset >= self.file_size {
      return Ok(FsData {
        data: Vec::new(),
        eof: true,
      });
    }
    let avail = (self.file_size - offset).min(size as u64) as usize;
    let mut data = Vec::with_capacity(avail);
    for i in 0..avail {
      data.push(Self::byte_at(offset + i as u64));
    }
    let eof = offset + avail as u64 >= self.file_size;
    Ok(FsData { data, eof })
  }
}

#[tokio::test]
async fn prefetcher_two_stage_scaling_and_backward_seek() {
  let file_size = 64 * 1024 * 1024;
  let source = MockReadSource::new(file_size);
  let prefetcher = Prefetcher::new(Arc::clone(&source));

  // Read sequentially in 128 KiB chunks across multiple prefetch windows.
  let chunk_size = 128 * 1024u32;
  let mut offset = 0u64;
  let target = (INITIAL_REQUEST_SIZE * 4) as u64;
  while offset < target {
    let data = prefetcher.read(10, 1, offset, chunk_size).await.unwrap();
    assert_eq!(data.len(), chunk_size as usize);
    assert_eq!(data[0], MockReadSource::byte_at(offset));
    assert_eq!(data[data.len() - 1], MockReadSource::byte_at(offset + chunk_size as u64 - 1));
    offset += chunk_size as u64;
  }

  let reqs = source.recorded();
  assert!(reqs.len() >= 3, "expected scaled prefetch requests, got {reqs:?}");
  assert_eq!(reqs[0], (0, INITIAL_REQUEST_SIZE as u32));
  assert_eq!(reqs[1].1, (INITIAL_REQUEST_SIZE * 2).min(MAX_REQUEST_SIZE) as u32);
  assert_eq!(reqs[2].1, (INITIAL_REQUEST_SIZE * 4).min(MAX_REQUEST_SIZE) as u32);

  // Backward seek within 1 MiB should hit the backward SeekWindow with 0 RPCs.
  let reqs_before = source.recorded().len();
  let back_offset = offset - (BACKWARD_SEEK_WINDOW as u64 / 2);
  let back = prefetcher.read(10, 1, back_offset, 4096).await.unwrap();
  assert_eq!(back.len(), 4096);
  assert_eq!(back[0], MockReadSource::byte_at(back_offset));
  assert_eq!(source.recorded().len(), reqs_before, "backward seek should not issue RPCs");
}

#[tokio::test]
async fn prefetcher_tolerates_out_of_order_readahead_and_resets_on_random_seek() {
  let file_size = 64 * 1024 * 1024;
  let source = MockReadSource::new(file_size);
  let prefetcher = Prefetcher::new(Arc::clone(&source));

  // Initial read starts the 2-stage pipeline (stage 1: 1.125 MiB, stage 2: 2.25 MiB).
  let first = prefetcher.read(10, 2, 0, 128 * 1024).await.unwrap();
  assert_eq!(first.len(), 128 * 1024);

  // Out-of-order kernel readahead: read at 256 KiB before 128 KiB.
  let reqs_before = source.recorded().len();
  let ooo = prefetcher.read(10, 2, 256 * 1024, 128 * 1024).await.unwrap();
  assert_eq!(ooo.len(), 128 * 1024);
  assert_eq!(ooo[0], MockReadSource::byte_at(256 * 1024));
  let earlier = prefetcher.read(10, 2, 128 * 1024, 128 * 1024).await.unwrap();
  assert_eq!(earlier[0], MockReadSource::byte_at(128 * 1024));
  assert_eq!(source.recorded().len(), reqs_before, "out-of-order readahead inside window must not cancel prefetch stream");

  // Random seek far past FORWARD_SKIP_TOLERANCE resets window back to INITIAL_REQUEST_SIZE.
  let far_offset = (INITIAL_REQUEST_SIZE as u64) * 4 + FORWARD_SKIP_TOLERANCE + 1024 * 1024;
  let jumped = prefetcher.read(10, 2, far_offset, 4096).await.unwrap();
  assert_eq!(jumped.len(), 4096);
  assert_eq!(jumped[0], MockReadSource::byte_at(far_offset));

  let reqs = source.recorded();
  let reset_req = reqs.iter().find(|&&(off, _)| off == far_offset).copied();
  assert_eq!(reset_req, Some((far_offset, INITIAL_REQUEST_SIZE as u32)), "random seek should reset request size to INITIAL_REQUEST_SIZE");
}

// ---------------------------------------------------------------------------
// WriteBehind tests
// ---------------------------------------------------------------------------

struct MockWriteSink {
  inflight: AtomicUsize,
  max_inflight: AtomicUsize,
  writes: Mutex<HashMap<u64, Vec<u8>>>,
  gate: Option<Arc<Notify>>,
  fail_offset: Option<(u64, i32)>,
}

impl MockWriteSink {
  fn new(gate: Option<Arc<Notify>>, fail_offset: Option<(u64, i32)>) -> Arc<Self> {
    Arc::new(Self {
      inflight: AtomicUsize::new(0),
      max_inflight: AtomicUsize::new(0),
      writes: Mutex::new(HashMap::new()),
      gate,
      fail_offset,
    })
  }
}

#[async_trait::async_trait]
impl WriteSink for MockWriteSink {
  async fn write_chunk(&self, _ino: u64, _fh: u64, offset: u64, data: Vec<u8>) -> Result<u32, i32> {
    let cur = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
    self.max_inflight.fetch_max(cur, Ordering::SeqCst);

    if let Some(gate) = &self.gate {
      gate.notified().await;
    }

    self.inflight.fetch_sub(1, Ordering::SeqCst);

    if let Some((bad_offset, errno)) = self.fail_offset
      && offset == bad_offset
    {
      return Err(errno);
    }

    let len = data.len() as u32;
    self.writes.lock().unwrap().insert(offset, data);
    Ok(len)
  }
}

#[tokio::test]
async fn write_behind_pipelines_concurrently_and_orders_flush_barrier() {
  let gate = Arc::new(Notify::new());
  let sink = MockWriteSink::new(Some(Arc::clone(&gate)), None);
  let wb = WriteBehind::new(Arc::clone(&sink));

  assert!(!wb.has_written(7).await);

  // Enqueue 4 chunks; none have finished yet because `gate` is held.
  for i in 0..4u64 {
    let written = wb.write(1, 7, i * 1024, vec![i as u8; 1024]).await.unwrap();
    assert_eq!(written, 1024);
  }
  assert!(wb.has_written(7).await);

  // Give spawned tasks a moment to enter `write_chunk` concurrently.
  tokio::time::sleep(Duration::from_millis(20)).await;
  assert!(sink.max_inflight.load(Ordering::SeqCst) >= 2, "expected concurrent pipelined writes");

  // Start flush barrier while writes are still in flight, then release gate.
  let flush_task = {
    let wb_flush = async { wb.flush(7).await };
    let release_gate = async {
      tokio::time::sleep(Duration::from_millis(15)).await;
      gate.notify_waiters();
    };
    let (res, ()) = tokio::join!(wb_flush, release_gate);
    res
  };
  flush_task.unwrap();

  let recorded = sink.writes.lock().unwrap();
  assert_eq!(recorded.len(), 4);
  for i in 0..4u64 {
    assert_eq!(recorded.get(&(i * 1024)).unwrap(), &vec![i as u8; 1024]);
  }
}

#[tokio::test]
async fn write_behind_propagates_first_error_on_flush() {
  const ENOSPC: i32 = 28;
  let sink = MockWriteSink::new(None, Some((1024, ENOSPC)));
  let wb = WriteBehind::new(Arc::clone(&sink));

  wb.write(1, 9, 0, vec![1; 1024]).await.unwrap();
  wb.write(1, 9, 1024, vec![2; 1024]).await.unwrap();

  let err = wb.flush(9).await.unwrap_err();
  assert_eq!(err, ENOSPC);
}

// ROOT CAUSE:
//
// Path-based `stat(path)` issues FUSE `getattr(inode, fh = None)` right after a
// write. Previously `WriteBehind` only flushed by `fh`, so `getattr(inode, None)`
// did not wait for in-flight write-behind RPCs on `inode`, causing remote
// `getattr` to observe a stale `0`-byte size and poison `attr_cache`.
//
// Before the fix, there was no inode-level write-behind barrier.
// The fix adds `WriteBehind::flush_inode(ino)` so `getattr`/`lookup`/`read`/
// `setattr` drain all in-flight writes for that inode without blocking on other
// inodes or swallowing deferred handle errors meant for `flush`/`release`.
#[tokio::test]
async fn write_behind_flush_inode_drains_matching_inode_only() {
  let gate = Arc::new(Notify::new());
  let sink = MockWriteSink::new(Some(Arc::clone(&gate)), None);
  let wb = WriteBehind::new(Arc::clone(&sink));

  assert!(!wb.flush_inode(42).await);

  wb.write(42, 10, 0, vec![0xaa; 512]).await.unwrap();
  wb.write(42, 11, 512, vec![0xbb; 512]).await.unwrap();
  // Unrelated inode with no writes must not report flushed.
  assert!(!wb.flush_inode(99).await);

  let (flushed, ()) = tokio::join!(wb.flush_inode(42), async {
    tokio::time::sleep(Duration::from_millis(15)).await;
    gate.notify_waiters();
  });
  assert!(flushed);

  {
    let recorded = sink.writes.lock().unwrap();
    assert_eq!(recorded.get(&0).unwrap(), &vec![0xaa; 512]);
    assert_eq!(recorded.get(&512).unwrap(), &vec![0xbb; 512]);
  }

  wb.release(10).await.unwrap();
  wb.release(11).await.unwrap();
  assert!(!wb.flush_inode(42).await);
}

#[tokio::test]
async fn write_behind_flush_inode_preserves_deferred_error_for_handle_flush() {
  const ENOSPC: i32 = 28;
  let sink = MockWriteSink::new(None, Some((0, ENOSPC)));
  let wb = WriteBehind::new(Arc::clone(&sink));

  wb.write(7, 20, 0, vec![1; 512]).await.unwrap();
  assert!(wb.flush_inode(7).await);

  let err = wb.flush(20).await.unwrap_err();
  assert_eq!(err, ENOSPC);
}

// ---------------------------------------------------------------------------
// FsRpcClient tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rpc_client_multiplexes_out_of_order_responses() {
  let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(16);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(16);

  let client = FsRpcClient::from_stream(req_tx, ReceiverStream::new(resp_rx));

  // Mock server that collects two requests and replies in reverse order.
  tokio::spawn(async move {
    let r1 = req_rx.recv().await.unwrap();
    let r2 = req_rx.recv().await.unwrap();

    // Reply to r2 first, then r1.
    for r in [r2, r1] {
      let body = match r.body.unwrap() {
        session_request::Body::Ping(p) => session_response::Body::Pong(FsPong {
          timestamp_ms: p.timestamp_ms,
        }),
        session_request::Body::Getattr(g) => session_response::Body::Attr(FsAttrReply {
          attr: Some(FsAttr {
            ino: g.ino,
            size: g.ino * 10,
            ..Default::default()
          }),
        }),
        _ => session_response::Body::Error(FsError {
          errno: EIO,
          message: "unexpected".into(),
        }),
      };
      resp_tx
        .send(Ok(SessionResponse {
          id: r.id,
          body: Some(body),
        }))
        .await
        .unwrap();
    }
  });

  let (pong, attr) = tokio::join!(client.ping(12345), client.getattr(42, None));
  assert_eq!(pong.unwrap().timestamp_ms, 12345);
  assert_eq!(attr.unwrap().size, 420);
}

#[tokio::test]
async fn rpc_client_fails_fast_with_eio_on_disconnect() {
  let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(8);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

  let client = FsRpcClient::from_stream(req_tx, ReceiverStream::new(resp_rx));
  let cancel = client.cancelled();

  // Receive the request and immediately drop the response stream (disconnect).
  tokio::spawn(async move {
    let _req = req_rx.recv().await.unwrap();
    drop(resp_tx);
  });

  let err = client.ping(1).await.unwrap_err();
  assert_eq!(err, EIO);
  assert!(cancel.is_cancelled());

  // Subsequent calls after disconnect also fail immediately with EIO.
  assert_eq!(client.ping(2).await.unwrap_err(), EIO);
}

#[tokio::test]
async fn rpc_client_cancels_on_force_unmount() {
  let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(8);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

  let client = FsRpcClient::from_stream(req_tx, ReceiverStream::new(resp_rx));
  let cancel = client.cancelled();

  tokio::spawn(async move {
    let _req = req_rx.recv().await.unwrap();
    resp_tx
      .send(Ok(SessionResponse {
        id: 0,
        body: Some(session_response::Body::ForceUnmount(FsForceUnmount {
          reason: "run stopped".into(),
        })),
      }))
      .await
      .unwrap();
  });

  let err = client.getattr(1, None).await.unwrap_err();
  assert_eq!(err, EIO);
  assert!(cancel.is_cancelled());
  assert_eq!(client.force_unmount_reason().as_deref(), Some("run stopped"));
}

fn sample_mount_req() -> FsMount {
  FsMount {
    executor: "runner-x".into(),
    source: "/workspace".into(),
    target: "/home/actor/workspace".into(),
    writable: true,
    lock_mode: FsLockMode::Local.into(),
    ..Default::default()
  }
}

// ROOT CAUSE:
//
// If the runner's transport dropped transiently (e.g. idle-proxy cut),
// `FsRpcClient` cancelled its mount token immediately on stream EOF instead of
// reconnecting within the runner grace window.
//
// Before the fix, any unexpected stream close unmounted FUSE3 immediately.
// The fix fails in-flight RPCs with EIO, reconnects via the connector, replays
// `FsMount`, and resumes serving without cancelling the mount.
#[tokio::test]
async fn rpc_client_reconnects_after_transient_disconnect_and_replays_mount() {
  let (req_tx1, mut req_rx1) = mpsc::channel::<SessionRequest>(8);
  let (resp_tx1, resp_rx1) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

  let mount_req = sample_mount_req();
  let expected_mount = mount_req.clone();
  let attempts = Arc::new(AtomicUsize::new(0));
  let replayed_mount = Arc::new(Mutex::new(None::<FsMount>));

  let attempts_for_conn = Arc::clone(&attempts);
  let replayed_for_conn = Arc::clone(&replayed_mount);
  let connector: SessionConnector = Arc::new(move || {
    let attempt = attempts_for_conn.fetch_add(1, Ordering::SeqCst);
    let replayed = Arc::clone(&replayed_for_conn);
    Box::pin(async move {
      let (tx, mut rx) = mpsc::channel::<SessionRequest>(8);
      let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

      tokio::spawn(async move {
        let first = rx.recv().await.unwrap();
        if attempt == 0 {
          // Simulate daemon returning EIO to FsMount while the runner is still
          // reconnecting.
          let _ = resp_tx
            .send(Ok(SessionResponse {
              id: first.id,
              body: Some(session_response::Body::Error(FsError {
                errno: EIO,
                message: "runner not connected".into(),
              })),
            }))
            .await;
          return;
        }

        match first.body {
          Some(session_request::Body::Mount(m)) => {
            *replayed.lock().unwrap() = Some(m);
            resp_tx
              .send(Ok(SessionResponse {
                id: first.id,
                body: Some(session_response::Body::Mounted(FsMounted {
                  writable: true,
                  lock_mode: FsLockMode::Local.into(),
                  ..Default::default()
                })),
              }))
              .await
              .unwrap();
          }
          other => panic!("expected replayed FsMount, got {other:?}"),
        }

        while let Some(req) = rx.recv().await {
          let body = match req.body.unwrap() {
            session_request::Body::Ping(p) => session_response::Body::Pong(FsPong {
              timestamp_ms: p.timestamp_ms,
            }),
            session_request::Body::Getattr(g) => session_response::Body::Attr(FsAttrReply {
              attr: Some(FsAttr {
                ino: g.ino,
                size: 77,
                ..Default::default()
              }),
            }),
            _ => session_response::Body::Error(FsError {
              errno: EIO,
              message: "unexpected".into(),
            }),
          };
          if resp_tx
            .send(Ok(SessionResponse {
              id: req.id,
              body: Some(body),
            }))
            .await
            .is_err()
          {
            break;
          }
        }
      });

      let stream: SessionResponseStream = Box::pin(ReceiverStream::new(resp_rx));
      Ok((tx, stream))
    })
  });

  let client = FsRpcClient::with_connector(req_tx1, ReceiverStream::new(resp_rx1), connector, mount_req, Duration::from_secs(5));
  let cancel = client.cancelled();

  // Receive the initial request and drop the first stream without replying.
  tokio::spawn(async move {
    let _req = req_rx1.recv().await.unwrap();
    drop(resp_tx1);
  });

  // In-flight call fails with EIO, but the mount is NOT cancelled.
  let err = client.ping(1).await.unwrap_err();
  assert_eq!(err, EIO);
  assert!(!cancel.is_cancelled());

  // Subsequent calls wait through reconnect and succeed on the new session.
  let pong = client.ping(999).await.unwrap();
  assert_eq!(pong.timestamp_ms, 999);
  let attr = client.getattr(1, None).await.unwrap();
  assert_eq!(attr.ino, 1);
  assert_eq!(attr.size, 77);

  assert!(!cancel.is_cancelled());
  assert_eq!(client.session_epoch(), 1);
  assert_eq!(attempts.load(Ordering::SeqCst), 2);
  assert_eq!(replayed_mount.lock().unwrap().as_ref(), Some(&expected_mount));
}

#[tokio::test]
async fn rpc_client_with_connector_cancels_immediately_on_force_unmount() {
  let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(8);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

  let attempts = Arc::new(AtomicUsize::new(0));
  let attempts_for_conn = Arc::clone(&attempts);
  let connector: SessionConnector = Arc::new(move || {
    attempts_for_conn.fetch_add(1, Ordering::SeqCst);
    Box::pin(async move { Err("connector must not be called on force unmount".into()) })
  });

  let client = FsRpcClient::with_connector(req_tx, ReceiverStream::new(resp_rx), connector, sample_mount_req(), Duration::from_secs(5));
  let cancel = client.cancelled();

  tokio::spawn(async move {
    let _req = req_rx.recv().await.unwrap();
    resp_tx
      .send(Ok(SessionResponse {
        id: 0,
        body: Some(session_response::Body::ForceUnmount(FsForceUnmount {
          reason: "run stopped".into(),
        })),
      }))
      .await
      .unwrap();
  });

  let err = client.ping(1).await.unwrap_err();
  assert_eq!(err, EIO);
  assert!(cancel.is_cancelled());
  assert_eq!(client.force_unmount_reason().as_deref(), Some("run stopped"));
  assert_eq!(attempts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rpc_client_cancels_when_reconnect_window_exhausted() {
  let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(8);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

  let attempts = Arc::new(AtomicUsize::new(0));
  let attempts_for_conn = Arc::clone(&attempts);
  let connector: SessionConnector = Arc::new(move || {
    attempts_for_conn.fetch_add(1, Ordering::SeqCst);
    Box::pin(async move { Err("runner unavailable".into()) })
  });

  let client = FsRpcClient::with_connector(req_tx, ReceiverStream::new(resp_rx), connector, sample_mount_req(), Duration::from_millis(120));
  let cancel = client.cancelled();

  tokio::spawn(async move {
    let _req = req_rx.recv().await.unwrap();
    drop(resp_tx);
  });

  let err = client.ping(1).await.unwrap_err();
  assert_eq!(err, EIO);

  // Wait for the reconnect window to expire and cancel the mount.
  tokio::time::timeout(Duration::from_secs(2), cancel.cancelled()).await.expect("expected cancellation after reconnect window");
  assert!(client.is_cancelled());
  assert!(attempts.load(Ordering::SeqCst) >= 1);
  assert_eq!(client.ping(2).await.unwrap_err(), EIO);
}

// ---------------------------------------------------------------------------
// Workspace mount backend selection & UNIMPLEMENTED detection tests
// ---------------------------------------------------------------------------

#[test]
fn fs_backend_parse_handles_defaults_and_overrides() {
  use super::FsBackend;

  assert_eq!(FsBackend::parse(None), FsBackend::Auto);
  assert_eq!(FsBackend::parse(Some("")), FsBackend::Auto);
  assert_eq!(FsBackend::parse(Some("auto")), FsBackend::Auto);
  assert_eq!(FsBackend::parse(Some("unknown")), FsBackend::Auto);
  assert_eq!(FsBackend::parse(Some("sshfs")), FsBackend::Sshfs);
  assert_eq!(FsBackend::parse(Some(" SSHFS ")), FsBackend::Sshfs);
  assert_eq!(FsBackend::parse(Some("fuse3")), FsBackend::Fuse3);
  assert_eq!(FsBackend::parse(Some("FUSE3")), FsBackend::Fuse3);
}

#[cfg(unix)]
#[test]
fn is_unimplemented_detects_direct_and_wrapped_grpc_statuses() {
  use super::is_unimplemented;

  let direct_client_err: anyhow::Error = needy_api_client::Error::Status(tonic::Status::unimplemented("no FsService")).into();
  assert!(is_unimplemented(&direct_client_err));

  let wrapped_client_err = direct_client_err.context("mount /workspace");
  assert!(is_unimplemented(&wrapped_client_err));

  let direct_status: anyhow::Error = tonic::Status::unimplemented("missing method").into();
  assert!(is_unimplemented(&direct_status));

  let permission_denied: anyhow::Error = needy_api_client::Error::Status(tonic::Status::permission_denied("denied")).into();
  assert!(!is_unimplemented(&permission_denied));

  let other_err = anyhow::anyhow!("unrelated io failure");
  assert!(!is_unimplemented(&other_err));
}

// ---------------------------------------------------------------------------
// Scoped exec_epoch & MetadataCache (lookup + getattr + singleflight) tests
// ---------------------------------------------------------------------------

// ROOT CAUSE:
//
// Previously, every routed command called a global `bump_exec_epoch()`, which
// wiped all caches on every writable FUSE3 mount — including unrelated
// `$CLAUDE_CONFIG_DIR` / plugin mounts (`~/.config/needy-remote-claude/claude`)
// whenever a workspace command or hook exited. On WAN tunnels, that forced
// deep-path `stat(CLAUDE_PLUGIN_ROOT)` checks before `PreToolUse` spawn() to
// re-traverse 9+ directory levels over the network, exceeding 5s hook budgets.
//
// Scoped `ExecEpochCursor` records `(executor, cwd)` and only invalidates
// mounts on the same executor whose target path overlaps `cwd`.
#[test]
fn exec_epoch_scopes_invalidation_to_overlapping_mount_and_executor() {
  use super::exec_epoch::{ExecEpochCursor, init_exec_epoch_at, paths_overlap, record_exec_epoch_at};

  let tmp = tempfile::tempdir().expect("tempdir");
  let log = tmp.path().join("fs-epoch");
  init_exec_epoch_at(&log);

  let workspace = ExecEpochCursor::new(&log, "local", "/Users/dev/project", true);
  let plugin_cfg = ExecEpochCursor::new(&log, "local", "/Users/dev/.config/needy-remote-claude/claude", true);
  let other_exec = ExecEpochCursor::new(&log, "docker", "/Users/dev/project", false);

  // Initially clean.
  assert!(!workspace.poll_should_invalidate());
  assert!(!plugin_cfg.poll_should_invalidate());
  assert!(!other_exec.poll_should_invalidate());

  // A routed command in the workspace invalidates only the workspace mount.
  record_exec_epoch_at(&log, "local", "/Users/dev/project/crates/core");
  assert!(workspace.poll_should_invalidate());
  assert!(!workspace.poll_should_invalidate(), "cursor advances after polling");
  assert!(!plugin_cfg.poll_should_invalidate(), "unrelated plugin/config mount must stay warm");
  assert!(!other_exec.poll_should_invalidate(), "different executor must not invalidate");

  // A command running inside the plugin/config mount invalidates only that mount.
  record_exec_epoch_at(&log, "local", "/Users/dev/.config/needy-remote-claude/claude/plugins");
  assert!(!workspace.poll_should_invalidate());
  assert!(plugin_cfg.poll_should_invalidate());

  // Path boundary safety: `/Users/dev/project-two` must NOT overlap `/Users/dev/project`.
  assert!(!paths_overlap("/Users/dev/project", "/Users/dev/project-two", false));
  assert!(paths_overlap("/Users/dev/project", "/Users/dev/project/sub", false));
  assert!(paths_overlap("/Users/dev/project/sub", "/Users/dev/project", false));
  assert!(paths_overlap("/Users/Dev/Project", "/users/dev/project/sub", true));
  assert!(!paths_overlap("/Users/Dev/Project", "/users/dev/project/sub", false));
}

#[tokio::test]
async fn metadata_cache_singleflight_coalesces_concurrent_lookups_and_getattrs() {
  use needy_api_proto::v1::FsEntry;

  use super::meta_cache::MetadataCache;

  let cache = Arc::new(MetadataCache::new(64, 64, false));
  let lookup_rpcs = Arc::new(AtomicUsize::new(0));
  let attr_rpcs = Arc::new(AtomicUsize::new(0));

  let mut lookup_tasks = Vec::new();
  for _ in 0..16 {
    let cache = Arc::clone(&cache);
    let rpcs = Arc::clone(&lookup_rpcs);
    lookup_tasks.push(tokio::spawn(async move {
      cache
        .lookup_or_fetch(1, "run-hook.cmd", Duration::from_secs(15), || async move {
          rpcs.fetch_add(1, Ordering::SeqCst);
          tokio::time::sleep(Duration::from_millis(40)).await;
          Ok(FsEntry {
            attr: Some(FsAttr {
              ino: 42,
              size: 128,
              ..Default::default()
            }),
            generation: 1,
          })
        })
        .await
    }));
  }

  for task in lookup_tasks {
    let entry = task.await.unwrap().unwrap();
    assert_eq!(entry.attr.unwrap().ino, 42);
  }
  assert_eq!(lookup_rpcs.load(Ordering::SeqCst), 1, "16 concurrent lookups must coalesce to 1 RPC");
  let stats = cache.stats();
  assert_eq!(stats.lookup_misses, 1);
  assert_eq!(stats.lookup_coalesced + stats.lookup_hits, 15);

  // `lookup` already populated `attr` for inode 42; test singleflight on a cold inode 99.
  let mut attr_tasks = Vec::new();
  for _ in 0..16 {
    let cache = Arc::clone(&cache);
    let rpcs = Arc::clone(&attr_rpcs);
    attr_tasks.push(tokio::spawn(async move {
      cache
        .getattr_or_fetch(99, Duration::from_secs(15), || async move {
          rpcs.fetch_add(1, Ordering::SeqCst);
          tokio::time::sleep(Duration::from_millis(40)).await;
          Ok(FsAttr {
            ino: 99,
            size: 512,
            ..Default::default()
          })
        })
        .await
    }));
  }
  for task in attr_tasks {
    let attr = task.await.unwrap().unwrap();
    assert_eq!(attr.size, 512);
  }
  assert_eq!(attr_rpcs.load(Ordering::SeqCst), 1, "16 concurrent getattrs must coalesce to 1 RPC");
}

#[tokio::test]
async fn metadata_cache_leader_cancellation_does_not_hang_waiters() {
  use needy_api_proto::v1::FsEntry;

  use super::meta_cache::MetadataCache;

  let cache = Arc::new(MetadataCache::new(64, 64, false));
  let started = Arc::new(Notify::new());

  let leader_cache = Arc::clone(&cache);
  let leader_started = Arc::clone(&started);
  let leader = tokio::spawn(async move {
    leader_cache
      .lookup_or_fetch(1, "slow.txt", Duration::from_secs(15), || async move {
        leader_started.notify_one();
        tokio::time::sleep(Duration::from_secs(10)).await;
        Ok(FsEntry::default())
      })
      .await
  });

  started.notified().await;

  let waiter_cache = Arc::clone(&cache);
  let waiter = tokio::spawn(async move {
    waiter_cache
      .lookup_or_fetch(1, "slow.txt", Duration::from_secs(15), || async move {
        Ok(FsEntry {
          attr: Some(FsAttr {
            ino: 77,
            ..Default::default()
          }),
          generation: 2,
        })
      })
      .await
  });

  tokio::time::sleep(Duration::from_millis(20)).await;
  leader.abort();

  let entry =
    tokio::time::timeout(Duration::from_secs(2), waiter).await.expect("waiter must not hang when leader is cancelled").unwrap().unwrap();
  assert_eq!(entry.attr.unwrap().ino, 77);
}

#[tokio::test]
async fn metadata_cache_case_insensitivity_and_targeted_invalidation() {
  use needy_api_proto::v1::FsEntry;

  use super::meta_cache::MetadataCache;

  let cache = MetadataCache::new(64, 64, true);
  cache.insert_lookup(
    1,
    "Hooks.JSON",
    FsEntry {
      attr: Some(FsAttr {
        ino: 10,
        ..Default::default()
      }),
      generation: 1,
    },
  );
  cache.insert_lookup(
    1,
    "keep.txt",
    FsEntry {
      attr: Some(FsAttr {
        ino: 11,
        ..Default::default()
      }),
      generation: 1,
    },
  );

  // Mixed-case hit returns cached entry with 0 fetch calls.
  let fetched = AtomicUsize::new(0);
  let entry = cache
    .lookup_or_fetch(1, "hooks.json", Duration::from_secs(15), || async {
      fetched.fetch_add(1, Ordering::SeqCst);
      Err(2) // ENOENT
    })
    .await
    .unwrap();
  assert_eq!(entry.attr.unwrap().ino, 10);
  assert_eq!(fetched.load(Ordering::SeqCst), 0);

  // Targeted invalidation evicts only `Hooks.JSON` (regardless of casing) and keeps `keep.txt`.
  cache.invalidate_entry(1, "hooks.json");
  assert!(cache.get_attr(10, Duration::from_secs(15)).is_none());
  assert!(cache.get_attr(11, Duration::from_secs(15)).is_some());
}

// End-to-end regression & RPC-reduction measurement for the PreToolUse deep
// plugin path stat storm: simulates a 9-level `$CLAUDE_PLUGIN_ROOT` mounted
// separately from the workspace over a high-RTT `FsRpcClient` link.
#[tokio::test]
async fn deep_plugin_path_survives_workspace_exec_without_wan_rpc_storm() {
  use needy_api_proto::v1::FsEntry;

  use super::exec_epoch::{ExecEpochCursor, init_exec_epoch_at, record_exec_epoch_at};
  use super::meta_cache::MetadataCache;

  let tmp = tempfile::tempdir().expect("tempdir");
  let log = tmp.path().join("fs-epoch");
  init_exec_epoch_at(&log);

  let workspace_cursor = ExecEpochCursor::new(&log, "local", "/Users/dev/project", true);
  let plugin_cursor = ExecEpochCursor::new(&log, "local", "/Users/dev/.config/needy-remote-claude/claude", true);
  let plugin_cache = MetadataCache::new(256, 256, true);

  let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(32);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(32);
  let client = FsRpcClient::from_stream(req_tx, ReceiverStream::new(resp_rx));

  // Mock remote executor serving a 9-level plugin path with simulated 10ms WAN RTT.
  let rpc_count = Arc::new(AtomicUsize::new(0));
  let server_rpcs = Arc::clone(&rpc_count);
  let server = tokio::spawn(async move {
    while let Some(req) = req_rx.recv().await {
      server_rpcs.fetch_add(1, Ordering::SeqCst);
      tokio::time::sleep(Duration::from_millis(10)).await;
      let resp = match req.body {
        Some(session_request::Body::Lookup(l)) => SessionResponse {
          id: req.id,
          body: Some(session_response::Body::Entry(FsEntry {
            attr: Some(FsAttr {
              ino: l.parent + 1,
              ..Default::default()
            }),
            generation: 1,
          })),
        },
        _ => SessionResponse {
          id: req.id,
          body: Some(session_response::Body::Error(FsError {
            errno: 38, // ENOSYS
            message: "unexpected".into(),
          })),
        },
      };
      if resp_tx.send(Ok(resp)).await.is_err() {
        break;
      }
    }
  });

  let components = [
    "plugins",
    "cache",
    "ryugi-dev",
    "adeck",
    "1.117.1",
    "hooks",
    "run-hook.cmd",
    "sub",
    "leaf",
  ];
  let ttl = Duration::from_secs(15);

  // Cold traversal of all 9 levels: 9 WAN RPCs.
  let mut parent = 1u64;
  for name in components {
    let entry = plugin_cache
      .lookup_or_fetch(parent, name, ttl, || {
        let client = Arc::clone(&client);
        async move { client.lookup(parent, name.to_string()).await }
      })
      .await
      .unwrap();
    parent = entry.attr.unwrap().ino;
  }
  assert_eq!(rpc_count.load(Ordering::SeqCst), 9);

  // Simulate 10 consecutive workspace commands/hooks (e.g., git + agent-event).
  // Under the old global `bump_exec_epoch()`, each iteration would clear the
  // plugin cache and force 90 extra WAN RPCs. With mount-scoped invalidation +
  // `MetadataCache`, the plugin mount sends 0 extra RPCs while the workspace
  // mount still invalidates immediately.
  let warm_start = std::time::Instant::now();
  for _ in 0..10 {
    record_exec_epoch_at(&log, "local", "/Users/dev/project");
    assert!(workspace_cursor.poll_should_invalidate());
    if plugin_cursor.poll_should_invalidate() {
      plugin_cache.clear();
    }
    let mut p = 1u64;
    for name in components {
      let entry = plugin_cache
        .lookup_or_fetch(p, name, ttl, || {
          let client = Arc::clone(&client);
          async move { client.lookup(p, name.to_string()).await }
        })
        .await
        .unwrap();
      p = entry.attr.unwrap().ino;
    }
  }
  let warm_elapsed = warm_start.elapsed();

  assert_eq!(rpc_count.load(Ordering::SeqCst), 9, "warm plugin traversals must issue 0 extra WAN RPCs");
  assert_eq!(plugin_cache.stats().lookup_hits, 90);
  // 90 uncached RPCs at 10ms each would take >= 900ms; warm cache hits must
  // stay well under 500ms even with Windows NTFS file-append overhead.
  assert!(warm_elapsed < Duration::from_millis(500), "10 warm 9-level traversals took {warm_elapsed:?}");

  drop(client);
  let _ = server.await;
}

#[tokio::test]
async fn bidirectional_fs_event_batch_invalidates_only_changed_file_and_fences_stale_rpcs() {
  use needy_api_proto::v1::{FsEntry, FsEvent, FsEventBatch, FsEventKind};

  use super::meta_cache::MetadataCache;

  let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(16);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(16);
  let client = FsRpcClient::from_stream(req_tx, ReceiverStream::new(resp_rx));
  let mut events_rx = client.take_events_rx().expect("events receiver available once");
  let cache = Arc::new(MetadataCache::new(64, 64, false));

  let ttl = Duration::from_secs(300);
  cache.insert_lookup(
    1,
    "run-hook.cmd",
    FsEntry {
      attr: Some(FsAttr {
        ino: 10,
        size: 100,
        ..Default::default()
      }),
      generation: 1,
    },
  );
  cache.insert_lookup(
    1,
    "main.rs",
    FsEntry {
      attr: Some(FsAttr {
        ino: 20,
        size: 200,
        ..Default::default()
      }),
      generation: 1,
    },
  );

  // Push a targeted Write event for `main.rs` (ino 20) over the bidirectional stream (id = 0).
  resp_tx
    .send(Ok(SessionResponse {
      id: 0,
      body: Some(session_response::Body::FsEvents(FsEventBatch {
        seq: 1,
        events: vec![FsEvent {
          kind: FsEventKind::Write as i32,
          path: "main.rs".into(),
          old_path: String::new(),
          ino: 20,
          parent_ino: 1,
          name: "main.rs".into(),
        }],
      })),
    }))
    .await
    .unwrap();

  let batch = tokio::time::timeout(Duration::from_secs(2), events_rx.recv()).await.expect("received FsEventBatch").unwrap();
  assert_eq!(batch.seq, 1);
  assert_eq!(client.watch_seq(), 1);

  let overflow = cache.apply_event_batch(&batch);
  assert!(!overflow);
  assert!(cache.get_attr(20, ttl).is_none(), "modified file must be invalidated");
  assert!(cache.get_attr(10, ttl).is_some(), "unrelated plugin file must remain hot");

  // Sequence fencing: an in-flight getattr that started BEFORE an FsEventBatch
  // arrives must NOT populate the cache with stale attributes when it finishes.
  let cache_for_task = Arc::clone(&cache);
  let started = Arc::new(Notify::new());
  let started_tx = Arc::clone(&started);
  let inflight = tokio::spawn(async move {
    cache_for_task
      .getattr_or_fetch(50, ttl, || async move {
        started_tx.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;
        Ok(FsAttr {
          ino: 50,
          size: 111,
          ..Default::default()
        })
      })
      .await
  });

  started.notified().await;
  cache.apply_event_batch(&FsEventBatch {
    seq: 2,
    events: vec![FsEvent {
      kind: FsEventKind::Write as i32,
      path: "fenced.rs".into(),
      old_path: String::new(),
      ino: 50,
      parent_ino: 1,
      name: "fenced.rs".into(),
    }],
  });

  let returned = inflight.await.unwrap().unwrap();
  assert_eq!(returned.size, 111);
  assert!(cache.get_attr(50, ttl).is_none(), "stale in-flight RPC must not be cached after a concurrent FsEventBatch fence");

  // Drain unused req_rx cleanly.
  drop(client);
  let _ = req_rx.try_recv();
}

#[test]
fn repro_f6_exec_epoch_cursor_matches_executor_cwd_on_non_identity_mount() {
  use super::MountConfig;
  use super::exec_epoch::{ExecEpochCursor, record_exec_epoch_at};

  let dir = tempfile::tempdir().unwrap();
  let epoch_path = dir.path().join("exec-epoch");
  // Mount where actor target (/home/agent/workspace) != executor source (/srv/host/project).
  let config = MountConfig::new("/home/agent/workspace", "build", "/srv/host/project", true, 1000, 1000);
  let cursor = ExecEpochCursor::with_source(&epoch_path, &config.executor, &config.target, Some(&config.source), config.case_insensitive);
  record_exec_epoch_at(&epoch_path, "build", "/srv/host/project/sub");
  assert!(
    cursor.poll_should_invalidate(),
    "routed command in executor-space /srv/host/project/sub failed to invalidate non-identity mount targeting /home/agent/workspace"
  );
}

#[tokio::test]
async fn repro_f13_reconnect_survives_early_fs_events_before_mounted() {
  use needy_api_proto::v1::FsEventBatch;
  use std::sync::atomic::{AtomicUsize, Ordering};
  let attempts = Arc::new(AtomicUsize::new(0));
  let attempts_for_conn = Arc::clone(&attempts);

  let (init_req_tx, init_req_rx) = mpsc::channel::<SessionRequest>(16);
  let (init_resp_tx, init_resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(16);
  // Immediately close initial stream to trigger reconnect.
  drop(init_req_rx);
  drop(init_resp_tx);

  let connector: super::client::SessionConnector = Arc::new(move || {
    let attempts = Arc::clone(&attempts_for_conn);
    Box::pin(async move {
      let n = attempts.fetch_add(1, Ordering::SeqCst);
      let (req_tx, mut req_rx) = mpsc::channel::<SessionRequest>(16);
      let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(16);
      tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
          match req.body {
            Some(session_request::Body::Mount(_)) => {
              if n == 0 {
                // Early FsEventBatch (id=0) arrives ahead of FsMounted on reconnect.
                let _ = resp_tx
                  .send(Ok(SessionResponse {
                    id: 0,
                    body: Some(session_response::Body::FsEvents(FsEventBatch {
                      seq: 1,
                      events: vec![],
                    })),
                  }))
                  .await;
              }
              let _ = resp_tx
                .send(Ok(SessionResponse {
                  id: req.id,
                  body: Some(session_response::Body::Mounted(FsMounted {
                    root: Some(FsAttr {
                      ino: 1,
                      ..Default::default()
                    }),
                    generation: 1,
                    writable: true,
                    case_insensitive: false,
                    lock_mode: FsLockMode::Local.into(),
                    watch_supported: true,
                  })),
                }))
                .await;
            }
            Some(session_request::Body::Ping(p)) => {
              let _ = resp_tx
                .send(Ok(SessionResponse {
                  id: req.id,
                  body: Some(session_response::Body::Pong(FsPong {
                    timestamp_ms: p.timestamp_ms,
                  })),
                }))
                .await;
            }
            _ => {}
          }
        }
      });
      Ok((req_tx, Box::pin(ReceiverStream::new(resp_rx)) as _))
    })
  });

  let client = FsRpcClient::with_connector(
    init_req_tx,
    ReceiverStream::new(init_resp_rx),
    connector,
    FsMount {
      executor: "local".into(),
      source: "/src".into(),
      target: "/mnt".into(),
      writable: true,
      ..Default::default()
    },
    Duration::from_secs(2),
  );

  // Wait for the background session loop to detect EOF on the initial stream
  // and complete the reconnect handshake before issuing `ping`.
  let deadline = std::time::Instant::now() + Duration::from_secs(2);
  while client.session_epoch() < 1 && std::time::Instant::now() < deadline {
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  assert_eq!(client.session_epoch(), 1, "client should have reconnected once");

  // Give reconnect 1 attempt; if early FsEventBatch breaks attempt 0, attempts will be > 1!
  let ping = tokio::time::timeout(Duration::from_secs(2), client.ping(1)).await;
  assert!(matches!(ping, Ok(Ok(_))), "ping after reconnect failed: {ping:?}");
  assert_eq!(attempts.load(Ordering::SeqCst), 1, "early FsEventBatch before FsMounted tore down reconnect attempt 0 and forced retries!");
}
