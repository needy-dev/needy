//! Opt-in identity-path projection of an executor's filesystem into an actor
//! (`profile.host_fs`).
//!
//! Projects non-OS executor roots at identical paths inside the actor (while
//! keeping Linux actor system directories and the actor's own `$HOME` intact),
//! derives the real executor workspace path as `cwd` when `cwd: identity`, and
//! injects daemon-enforced `exclude` / `read_only` rules into `FsMount`.

use std::collections::HashSet;

use needy_api_client::proto::v1::FsMount;
use needy_config::profile::{FileMode, HostFsCwdMode, HostFsHomeMode, HostFsTmpMode, Side as FileSide, is_protected_actor_root};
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

/// Builds the identity-path `HostMount`s declared by `run.profile.host_fs`.
///
/// Explicit `files:` mounts targeting the same path take precedence and are
/// never overwritten. Every `host_fs` mount sets `lazy = true` so broad
/// executor trees (such as `/Users` or `/Applications`) skip eager
/// `PrefetchTree` warming on boot.
pub(crate) fn mounts(run: &Run) -> Vec<HostMount> {
  let Some(host_fs) = &run.profile.host_fs else {
    return Vec::new();
  };
  let exec_name = host_fs.executor_name();
  let Some(instance) = run.executor(exec_name) else {
    return Vec::new();
  };
  let actor_home = trim_root(&run.profile.user.home());
  let explicit = explicit_mount_targets(run);
  let read_only = expand_list(&instance, &host_fs.read_only);
  let mut seen: HashSet<String> = HashSet::new();
  let mut out = Vec::new();

  let mut push_mount = |target: String, source: String, hybrid_tmp: bool| {
    let target = trim_root(&target);
    let source = trim_root(&source);
    let inherited_home = host_fs.home == HostFsHomeMode::Inherit && target == actor_home;
    if (target == actor_home || is_protected_actor_root(&target)) && !inherited_home {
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
    match detect_os(&instance) {
      ExecutorOs::Macos => {
        for &root in MACOS_AUTO_ROOTS {
          push_mount(root.to_string(), root.to_string(), false);
        }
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

  if host_fs.home == HostFsHomeMode::Inherit && !instance.home.is_empty() {
    push_mount(actor_home.clone(), instance.home.clone(), false);
  }

  out
}

/// Real executor workspace path to use as the actor's `cwd` when
/// `host_fs.cwd == identity` and the run's workspace comes from the projected
/// executor.
pub(crate) fn identity_cwd(run: &Run) -> Option<String> {
  let host_fs = run.profile.host_fs.as_ref()?;
  if host_fs.cwd != HostFsCwdMode::Identity {
    return None;
  }
  let exec_name = host_fs.executor_name();
  let instance = run.executor(exec_name)?;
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
  if name != exec_name {
    return None;
  }
  let expanded = trim_root(&instance.expand_home(path));
  (expanded.starts_with('/') && covers_path(run, exec_name, &expanded)).then_some(expanded)
}

/// Returns `(exclude, read_only)` patterns to inject into `mount` when `mount`
/// belongs to `run.profile.host_fs`. Explicit `files:` mounts (such as an
/// isolated `actor:/home/agent/.claude/` config mount) are unaffected.
pub(crate) fn mount_policy(daemon: &crate::Daemon, run: &Run, mount: &FsMount) -> Option<(bool, Vec<String>, Vec<String>)> {
  let host_fs = run.profile.host_fs.as_ref()?;
  if mount.executor != host_fs.executor_name() {
    return None;
  }
  let target = trim_root(&mount.target);
  let instance = run.executor(host_fs.executor_name())?;
  let workspace = run.profile.actor.workspace.as_ref().is_some_and(|workspace| {
    workspace.path == target
      && matches!(
        &workspace.from,
        Some(FileSide::Executor { name, path }) if name == &mount.executor && instance.expand_home(path) == mount.source
      )
  });
  if explicit_mount_targets(run).contains(&target) && !workspace {
    return None;
  }
  let source = trim_root(&mount.source);
  let projected = mounts(run);
  if !workspace && !projected.iter().any(|m| m.target == target && m.source == source) {
    return None;
  }
  let mut excludes = expand_list(&instance, &host_fs.effective_excludes());
  if instance.handle.driver == "native" || instance.on_runner().is_some_and(|name| daemon.is_local(name)) {
    // A broad inherited home can contain the control host's FUSE mount
    // points. Hiding that implementation directory prevents a tree walk
    // from entering its own mount recursively (see Run::run_mounts_dir).
    excludes.push(daemon.config.runtime_dir.join("mounts").display().to_string());
  }
  let read_only = expand_list(&instance, &host_fs.read_only);
  Some((host_fs.writable, excludes, read_only))
}

/// True when `path` lies inside one of `run`'s `host_fs` projected roots on
/// `executor` (meaning it is already an identity-mapped path on `executor`).
pub(crate) fn covers_path(run: &Run, executor: &str, path: &str) -> bool {
  let Some(host_fs) = &run.profile.host_fs else {
    return false;
  };
  if host_fs.executor_name() != executor {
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
