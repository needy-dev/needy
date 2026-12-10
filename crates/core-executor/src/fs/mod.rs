//! Executor-side workspace filesystem server (`HostFs`).
//!
//! Thin `needy.v1` (`FsService`) <-> `rbep.v1` wire adapter over
//! [`boxide_fs::server::HostFs`], which provides the cross-platform Linux,
//! macOS/BSD, and Windows filesystem backends, path policies, and debounced
//! host watcher.

pub mod wire;

#[cfg(test)]
mod mod_test;

pub use boxide_fs::server::{PathPolicy, PathPolicyBuilder};
pub use boxide_fs::wire::{ROOT_INO, errno, linux_flags};

use std::collections::HashMap;
use std::path::Path;

use boxide_fs::ChannelTransport;
use futures_util::{Stream, StreamExt};
use needy_api_proto::rbep::v1 as rbep;
use needy_api_proto::v1;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use self::wire::{
  attr_from_rbep, err_response, error_to_fs_err, fs_err, lock_mode_from_rbep, lock_mode_to_rbep, mount_to_rbep, mounted_from_rbep,
  request_body_to_rbep, response_from_rbep,
};

const BRIDGE_QUEUE: usize = 64;
const MAX_INLINE_FILE_CAP: usize = 64 * 1024;
const MAX_INLINE_TOTAL_CAP: usize = 8 * 1024 * 1024;

/// Executor-side workspace filesystem server.
///
/// Cloneable handle backed by [`boxide_fs::server::HostFs`], safe to share
/// across concurrent Tokio tasks handling a multiplexed `FsService` session.
#[derive(Clone)]
pub struct HostFs {
  inner: boxide_fs::server::HostFs,
}

impl HostFs {
  /// Open a directory or regular file for serving `FsService` RPCs.
  pub fn open(root: impl AsRef<Path>, writable: bool, lock_mode: v1::FsLockMode) -> Result<Self, v1::FsError> {
    Self::open_with_policy(root, writable, lock_mode, None)
  }

  /// Open a mount from its wire [`v1::FsMount`] request, applying any
  /// daemon-supplied `exclude` and `read_only` path rules.
  pub fn open_mount(mount: &v1::FsMount) -> Result<Self, v1::FsError> {
    let lock_mode = v1::FsLockMode::try_from(mount.lock_mode).unwrap_or(v1::FsLockMode::Local);
    let policy = if mount.exclude.is_empty() && mount.read_only.is_empty() {
      None
    } else {
      let built = PathPolicy::builder()
        .root(&mount.source)
        .exclude(mount.exclude.iter().cloned())
        .read_only(mount.read_only.iter().cloned())
        .build()
        .map_err(error_to_fs_err)?;
      Some(built)
    };
    Self::open_with_policy(&mount.source, mount.writable, lock_mode, policy)
  }

  /// Open a directory or regular file with an optional [`PathPolicy`].
  pub fn open_with_policy(
    root: impl AsRef<Path>,
    writable: bool,
    lock_mode: v1::FsLockMode,
    policy: Option<PathPolicy>,
  ) -> Result<Self, v1::FsError> {
    let mut builder = boxide_fs::server::HostFs::builder(root.as_ref()).writable(writable).lock_mode(lock_mode_to_rbep(lock_mode));
    if let Some(policy) = policy {
      builder = builder.policy(policy);
    }
    let inner = builder.build().map_err(error_to_fs_err)?;
    Ok(Self { inner })
  }

  /// Backing root path on the executor host.
  pub fn root_path(&self) -> &Path {
    self.inner.root()
  }

  /// True when this mount is backed by a single regular file rather than a directory.
  pub fn is_file_root(&self) -> bool {
    self.inner.is_file_root()
  }

  /// Attributes of the mounted workspace root (`ino = 1`).
  pub fn root_attr(&self) -> v1::FsAttr {
    attr_from_rbep(self.inner.root_attr())
  }

  /// True when the backing workspace filesystem is case-insensitive.
  pub fn case_insensitive(&self) -> bool {
    !self.inner.is_case_sensitive()
  }

  /// True when mutating operations are permitted on this mount.
  pub fn writable(&self) -> bool {
    !self.inner.is_read_only()
  }

  /// Negotiated lock mode for this mount.
  pub fn lock_mode(&self) -> v1::FsLockMode {
    lock_mode_from_rbep(self.inner.lock_mode())
  }

  /// Generation number reported for entries created in this session.
  pub fn generation(&self) -> u64 {
    self.inner.generation()
  }

  fn mounted_reply(&self, watch_supported: bool) -> v1::FsMounted {
    let mut mounted = mounted_from_rbep(self.inner.mounted_reply(self.inner.lock_mode()));
    mounted.watch_supported = watch_supported;
    mounted
  }

  /// Handle a single `SessionRequest`, delegating to [`boxide_fs::server::HostFs`].
  pub async fn handle(&self, req: v1::SessionRequest) -> v1::SessionResponse {
    let id = req.id;
    let Some(body) = req.body else {
      return err_response(id, fs_err(errno::EINVAL, "empty session request"));
    };

    match body {
      v1::session_request::Body::Ping(p) => v1::SessionResponse {
        id,
        body: Some(v1::session_response::Body::Pong(v1::FsPong {
          timestamp_ms: p.timestamp_ms,
        })),
      },
      v1::session_request::Body::Mount(_) => v1::SessionResponse {
        id,
        body: Some(v1::session_response::Body::Mounted(self.mounted_reply(false))),
      },
      v1::session_request::Body::PrefetchTree(r) if r.max_inline_file_bytes > 0 => self.handle_prefetch_with_inline(id, r).await,
      other => {
        let Some(rbep_body) = request_body_to_rbep(other) else {
          return err_response(id, fs_err(errno::EINVAL, "unsupported session request"));
        };
        let resp = self
          .inner
          .handle(rbep::FsRequest {
            id,
            body: Some(rbep_body),
          })
          .await;
        response_from_rbep(resp)
      }
    }
  }

  /// Run `PrefetchTree` through `boxide-fs` and inline matching small metadata
  /// files (`.git/HEAD`, `Cargo.toml`, `SKILL.md`, etc.) when requested by
  /// `needy.v1`'s `max_inline_file_bytes`.
  async fn handle_prefetch_with_inline(&self, id: u64, req: v1::FsPrefetchTree) -> v1::SessionResponse {
    let max_inline_file = (req.max_inline_file_bytes as usize).min(MAX_INLINE_FILE_CAP);
    let max_inline_total = (req.max_inline_total_bytes as usize).min(MAX_INLINE_TOTAL_CAP);
    let start_ino = req.ino;

    let rbep_req = rbep::FsRequest {
      id,
      body: request_body_to_rbep(v1::session_request::Body::PrefetchTree(req)),
    };
    let resp = response_from_rbep(self.inner.handle(rbep_req).await);
    let Some(v1::session_response::Body::PrefetchTree(mut reply)) = resp.body else {
      return resp;
    };

    let mut dir_rels: HashMap<u64, String> = HashMap::new();
    dir_rels.insert(start_ino, String::new());
    let mut total_inline_bytes = 0usize;

    for dir in &reply.dirs {
      let rel_dir = dir_rels.get(&dir.ino).cloned().unwrap_or_default();
      let in_git = rel_dir == ".git" || rel_dir.starts_with(".git/");
      let in_agent_meta = rel_dir == ".agents" || rel_dir.starts_with(".agents/") || rel_dir == ".claude" || rel_dir.starts_with(".claude/");

      for entry in &dir.entries {
        let Some(attr) = entry.attr.as_ref() else {
          continue;
        };
        let kind = v1::FsFileType::try_from(attr.kind).ok();
        if kind == Some(v1::FsFileType::Directory) {
          let child_rel = if rel_dir.is_empty() {
            entry.name.clone()
          } else {
            format!("{rel_dir}/{}", entry.name)
          };
          dir_rels.insert(entry.ino, child_rel);
        } else if kind == Some(v1::FsFileType::Regular) {
          let size = attr.size as usize;
          if want_inline_file(&entry.name, in_git, in_agent_meta)
            && size <= max_inline_file
            && total_inline_bytes.saturating_add(size) <= max_inline_total
            && let Some(data) = self.read_inline_file(entry.ino, size).await
          {
            total_inline_bytes += data.len();
            reply.files.push(v1::FsPrefetchFileData {
              ino: entry.ino,
              data,
            });
          }
        }
      }
    }

    v1::SessionResponse {
      id,
      body: Some(v1::session_response::Body::PrefetchTree(reply)),
    }
  }

  async fn read_inline_file(&self, ino: u64, size: usize) -> Option<Vec<u8>> {
    let open_resp = self
      .inner
      .handle(rbep::FsRequest {
        id: 0,
        body: Some(rbep::fs_request::Body::Open(rbep::FsOpen {
          ino,
          flags: linux_flags::O_RDONLY,
          writeback: false,
        })),
      })
      .await;
    let Some(rbep::fs_response::Body::Opened(opened)) = open_resp.body else {
      return None;
    };
    let read_resp = self
      .inner
      .handle(rbep::FsRequest {
        id: 0,
        body: Some(rbep::fs_request::Body::Read(rbep::FsRead {
          ino,
          fh: opened.fh,
          offset: 0,
          size: size as u32,
        })),
      })
      .await;
    let _ = self
      .inner
      .handle(rbep::FsRequest {
        id: 0,
        body: Some(rbep::fs_request::Body::Release(rbep::FsRelease {
          ino,
          fh: opened.fh,
          lock_owner: 0,
        })),
      })
      .await;
    match read_resp.body {
      Some(rbep::fs_response::Body::Data(d)) => Some(d.data),
      _ => None,
    }
  }

  /// Serve a multiplexed `SessionRequest` stream: processes the initial
  /// `FsMount` handshake, delegates concurrent RPC dispatch and host watching
  /// to [`boxide_fs::server::HostFs::serve`], and translates frames between
  /// `needy.v1` and `rbep.v1`.
  pub async fn serve_stream<In, E, OpenFn>(mut incoming: In, outbound: mpsc::Sender<v1::SessionResponse>, open_fs: OpenFn)
  where
    In: Stream<Item = Result<v1::SessionRequest, E>> + Unpin + Send + 'static,
    E: std::fmt::Display + Send + 'static,
    OpenFn: FnOnce(&v1::FsMount) -> Result<HostFs, v1::FsError> + Send,
  {
    let first = match incoming.next().await {
      Some(Ok(req)) => req,
      Some(Err(err)) => {
        tracing::debug!("fs session stream error before mount: {err}");
        return;
      }
      None => return,
    };

    let mount_req = match first.body {
      Some(v1::session_request::Body::Mount(m)) => m,
      _ => {
        let _ = outbound.send(err_response(first.id, fs_err(errno::EINVAL, "first request on fs session must be FsMount"))).await;
        return;
      }
    };

    let fs = match open_fs(&mount_req) {
      Ok(fs) => fs,
      Err(err) => {
        let _ = outbound.send(err_response(first.id, err)).await;
        return;
      }
    };

    let (rbep_req_tx, rbep_req_rx) = mpsc::channel::<rbep::FsRequest>(BRIDGE_QUEUE);
    let (rbep_resp_tx, mut rbep_resp_rx) = mpsc::channel::<rbep::FsResponse>(BRIDGE_QUEUE);
    let server_transport = ChannelTransport::new(rbep_resp_tx, rbep_req_rx);
    let rbep_mount = mount_to_rbep(&mount_req);
    let inner_fs = fs.inner.clone();

    let serve_task = tokio::spawn(async move {
      let _ = boxide_fs::server::HostFs::serve(rbep_mount, server_transport, move |_| Ok(inner_fs)).await;
    });

    // Receive the initial `id = 0` `FsMounted` (or `Error`) frame from
    // `boxide_fs::server::HostFs::serve` and remap its id to `first.id` before
    // forwarding any subsequent requests so `FsMounted` is always frame #1.
    let Some(first_rbep_resp) = rbep_resp_rx.recv().await else {
      drop(rbep_req_tx);
      let _ = serve_task.await;
      return;
    };
    let mut first_resp = response_from_rbep(first_rbep_resp);
    first_resp.id = first.id;
    let is_mounted = matches!(first_resp.body, Some(v1::session_response::Body::Mounted(_)));
    if outbound.send(first_resp).await.is_err() || !is_mounted {
      drop(rbep_req_tx);
      let _ = serve_task.await;
      return;
    }

    let out_tx = outbound.clone();
    let outbound_task = tokio::spawn(async move {
      while let Some(resp) = rbep_resp_rx.recv().await {
        if out_tx.send(response_from_rbep(resp)).await.is_err() {
          break;
        }
      }
    });

    let mut local_tasks = JoinSet::new();
    while let Some(item) = incoming.next().await {
      match item {
        Ok(req) => {
          let id = req.id;
          let Some(body) = req.body else {
            if outbound.send(err_response(id, fs_err(errno::EINVAL, "empty session request"))).await.is_err() {
              break;
            }
            continue;
          };
          match body {
            v1::session_request::Body::Ping(p) => {
              let pong = v1::SessionResponse {
                id,
                body: Some(v1::session_response::Body::Pong(v1::FsPong {
                  timestamp_ms: p.timestamp_ms,
                })),
              };
              if outbound.send(pong).await.is_err() {
                break;
              }
            }
            v1::session_request::Body::Mount(_) => {
              let resp = v1::SessionResponse {
                id,
                body: Some(v1::session_response::Body::Mounted(fs.mounted_reply(false))),
              };
              if outbound.send(resp).await.is_err() {
                break;
              }
            }
            v1::session_request::Body::PrefetchTree(r) if r.max_inline_file_bytes > 0 => {
              let fs = fs.clone();
              let tx = outbound.clone();
              local_tasks.spawn(async move {
                let resp = fs.handle_prefetch_with_inline(id, r).await;
                let _ = tx.send(resp).await;
              });
            }
            other => {
              let Some(rbep_body) = request_body_to_rbep(other) else {
                continue;
              };
              if rbep_req_tx
                .send(rbep::FsRequest {
                  id,
                  body: Some(rbep_body),
                })
                .await
                .is_err()
              {
                break;
              }
            }
          }
        }
        Err(err) => {
          tracing::debug!("fs session stream error: {err}");
          break;
        }
      }
      while local_tasks.try_join_next().is_some() {}
    }

    drop(rbep_req_tx);
    while local_tasks.join_next().await.is_some() {}
    let _ = serve_task.await;
    let _ = outbound_task.await;
  }
}

fn want_inline_file(name: &str, in_git: bool, in_agent_meta: bool) -> bool {
  in_agent_meta
    || (in_git && matches!(name, "HEAD" | "config" | "packed-refs" | "commondir"))
    || matches!(
      name,
      "SKILL.md"
        | "CLAUDE.md"
        | "AGENTS.md"
        | "package.json"
        | "Cargo.toml"
        | "tsconfig.json"
        | ".gitignore"
        | "settings.json"
        | "settings.local.json"
    )
}
