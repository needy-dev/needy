//! Actor-side async FUSE3 workspace mount client over `FsService`.
//!
//! Thin `needy.v1` (`FsService.Session`) <-> `rbep.v1` adapter over
//! [`boxide_fs::client`], which owns the Linux FUSE3 adapter, caching stack,
//! hybrid `/tmp` overlay, and session reconnection driver.

#[cfg(any(target_os = "linux", test))]
mod bridge;

#[cfg(test)]
mod mod_test;

use std::path::PathBuf;
use std::time::Duration;

use boxide_fs::client::{CacheConfig, MountOptions};
use needy_api_proto::v1::FsLockMode;
use needy_core_executor::fs::wire::lock_mode_to_rbep;

pub use boxide_fs::client::{detach, is_absent_remote_mount};

#[cfg(target_os = "linux")]
pub use crate::sshfs::Mount;

/// Environment variable selecting the workspace mount backend.
///
/// - Unset / empty / `"auto"`: use `fuse3` (`FsService`) and fall back to
///   `sshfs` if the server returns `UNIMPLEMENTED`.
/// - `"fuse3"`: require `fuse3` (`FsService`) without falling back to `sshfs`.
/// - `"sshfs"`: use `sshfs` directly (directory sources only).
///
/// NOTICE: single-file mounts require `FsService` and a FUSE3 guest; the
/// legacy SSHFS backend remains directory-only. Upgrade both ends to use files.
pub const FS_BACKEND_ENV: &str = "NEEDY_FS_BACKEND";

/// Optional environment variable overriding the FUSE3 metadata cache TTL
/// (`attr_ttl`, `entry_ttl`, and negative-lookup cache TTL) in seconds.
pub const FS_TTL_ENV: &str = "NEEDY_FS_TTL";

/// Shared tmpfs log written by guest `proxy` whenever a routed command
/// finishes on an executor, so overlapping writable FUSE3 mounts invalidate
/// their read-through caches without wiping unrelated mounts.
pub const EXEC_EPOCH_PATH: &str = "/run/needy/fs-epoch";

/// Default local backing directory for hybrid `/tmp` overlay mounts inside an
/// actor when [`MountConfig::hybrid_tmp_dir`] is unset.
const DEFAULT_HYBRID_TMP_DIR: &str = "/run/needy/tmp-local";

/// Neutral FUSE filesystem name reported to the kernel (`MountOption::FSName`).
const DEFAULT_FS_NAME: &str = "fuse-remote";

/// Actor-private top-level entry patterns under `/tmp` that stay on the local
/// backing directory in hybrid `/tmp` mode:
/// - `.attachments`: legacy client-staged attachment paths. Current internal
///   staging uses native /run tmpfs (`crate::terminal::PASTE_DIR`).
/// - `.merge-*`: daemon three-way merge driver staging trees.
const HYBRID_TMP_LOCAL_PREFIXES: &[&str] = &[".attachments", ".merge-*"];

/// Parses a positive integer seconds value from `NEEDY_FS_TTL`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_ttl_secs(raw: Option<&str>) -> Option<Duration> {
  boxide_fs::client::parse_ttl_secs(raw)
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FsBackend {
  Auto,
  Fuse3,
  Sshfs,
}

#[cfg(any(target_os = "linux", test))]
impl FsBackend {
  #[cfg(target_os = "linux")]
  fn from_env() -> Self {
    Self::parse(std::env::var(FS_BACKEND_ENV).ok().as_deref())
  }

  pub(crate) fn parse(raw: Option<&str>) -> Self {
    match raw.map(str::trim) {
      Some(v) if v.eq_ignore_ascii_case("sshfs") => Self::Sshfs,
      Some(v) if v.eq_ignore_ascii_case("fuse3") => Self::Fuse3,
      _ => Self::Auto,
    }
  }
}

/// Returns `true` when `err` carries a gRPC `UNIMPLEMENTED` status, indicating
/// an older server that does not serve `FsService`.
#[cfg(all(unix, any(target_os = "linux", test)))]
pub(crate) fn is_unimplemented(err: &anyhow::Error) -> bool {
  err.chain().any(|cause| {
    if let Some(needy_api_client::Error::Status(status)) = cause.downcast_ref::<needy_api_client::Error>() {
      return status.code() == tonic::Code::Unimplemented;
    }
    if let Some(status) = cause.downcast_ref::<tonic::Status>() {
      return status.code() == tonic::Code::Unimplemented;
    }
    false
  })
}

/// Configuration for mounting an executor workspace via `FsService`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountConfig {
  /// Mount target path on this machine.
  pub target: String,
  /// Executor name in the run's profile.
  pub executor: String,
  /// Directory or regular file path on the executor.
  pub source: String,
  /// Whether the mount permits writes.
  pub writable: bool,
  /// POSIX file lock enforcement mode (`Local` or `Remote`).
  pub lock_mode: FsLockMode,
  /// Owner UID reported for mounted files and applied to newly created mount dirs.
  pub uid: u32,
  /// Owner GID reported for mounted files and applied to newly created mount dirs.
  pub gid: u32,
  /// Kernel attribute cache TTL.
  pub attr_ttl: Duration,
  /// Kernel directory entry cache TTL.
  pub entry_ttl: Duration,
  /// Whether the remote executor filesystem is case-insensitive (set from `FsMounted`).
  pub case_insensitive: bool,
  /// Whether the remote executor pushes `FsEventBatch` invalidations over
  /// `FsService.Session` (set from `FsMounted.watch_supported`).
  pub watch_supported: bool,
  /// Skip eager background `PrefetchTree` warming on mount (for broad `host_fs` roots).
  pub lazy: bool,
  /// Keep actor-local Unix domain sockets and actor-private prefixes on local
  /// tmpfs while forwarding ordinary files to the executor (hybrid `/tmp`).
  pub hybrid_tmp: bool,
  /// Optional override for the local backing directory of a hybrid `/tmp`
  /// mount. When `None`, `/run/needy/tmp-local` is used.
  pub hybrid_tmp_dir: Option<PathBuf>,
}

impl MountConfig {
  /// Default kernel attribute cache TTL for writable mounts.
  pub const DEFAULT_ATTR_TTL: Duration = CacheConfig::DEFAULT_ATTR_TTL;
  /// Default kernel directory entry cache TTL for writable mounts.
  pub const DEFAULT_ENTRY_TTL: Duration = CacheConfig::DEFAULT_ENTRY_TTL;
  /// Default kernel attribute and entry cache TTL for writable mounts backed
  /// by active host-side `FsEventBatch` push invalidation (`watch_supported`).
  pub const DEFAULT_WATCHED_TTL: Duration = CacheConfig::DEFAULT_WATCHED_TTL;
  /// Default kernel attribute and entry cache TTL for read-only mounts
  /// (e.g. `/Applications`, `/opt/homebrew`), which change rarely.
  pub const DEFAULT_READONLY_TTL: Duration = CacheConfig::DEFAULT_READONLY_TTL;

  /// Creates a `MountConfig` with default attribute/entry TTLs (15s writable,
  /// 300s read-only) and local kernel VFS locking.
  pub fn new(target: impl Into<String>, executor: impl Into<String>, source: impl Into<String>, writable: bool, uid: u32, gid: u32) -> Self {
    let (attr_ttl, entry_ttl) = if writable {
      (Self::DEFAULT_ATTR_TTL, Self::DEFAULT_ENTRY_TTL)
    } else {
      (Self::DEFAULT_READONLY_TTL, Self::DEFAULT_READONLY_TTL)
    };
    Self {
      target: target.into(),
      executor: executor.into(),
      source: source.into(),
      writable,
      lock_mode: FsLockMode::Local,
      uid,
      gid,
      attr_ttl,
      entry_ttl,
      case_insensitive: false,
      watch_supported: false,
      lazy: false,
      hybrid_tmp: false,
      hybrid_tmp_dir: None,
    }
  }

  /// Converts this configuration into [`boxide_fs::client::MountOptions`].
  pub fn to_mount_options(&self) -> MountOptions {
    let cache = CacheConfig::default().attr_ttl(self.attr_ttl).entry_ttl(self.entry_ttl).negative_ttl(self.entry_ttl).prefetch(!self.lazy);
    let mut opts = MountOptions::new(&self.target)
      .executor(&self.executor)
      .source(&self.source)
      .writable(self.writable)
      .lock_mode(lock_mode_to_rbep(self.lock_mode))
      .owner(self.uid, self.gid)
      .cache(cache)
      .fs_name(DEFAULT_FS_NAME)
      .exec_epoch_path(EXEC_EPOCH_PATH)
      .case_insensitive(self.case_insensitive)
      .watch_supported(self.watch_supported);
    if self.hybrid_tmp {
      let dir = self.hybrid_tmp_dir.clone().unwrap_or_else(|| PathBuf::from(DEFAULT_HYBRID_TMP_DIR));
      opts = opts.hybrid_tmp_dir(dir).hybrid_tmp_local_prefixes(HYBRID_TMP_LOCAL_PREFIXES.iter().copied());
    }
    opts
  }
}

/// Creates [`EXEC_EPOCH_PATH`] as world-writable (`0o666`) so non-root guest
/// proxy invocations can append routed-command records after commands finish.
#[cfg(target_os = "linux")]
pub fn init_exec_epoch() {
  boxide_fs::client::init_exec_epoch_at(std::path::Path::new(EXEC_EPOCH_PATH));
}

/// Records a completed routed command `(executor, cwd)` in [`EXEC_EPOCH_PATH`]
/// so only writable FUSE3 mounts on that executor whose target path overlaps
/// `cwd` invalidate their caches. Best-effort: never fails the command.
#[cfg(target_os = "linux")]
pub fn record_exec_epoch(executor: &str, cwd: &str) {
  boxide_fs::client::record_exec_epoch_at(std::path::Path::new(EXEC_EPOCH_PATH), executor, cwd);
}

/// Appends an unscoped invalidation marker to [`EXEC_EPOCH_PATH`] (matching
/// every writable mount). Prefer [`record_exec_epoch`] when the executor and
/// working directory are known.
#[cfg(target_os = "linux")]
pub fn bump_exec_epoch() {
  boxide_fs::client::record_exec_epoch_at(std::path::Path::new(EXEC_EPOCH_PATH), "", "");
}

/// Opens an initial `FsService.Session` on `client`, bridges it to `rbep.v1`,
/// reads the `FsMounted` handshake, and wires automatic reconnection and
/// immediate `FsForceUnmount` cancellation into an [`boxide_fs::client::FsClient`].
#[cfg(target_os = "linux")]
async fn connect_bridged(
  client: &needy_api_client::Client,
  config: &MountConfig,
) -> anyhow::Result<(needy_api_proto::rbep::v1::FsMounted, std::sync::Arc<boxide_fs::client::FsClient>)> {
  use boxide_fs::client::{DEFAULT_RECONNECT_WINDOW, FsClient, SessionConnector};
  use boxide_fs::wire::errno;

  let (needy_tx, needy_rx) = client.fs_session().await?;
  let mount_req = needy_api_proto::v1::FsMount {
    executor: config.executor.clone(),
    source: config.source.clone(),
    target: config.target.clone(),
    writable: config.writable,
    lock_mode: config.lock_mode.into(),
    exclude: Vec::new(),
    read_only: Vec::new(),
  };

  let force_unmount = bridge::ForceUnmountHandle::default();
  let (rbep_tx, rbep_rx) = bridge::bridge_session(needy_tx, needy_rx, mount_req.clone(), force_unmount.clone()).await?;
  let (mounted, rbep_rx) =
    FsClient::read_mounted(rbep_rx).await.map_err(|code| boxide_fs::Error::backend(code, format!("FsMount failed with errno {code}")))?;

  let reconnect_client = client.clone();
  let reconnect_mount = mount_req;
  let reconnect_force_unmount = force_unmount.clone();
  let connector: SessionConnector = std::sync::Arc::new(move || {
    let reconnect_client = reconnect_client.clone();
    let reconnect_mount = reconnect_mount.clone();
    let reconnect_force_unmount = reconnect_force_unmount.clone();
    Box::pin(async move {
      if reconnect_force_unmount.is_triggered() {
        return Err(boxide_fs::Error::backend(errno::EIO, "fs session force-unmounted"));
      }
      let (tx, rx) = reconnect_client.fs_session().await.map_err(|e| boxide_fs::Error::backend(errno::EIO, e.to_string()))?;
      bridge::bridge_session(tx, rx, reconnect_mount, reconnect_force_unmount).await
    })
  });

  let rpc = FsClient::with_connector(rbep_tx, rbep_rx, connector, DEFAULT_RECONNECT_WINDOW);
  force_unmount.attach(&rpc);
  Ok((mounted, rpc))
}

/// Opens an `FsService.Session` stream on `client`, mounts the workspace at
/// `config.target` via FUSE3 with automatic session reconnection across
/// transient disconnects, and keeps the [`boxide_fs::client::MountGuard`] alive
/// in a background task until unmounted or permanently cancelled.
#[cfg(target_os = "linux")]
pub async fn mount(client: &needy_api_client::Client, config: MountConfig) -> anyhow::Result<()> {
  let (mounted, rpc) = connect_bridged(client, &config).await?;
  let guard = boxide_fs::client::spawn_mount(rpc, mounted, config.to_mount_options()).await?;
  tokio::spawn(guard.wait());
  Ok(())
}

/// Non-Linux stub for [`mount`].
#[cfg(all(unix, not(target_os = "linux")))]
pub async fn mount(_client: &needy_api_client::Client, config: MountConfig) -> anyhow::Result<()> {
  anyhow::bail!("FUSE3 workspace mounts are only supported on Linux (target: {})", config.target)
}

/// Mounts an executor workspace at `m.target` for `uid:gid`.
///
/// Uses the async FUSE3 `FsService` client by default. Setting
/// `NEEDY_FS_BACKEND=sshfs` opts out to legacy `sshfs`. When `NEEDY_FS_BACKEND`
/// is unset (or not explicitly `"fuse3"`) and the server returns
/// `UNIMPLEMENTED`, this falls back to `sshfs` automatically.
#[cfg(target_os = "linux")]
pub async fn mount_workspace(client: &needy_api_client::Client, m: &crate::sshfs::Mount, uid: u32, gid: u32) -> anyhow::Result<()> {
  let backend = FsBackend::from_env();
  if backend == FsBackend::Sshfs {
    tracing::debug!("mount {}: using sshfs ({FS_BACKEND_ENV}=sshfs)", m.target);
    return crate::sshfs::mount(client, m, uid, gid).await;
  }

  let mut config = MountConfig::new(m.target.clone(), m.executor.clone(), m.source.clone(), m.writable, uid, gid);
  config.lazy = m.lazy;
  config.hybrid_tmp = m.hybrid_tmp;
  config.hybrid_tmp_dir = m.hybrid_tmp_dir.clone();
  if let Some(ttl) = parse_ttl_secs(std::env::var(FS_TTL_ENV).ok().as_deref()) {
    config.attr_ttl = ttl;
    config.entry_ttl = ttl;
  }
  match mount(client, config).await {
    Ok(()) => Ok(()),
    Err(err) if backend == FsBackend::Auto && is_unimplemented(&err) => {
      tracing::info!("mount {}: FsService unimplemented on server, falling back to sshfs", m.target);
      crate::sshfs::mount(client, m, uid, gid).await
    }
    Err(err) => Err(err),
  }
}
