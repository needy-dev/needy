//! Route stubs. The kernel can only route a file that exists, so routed
//! commands the actor does not have get empty placeholder files on the
//! driving program's `PATH`. A container has no such kernel, so its stubs are
//! links to the proxy, which asks the daemon for every one.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

// A container's stubs link to the proxy.
use crate::contract::PROXY;

pub(super) use crate::guest::capture::shim::SYSTEM_PATH;
use crate::guest::capture::shim::TRAMPOLINE_DIR;
use crate::terminal::TOOLS_DIR;

/// The stubs' directory, last on the driving program's `PATH`.
pub(in crate::guest) const STUB_DIR: &str = "/run/needy/bin";

/// The driving program's `PATH`: the trampolines when init made them (in a
/// container), needy's guest tools when present (clipboard shims on a
/// terminal), the image's `PATH` (or [`SYSTEM_PATH`] when empty), then the
/// stubs.
pub(super) fn search_path(image_path: &str) -> String {
  search_path_for(image_path, Path::new(TRAMPOLINE_DIR).is_dir(), Path::new(TOOLS_DIR).is_dir())
}

fn search_path_for(image_path: &str, has_trampolines: bool, has_tools: bool) -> String {
  let base = if image_path.is_empty() {
    SYSTEM_PATH
  } else {
    image_path
  };
  let mut parts: Vec<&str> = Vec::with_capacity(4);
  if has_trampolines {
    parts.push(TRAMPOLINE_DIR);
  }
  if has_tools {
    parts.push(TOOLS_DIR);
  }
  parts.push(base);
  parts.push(STUB_DIR);
  parts.join(":")
}

/// Installs guest clipboard shims (`wl-paste`, `xclip`) in [`TOOLS_DIR`] as
/// direct symlinks to `/.needy/needy` (no base-image change, no `/bin/sh`
/// wrapper).
pub(super) fn install_clipboard_tools() {
  install_clipboard_tools_in(Path::new(TOOLS_DIR));
}

fn install_clipboard_tools_in(dir: &Path) {
  if let Err(e) = std::fs::create_dir_all(dir) {
    tracing::warn!("cannot create {}: {e}", dir.display());
    return;
  }
  for name in ["wl-paste", "xclip"] {
    let link = dir.join(name);
    if link.symlink_metadata().is_ok() {
      continue;
    }
    let temporary = dir.join(format!(".{name}.new"));
    let _ = std::fs::remove_file(&temporary);
    let created = std::os::unix::fs::symlink(crate::contract::GUEST, &temporary);
    if let Err(e) = created.and_then(|()| std::fs::rename(&temporary, &link)) {
      tracing::warn!("cannot create clipboard tool {}: {e}", link.display());
      let _ = std::fs::remove_file(&temporary);
    }
  }
}

/// Creates a stub for each plain command name the actor lacks: an empty
/// file in a VM, a link to the proxy in a container.
pub(super) fn create(names: &[String], image_path: &str, container: bool) {
  create_in(Path::new(STUB_DIR), names, image_path, container);
}

/// [`create`] in `dir`. A stub that exists stays as it is, and a new one
/// appears whole: it is written under a temporary name and renamed into
/// place, since executing a file that is open for writing fails with
/// `ETXTBSY` and the route list can come again while the program runs.
fn create_in(dir: &Path, names: &[String], image_path: &str, container: bool) {
  if let Err(e) = std::fs::create_dir_all(dir) {
    tracing::warn!("cannot create {}; routed commands the actor lacks are not found: {e}", dir.display());
    return;
  }
  let base = if image_path.is_empty() {
    SYSTEM_PATH
  } else {
    image_path
  };
  for name in names {
    if name.contains('/') || name == "*" || name.is_empty() {
      continue;
    }
    if base.split(':').filter(|d| !d.is_empty()).any(|d| Path::new(d).join(name).exists()) {
      continue;
    }
    let stub = dir.join(name);
    if stub.symlink_metadata().is_ok() {
      continue;
    }
    let temporary = dir.join(format!(".{name}.new"));
    // One a start that died midway left; usually there is none.
    let _ = std::fs::remove_file(&temporary);
    let created = if container {
      std::os::unix::fs::symlink(PROXY, &temporary)
    } else {
      std::fs::write(&temporary, b"").and_then(|()| std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)))
    };
    if let Err(e) = created.and_then(|()| std::fs::rename(&temporary, &stub)) {
      tracing::warn!("cannot create the route stub {}: {e}", stub.display());
      // Nothing to clean up when the temporary file was never made.
      let _ = std::fs::remove_file(&temporary);
    }
  }
}

#[cfg(test)]
#[path = "stubs_test.rs"]
mod tests;
