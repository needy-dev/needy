//! Actor-side async FUSE3 workspace mount client over `FsService`.
//!
//! Platform-neutral components ([`client`], [`exec_epoch`], [`meta_cache`],
//! [`neg_cache`], [`prefetch`], [`write_behind`]) build and test on every OS.
//! The Linux FUSE3 adapter lives in `fuse` (`#[cfg(target_os = "linux")]`).

pub mod client;
pub mod exec_epoch;
#[cfg(target_os = "linux")]
pub mod fuse;
#[cfg(all(unix, any(target_os = "linux", test)))]
pub(crate) mod hybrid_tmp;
pub mod meta_cache;
pub mod neg_cache;
pub mod prefetch;
#[cfg(all(unix, any(target_os = "linux", test)))]
mod target;
pub mod write_behind;

#[cfg(test)]
mod mod_test;

use std::time::Duration;

use needy_api_proto::v1::FsLockMode;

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

/// Parses a positive integer seconds value from `NEEDY_FS_TTL`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_ttl_secs(raw: Option<&str>) -> Option<Duration> {
  let secs: u64 = raw?.trim().parse().ok()?;
  (secs > 0).then(|| Duration::from_secs(secs))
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
  /// mount. When `None`, [`crate::fs::hybrid_tmp::DEFAULT_BACKING_DIR`] is used.
  pub hybrid_tmp_dir: Option<std::path::PathBuf>,
}

impl MountConfig {
  /// Default kernel attribute cache TTL for writable mounts.
  pub const DEFAULT_ATTR_TTL: Duration = Duration::from_secs(15);
  /// Default kernel directory entry cache TTL for writable mounts.
  pub const DEFAULT_ENTRY_TTL: Duration = Duration::from_secs(15);
  /// Default kernel attribute and entry cache TTL for writable mounts backed
  /// by active host-side `FsEventBatch` push invalidation (`watch_supported`).
  pub const DEFAULT_WATCHED_TTL: Duration = Duration::from_secs(300);
  /// Default kernel attribute and entry cache TTL for read-only mounts
  /// (e.g. `/Applications`, `/opt/homebrew`), which change rarely.
  pub const DEFAULT_READONLY_TTL: Duration = Duration::from_secs(300);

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
}

/// Shared tmpfs log written by guest `proxy` whenever a routed command
/// finishes on an executor, so overlapping writable FUSE3 mounts invalidate
/// their read-through caches without wiping unrelated mounts.
#[cfg(target_os = "linux")]
pub use exec_epoch::EXEC_EPOCH_PATH;

/// Creates [`EXEC_EPOCH_PATH`] as world-writable (`0o666`) so non-root guest
/// proxy invocations can append routed-command records after commands finish.
#[cfg(target_os = "linux")]
pub fn init_exec_epoch() {
  exec_epoch::init_exec_epoch_at(std::path::Path::new(EXEC_EPOCH_PATH));
}

/// Records a completed routed command `(executor, cwd)` in [`EXEC_EPOCH_PATH`]
/// so only writable FUSE3 mounts on that executor whose target path overlaps
/// `cwd` invalidate their caches. Best-effort: never fails the command.
#[cfg(target_os = "linux")]
pub fn record_exec_epoch(executor: &str, cwd: &str) {
  exec_epoch::record_exec_epoch_at(std::path::Path::new(EXEC_EPOCH_PATH), executor, cwd);
}

/// Appends an unscoped invalidation marker to [`EXEC_EPOCH_PATH`] (matching
/// every writable mount). Prefer [`record_exec_epoch`] when the executor and
/// working directory are known.
#[cfg(target_os = "linux")]
pub fn bump_exec_epoch() {
  exec_epoch::record_exec_epoch_at(std::path::Path::new(EXEC_EPOCH_PATH), "", "");
}

/// Legacy stamp helper kept until `fuse.rs` migrates to `ExecEpochCursor`.
#[cfg(target_os = "linux")]
pub fn read_exec_epoch() -> u64 {
  use std::os::unix::fs::MetadataExt;
  match std::fs::metadata(EXEC_EPOCH_PATH) {
    Ok(meta) => meta.len().wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ ((meta.mtime() as u64).wrapping_shl(32)) ^ (meta.mtime_nsec() as u64),
    Err(_) => 0,
  }
}

/// Detaches the FUSE mount at `target` so the kernel stops forwarding requests
/// and the serving session exits cleanly.
///
/// Uses `umount2(MNT_DETACH)` when privileged (e.g. inside a VM guest `init`),
/// falling back to `fusermount3 -u -z` when unprivileged.
// Reference: https://man7.org/linux/man-pages/man8/fusermount3.8.html
// (read 2026-11-27: `-u` unmounts, `-z` lazily, matching `MNT_DETACH`).
#[cfg(target_os = "linux")]
pub fn detach(target: &str) -> anyhow::Result<()> {
  use anyhow::Context as _;

  let target = target.trim_end_matches('/');
  match nix::mount::umount2(target, nix::mount::MntFlags::MNT_DETACH) {
    Ok(()) => Ok(()),
    Err(nix::errno::Errno::EPERM) => {
      let status = std::process::Command::new("fusermount3").args(["-u", "-z", target]).status().context("cannot run fusermount3")?;
      anyhow::ensure!(status.success(), "fusermount3 -u -z {target}: {status}");
      Ok(())
    }
    Err(e) => Err(anyhow::anyhow!("cannot detach {target}: {e}")),
  }
}

/// Non-Linux stub for [`detach`].
#[cfg(not(target_os = "linux"))]
pub fn detach(target: &str) -> anyhow::Result<()> {
  anyhow::bail!("FUSE mount detach is only supported on Linux (target: {target})")
}

/// Opens an `FsService.Session` stream on `client`, mounts the workspace at
/// `config.target` via FUSE3 with automatic session reconnection across
/// transient disconnects, and keeps the [`fuse::MountGuard`] alive in a
/// background task until unmounted or permanently cancelled.
#[cfg(target_os = "linux")]
pub async fn mount(client: &needy_api_client::Client, config: MountConfig) -> anyhow::Result<()> {
  let (tx, rx) = client.fs_session().await?;
  let mount_req = needy_api_proto::v1::FsMount {
    executor: config.executor.clone(),
    source: config.source.clone(),
    target: config.target.clone(),
    writable: config.writable,
    lock_mode: config.lock_mode.into(),
    exclude: Vec::new(),
    read_only: Vec::new(),
  };
  let reconnect_client = client.clone();
  let connector: client::SessionConnector = std::sync::Arc::new(move || {
    let reconnect_client = reconnect_client.clone();
    Box::pin(async move {
      let (tx, rx) = reconnect_client.fs_session().await.map_err(|e| e.to_string())?;
      let rx: client::SessionResponseStream = Box::pin(rx);
      Ok((tx, rx))
    })
  });
  let rpc = client::FsRpcClient::with_connector(tx, rx, connector, mount_req, client::DEFAULT_RECONNECT_WINDOW);
  let guard = fuse::spawn_mount(rpc, config).await?;
  tokio::spawn(guard.wait());
  Ok(())
}

/// Non-Linux stub for [`mount`].
#[cfg(all(unix, not(target_os = "linux")))]
pub async fn mount(_client: &needy_api_client::Client, config: MountConfig) -> anyhow::Result<()> {
  anyhow::bail!("FUSE3 workspace mounts are only supported on Linux (target: {})", config.target)
}

/// True when `err` came from the remote executor reporting `ENOENT` for a
/// mount source path (for example an optional `host_fs` auto-root such as
/// `/opt/homebrew` or `/data` that does not exist on that executor).
pub fn is_absent_remote_mount(err: &anyhow::Error) -> bool {
  let msg = format!("{err:#}");
  msg.contains("FsMount failed with errno 2") || msg.contains("FsMount failed (errno 2)")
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
