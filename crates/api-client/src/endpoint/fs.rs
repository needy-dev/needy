//! needy's `FsService.Session` over an RBEP file stream (spec §6). The two
//! are close: inode-based requests with ids. What differs is translated
//! here: names are bytes in RBEP and strings in needy, a read or a write
//! larger than the server's `max_io_bytes` is split, and needy-only
//! messages (`FsPing`, inline prefetch data) are answered or left out.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use needy_api_proto::rbep::v1::{self as rbep, frame};
use needy_api_proto::v1::{self, SessionRequest, SessionResponse, session_request, session_response};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

use crate::FsSession;
use boxide_rbep::{Session, StreamSender};

const QUEUE: usize = 64;
/// Room in a frame for everything but a read's or a write's payload.
const FRAME_OVERHEAD: usize = 4096;

// Linux errno values, as both protocols carry them.
// Source: https://github.com/torvalds/linux/blob/v6.12/include/uapi/asm-generic/errno-base.h
const EIO: i32 = 5;
const ENOSYS: i32 = 38;
const EILSEQ: i32 = 84;

pub(super) fn session(session: Session) -> FsSession {
  let (requests, request_rx) = mpsc::channel::<SessionRequest>(QUEUE);
  let (responses, response_rx) = mpsc::channel::<Result<SessionResponse, Status>>(QUEUE);
  tokio::spawn(async move {
    if let Err(status) = run(session, request_rx, responses.clone()).await {
      let _ = responses.send(Err(status)).await;
    }
  });
  (requests, Box::pin(ReceiverStream::new(response_rx)))
}

/// What an RBEP request id answers.
enum Pending {
  One {
    id: u64,
  },
  /// One part of a split read or write.
  Part {
    group: u64,
    index: usize,
  },
}

/// A read or a write split into parts (spec §6.1: `max_io_bytes`).
struct Group {
  id: u64,
  parts: Vec<Option<Result<rbep::fs_response::Body, (i32, String)>>>,
  write: bool,
}

struct State {
  pending: HashMap<u64, Pending>,
  groups: HashMap<u64, Group>,
}

async fn run(
  session: Session,
  mut requests: mpsc::Receiver<SessionRequest>,
  responses: mpsc::Sender<Result<SessionResponse, Status>>,
) -> Result<(), Status> {
  let first = requests.recv().await.ok_or_else(|| Status::invalid_argument("a file session starts with FsMount"))?;
  let Some(session_request::Body::Mount(mount)) = first.body else {
    return Err(Status::invalid_argument("a file session starts with FsMount"));
  };
  let stream = session
    .open_fs(rbep::FsMount {
      root: mount.source.into_bytes(),
      read_only: !mount.writable,
      lock_mode: mount.lock_mode,
      resume: Vec::new(),
      extensions: HashMap::new(),
    })
    .map_err(|e| Status::unavailable(e.to_string()))?;
  let (sender, mut receiver) = stream.into_split();

  let mounted = loop {
    let frame = match receiver.recv().await {
      Ok(Some(frame)) => frame,
      Ok(None) | Err(_) => {
        return Err(Status::unavailable("the endpoint session ended before the mount"));
      }
    };
    match frame.body {
      Some(frame::Body::FsResponse(rbep::FsResponse {
        body: Some(rbep::fs_response::Body::Mounted(mounted)),
        ..
      })) => break mounted,
      Some(frame::Body::FsResponse(rbep::FsResponse {
        body: Some(rbep::fs_response::Body::Error(error)),
        ..
      })) => {
        let _ = responses.send(Ok(error_response(first.id, error.errno, error.message))).await;
        return Ok(());
      }
      Some(frame::Body::Close(close)) => {
        let _ = responses.send(Ok(error_response(first.id, EIO, close.message))).await;
        return Ok(());
      }
      _ => continue,
    }
  };
  let max_io = match mounted.max_io_bytes as usize {
    0 => session.peer_frame_limit() - FRAME_OVERHEAD,
    n => n,
  };
  let case_sensitive = mounted.capabilities.iter().any(|c| c == "fs.case-sensitive");
  let watch_supported = mounted.capabilities.iter().any(|c| c == "fs.watch");
  let _ = responses
    .send(Ok(SessionResponse {
      id: first.id,
      body: Some(session_response::Body::Mounted(v1::FsMounted {
        root: mounted.root.map(attr),
        generation: mounted.generation,
        lock_mode: mounted.lock_mode,
        writable: !mounted.read_only,
        case_insensitive: !case_sensitive,
        watch_supported,
      })),
    }))
    .await;

  let state = Arc::new(Mutex::new(State {
    pending: HashMap::new(),
    groups: HashMap::new(),
  }));
  let next = Arc::new(AtomicU64::new(1));

  let reader_state = state.clone();
  let reader_responses = responses.clone();
  let reader = tokio::spawn(async move {
    loop {
      let frame = match receiver.recv().await {
        Ok(Some(frame)) => frame,
        Ok(None) => {
          // The session ended: requests still waiting are never answered, so
          // the needy client must see the session fail and mount again.
          let reason = receiver.session_reason().unwrap_or_else(|| "the endpoint stream ended".into());
          let _ = reader_responses.send(Err(Status::unavailable(reason))).await;
          return;
        }
        Err(err) => {
          let reason = receiver.session_reason().unwrap_or_else(|| err.to_string());
          let _ = reader_responses.send(Err(Status::unavailable(reason))).await;
          return;
        }
      };
      match frame.body {
        Some(frame::Body::FsResponse(response)) => {
          if let Some(reply) = answer(&reader_state, response)
            && reader_responses.send(Ok(reply)).await.is_err()
          {
            return;
          }
        }
        Some(frame::Body::Close(close)) => {
          let _ = reader_responses
            .send(Ok(SessionResponse {
              id: 0,
              body: Some(session_response::Body::ForceUnmount(v1::FsForceUnmount {
                reason: close.message,
              })),
            }))
            .await;
          return;
        }
        _ => {}
      }
    }
  });

  while let Some(request) = requests.recv().await {
    let id = request.id;
    let Some(body) = request.body else { continue };
    match body {
      // needy's own liveness check is answered here; RBEP's is on stream 0.
      session_request::Body::Ping(ping) => {
        let _ = responses
          .send(Ok(SessionResponse {
            id,
            body: Some(session_response::Body::Pong(v1::FsPong {
              timestamp_ms: ping.timestamp_ms,
            })),
          }))
          .await;
      }
      session_request::Body::Read(read) if read.size as usize > max_io => {
        let parts = (read.size as usize).div_ceil(max_io);
        let group = start_group(&state, id, parts, false);
        for index in 0..parts {
          let offset = read.offset + (index * max_io) as u64;
          let size = (read.size as usize - index * max_io).min(max_io) as u32;
          let body = rbep::fs_request::Body::Read(rbep::FsRead {
            ino: read.ino,
            fh: read.fh,
            offset,
            size,
          });
          send(&sender, &state, &next, Pending::Part { group, index }, body).await;
        }
      }
      session_request::Body::Write(write) if write.data.len() > max_io => {
        let parts = write.data.len().div_ceil(max_io);
        let group = start_group(&state, id, parts, true);
        for (index, chunk) in write.data.chunks(max_io).enumerate() {
          let body = rbep::fs_request::Body::Write(rbep::FsWrite {
            ino: write.ino,
            fh: write.fh,
            offset: write.offset + (index * max_io) as u64,
            data: chunk.to_vec(),
          });
          send(&sender, &state, &next, Pending::Part { group, index }, body).await;
        }
      }
      body => match request_body(body) {
        Ok(Some(body)) => send(&sender, &state, &next, Pending::One { id }, body).await,
        // `forget` has no reply in either protocol.
        Ok(None) => {}
        Err((errno, message)) => {
          let _ = responses.send(Ok(error_response(id, errno, message))).await;
        }
      },
    }
  }
  // The client unmounted: end the RBEP stream.
  sender.close(rbep::StatusCode::Ok, "unmounted");
  reader.abort();
  Ok(())
}

fn start_group(state: &Mutex<State>, id: u64, parts: usize, write: bool) -> u64 {
  let mut state = lock(state);
  // Group keys are the needy id, which the client keeps unique while it waits.
  state.groups.insert(
    id,
    Group {
      id,
      parts: (0..parts).map(|_| None).collect(),
      write,
    },
  );
  id
}

async fn send(sender: &StreamSender, state: &Mutex<State>, next: &AtomicU64, pending: Pending, body: rbep::fs_request::Body) {
  let wire_id = next.fetch_add(1, Ordering::SeqCst);
  lock(state).pending.insert(wire_id, pending);
  // A send fails only once the session ended; the reader then reports it.
  let _ = sender
    .send(frame::Body::FsRequest(rbep::FsRequest {
      id: wire_id,
      body: Some(body),
    }))
    .await;
}

/// The needy reply for an RBEP response, once a whole request is answered.
fn answer(state: &Mutex<State>, response: rbep::FsResponse) -> Option<SessionResponse> {
  if response.id == 0
    && let Some(body @ rbep::fs_response::Body::FsEvents(_)) = response.body
  {
    return Some(SessionResponse {
      id: 0,
      body: Some(response_body(body)),
    });
  }
  let mut state = lock(state);
  let pending = state.pending.remove(&response.id)?;
  let body = response.body?;
  match pending {
    Pending::One { id } => Some(SessionResponse {
      id,
      body: Some(response_body(body)),
    }),
    Pending::Part { group, index } => {
      let entry = state.groups.get_mut(&group)?;
      entry.parts[index] = Some(match body {
        rbep::fs_response::Body::Error(error) => Err((error.errno, error.message)),
        other => Ok(other),
      });
      if entry.parts.iter().any(Option::is_none) {
        return None;
      }
      let group = state.groups.remove(&group)?;
      Some(SessionResponse {
        id: group.id,
        body: Some(join(group)),
      })
    }
  }
}

/// A split read's data in order up to its end, or a split write's total.
fn join(group: Group) -> session_response::Body {
  let mut data = Vec::new();
  let mut written = 0u32;
  let mut eof = false;
  for part in group.parts.into_iter().flatten() {
    match part {
      Err((errno, message)) => return session_response::Body::Error(v1::FsError { errno, message }),
      Ok(rbep::fs_response::Body::Data(part)) if !eof => {
        data.extend_from_slice(&part.data);
        eof = part.eof;
      }
      Ok(rbep::fs_response::Body::Written(part)) => written += part.written,
      Ok(_) => {}
    }
  }
  if group.write {
    session_response::Body::Written(v1::FsWritten { written })
  } else {
    session_response::Body::Data(v1::FsData { data, eof })
  }
}

type Refused = (i32, String);

fn name(text: String) -> Vec<u8> {
  text.into_bytes()
}

fn unicode(bytes: Vec<u8>) -> Result<String, Refused> {
  // NOTICE: needy's file protocol names files with strings; a name that is
  // not UTF-8 on the executor cannot be given to the actor.
  String::from_utf8(bytes).map_err(|_| (EILSEQ, "a name that is not UTF-8".to_string()))
}

/// needy's request as RBEP's; `None` for one RBEP is not sent.
fn request_body(body: session_request::Body) -> Result<Option<rbep::fs_request::Body>, Refused> {
  use rbep::fs_request::Body as B;
  use session_request::Body as N;
  Ok(Some(match body {
    N::Lookup(r) => B::Lookup(rbep::FsLookup {
      parent: r.parent,
      name: name(r.name),
    }),
    N::Getattr(r) => B::Getattr(rbep::FsGetAttr {
      ino: r.ino,
      fh: r.fh,
    }),
    N::Setattr(r) => B::Setattr(rbep::FsSetAttr {
      ino: r.ino,
      fh: r.fh,
      mode: r.mode,
      size: r.size,
      atime_sec: r.atime_sec,
      atime_nsec: r.atime_nsec,
      mtime_sec: r.mtime_sec,
      mtime_nsec: r.mtime_nsec,
      uid: None,
      gid: None,
    }),
    N::Readdirplus(r) => B::Readdirplus(rbep::FsReadDirPlus {
      ino: r.ino,
      offset: r.offset,
      max_entries: r.max_entries,
    }),
    N::Open(r) => B::Open(rbep::FsOpen {
      ino: r.ino,
      flags: r.flags,
      writeback: r.writeback,
    }),
    N::Read(r) => B::Read(rbep::FsRead {
      ino: r.ino,
      fh: r.fh,
      offset: r.offset,
      size: r.size,
    }),
    N::Write(r) => B::Write(rbep::FsWrite {
      ino: r.ino,
      fh: r.fh,
      offset: r.offset,
      data: r.data,
    }),
    N::Flush(r) => B::Flush(rbep::FsFlush {
      ino: r.ino,
      fh: r.fh,
      lock_owner: r.lock_owner,
    }),
    N::Fsync(r) => B::Fsync(rbep::FsFsync {
      ino: r.ino,
      fh: r.fh,
      datasync: r.datasync,
    }),
    N::Release(r) => B::Release(rbep::FsRelease {
      ino: r.ino,
      fh: r.fh,
      lock_owner: r.lock_owner,
    }),
    N::Create(r) => B::Create(rbep::FsCreate {
      parent: r.parent,
      name: name(r.name),
      mode: r.mode,
      flags: r.flags,
      writeback: r.writeback,
    }),
    N::Mkdir(r) => B::Mkdir(rbep::FsMkdir {
      parent: r.parent,
      name: name(r.name),
      mode: r.mode,
    }),
    N::Unlink(r) => B::Unlink(rbep::FsUnlink {
      parent: r.parent,
      name: name(r.name),
    }),
    N::Rmdir(r) => B::Rmdir(rbep::FsRmdir {
      parent: r.parent,
      name: name(r.name),
    }),
    N::Rename(r) => B::Rename(rbep::FsRename {
      parent: r.parent,
      name: name(r.name),
      new_parent: r.new_parent,
      new_name: name(r.new_name),
      flags: r.flags,
    }),
    N::Symlink(r) => B::Symlink(rbep::FsSymlink {
      parent: r.parent,
      name: name(r.name),
      link_target: name(r.link_target),
    }),
    N::Readlink(r) => B::Readlink(rbep::FsReadLink { ino: r.ino }),
    N::Link(r) => B::Link(rbep::FsLink {
      ino: r.ino,
      new_parent: r.new_parent,
      new_name: name(r.new_name),
    }),
    N::Statfs(r) => B::Statfs(rbep::FsStatFs { ino: r.ino }),
    N::Forget(r) => B::Forget(rbep::FsForget {
      items: r
        .items
        .into_iter()
        .map(|i| rbep::FsForgetItem {
          ino: i.ino,
          nlookup: i.nlookup,
        })
        .collect(),
    }),
    N::Getlock(r) => B::Getlock(rbep::FsGetLock {
      ino: r.ino,
      fh: r.fh,
      lock_owner: r.lock_owner,
      range: r.range.map(lock_range),
    }),
    N::Setlock(r) => B::Setlock(rbep::FsSetLock {
      ino: r.ino,
      fh: r.fh,
      lock_owner: r.lock_owner,
      range: r.range.map(lock_range),
      sleep: r.sleep,
    }),
    N::CreateAndWrite(r) => B::CreateAndWrite(rbep::FsCreateAndWrite {
      parent: r.parent,
      name: name(r.name),
      mode: r.mode,
      data: r.data,
    }),
    // NOTICE: RBEP's prefetch carries no file contents; needy's inline
    // small-file limits are dropped and the reply has no `files`.
    N::PrefetchTree(r) => B::PrefetchTree(rbep::FsPrefetchTree {
      ino: r.ino,
      max_depth: r.max_depth,
      max_dirs: r.max_dirs,
      skip_names: r.skip_names.into_iter().map(name).collect(),
    }),
    N::WatchControl(w) => B::WatchControl(rbep::FsWatchControl {
      enabled: w.enabled,
      debounce_ms: w.debounce_ms,
    }),
    N::Mount(_) => return Err((ENOSYS, "a file session mounts once".into())),
    // Answered before translation.
    N::Ping(_) => return Ok(None),
  }))
}

fn response_body(body: rbep::fs_response::Body) -> session_response::Body {
  use rbep::fs_response::Body as B;
  use session_response::Body as N;
  let converted: Result<N, Refused> = (|| {
    Ok(match body {
      B::Error(e) => N::Error(v1::FsError {
        errno: e.errno,
        message: e.message,
      }),
      B::Mounted(_) => return Err((EIO, "a second FsMounted".into())),
      B::Entry(e) => N::Entry(v1::FsEntry {
        attr: e.attr.map(attr),
        generation: e.generation,
      }),
      B::Attr(a) => N::Attr(v1::FsAttrReply {
        attr: a.attr.map(attr),
      }),
      B::Readdirplus(r) => N::Readdirplus(v1::FsReadDirPlusReply {
        entries: entries(r.entries),
        eof: r.eof,
      }),
      B::Opened(o) => N::Opened(v1::FsOpened {
        fh: o.fh,
        open_flags: o.open_flags,
      }),
      B::Data(d) => N::Data(v1::FsData {
        data: d.data,
        eof: d.eof,
      }),
      B::Written(w) => N::Written(v1::FsWritten { written: w.written }),
      B::Ok(_) => N::Ok(v1::FsOk {}),
      B::Created(c) => N::Created(v1::FsCreated {
        attr: c.attr.map(attr),
        generation: c.generation,
        fh: c.fh,
        open_flags: c.open_flags,
      }),
      B::LinkTarget(t) => N::LinkTarget(v1::FsLinkTarget {
        target: unicode(t.target)?,
      }),
      B::Statfs(s) => N::Statfs(v1::FsStatFsReply {
        blocks: s.blocks,
        bfree: s.bfree,
        bavail: s.bavail,
        files: s.files,
        ffree: s.ffree,
        bsize: s.bsize,
        namelen: s.namelen,
        frsize: s.frsize,
      }),
      B::Lock(l) => N::Lock(v1::FsLockReply {
        range: l.range.map(|r| v1::FsLockRange {
          start: r.start,
          end: r.end,
          kind: r.kind,
          pid: r.pid,
        }),
      }),
      // NOTICE: needy's prefetch reply has no field for the directories a
      // endpoint did not reach (`unvisited`); the client lists them on
      // demand instead.
      B::PrefetchTree(p) => N::PrefetchTree(v1::FsPrefetchTreeReply {
        dirs: p
          .dirs
          .into_iter()
          .map(|d| v1::FsPrefetchDir {
            ino: d.ino,
            entries: entries(d.entries),
          })
          .collect(),
        files: Vec::new(),
      }),
      B::FsEvents(batch) => N::FsEvents(v1::FsEventBatch {
        seq: batch.seq,
        events: batch
          .events
          .into_iter()
          .map(|e| v1::FsEvent {
            kind: e.kind,
            path: String::from_utf8_lossy(&e.path).into_owned(),
            old_path: String::from_utf8_lossy(&e.old_path).into_owned(),
            ino: e.ino,
            parent_ino: e.parent_ino,
            name: String::from_utf8_lossy(&e.name).into_owned(),
          })
          .collect(),
      }),
    })
  })();
  converted.unwrap_or_else(|(errno, message)| N::Error(v1::FsError { errno, message }))
}

/// Directory entries whose names needy can carry; the others are left out,
/// as needy's own host file system leaves them out.
fn entries(entries: Vec<rbep::FsDirEntry>) -> Vec<v1::FsDirEntry> {
  entries
    .into_iter()
    .filter_map(|e| {
      Some(v1::FsDirEntry {
        ino: e.ino,
        offset: e.offset,
        name: unicode(e.name).ok()?,
        attr: e.attr.map(attr),
        generation: e.generation,
      })
    })
    .collect()
}

fn attr(a: rbep::FsAttr) -> v1::FsAttr {
  // REVIEW: needy's FsAttr has no validity; the client uses its own TTL
  // rather than the server's `valid_ms`.
  v1::FsAttr {
    ino: a.ino,
    size: a.size,
    blocks: a.blocks,
    atime_sec: a.atime_sec,
    atime_nsec: a.atime_nsec,
    mtime_sec: a.mtime_sec,
    mtime_nsec: a.mtime_nsec,
    ctime_sec: a.ctime_sec,
    ctime_nsec: a.ctime_nsec,
    kind: a.kind,
    perm: a.perm,
    nlink: a.nlink,
    uid: a.uid,
    gid: a.gid,
    blksize: a.blksize,
  }
}

fn lock_range(r: v1::FsLockRange) -> rbep::FsLockRange {
  rbep::FsLockRange {
    start: r.start,
    end: r.end,
    kind: r.kind,
    pid: r.pid,
  }
}

fn error_response(id: u64, errno: i32, message: String) -> SessionResponse {
  SessionResponse {
    id,
    body: Some(session_response::Body::Error(v1::FsError { errno, message })),
  }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Empirical repro for F1: RBEP endpoint must negotiate `"fs.watch"` and
  /// `answer()` must forward unsolicited `id == 0` `FsEvents` batches instead
  /// of dropping them on `state.pending.remove(&0)`.
  #[test]
  fn repro_f1_rbep_forwards_unsolicited_fs_events_with_id_zero() {
    let state = Mutex::new(State {
      pending: HashMap::new(),
      groups: HashMap::new(),
    });
    let wire = rbep::FsResponse {
      id: 0,
      body: Some(rbep::fs_response::Body::FsEvents(rbep::FsEventBatch {
        seq: 7,
        events: vec![rbep::FsEvent {
          kind: v1::FsEventKind::Write as i32,
          path: b"hello.txt".to_vec(),
          old_path: Vec::new(),
          ino: 42,
          parent_ino: 1,
          name: b"hello.txt".to_vec(),
        }],
      })),
    };

    let forwarded = answer(&state, wire).expect("id=0 FsEvents must be forwarded, not dropped");
    assert_eq!(forwarded.id, 0);
    match forwarded.body {
      Some(session_response::Body::FsEvents(batch)) => {
        assert_eq!(batch.seq, 7);
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].ino, 42);
        assert_eq!(batch.events[0].name, "hello.txt");
      }
      other => panic!("expected FsEvents body, got {other:?}"),
    }
  }
}
