//! First-class identity-path projection of an executor's filesystem into an
//! actor (`profile.host_fs`, enabled by default for native executors).
//!
//! Projects non-OS executor roots at identical paths inside the actor (while
//! keeping Linux actor system directories and the actor's own `$HOME` intact),
//! derives the real executor workspace path as `cwd` when `cwd: identity`, and
//! injects daemon-enforced `exclude` / `read_only` rules into `FsMount`.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use needy_api_client::proto::v1::FsMount;
use needy_config::profile::{
  ActorDriver, ExecutorDriver, FileMode, HostFs, HostFsCwdMode, HostFsTmpMode, MACOS_DEFAULT_READ_ONLY, Side as FileSide,
  is_protected_actor_root,
};
use needy_core_actor::driver::HostMount;

use crate::pool::Instance;
use crate::run::Run;

/// Default non-OS roots projected from a macOS executor.
const MACOS_AUTO_ROOTS: &[&str] = &[
  "/Users",
  "/private/var/folders",
  "/Volumes",
  "/Applications",
  "/opt/homebrew",
];
/// Default non-OS roots projected from a Linux executor (excluding the
/// executor's home directory, which is added individually so it never shadows
/// the actor's own `/home/<user>`).
const LINUX_AUTO_ROOTS: &[&str] = &["/mnt", "/media", "/srv", "/data", "/opt"];

// TODO(host_fs-windows): add `ExecutorOs::Windows` with WSL-style `/mnt/<drive>`
// projection, `WindowsFs::readlink` symlinkroot rewriting, and bidirectional
// drive `path_map` conversion once Windows `host_fs` support is scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecutorOs {
  Macos,
  Linux,
}

fn detect_os(instance: &Instance) -> ExecutorOs {
  if instance.home.starts_with("/Users/") || instance.home == "/Users" {
    return ExecutorOs::Macos;
  }
  if instance.home.starts_with("/home/") || instance.home == "/root" {
    return ExecutorOs::Linux;
  }
  if instance.on_runner().is_none() && cfg!(target_os = "macos") {
    ExecutorOs::Macos
  } else {
    ExecutorOs::Linux
  }
}

/// Effective `host_fs` configuration and target native executor instance for
/// `run`.
///
/// - When `profile.host_fs` is explicitly disabled (`host_fs: false` or
///   `enabled: false`), returns `None`.
/// - When `profile.host_fs` is omitted, defaults to enabled for the run's
///   default native executor (or sole native executor when `executors.len() == 1`).
/// - When `profile.host_fs` is enabled with `from` omitted, resolves the same
///   default/sole native executor.
struct Effective<'a> {
  host_fs: Cow<'a, HostFs>,
  exec_name: String,
  instance: Arc<Instance>,
}

fn default_native_executor_name(run: &Run) -> Option<String> {
  if let Some(name) = &run.profile.default_executor {
    let is_native = run.profile.executors.get(name).is_some_and(|e| e.driver == ExecutorDriver::Native);
    return is_native.then(|| name.clone());
  }
  if run.profile.executors.len() == 1 {
    let (name, exec) = run.profile.executors.iter().next()?;
    return (exec.driver == ExecutorDriver::Native).then(|| name.clone());
  }
  None
}

/// True when this daemon host can automatically mount `host_fs` for a
/// `linux-container` actor. Container actors mount FUSE on the daemon host
/// rather than inside a VM guest, so auto-default requires Linux with
/// `/dev/fuse`.
fn linux_container_auto_host_fs_supported() -> bool {
  #[cfg(target_os = "linux")]
  {
    std::path::Path::new("/dev/fuse").exists()
  }
  #[cfg(not(target_os = "linux"))]
  {
    false
  }
}

fn resolve(run: &Run) -> Option<Effective<'_>> {
  let host_fs = match &run.profile.host_fs {
    Some(h) if !h.enabled => return None,
    Some(h) => Cow::Borrowed(h),
    None => {
      if run.profile.actor.driver == ActorDriver::LinuxContainer && !linux_container_auto_host_fs_supported() {
        return None;
      }
      Cow::Owned(HostFs::default())
    }
  };
  let exec_name = match host_fs.executor_name() {
    Some(name) => name.to_string(),
    None => default_native_executor_name(run)?,
  };
  let instance = run.executor(&exec_name)?;
  Some(Effective {
    host_fs,
    exec_name,
    instance,
  })
}

fn effective_read_only(host_fs: &HostFs, instance: &Instance) -> Vec<String> {
  let mut out = expand_list(instance, &host_fs.read_only);
  if host_fs.roots.is_empty() && detect_os(instance) == ExecutorOs::Macos {
    for &ro in MACOS_DEFAULT_READ_ONLY {
      if !out.iter().any(|existing| trim_root(existing) == ro) {
        out.push(ro.to_string());
      }
    }
  }
  out
}

fn trim_root(path: &str) -> String {
  let trimmed = path.trim().trim_end_matches('/');
  if trimmed.is_empty() {
    "/".to_string()
  } else {
    trimmed.to_string()
  }
}

fn expand_list(instance: &Instance, items: &[String]) -> Vec<String> {
  items.iter().map(|p| instance.expand_home(p)).collect()
}

fn root_is_read_only(root: &str, read_only: &[String]) -> bool {
  let root = trim_root(root);
  read_only.iter().any(|rule| {
    let rule = trim_root(rule);
    rule == root || root.starts_with(&format!("{rule}/"))
  })
}

fn explicit_mount_targets(run: &Run) -> HashSet<String> {
  let mut targets = HashSet::new();
  for (name, mapping) in &run.profile.files.mappings {
    if !crate::files::selected(run, name) || mapping.mode != FileMode::Mount {
      continue;
    }
    if let FileSide::Actor(target) = &mapping.to {
      targets.insert(trim_root(target));
    }
  }
  targets
}

/// Builds the identity-path `HostMount`s for `run` (active by default for
/// native executors unless opted out with `host_fs: false`).
///
/// Explicit `files:` mounts targeting the same path take precedence and are
/// never overwritten. Every `host_fs` mount sets `lazy = true` so broad
/// executor trees (such as `/Users` or `/Applications`) skip eager
/// `PrefetchTree` warming on boot.
pub(crate) fn mounts(run: &Run) -> Vec<HostMount> {
  let Some(eff) = resolve(run) else {
    return Vec::new();
  };
  let host_fs = eff.host_fs.as_ref();
  let exec_name = eff.exec_name.as_str();
  let instance = &eff.instance;
  let actor_home = trim_root(&run.profile.user.home());
  let explicit = explicit_mount_targets(run);
  let read_only = effective_read_only(host_fs, instance);
  let mut seen: HashSet<String> = HashSet::new();
  let mut out = Vec::new();

  let mut push_mount = |target: String, source: String, hybrid_tmp: bool| {
    let target = trim_root(&target);
    let source = trim_root(&source);
    if target == actor_home || is_protected_actor_root(&target) {
      return;
    }
    if explicit.contains(&target) || !seen.insert(target.clone()) {
      return;
    }
    let writable = host_fs.writable && !root_is_read_only(&source, &read_only);
    out.push(HostMount {
      target,
      executor: exec_name.to_string(),
      source,
      writable,
      sftp_command: instance.handle.sftp.clone(),
      lazy: true,
      hybrid_tmp,
    });
  };

  if !host_fs.roots.is_empty() {
    for raw in &host_fs.roots {
      let root = trim_root(&instance.expand_home(raw));
      let hybrid_tmp = root == "/tmp" && host_fs.tmp == HostFsTmpMode::Hybrid;
      push_mount(root.clone(), root, hybrid_tmp);
    }
  } else {
    match detect_os(instance) {
      ExecutorOs::Macos => {
        for &root in MACOS_AUTO_ROOTS {
          push_mount(root.to_string(), root.to_string(), false);
        }
        // macOS `TMPDIR` resolves through `/var/folders` -> `/private/var/folders`,
        // whereas Linux `/var` is a real directory. Project `/var/folders` as well
        // so tools using `TMPDIR` see the same files in the actor.
        push_mount("/var/folders".into(), "/private/var/folders".into(), false);
        match host_fs.tmp {
          HostFsTmpMode::Hybrid => {
            push_mount("/private/tmp".into(), "/private/tmp".into(), false);
            push_mount("/tmp".into(), "/private/tmp".into(), true);
          }
          HostFsTmpMode::PrivateTmp => {
            push_mount("/private/tmp".into(), "/private/tmp".into(), false);
          }
          HostFsTmpMode::Actor => {}
        }
      }
      ExecutorOs::Linux => {
        if !instance.home.is_empty() {
          let home = trim_root(&instance.home);
          if home != actor_home && !is_protected_actor_root(&home) {
            push_mount(home.clone(), home, false);
          }
        }
        for &root in LINUX_AUTO_ROOTS {
          push_mount(root.to_string(), root.to_string(), false);
        }
        if host_fs.tmp == HostFsTmpMode::Hybrid {
          push_mount("/tmp".into(), "/tmp".into(), true);
        }
      }
    }
  }

  out
}

/// Real executor workspace path to use as the actor's `cwd` when
/// `host_fs.cwd == identity` and the run's workspace comes from the projected
/// executor.
pub(crate) fn identity_cwd(run: &Run) -> Option<String> {
  let eff = resolve(run)?;
  if eff.host_fs.cwd != HostFsCwdMode::Identity {
    return None;
  }
  let from = run
    .profile
    .actor
    .workspace
    .as_ref()
    .and_then(|w| w.from.as_ref())
    .or_else(|| run.profile.files.mappings.get(needy_config::profile::WORKSPACE).map(|m| &m.from))?;
  let FileSide::Executor { name, path } = from else {
    return None;
  };
  if name != &eff.exec_name {
    return None;
  }
  let expanded = trim_root(&eff.instance.expand_home(path));
  (expanded.starts_with('/') && covers_path(run, &eff.exec_name, &expanded)).then_some(expanded)
}

/// Returns `(exclude, read_only)` patterns to inject into `mount` when `mount`
/// belongs to `run`'s effective `host_fs`. Explicit `files:` mounts (such as an
/// isolated `actor:/home/agent/.claude/` config mount) are unaffected.
pub(crate) fn mount_policy(run: &Run, mount: &FsMount) -> Option<(Vec<String>, Vec<String>)> {
  let eff = resolve(run)?;
  if mount.executor != eff.exec_name {
    return None;
  }
  let target = trim_root(&mount.target);
  if explicit_mount_targets(run).contains(&target) {
    return None;
  }
  let source = trim_root(&mount.source);
  let projected = mounts(run);
  if !projected.iter().any(|m| m.target == target || m.source == source) {
    return None;
  }
  let excludes = expand_list(&eff.instance, &eff.host_fs.effective_excludes());
  let read_only = effective_read_only(&eff.host_fs, &eff.instance);
  Some((excludes, read_only))
}

/// True when `path` lies inside one of `run`'s `host_fs` projected roots on
/// `executor` (meaning it is already an identity-mapped path on `executor`).
pub(crate) fn covers_path(run: &Run, executor: &str, path: &str) -> bool {
  let Some(eff) = resolve(run) else {
    return false;
  };
  if eff.exec_name != executor {
    return false;
  }
  let path = trim_root(path);
  mounts(run).iter().any(|m| path == m.target || path.starts_with(&format!("{}/", m.target.trim_end_matches('/'))))
}

/// Helper kept for tests and diagnostics inspecting the effective `HostFs`
/// rules for a given executor home directory.
#[cfg(test)]
pub(crate) fn expand_excludes_for_home(host_fs: &needy_config::profile::HostFs, home: &str) -> Vec<String> {
  host_fs.effective_excludes().into_iter().map(|p| needy_core_executor::driver::expand_home(&p, home)).collect()
}

#[cfg(test)]
mod tests {
  use needy_config::profile::HostFs;

  use super::*;

  #[test]
  fn default_preset_expands_agent_and_security_excludes_against_executor_home() {
    let host_fs: HostFs = serde_yaml::from_str("from: executor:local\nexclude:\n  - ~/Private\n").unwrap();
    let expanded = expand_excludes_for_home(&host_fs, "/Users/alice");
    assert!(expanded.contains(&"/Users/alice/.ssh".to_string()));
    assert!(expanded.contains(&"/Users/alice/Library/Keychains".to_string()));
    assert!(expanded.contains(&"/Users/alice/.claude".to_string()));
    assert!(expanded.contains(&"/Users/alice/.claude.json".to_string()));
    assert!(expanded.contains(&"/Users/alice/Private".to_string()));
  }
}
