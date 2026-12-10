//! The process host: runs processes on this machine and keeps them
//! independent of clients, backed by `boxide-exec`.
//!
//! A process belongs to the [`Host`], not to the stream that started it.
//! Output is fanned out to attached clients and kept in a bounded replay
//! buffer ([`Proc`]), so a client may disconnect and attach again. A finished
//! process stays listed for the host's retention period, then expires.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use boxide_exec::{Error, FALLBACK_TERM, Input, RETENTION, Spec, Subscriber, TermFallback};
use bytes::Bytes;
pub use needy_common::process::Exit;
use needy_common::time::now_ms;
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

// Source: xterm patch 412 OSC commands:
// https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-412/ctlseqs.txt#L2012
// Reference: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
// TODO(boxide-exec): move window title and last_activity_ms tracking into
// boxide_exec::Proc so needy does not run a per-process metadata viewer.
#[derive(Default)]
struct TitleSink {
  title: Option<String>,
  changed: bool,
}

impl vte::Perform for TitleSink {
  fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
    if matches!(params.first().copied(), Some(b"0" | b"2")) {
      let raw = if params.len() <= 2 {
        params.get(1).copied().unwrap_or_default().to_vec()
      } else {
        params[1..].join(&b';')
      };
      let title: String = String::from_utf8_lossy(&raw).chars().filter(|c| !c.is_control()).take(512).collect();
      self.title = (!title.trim().is_empty()).then_some(title);
      self.changed = true;
    }
  }
}

struct TitleTracker {
  parser: vte::Parser,
  sink: TitleSink,
}

impl TitleTracker {
  fn new() -> Self {
    Self {
      parser: vte::Parser::new(),
      sink: TitleSink::default(),
    }
  }

  fn advance(&mut self, bytes: &[u8]) -> bool {
    self.sink.changed = false;
    self.parser.advance(&mut self.sink, bytes);
    self.sink.changed
  }

  fn title(&self) -> Option<String> {
    self.sink.title.clone()
  }
}

struct ProcMeta {
  last_activity_ms: AtomicI64,
  title: Mutex<Option<String>>,
}

impl ProcMeta {
  fn new(started_at_ms: i64) -> Self {
    Self {
      last_activity_ms: AtomicI64::new(started_at_ms),
      title: Mutex::new(None),
    }
  }

  fn touch(&self) {
    self.last_activity_ms.fetch_max(now_ms(), Ordering::Relaxed);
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
  meta: Arc<ProcMeta>,
}

impl Proc {
  fn wrap(inner: Arc<boxide_exec::Proc>, meta: Arc<ProcMeta>) -> Arc<Self> {
    Arc::new(Self {
      id: inner.id().to_owned(),
      argv: inner.argv().to_vec(),
      pid: inner.pid(),
      tty: inner.tty(),
      started_at_ms: inner.started_at_ms(),
      run_id: inner.run_id().to_owned(),
      term_fallback: inner.term_fallback().cloned(),
      inner,
      meta,
    })
  }

  /// Current program-supplied window title, available without a subscription.
  pub fn title(&self) -> Option<String> {
    self.meta.title.lock().unwrap_or_else(|e| e.into_inner()).clone()
  }

  pub fn last_activity_ms(&self) -> i64 {
    self.meta.last_activity_ms.load(Ordering::Relaxed)
  }

  /// Sends stdin, end of input or a resize to the process without blocking,
  /// or delivers a signal to its process group immediately.
  pub fn send(&self, input: Input) {
    if matches!(input, Input::Stdin(_)) {
      self.meta.touch();
    }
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
      meta: self.meta.clone(),
    }
  }
}

/// One client of a process: its input goes through [`Client::send`], which
/// arbitrates the window size. Dropping it leaves the process to the other
/// clients.
pub struct Client {
  inner: boxide_exec::Client,
  meta: Arc<ProcMeta>,
}

impl Client {
  pub async fn send(&self, input: Input) {
    if matches!(input, Input::Stdin(_)) {
      self.meta.touch();
    }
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
  /// Every stream and metadata task owned by this host.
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
    let meta = Arc::new(ProcMeta::new(inner.started_at_ms()));
    let proc = Proc::wrap(inner.clone(), meta.clone());
    self.table().insert(proc.id.clone(), proc.clone());

    let mut sub = inner.subscribe(true, Subscriber::Viewer);
    let cancel = self.inner.cancel.clone();
    let track_title = inner.tty();
    self.inner.tasks.spawn(async move {
      let mut tracker = track_title.then(TitleTracker::new);
      let mut handle = |event: &boxide_exec::Output| -> bool {
        match event {
          boxide_exec::Output::Stdout(bytes) | boxide_exec::Output::Stderr(bytes) => {
            meta.touch();
            if let Some(tracker) = tracker.as_mut()
              && tracker.advance(bytes)
            {
              *meta.title.lock().unwrap_or_else(|e| e.into_inner()) = tracker.title();
            }
            true
          }
          boxide_exec::Output::Exit(_) => false,
          _ => true,
        }
      };
      for event in sub.past {
        if !handle(&event) {
          return;
        }
      }
      loop {
        tokio::select! {
          biased;
          () = cancel.cancelled() => return,
          event = sub.live.recv() => match event {
            Ok(event) => {
              if !handle(&event) {
                return;
              }
            }
            Err(_) => return,
          }
        }
      }
    });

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
