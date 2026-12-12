//! Bounded optional work concurrent with an independent actor entry program.

#[cfg(any(target_os = "linux", test))]
use std::io::Read;
#[cfg(any(target_os = "linux", test))]
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const ENV: &str = "NEEDY_STARTUP_WARMUP";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
  pub metadata_paths: Vec<String>,
  pub max_entries: usize,
  pub query_cache: Option<crate::query_cache::Settings>,
  pub preexecute: bool,
  pub budget_ms: u64,
  pub window_ms: u64,
  pub diagnostics: bool,
}

impl Default for Options {
  fn default() -> Self {
    Self {
      metadata_paths: vec![],
      max_entries: 64,
      query_cache: None,
      preexecute: false,
      budget_ms: 1500,
      window_ms: 10000,
      diagnostics: false,
    }
  }
}

impl Options {
  pub fn enabled(&self) -> bool {
    !self.metadata_paths.is_empty() || self.query_cache.is_some()
  }
  pub fn valid(&self) -> bool {
    (1..=256).contains(&self.max_entries)
      && (1..=5000).contains(&self.budget_ms)
      && (self.budget_ms..=60000).contains(&self.window_ms)
      && self.metadata_paths.len() <= 32
      && self.metadata_paths.iter().all(|p| !p.is_empty() && p.len() <= 4096)
      && self.query_cache.as_ref().is_none_or(|s| s.valid())
      && (!self.preexecute || self.query_cache.is_some())
  }
}

/// Read only explicitly named paths and their immediate children. Never crawl
/// an entire project or follow a symlink. Existing FUSE watch/cache rules apply.
#[cfg(any(target_os = "linux", test))]
fn warm_metadata(options: &Options, cwd: &Path) -> usize {
  let mut pending: std::collections::VecDeque<_> = options.metadata_paths.iter().map(|p| cwd.join(p)).collect();
  let mut visited = 0;
  while visited < options.max_entries {
    let Some(path) = pending.pop_front() else {
      break;
    };
    visited += 1;
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
      if meta.is_file() && meta.len() <= 32768 {
        if let Ok(file) = std::fs::File::open(path) {
          let _ = file.take(32768).read_to_end(&mut Vec::new());
        }
      } else if meta.is_dir()
        && options.metadata_paths.iter().any(|p| cwd.join(p) == path)
        && let Ok(entries) = std::fs::read_dir(path)
      {
        pending.extend(entries.take(options.max_entries - visited).flatten().map(|entry| entry.path()));
      }
    }
  }
  visited
}

/// Prepare a private namespace and start a detached worker before exec. Called
/// only in init's single-threaded user wrapper, after dropping privileges.
#[cfg(target_os = "linux")]
pub(crate) fn launch() -> anyhow::Result<()> {
  use std::os::unix::process::CommandExt;
  let Ok(raw) = std::env::var(ENV) else {
    return Ok(());
  };
  let options: Options = serde_json::from_str(&raw)?;
  anyhow::ensure!(options.valid(), "invalid startup warmup configuration");
  if !options.enabled() {
    return Ok(());
  }
  let directory = tempfile::Builder::new().prefix("query-cache-").tempdir_in("/run/needy/tmp")?;
  let path = directory.path();
  std::fs::write(path.join("options.json"), &raw)?;
  std::fs::write(path.join("expires-at"), (crate::query_cache::now_ms() + options.window_ms).to_string())?;
  // SAFETY: init --as-user has not created threads, and immediately execs.
  unsafe {
    std::env::remove_var(ENV);
    std::env::set_var("NEEDY_QUERY_CACHE_DIR", path);
    if let Some(settings) = &options.query_cache {
      std::env::set_var("NEEDY_QUERY_CACHE", serde_json::to_string(settings)?);
    }
    if options.diagnostics {
      let log = Path::new("/run/needy/tmp").join(format!("needy-startup-{}.jsonl", path.file_name().unwrap().to_string_lossy()));
      std::env::set_var("NEEDY_QUERY_CACHE_LOG", log);
    }
  }
  let worker = std::process::Command::new(crate::contract::GUEST)
    .args(["init", "--startup-worker"])
    .arg(path)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .process_group(0)
    .spawn();
  if worker.is_ok() {
    let _ = directory.keep();
  }
  // A warmup process is an optimization. Spawn failure must not prevent entry.
  Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn worker(path: &Path, metadata_only: bool) -> anyhow::Result<()> {
  use std::os::unix::fs::MetadataExt;
  use std::os::unix::process::CommandExt;
  use std::time::{Duration, Instant};
  // Only init's private namespace may be cleaned up. Reject arbitrary argv
  // paths before reading their configuration or deleting anything.
  anyhow::ensure!(
    path.parent() == Some(Path::new("/run/needy/tmp"))
      && path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with("query-cache-") && name.len() > 12),
    "invalid startup namespace"
  );
  let metadata = std::fs::symlink_metadata(path)?;
  anyhow::ensure!(metadata.is_dir() && metadata.uid() == nix::unistd::Uid::effective().as_raw(), "invalid startup namespace owner");
  let options: Options = serde_json::from_slice(&std::fs::read(path.join("options.json"))?)?;
  anyhow::ensure!(options.valid(), "invalid startup warmup configuration");
  let started = Instant::now();
  if metadata_only {
    let _ = warm_metadata(&options, &std::env::current_dir()?);
    crate::query_cache::diagnostic("metadata_completed", started.elapsed());
    return Ok(());
  }
  let mut queue = std::collections::VecDeque::new();
  if !options.metadata_paths.is_empty() {
    queue.push_back((
      false,
      vec![
        crate::contract::GUEST.into(),
        "init".into(),
        "--metadata-worker".into(),
        path.to_string_lossy().into_owned(),
      ],
    ));
  }
  if options.preexecute
    && let Some(settings) = &options.query_cache
  {
    queue.extend(settings.queries.iter().cloned().map(|argv| (true, argv)));
  }
  let mut children: Vec<std::process::Child> = Vec::new();
  while started.elapsed() < Duration::from_millis(options.budget_ms) {
    while children.len() < 4
      && let Some((query, argv)) = queue.pop_front()
    {
      let mut command = if query {
        let remaining = Duration::from_millis(options.budget_ms).saturating_sub(started.elapsed()).as_millis() as u64;
        if remaining <= 250 {
          continue;
        }
        // A needy caller bypasses binfmt capture to prevent recursive routing.
        // Enter the existing proxy explicitly, so policy/placement/cache all run.
        let mut command = std::process::Command::new(crate::contract::GUEST);
        command.args(["init", "--preexecute-query"]).args(&argv);
        command.env("NEEDY_QUERY_PREEXEC_DEADLINE_MS", (crate::query_cache::now_ms() + remaining - 250).to_string());
        command
      } else {
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        command
      };
      if let Ok(child) = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
      {
        children.push(child);
      }
    }
    children.retain_mut(|child| child.try_wait().ok().flatten().is_none());
    if children.is_empty() && queue.is_empty() {
      break;
    }
    std::thread::sleep(Duration::from_millis(5));
  }
  for mut child in children {
    // Each worker child has its own process group, separate from the entry.
    let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(child.id() as i32), nix::sys::signal::Signal::SIGKILL);
    let _ = child.try_wait();
  }
  crate::query_cache::diagnostic("warmup_finished", started.elapsed());
  std::thread::sleep(Duration::from_millis(options.window_ms).saturating_sub(started.elapsed()));
  let _ = std::fs::remove_dir_all(path);
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn metadata_warming_is_bounded_and_does_not_follow_links() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("metadata")).unwrap();
    for i in 0..10 {
      std::fs::write(dir.path().join("metadata").join(i.to_string()), b"value").unwrap();
    }
    std::os::unix::fs::symlink(dir.path(), dir.path().join("metadata/loop")).unwrap();
    let mut options = Options {
      metadata_paths: vec!["metadata".into()],
      max_entries: 4,
      ..Default::default()
    };
    assert_eq!(warm_metadata(&options, dir.path()), 4);
    options.metadata_paths = vec!["metadata/loop".into()];
    assert_eq!(warm_metadata(&options, dir.path()), 1);
  }

  #[test]
  fn defaults_do_nothing_and_invalid_work_budgets_are_rejected() {
    let mut options = Options::default();
    assert!(!options.enabled());
    assert!(options.valid());
    options.window_ms = 60001;
    assert!(!options.valid());
  }
}
