//! Wire translation between `needy.v1` (`FsService`) and `rbep.v1` (`boxide-fs`).

use std::collections::HashMap;

use boxide_fs::{ErrorKind, rbep_cap};
use needy_api_proto::rbep::v1 as rbep;
use needy_api_proto::v1;

use super::errno;

// Linux `EILSEQ` (illegal byte sequence) for non-UTF-8 symlink targets that
// `needy.v1`'s `string` fields cannot represent.
// Source: https://github.com/torvalds/linux/blob/v6.12/include/uapi/asm-generic/errno.h
// Reference: Linux `errno(3)`
const EILSEQ: i32 = 84;

pub(super) fn fs_err(code: i32, message: impl Into<String>) -> v1::FsError {
  v1::FsError {
    errno: code,
    message: message.into(),
  }
}

pub(super) fn err_response(id: u64, err: v1::FsError) -> v1::SessionResponse {
  v1::SessionResponse {
    id,
    body: Some(v1::session_response::Body::Error(err)),
  }
}

pub(super) fn error_to_fs_err(err: boxide_fs::Error) -> v1::FsError {
  if let boxide_fs::Error::Backend {
    errno: code,
    message,
  } = err
  {
    return v1::FsError {
      errno: code,
      message,
    };
  }
  let code = match err.kind() {
    ErrorKind::NotFound => errno::ENOENT,
    ErrorKind::PermissionDenied | ErrorKind::RootPolicy => errno::EACCES,
    ErrorKind::AlreadyExists => errno::EEXIST,
    ErrorKind::NotADirectory => errno::ENOTDIR,
    ErrorKind::IsADirectory => errno::EISDIR,
    ErrorKind::InvalidInput => errno::EINVAL,
    ErrorKind::ReadOnly => errno::EROFS,
    ErrorKind::Unsupported => errno::EOPNOTSUPP,
    ErrorKind::Protocol => errno::EPROTO,
    _ => errno::EIO,
  };
  v1::FsError {
    errno: code,
    message: err.to_string(),
  }
}

pub(super) fn lock_mode_to_rbep(mode: v1::FsLockMode) -> rbep::FsLockMode {
  match mode {
    v1::FsLockMode::Unspecified => rbep::FsLockMode::Unspecified,
    v1::FsLockMode::Local => rbep::FsLockMode::Local,
    v1::FsLockMode::Remote => rbep::FsLockMode::Remote,
  }
}

pub(super) fn lock_mode_from_rbep(mode: rbep::FsLockMode) -> v1::FsLockMode {
  match mode {
    rbep::FsLockMode::Unspecified => v1::FsLockMode::Unspecified,
    rbep::FsLockMode::Local => v1::FsLockMode::Local,
    rbep::FsLockMode::Remote => v1::FsLockMode::Remote,
  }
}

pub(super) fn mount_to_rbep(mount: &v1::FsMount) -> rbep::FsMount {
  rbep::FsMount {
    root: mount.source.as_bytes().to_vec(),
    read_only: !mount.writable,
    lock_mode: mount.lock_mode,
    resume: Vec::new(),
    extensions: HashMap::new(),
  }
}

pub(super) fn mounted_from_rbep(mounted: rbep::FsMounted) -> v1::FsMounted {
  let case_sensitive = mounted.capabilities.iter().any(|c| c == rbep_cap::CASE_SENSITIVE);
  let watch_supported = mounted.capabilities.iter().any(|c| c == rbep_cap::WATCH);
  v1::FsMounted {
    root: mounted.root.map(attr_from_rbep),
    generation: mounted.generation,
    lock_mode: mounted.lock_mode,
    writable: !mounted.read_only,
    case_insensitive: !case_sensitive,
    watch_supported,
  }
}

/// Translate a `needy.v1` request body to `rbep.v1`.
///
/// Returns `None` for needy-only control messages (`Mount`, `Ping`) that the
/// adapter handles directly.
pub(super) fn request_body_to_rbep(body: v1::session_request::Body) -> Option<rbep::fs_request::Body> {
  use rbep::fs_request::Body as R;
  use v1::session_request::Body as N;
  Some(match body {
    N::Mount(_) | N::Ping(_) => return None,
    N::Lookup(r) => R::Lookup(rbep::FsLookup {
      parent: r.parent,
      name: r.name.into_bytes(),
    }),
    N::Getattr(r) => R::Getattr(rbep::FsGetAttr {
      ino: r.ino,
      fh: r.fh,
    }),
    N::Setattr(r) => R::Setattr(rbep::FsSetAttr {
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
    N::Readdirplus(r) => R::Readdirplus(rbep::FsReadDirPlus {
      ino: r.ino,
      offset: r.offset,
      max_entries: r.max_entries,
    }),
    N::Open(r) => R::Open(rbep::FsOpen {
      ino: r.ino,
      flags: r.flags,
      writeback: r.writeback,
    }),
    N::Read(r) => R::Read(rbep::FsRead {
      ino: r.ino,
      fh: r.fh,
      offset: r.offset,
      size: r.size,
    }),
    N::Write(r) => R::Write(rbep::FsWrite {
      ino: r.ino,
      fh: r.fh,
      offset: r.offset,
      data: r.data,
    }),
    N::Flush(r) => R::Flush(rbep::FsFlush {
      ino: r.ino,
      fh: r.fh,
      lock_owner: r.lock_owner,
    }),
    N::Fsync(r) => R::Fsync(rbep::FsFsync {
      ino: r.ino,
      fh: r.fh,
      datasync: r.datasync,
    }),
    N::Release(r) => R::Release(rbep::FsRelease {
      ino: r.ino,
      fh: r.fh,
      lock_owner: r.lock_owner,
    }),
    N::Create(r) => R::Create(rbep::FsCreate {
      parent: r.parent,
      name: r.name.into_bytes(),
      mode: r.mode,
      flags: r.flags,
      writeback: r.writeback,
    }),
    N::Mkdir(r) => R::Mkdir(rbep::FsMkdir {
      parent: r.parent,
      name: r.name.into_bytes(),
      mode: r.mode,
    }),
    N::Unlink(r) => R::Unlink(rbep::FsUnlink {
      parent: r.parent,
      name: r.name.into_bytes(),
    }),
    N::Rmdir(r) => R::Rmdir(rbep::FsRmdir {
      parent: r.parent,
      name: r.name.into_bytes(),
    }),
    N::Rename(r) => R::Rename(rbep::FsRename {
      parent: r.parent,
      name: r.name.into_bytes(),
      new_parent: r.new_parent,
      new_name: r.new_name.into_bytes(),
      flags: r.flags,
    }),
    N::Symlink(r) => R::Symlink(rbep::FsSymlink {
      parent: r.parent,
      name: r.name.into_bytes(),
      link_target: r.link_target.into_bytes(),
    }),
    N::Readlink(r) => R::Readlink(rbep::FsReadLink { ino: r.ino }),
    N::Link(r) => R::Link(rbep::FsLink {
      ino: r.ino,
      new_parent: r.new_parent,
      new_name: r.new_name.into_bytes(),
    }),
    N::Statfs(r) => R::Statfs(rbep::FsStatFs { ino: r.ino }),
    N::Forget(r) => R::Forget(rbep::FsForget {
      items: r
        .items
        .into_iter()
        .map(|i| rbep::FsForgetItem {
          ino: i.ino,
          nlookup: i.nlookup,
        })
        .collect(),
    }),
    N::Getlock(r) => R::Getlock(rbep::FsGetLock {
      ino: r.ino,
      fh: r.fh,
      lock_owner: r.lock_owner,
      range: r.range.map(lock_range_to_rbep),
    }),
    N::Setlock(r) => R::Setlock(rbep::FsSetLock {
      ino: r.ino,
      fh: r.fh,
      lock_owner: r.lock_owner,
      range: r.range.map(lock_range_to_rbep),
      sleep: r.sleep,
    }),
    N::CreateAndWrite(r) => R::CreateAndWrite(rbep::FsCreateAndWrite {
      parent: r.parent,
      name: r.name.into_bytes(),
      mode: r.mode,
      data: r.data,
    }),
    N::PrefetchTree(r) => R::PrefetchTree(rbep::FsPrefetchTree {
      ino: r.ino,
      max_depth: r.max_depth,
      max_dirs: r.max_dirs,
      skip_names: r.skip_names.into_iter().map(String::into_bytes).collect(),
    }),
    N::WatchControl(w) => R::WatchControl(rbep::FsWatchControl {
      enabled: w.enabled,
      debounce_ms: w.debounce_ms,
    }),
  })
}

pub(super) fn response_from_rbep(resp: rbep::FsResponse) -> v1::SessionResponse {
  v1::SessionResponse {
    id: resp.id,
    body: resp.body.map(response_body_from_rbep),
  }
}

pub(super) fn response_body_from_rbep(body: rbep::fs_response::Body) -> v1::session_response::Body {
  use rbep::fs_response::Body as R;
  use v1::session_response::Body as N;
  match body {
    R::Error(e) => N::Error(v1::FsError {
      errno: e.errno,
      message: e.message,
    }),
    R::Mounted(m) => N::Mounted(mounted_from_rbep(m)),
    R::Entry(e) => N::Entry(v1::FsEntry {
      attr: e.attr.map(attr_from_rbep),
      generation: e.generation,
    }),
    R::Attr(a) => N::Attr(v1::FsAttrReply {
      attr: a.attr.map(attr_from_rbep),
    }),
    R::Readdirplus(r) => N::Readdirplus(v1::FsReadDirPlusReply {
      entries: entries_from_rbep(r.entries),
      eof: r.eof,
    }),
    R::Opened(o) => N::Opened(v1::FsOpened {
      fh: o.fh,
      open_flags: o.open_flags,
    }),
    R::Data(d) => N::Data(v1::FsData {
      data: d.data,
      eof: d.eof,
    }),
    R::Written(w) => N::Written(v1::FsWritten { written: w.written }),
    R::Ok(_) => N::Ok(v1::FsOk {}),
    R::Created(c) => N::Created(v1::FsCreated {
      attr: c.attr.map(attr_from_rbep),
      generation: c.generation,
      fh: c.fh,
      open_flags: c.open_flags,
    }),
    R::LinkTarget(t) => match String::from_utf8(t.target) {
      Ok(target) => N::LinkTarget(v1::FsLinkTarget { target }),
      Err(_) => N::Error(fs_err(EILSEQ, "symlink target is not UTF-8")),
    },
    R::Statfs(s) => N::Statfs(v1::FsStatFsReply {
      blocks: s.blocks,
      bfree: s.bfree,
      bavail: s.bavail,
      files: s.files,
      ffree: s.ffree,
      bsize: s.bsize,
      namelen: s.namelen,
      frsize: s.frsize,
    }),
    R::Lock(l) => N::Lock(v1::FsLockReply {
      range: l.range.map(|r| v1::FsLockRange {
        start: r.start,
        end: r.end,
        kind: r.kind,
        pid: r.pid,
      }),
    }),
    R::PrefetchTree(p) => N::PrefetchTree(v1::FsPrefetchTreeReply {
      dirs: p
        .dirs
        .into_iter()
        .map(|d| v1::FsPrefetchDir {
          ino: d.ino,
          entries: entries_from_rbep(d.entries),
        })
        .collect(),
      files: Vec::new(),
    }),
    R::FsEvents(batch) => N::FsEvents(v1::FsEventBatch {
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
  }
}

pub(super) fn entries_from_rbep(entries: Vec<rbep::FsDirEntry>) -> Vec<v1::FsDirEntry> {
  entries
    .into_iter()
    .filter_map(|e| {
      Some(v1::FsDirEntry {
        ino: e.ino,
        offset: e.offset,
        name: String::from_utf8(e.name).ok()?,
        attr: e.attr.map(attr_from_rbep),
        generation: e.generation,
      })
    })
    .collect()
}

pub(super) fn attr_from_rbep(a: rbep::FsAttr) -> v1::FsAttr {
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

fn lock_range_to_rbep(r: v1::FsLockRange) -> rbep::FsLockRange {
  rbep::FsLockRange {
    start: r.start,
    end: r.end,
    kind: r.kind,
    pid: r.pid,
  }
}
