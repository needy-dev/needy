//! Per-program clipboard sockets and attachment budgets inside a shared actor.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{AttachmentStore, ClipboardHub, clipboard};

pub const SOCKET_ENV: &str = "NEEDY_CLIPBOARD_SOCKET";

pub struct Session {
  pub clipboard: Arc<ClipboardHub>,
  pub attachments: Arc<AttachmentStore>,
  pub socket: PathBuf,
  cancel: CancellationToken,
  _directory: tempfile::TempDir,
  _paste: tempfile::TempDir,
}

impl Drop for Session {
  fn drop(&mut self) {
    self.cancel.cancel();
  }
}

#[derive(Clone)]
pub struct Sessions {
  directory: PathBuf,
  owner: Option<(u32, u32)>,
  paste: PathBuf,
  programs: Arc<Mutex<HashMap<String, Arc<Session>>>>,
}

impl Sessions {
  pub fn new(directory: PathBuf, paste: PathBuf, owner: Option<(u32, u32)>) -> Self {
    Self {
      directory,
      paste,
      owner,
      programs: Arc::default(),
    }
  }

  pub fn create(&self) -> Result<Arc<Session>, Status> {
    let make = || -> anyhow::Result<_> {
      use std::os::unix::fs::PermissionsExt;
      std::fs::create_dir_all(&self.directory)?;
      let directory = tempfile::Builder::new().prefix("p-").tempdir_in(&self.directory)?;
      std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
      if let Some((uid, gid)) = self.owner {
        std::os::unix::fs::chown(directory.path(), Some(uid), Some(gid))?;
      }
      let socket = directory.path().join("clipboard.sock");
      let listener = clipboard::bind_socket(&socket, self.owner)?;
      let clipboard = Arc::new(ClipboardHub::default());
      std::fs::create_dir_all(&self.paste)?;
      let paste = tempfile::Builder::new().prefix("p-").tempdir_in(&self.paste)?;
      let attachments = Arc::new(AttachmentStore::new(paste.path().to_owned(), self.owner));
      let cancel = CancellationToken::new();
      tokio::spawn(clipboard::serve_socket(listener, clipboard.clone(), cancel.clone()));
      Ok(Arc::new(Session {
        clipboard,
        attachments,
        socket,
        cancel,
        _directory: directory,
        _paste: paste,
      }))
    };
    make().map_err(|error| Status::internal(format!("cannot create actor program session: {error:#}")))
  }

  pub fn get(&self, process: &str) -> Option<Arc<Session>> {
    self.programs.lock().unwrap_or_else(|p| p.into_inner()).get(process).cloned()
  }

  pub fn insert(&self, process: String, session: Arc<Session>) {
    self.programs.lock().unwrap_or_else(|p| p.into_inner()).insert(process, session);
  }

  pub fn remove(&self, process: &str) {
    self.programs.lock().unwrap_or_else(|p| p.into_inner()).remove(process);
  }
}
