//! The process host: runs processes on this machine and keeps them
//! independent of clients, backed by `boxide-exec`.
//!
//! A process belongs to the [`Host`], not to the stream that started it.
//! Output is fanned out to attached clients and kept in a bounded replay
//! buffer ([`Proc`]), so a client may disconnect and attach again. A finished
//! process stays listed for the host's retention period, then expires.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use boxide_exec::{BlockedKind, Error, FALLBACK_TERM, Input, ProgramState, ProgramStatus, RETENTION, Spec, Subscriber, TermFallback};
use bytes::Bytes;
pub use needy_common::process::Exit;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Capacity {
  pub key: String,
  pub max_procs: u32,
  pub on_full: needy_config::profile::OnFull,
}

impl From<Capacity> for boxide_exec::Capacity {
  fn from(capacity: Capacity) -> Self {
    Self {
      key: capacity.key,
      max_procs: capacity.max_procs,
      on_full: match capacity.on_full {
        needy_config::profile::OnFull::Wait => boxide_exec::OnFull::Wait,
        needy_config::profile::OnFull::Reject => boxide_exec::OnFull::Reject,
      },
    }
  }
}

#[derive(Debug, Clone)]
pub enum Output {
  Stdout(Bytes),
  Stderr(Bytes),
  Exit(Exit),
}

fn convert_exit(exit: boxide_exec::Exit) -> Exit {
  Exit {
    code: exit.code,
    signal: exit.signal,
  }
}

fn convert_output(output: boxide_exec::Output) -> Output {
  match output {
    boxide_exec::Output::Stdout(bytes) => Output::Stdout(bytes),
    boxide_exec::Output::Stderr(bytes) => Output::Stderr(bytes),
    boxide_exec::Output::Exit(exit) => Output::Exit(convert_exit(exit)),
    other => unreachable!("unexpected boxide_exec::Output variant: {other:?}"),
  }
}

/// A managed process owned by a [`Host`].
pub struct Proc {
  pub id: String,
  pub argv: Vec<String>,
  pub pid: i64,
  pub tty: bool,
  pub started_at_ms: i64,
  pub run_id: String,
  /// The terminal type the executor set instead of the client's.
  pub term_fallback: Option<TermFallback>,
  inner: Arc<boxide_exec::Proc>,
}

impl Proc {
  fn wrap(inner: Arc<boxide_exec::Proc>) -> Arc<Self> {
    Arc::new(Self {
      id: inner.id().to_owned(),
      argv: inner.argv().to_vec(),
      pid: inner.pid(),
      tty: inner.tty(),
      started_at_ms: inner.started_at_ms(),
      run_id: inner.run_id().to_owned(),
      term_fallback: inner.term_fallback().cloned(),
      inner,
    })
  }

  /// Current program-supplied window title, available without a subscription.
  pub fn title(&self) -> Option<String> {
    self.inner.title()
  }

  pub fn last_activity_ms(&self) -> i64 {
    self.inner.last_activity_ms()
  }

  /// Active OSC 7501 program status records in recency order (oldest to newest).
  pub fn program_status(&self) -> Vec<ProgramStatus> {
    self.inner.program_status()
  }

  /// Sends stdin, end of input or a resize to the process without blocking,
  /// or delivers a signal to its process group immediately.
  pub fn send(&self, input: Input) {
    self.inner.send(input);
  }

  pub fn exit(&self) -> Option<Exit> {
    self.inner.exit().map(convert_exit)
  }

  pub async fn wait(&self) -> Exit {
    match self.inner.wait().await {
      Ok(exit) => convert_exit(exit),
      Err(_) => Exit {
        code: None,
        signal: "SIGKILL".into(),
      },
    }
  }

  pub fn subscribe(&self, replay: bool, subscriber: Subscriber) -> Subscription {
    let sub = self.inner.subscribe(replay, subscriber);
    let past = sub.past.into_iter().map(convert_output).collect();
    let behind = Arc::new(AtomicBool::new(false));
    Subscription {
      past,
      live: Live {
        inner: sub.live,
        behind: behind.clone(),
      },
      behind,
    }
  }

  pub fn join(self: &Arc<Self>, window: Option<(u16, u16)>, read_only: bool) -> Client {
    Client {
      inner: self.inner.join(window, read_only),
    }
  }
}

/// One client of a process: its input goes through [`Client::send`], which
/// arbitrates the window size. Dropping it leaves the process to the other
/// clients.
pub struct Client {
  inner: boxide_exec::Client,
}

impl Client {
  pub async fn send(&self, input: Input) {
    // `ProcessEnded` means the process already exited; late client input has nowhere to go.
    let _ = self.inner.send(input).await;
  }
}

/// A subscriber's output: what happened before it subscribed, then what
/// happens after. The two never overlap.
pub struct Subscription {
  pub past: Vec<Output>,
  pub live: Live,
  behind: Arc<AtomicBool>,
}

impl Subscription {
  /// Whether `live` ended because this viewer could not keep up.
  pub fn fell_behind(&self) -> bool {
    self.behind.load(Ordering::SeqCst)
  }
}

/// A subscriber's live output.
pub struct Live {
  inner: boxide_exec::Live,
  behind: Arc<AtomicBool>,
}

impl Live {
  pub async fn recv(&mut self) -> Option<Output> {
    match self.inner.recv().await {
      Ok(output) => Some(convert_output(output)),
      Err(boxide_exec::RecvError::FellBehind) => {
        self.behind.store(true, Ordering::SeqCst);
        None
      }
      Err(_) => None,
    }
  }

  pub fn try_recv(&mut self) -> Result<Output, tokio::sync::mpsc::error::TryRecvError> {
    match self.inner.try_recv() {
      Ok(output) => Ok(convert_output(output)),
      Err(boxide_exec::TryRecvError::Empty) => Err(tokio::sync::mpsc::error::TryRecvError::Empty),
      Err(boxide_exec::TryRecvError::FellBehind) => {
        self.behind.store(true, Ordering::SeqCst);
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
      }
      Err(_) => Err(tokio::sync::mpsc::error::TryRecvError::Disconnected),
    }
  }
}

/// The process table of one machine. Clones share the table.
#[derive(Clone)]
pub struct Host {
  inner: Arc<Inner>,
}

struct Inner {
  host: boxide_exec::Host,
  procs: Mutex<HashMap<String, Arc<Proc>>>,
  /// Every stream task owned by this host.
  tasks: TaskTracker,
  cancel: CancellationToken,
}

impl Default for Host {
  fn default() -> Self {
    Self::new(RETENTION)
  }
}

impl Host {
  /// A host whose finished processes expire after `retention`.
  pub fn new(retention: Duration) -> Self {
    Self {
      inner: Arc::new(Inner {
        host: boxide_exec::Host::new(retention),
        procs: Mutex::new(HashMap::new()),
        tasks: TaskTracker::new(),
        cancel: CancellationToken::new(),
      }),
    }
  }

  pub fn get(&self, id: &str) -> Option<Arc<Proc>> {
    let _ = self.inner.host.get(id)?;
    self.table().get(id).cloned()
  }

  /// Running processes and those that finished within the retention period,
  /// oldest first.
  pub fn list(&self) -> Vec<Arc<Proc>> {
    let live = self.inner.host.list();
    let table = self.table();
    live.into_iter().filter_map(|p| table.get(p.id()).cloned()).collect()
  }

  pub(crate) async fn spawn_with_capacity(&self, spec: Spec, capacity: Option<Capacity>) -> Result<Arc<Proc>, Error> {
    let inner = self.inner.host.spawn_with_capacity(spec, capacity.map(Into::into)).await?;
    Ok(self.register(inner))
  }

  /// Starts a process. Its tasks belong to the host, not to the caller.
  pub fn spawn(&self, spec: Spec) -> Result<Arc<Proc>, Error> {
    let inner = self.inner.host.spawn(spec)?;
    Ok(self.register(inner))
  }

  /// Seals an invocation against late starts and returns its running
  /// processes under the same admission lock as spawn.
  pub fn end_run(&self, run: &str) -> Vec<Arc<Proc>> {
    let running = self.inner.host.end_run(run);
    let table = self.table();
    running.into_iter().filter_map(|p| table.get(p.id()).cloned()).collect()
  }

  /// Kills every running process and waits for the host's tasks to end.
  pub async fn shutdown(&self) {
    self.inner.cancel.cancel();
    self.inner.host.shutdown().await;
    self.inner.tasks.close();
    self.inner.tasks.wait().await;
  }

  /// The tracker and token stream tasks of this host's processes run under.
  pub(crate) fn tasks(&self) -> (&TaskTracker, &CancellationToken) {
    (&self.inner.tasks, &self.inner.cancel)
  }

  fn register(&self, inner: Arc<boxide_exec::Proc>) -> Arc<Proc> {
    let proc = Proc::wrap(inner);
    self.table().insert(proc.id.clone(), proc.clone());
    proc
  }

  fn table(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Proc>>> {
    let mut procs = self.inner.procs.lock().unwrap_or_else(|e| e.into_inner());
    procs.retain(|id, _| self.inner.host.get(id).is_some());
    procs
  }
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
