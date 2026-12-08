//! Prepare a mount point without replacing or truncating existing content.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use needy_api_proto::v1::FsFileType;

pub(super) fn prepare(target: &Path, kind: FsFileType, uid: u32, gid: u32) -> Result<()> {
  match kind {
    FsFileType::Directory => {
      // Fast path: when the directory mountpoint already exists (including
      // symlinks to existing directories), skip ancestor walks and a second
      // `stat` syscall.
      if std::fs::metadata(target).is_ok_and(|meta| meta.is_dir()) {
        return Ok(());
      }
      crate::sshfs::create_mount_target(target, uid, gid)?;
    }
    FsFileType::Regular => {
      if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::sshfs::create_mount_target(parent, uid, gid)?;
      }
      use std::os::unix::fs::OpenOptionsExt as _;
      match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(target) {
        Ok(file) => {
          if let Err(err) = std::os::unix::fs::fchown(&file, Some(uid), Some(gid))
            && err.kind() != std::io::ErrorKind::PermissionDenied
          {
            return Err(err).context("cannot set mount point ownership");
          }
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err).with_context(|| format!("cannot create mount point {}", target.display())),
      }
    }
    _ => anyhow::bail!("mount source must be a directory or regular file"),
  }
  // Directory mounts keep their existing symlink-target behavior. Only the
  // new file target must be a regular file itself, never a followed symlink.
  let metadata = if kind == FsFileType::Directory {
    std::fs::metadata(target)
  } else {
    std::fs::symlink_metadata(target)
  }
  .with_context(|| format!("cannot inspect mount point {}", target.display()))?;
  ensure!(
    match kind {
      FsFileType::Directory => metadata.is_dir(),
      FsFileType::Regular => metadata.is_file(),
      _ => false,
    },
    "mount point {} must be a {} (symlinks are not accepted)",
    target.display(),
    if kind == FsFileType::Regular {
      "regular file"
    } else {
      "directory"
    }
  );
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn file_target_preserves_existing_content_and_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("config/settings.json");
    let (uid, gid) = (nix::unistd::geteuid().as_raw(), nix::unistd::getegid().as_raw());
    prepare(&target, FsFileType::Regular, uid, gid).unwrap();
    assert!(target.is_file());
    std::fs::write(&target, b"existing").unwrap();
    let sibling = target.with_file_name("history.json");
    std::fs::write(&sibling, b"history").unwrap();
    prepare(&target, FsFileType::Regular, uid, gid).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"existing");
    assert_eq!(std::fs::read(&sibling).unwrap(), b"history");
    assert!(prepare(&target, FsFileType::Directory, uid, gid).is_err());
    assert!(prepare(target.parent().unwrap(), FsFileType::Regular, uid, gid).is_err());
  }

  #[test]
  fn target_symlinks_are_rejected_without_touching_the_destination() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("original");
    let link = dir.path().join("link");
    std::fs::write(&file, b"original").unwrap();
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert!(prepare(&link, FsFileType::Regular, nix::unistd::geteuid().as_raw(), nix::unistd::getegid().as_raw()).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"original");
  }

  #[test]
  fn directory_fast_path_accepts_existing_dir_and_symlink_and_rejects_file() {
    let dir = tempfile::tempdir().unwrap();
    let (uid, gid) = (nix::unistd::geteuid().as_raw(), nix::unistd::getegid().as_raw());
    let existing = dir.path().join("existing");
    std::fs::create_dir(&existing).unwrap();
    prepare(&existing, FsFileType::Directory, uid, gid).unwrap();

    let dir_link = dir.path().join("dir-link");
    std::os::unix::fs::symlink(&existing, &dir_link).unwrap();
    prepare(&dir_link, FsFileType::Directory, uid, gid).unwrap();

    let file = dir.path().join("regular");
    std::fs::write(&file, b"x").unwrap();
    assert!(prepare(&file, FsFileType::Directory, uid, gid).is_err());
  }
}
