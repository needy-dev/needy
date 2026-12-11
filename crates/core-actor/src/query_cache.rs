//! Opt-in bounded results for explicitly declared read-only routed queries.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Configuration is explicit: callers declare which exact argv are read-only.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
  pub ttl_ms: u64,
  pub max_output_bytes: usize,
  pub queries: Vec<Vec<String>>,
}

impl Settings {
  pub fn valid(&self) -> bool {
    (1..=5000).contains(&self.ttl_ms)
      && (1..=65536).contains(&self.max_output_bytes)
      && self.queries.len() <= 32
      && self.queries.iter().all(|q| !q.is_empty() && q.len() <= 128 && q.iter().map(String::len).sum::<usize>() <= 16384)
  }

  pub fn matches(&self, argv: &[String]) -> bool {
    self.valid() && self.queries.iter().any(|query| query == argv)
  }
}

/// Hash the effective request after policy, including stable environment order.
pub fn key(start: &needy_api_proto::v1::ExecStart) -> String {
  let env: BTreeMap<_, _> = start.env.iter().collect();
  let bytes = serde_json::to_vec(&(&start.argv, &start.cwd, env, start.clear_env, &start.executor, start.search_path_if_missing)).unwrap();
  format!("{:x}", Sha256::digest(bytes))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Chunk {
  Stdout(Vec<u8>),
  Stderr(Vec<u8>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
  pub chunks: Vec<Chunk>,
  pub code: i32,
  created_ms: u64,
  generation: String,
}

impl Record {
  pub fn new(chunks: Vec<Chunk>, code: i32) -> Self {
    Self {
      chunks,
      code,
      created_ms: now_ms(),
      generation: String::new(),
    }
  }

  fn size(&self) -> usize {
    self
      .chunks
      .iter()
      .map(|chunk| match chunk {
        Chunk::Stdout(b) | Chunk::Stderr(b) => b.len(),
      })
      .sum()
  }
}

pub(crate) fn now_ms() -> u64 {
  SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub struct Cache {
  directory: PathBuf,
  settings: Settings,
}

impl Cache {
  pub fn new(directory: &Path, settings: Settings) -> Self {
    Self {
      directory: directory.into(),
      settings,
    }
  }

  /// One nonblocking attempt. The async caller may briefly wait and try again.
  pub fn acquire(&self, key: &str) -> std::io::Result<Lease<'_>> {
    let expires = std::fs::read_to_string(self.directory.join("expires-at")).ok().and_then(|v| v.parse::<u64>().ok());
    if expires.is_none_or(|expires| expires <= now_ms()) {
      return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "startup cache window ended"));
    }
    if !self.settings.valid() || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
      return Err(std::io::Error::other("invalid query cache settings/key"));
    }
    // A startup worker creates and owns this private directory. Never recreate
    // it here: deletion is the hard end of the launch's cache window.
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(self.directory.join(format!("{key}.lock")))?;
    lock.try_lock().map_err(|e| std::io::Error::new(std::io::ErrorKind::WouldBlock, e))?;
    let generation = self.generation();
    let path = self.directory.join(format!("{key}.json"));
    let hit = File::open(&path).ok().and_then(|file| {
      let mut bytes = Vec::new();
      // JSON byte arrays expand binary output by at most four characters/byte.
      file.take((self.settings.max_output_bytes * 6 + 8192) as u64).read_to_end(&mut bytes).ok()?;
      let record: Record = serde_json::from_slice(&bytes).ok()?;
      let age = now_ms().checked_sub(record.created_ms)?;
      (age < self.settings.ttl_ms && record.generation == generation && record.size() <= self.settings.max_output_bytes).then_some(record)
    });
    Ok(Lease {
      cache: self,
      _lock: lock,
      generation,
      path,
      hit,
    })
  }

  fn generation(&self) -> String {
    std::fs::read_to_string(self.directory.join("generation")).unwrap_or_default()
  }

  pub fn invalidate(&self) -> std::io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
    write!(file, "{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos())?;
    file.persist(self.directory.join("generation")).map_err(|e| e.error)?;
    Ok(())
  }
}

pub struct Lease<'a> {
  cache: &'a Cache,
  _lock: File,
  generation: String,
  path: PathBuf,
  hit: Option<Record>,
}

impl Lease<'_> {
  pub fn hit(&self) -> Option<&Record> {
    self.hit.as_ref()
  }

  pub fn store(&self, record: &Record) -> std::io::Result<()> {
    if record.size() > self.cache.settings.max_output_bytes
      || !(0..=255).contains(&record.code)
      || self.cache.generation() != self.generation
    {
      return Ok(());
    }
    // Bound the per-launch number of environment-dependent entries too.
    if std::fs::read_dir(&self.cache.directory)?.take(257).count() > 256 {
      return Ok(());
    }
    let mut record = record.clone();
    record.generation = self.generation.clone();
    let mut file = tempfile::NamedTempFile::new_in(&self.cache.directory)?;
    serde_json::to_writer(&mut file, &record)?;
    file.persist(&self.path).map_err(|e| e.error)?;
    Ok(())
  }
}

/// Observe bounded output without changing the normal process relay.
#[derive(Default)]
pub struct Capture {
  pub chunks: Vec<Chunk>,
  bytes: usize,
  complete: Option<i32>,
  rejected: bool,
}

impl Capture {
  pub fn observe(&mut self, event: &needy_api_client::exec::Event, limit: usize) {
    use needy_api_client::exec::Event;
    match event {
      Event::Stdout(b) | Event::Stderr(b) => {
        self.bytes = self.bytes.saturating_add(b.len());
        // Also bound empty/tiny event overhead.
        if self.bytes > limit || self.chunks.len() >= 1024 {
          self.rejected = true;
          self.chunks.clear();
        } else if !self.rejected && !b.is_empty() {
          self.chunks.push(if matches!(event, Event::Stdout(_)) {
            Chunk::Stdout(b.clone())
          } else {
            Chunk::Stderr(b.clone())
          });
        }
      }
      Event::Exited(exit) if exit.signal.is_empty() => self.complete = exit.code,
      Event::Trace(_) | Event::Started(_) => {}
      _ => self.rejected = true,
    }
  }

  pub fn finish(&self) -> Option<Record> {
    (!self.rejected).then(|| self.complete.map(|code| Record::new(self.chunks.clone(), code))).flatten()
  }
}

/// Let a bounded query finish normally, or kill its executor process and keep
/// reading briefly for the exit acknowledgement before dropping the stream.
pub async fn with_deadline<F: std::future::Future, K: std::future::Future<Output = ()>>(
  run: F,
  delay: Duration,
  kill: K,
) -> Option<F::Output> {
  tokio::pin!(run);
  match tokio::time::timeout(delay, &mut run).await {
    Ok(output) => Some(output),
    Err(_) => {
      let _ = tokio::time::timeout(Duration::from_millis(100), kill).await;
      tokio::time::timeout(Duration::from_millis(100), &mut run).await.ok()
    }
  }
}

/// Optional append-only diagnostics; never emit into a routed command's output.
pub fn diagnostic(outcome: &str, elapsed: Duration) {
  let Some(path) = std::env::var_os("NEEDY_QUERY_CACHE_LOG") else {
    return;
  };
  use std::os::unix::fs::OpenOptionsExt;
  if let Ok(mut log) = OpenOptions::new().create(true).append(true).mode(0o600).open(path) {
    let _ = writeln!(log, "{}", serde_json::json!({"at_ms": now_ms(), "outcome": outcome, "elapsed_ms": elapsed.as_secs_f64() * 1000.0}));
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::collections::HashMap;

  fn settings() -> Settings {
    Settings {
      ttl_ms: 30,
      max_output_bytes: 32,
      queries: vec![vec!["query".into()]],
    }
  }

  #[test]
  fn preserves_error_output_and_nonzero_status_until_expiration() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("expires-at"), (now_ms() + 60000).to_string()).unwrap();
    let cache = Cache::new(dir.path(), settings());
    let lease = cache.acquire("key").unwrap();
    assert!(lease.hit().is_none());
    lease.store(&Record::new(vec![Chunk::Stderr(b"missing\n".to_vec())], 1)).unwrap();
    drop(lease);
    assert_eq!(cache.acquire("key").unwrap().hit().unwrap().code, 1);
    std::thread::sleep(std::time::Duration::from_millis(45));
    assert!(cache.acquire("key").unwrap().hit().is_none());
  }

  #[test]
  fn writes_invalidate_hits_and_inflight_results() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("expires-at"), (now_ms() + 60000).to_string()).unwrap();
    let cache = Cache::new(dir.path(), settings());
    let lease = cache.acquire("key").unwrap();
    cache.invalidate().unwrap();
    lease.store(&Record::new(vec![], 0)).unwrap();
    drop(lease);
    assert!(cache.acquire("key").unwrap().hit().is_none());
    let lease = cache.acquire("key").unwrap();
    lease.store(&Record::new(vec![], 0)).unwrap();
    drop(lease);
    cache.invalidate().unwrap();
    assert!(cache.acquire("key").unwrap().hit().is_none());
  }

  #[test]
  fn simultaneous_queries_share_one_producer_and_output_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("expires-at"), (now_ms() + 60000).to_string()).unwrap();
    let cache = Cache::new(dir.path(), settings());
    let lease = cache.acquire("key").unwrap();
    assert!(cache.acquire("key").is_err());
    lease.store(&Record::new(vec![Chunk::Stdout(vec![0; 33])], 0)).unwrap();
    drop(lease);
    assert!(cache.acquire("key").unwrap().hit().is_none());
  }

  #[test]
  fn incomplete_signaled_and_oversized_streams_are_not_records() {
    use needy_api_client::exec::Event;
    let mut capture = Capture::default();
    capture.observe(&Event::Stdout(b"partial".to_vec()), 32);
    assert!(capture.finish().is_none());
    capture.observe(
      &Event::Exited(needy_common::process::Exit {
        code: None,
        signal: "TERM".into(),
      }),
      32,
    );
    assert!(capture.finish().is_none());
    let mut capture = Capture::default();
    capture.observe(&Event::Stdout(vec![0; 33]), 32);
    capture.observe(
      &Event::Exited(needy_common::process::Exit {
        code: Some(0),
        signal: String::new(),
      }),
      32,
    );
    assert!(capture.finish().is_none());
  }

  #[test]
  fn a_dead_worker_cannot_extend_the_launch_cache_window() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("expires-at"), (now_ms() + 60000).to_string()).unwrap();
    std::fs::write(dir.path().join("expires-at"), (now_ms() + 10).to_string()).unwrap();
    let cache = Cache::new(
      dir.path(),
      Settings {
        ttl_ms: 5000,
        ..settings()
      },
    );
    let lease = cache.acquire("key").unwrap();
    lease.store(&Record::new(vec![], 0)).unwrap();
    drop(lease);
    std::thread::sleep(Duration::from_millis(20));
    assert!(cache.acquire("key").is_err());
  }

  #[tokio::test]
  async fn timeout_kills_then_waits_for_exit_instead_of_only_dropping_a_stream() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let outcome = with_deadline(async { rx.await.unwrap() }, Duration::from_millis(1), async move {
      let _ = tx.send("killed");
    })
    .await;
    assert_eq!(outcome, Some("killed"));
  }

  #[test]
  fn exact_keys_separate_environment_cwd_target_and_arguments() {
    let start = needy_api_proto::v1::ExecStart {
      argv: vec!["query".into()],
      cwd: "/home/user/project".into(),
      executor: "local".into(),
      ..Default::default()
    };
    let base = key(&start);
    let mut other = start.clone();
    other.env = HashMap::from([("MODE".into(), "two".into())]);
    assert_ne!(base, key(&other));
    other = start.clone();
    other.cwd.push_str("/other");
    assert_ne!(base, key(&other));
    other = start.clone();
    other.executor = "other".into();
    assert_ne!(base, key(&other));
    other = start.clone();
    other.argv.push("write".into());
    assert_ne!(base, key(&other));
    assert!(settings().matches(&start.argv));
    assert!(!settings().matches(&other.argv));
  }
}
