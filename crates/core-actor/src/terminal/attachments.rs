//! Staged attachment store inside an actor (`/run/needy/attachments/`): atomic
//! writes owned by the run's user with sanitized filenames, a per-file size
//! cap and a FIFO session byte budget so repeated drops cannot fill tmpfs.

use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Maximum size of one staged attachment (20 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
/// Maximum total bytes kept in the staged directory per run (100 MiB).
pub const MAX_SESSION_BYTES: usize = 100 * 1024 * 1024;
/// Maximum length of the sanitized filename stem+extension.
const MAX_FILENAME_LEN: usize = 80;

struct Entry {
  path: PathBuf,
  bytes: usize,
}

#[derive(Default)]
struct State {
  next_seq: u64,
  total_bytes: usize,
  entries: VecDeque<Entry>,
}

/// Manages files staged by attached clients for the driving program to read.
pub struct AttachmentStore {
  dir: PathBuf,
  /// Optional `(uid, gid)` to chown the directory and staged files to (used
  /// when guest init runs as root for a non-root driving program user).
  owner: Option<(u32, u32)>,
  max_file_bytes: usize,
  max_total_bytes: usize,
  state: Mutex<State>,
}

impl AttachmentStore {
  pub fn new(dir: PathBuf, owner: Option<(u32, u32)>) -> Self {
    Self::with_limits(dir, owner, MAX_ATTACHMENT_BYTES, MAX_SESSION_BYTES)
  }

  pub fn with_limits(dir: PathBuf, owner: Option<(u32, u32)>, max_file_bytes: usize, max_total_bytes: usize) -> Self {
    Self {
      dir,
      owner,
      max_file_bytes,
      max_total_bytes,
      state: Mutex::new(State::default()),
    }
  }

  /// Writes `data` atomically under `self.dir` with a sanitized filename and
  /// returns its absolute path. Evicts oldest entries once total staged bytes
  /// exceed `max_total_bytes`.
  pub fn stage(&self, filename: &str, data: &[u8]) -> Result<PathBuf, String> {
    if data.is_empty() {
      return Err("staged file is empty".into());
    }
    if data.len() > self.max_file_bytes {
      return Err(format!("staged file exceeds {} MiB limit", self.max_file_bytes / (1024 * 1024)));
    }
    let clean = sanitize_filename(filename);
    let seq = {
      let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
      state.next_seq += 1;
      state.next_seq
    };

    self.ensure_dir()?;
    let tmp = self.dir.join(format!(".tmp-{seq}"));
    let final_path = self.dir.join(format!("{seq}-{clean}"));

    if let Err(e) = write_private(&tmp, data, self.owner) {
      let _ = std::fs::remove_file(&tmp);
      return Err(format!("cannot write staged file: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, &final_path) {
      let _ = std::fs::remove_file(&tmp);
      return Err(format!("cannot publish staged file: {e}"));
    }

    let evicted = {
      let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
      state.total_bytes += data.len();
      state.entries.push_back(Entry {
        path: final_path.clone(),
        bytes: data.len(),
      });
      let mut evicted = Vec::new();
      while state.total_bytes > self.max_total_bytes && state.entries.len() > 1 {
        if let Some(old) = state.entries.pop_front() {
          state.total_bytes = state.total_bytes.saturating_sub(old.bytes);
          evicted.push(old.path);
        }
      }
      evicted
    };
    for old in evicted {
      if let Err(e) = std::fs::remove_file(&old)
        && e.kind() != std::io::ErrorKind::NotFound
      {
        tracing::debug!("cannot remove evicted staged file {}: {e}", old.display());
      }
    }

    Ok(final_path)
  }

  fn ensure_dir(&self) -> Result<(), String> {
    std::fs::create_dir_all(&self.dir).map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
    std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))
      .map_err(|e| format!("cannot restrict {}: {e}", self.dir.display()))?;
    if let Some((uid, gid)) = self.owner {
      std::os::unix::fs::chown(&self.dir, Some(uid), Some(gid))
        .map_err(|e| format!("cannot give {} to {uid}:{gid}: {e}", self.dir.display()))?;
    }
    Ok(())
  }
}

fn write_private(path: &Path, data: &[u8], owner: Option<(u32, u32)>) -> std::io::Result<()> {
  std::fs::write(path, data)?;
  std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
  if let Some((uid, gid)) = owner {
    std::os::unix::fs::chown(path, Some(uid), Some(gid))?;
  }
  Ok(())
}

/// Strips directory separators (POSIX and Windows) and replaces unsafe bytes
/// with `_`, keeping a short ASCII-safe basename for the staging directory.
pub(crate) fn sanitize_filename(raw: &str) -> String {
  let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
  let cleaned: String = base
    .chars()
    .map(|c| {
      if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
        c
      } else {
        '_'
      }
    })
    .collect();
  let trimmed = cleaned.trim_start_matches('.');
  if trimmed.is_empty() {
    return "paste.png".into();
  }
  if trimmed.len() <= MAX_FILENAME_LEN {
    return trimmed.to_string();
  }
  // Preserve the file extension when truncating long names so TUIs still
  // recognize the image type from the suffix.
  if let Some((stem, ext)) = trimmed.rsplit_once('.')
    && !ext.is_empty()
    && ext.len() <= 10
  {
    let keep = MAX_FILENAME_LEN.saturating_sub(ext.len() + 1);
    let prefix: String = stem.chars().take(keep).collect();
    if !prefix.is_empty() {
      return format!("{prefix}.{ext}");
    }
  }
  trimmed.chars().take(MAX_FILENAME_LEN).collect()
}
