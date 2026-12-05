//! Runs: create, get, list and stop, through `api-server`'s `Runs`
//! trait, and the registry of live and ended runs.
//!
//! A run is registered while it is created, so it is listed as
//! `creating`. A create that fails unwinds what it did and is kept as a
//! failed run; a stopped run is kept as stopped, so `run ls`,
//! `run logs` and `report` still find it.
//!
//! Every change of a run's state, and of the instances and processes it
//! holds, is written to `state.db` where its trace event is emitted, so
//! ended runs are listed from there, also after a restart, and a restarted
//! control plane reconciles the runs it finds open (`crate::reconcile`).

mod recovery;
pub mod state;
pub mod stop;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use needy_api_client::proto::v1::{KillProcessRequest, ListProcessesRequest};
use needy_api_server::control::{
  ControlError, FaultAdded, GuestSession, Logs, NewRun, ProfileCheck, ProfileToCheck, Route, RunEvents, RunFaults, RunInfo, Runs, StopMode,
  StoredEvent,
};
use needy_common::process::Exit;
use needy_common::sync::lock;
use needy_common::time::now_ms;
use needy_config::Source;
use needy_config::profile::{FaultDomain, Profile, TraceSink};
use needy_config::validate::{self, Severity};
use needy_core::chaos::Injector;
use needy_core::event::{self, ActorStop, Event, ExecutorRef, RunCreate, RunFail, RunStop};
use needy_core::intercept::exec::ExecContext;
use needy_core::recipe::{CompiledRecipe, PerRun};
use needy_core::types::{ActorState, Principal, RunState};
use needy_core_actor::driver;
use needy_core_actor::image::store::{Digest, LayerDisk, Snapshot};
use needy_core_executor::driver::Spec;
use needy_trace::Dispatch;
use needy_trace::sink::Sink;
use needy_trace::sink::jsonl::Jsonl;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::pool::{Instance, Site};
use crate::store::{self, InstanceKind, InstanceRecord, InstanceState, RunRecord};
use crate::{Daemon, actor, failed, files, routing, schedule};
use needy_api_server::control::Placement;
use state::{Refused, State};

/// Events a run's trace queue holds before it drops them.
// NOTICE: a burst larger than this while the sinks are slow is recorded as a
// `trace.gap`; 4096 envelopes are a few MiB at most.
const TRACE_QUEUE: usize = 4096;

/// How long a graceful stop waits, after the driving program's grace
/// period, for the actor to mirror out, report the program's exit and end.
// NOTICE: a mirror-out is packed in the guest and unpacked on the control
// host; a minute covers an agent's state directory of hundreds of MiB, and
// an actor still running then is killed without it.
pub const MIRROR_OUT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// A live run: being created, running, finished or stopping.
pub struct Run {
  pub id: String,
  pub name: String,
  pub group: String,
  pub profile_name: String,
  pub profile: Profile,
  /// The profile as the client resolved it, kept in `state.db`.
  pub(crate) profile_yaml: String,
  pub created_ms: i64,
  /// Last observed activity timestamp in Unix milliseconds (updated on guest
  /// RPCs, gateway traffic, routing decisions, and terminal/exec I/O).
  pub last_activity_ms: AtomicI64,
  pub dir: PathBuf,
  pub state: State,
  /// Its actor's lifecycle; `None` until the actor starts.
  pub actor: actor::state::State,
  /// A graceful stop its actor's guest waits for.
  pub stop_request: stop::StopRequest,
  /// Serializes cleanup and records completion independently of terminal state.
  stop_complete: tokio::sync::Mutex<bool>,
  /// The actor's driving program.
  pub actor_command: Vec<String>,
  /// The driving program's terminal size at the start; `None` runs it
  /// without one.
  pub tty: Option<needy_api_server::control::WindowSize>,
  /// The actor's process service for that terminal, once connected.
  pub terminal: tokio::sync::OnceCell<Arc<Instance>>,
  /// The terminal a remote actor's bridge reported (`BridgeTerminalReady`),
  /// which `terminal` is initialized from.
  // NOTICE: the bridge cannot set `terminal` itself: an attach waiting for
  // the remote terminal holds `terminal`'s initialization, and a
  // `tokio::sync::OnceCell` refuses `set` while it is being initialized.
  pub bridged_terminal: std::sync::OnceLock<Arc<Instance>>,
  /// The initial interactive client must subscribe before the program starts.
  pub wait_for_attach: bool,
  pub recipe: Option<CompiledRecipe>,
  pub injector: Arc<Injector>,
  /// The actor's route list as init is told it (`*` for every exec): set
  /// from the profile, and again whenever `needy chaos add` or `rm` changes
  /// the run's exec faults ([`Run::update_routes`]); `Guest::control`
  /// streams its changes to the actor.
  pub routes: tokio::sync::watch::Sender<Vec<String>>,
  pub trace: Dispatch,
  /// The run's executors by name, added as they are acquired.
  executors: Mutex<BTreeMap<String, Arc<Instance>>>,
  /// The executors it gave back, for `run ls`.
  released: Mutex<Vec<ExecutorRef>>,
  /// How the actor's driving program ended, as its init reported it.
  actor_exit: Mutex<Option<Exit>>,
  /// Why the run failed after it was created, such as an actor whose VM
  /// exited before its driving program did.
  failure: Mutex<Option<String>>,
  /// The runner its actor was placed on, once placed; `None` for the
  /// control host.
  pub(crate) actor_runner: Mutex<Option<String>>,
  /// Active control-stream generation ID of the remote actor runner bound to
  /// this run; `None` for local control-host actors.
  actor_runner_link: Mutex<Option<u64>>,
  /// Who asked for the run, as `run.create` records it.
  created_by: Option<Principal>,
  /// What its actor boots of its image, as `Guest::config` tells init.
  boot: Mutex<Boot>,
  /// Optional commit layer from the image's lockfile, passed by the CLI.
  pub image_commit: Option<needy_core::image::Commit>,
  /// Pinned feature digests (`canonical_ref -> sha256:<hex>`) from the
  /// image's lockfile, passed by the CLI.
  pub pinned_features: BTreeMap<String, String>,
  /// HTTP/CONNECT gateway registered for remote actor runs, served via the
  /// daemon's shared TCP gateway listener.
  gateway: Mutex<Option<Arc<needy_core_actor::sidecar::gateway::Gateway>>>,
  /// Where a remote actor's gateway runs, as its runner's bridge settled
  /// it on attach; `None` before the bridge attached, and for an actor on
  /// the control host, whose gateway the daemon runs.
  pub(crate) remote_gateway: Mutex<Option<GatewaySite>>,
  /// Outbound remote actor host bridge attachment slot (at most one per run).
  pub(crate) bridge: Mutex<crate::bridge::Slot>,
  /// The layer disks a remote actor's runner made of the run's snapshot,
  /// as `BridgePrepared` reported them; `None` until it does.
  pub(crate) remote_layers: tokio::sync::watch::Sender<Option<Vec<String>>>,
  /// Whether a remote actor's runner reported the VM started
  /// (`BridgeStarted`); the terminal wait counts from then.
  pub(crate) remote_started: tokio::sync::watch::Sender<bool>,
  /// The run's tasks: the relays of its commands, and its actor's
  /// guest listener, gateway and VM watch, which run under a child token.
  pub tasks: TaskTracker,
  pub cancel: CancellationToken,
}

impl Run {
  /// Records `event` in the run's trace.
  pub fn emit(&self, event: &Event) {
    emit(&self.trace, event);
  }

  /// Advances `last_activity_ms` to at least the current wall-clock time.
  pub fn touch_activity(&self) {
    self.last_activity_ms.fetch_max(now_ms(), Ordering::Relaxed);
  }

  /// The run's last observed activity timestamp in Unix milliseconds.
  pub fn last_activity_ms(&self) -> i64 {
    self.last_activity_ms.load(Ordering::Relaxed)
  }

  /// Registers the per-run [`Gateway`] for a remote actor run.
  pub(crate) fn set_gateway(&self, gateway: Arc<needy_core_actor::sidecar::gateway::Gateway>) {
    *lock(&self.gateway) = Some(gateway);
  }

  /// Returns the per-run [`Gateway`] while the remote actor run is active.
  pub(crate) fn gateway(&self) -> Option<Arc<needy_core_actor::sidecar::gateway::Gateway>> {
    lock(&self.gateway).clone()
  }

  pub fn executor(&self, name: &str) -> Option<Arc<Instance>> {
    self.lock_executors().get(name).cloned()
  }

  pub fn executors(&self) -> BTreeMap<String, Arc<Instance>> {
    self.lock_executors().clone()
  }

  /// Takes the run's executors out of it, to release them, and keeps
  /// them listed as released.
  fn take_executors(&self) -> BTreeMap<String, Arc<Instance>> {
    let taken = std::mem::take(&mut *self.lock_executors());
    lock(&self.released).extend(executor_refs(&taken));
    taken
  }

  /// The executable names the actor routes now: the profile's rules and
  /// the run's exec faults as they are now; `None` routes every exec.
  pub fn route_names(&self) -> Option<Vec<String>> {
    let faults = self.injector.faults(FaultDomain::Exec);
    needy_core::rules::route_names_for(&self.profile, faults.iter().filter_map(|(_, fault)| fault.exec.as_deref()))
  }

  /// Sets [`Run::routes`] from the run's exec faults now, after `needy
  /// chaos add` or `rm`; a running actor's init is told when it changed.
  pub fn update_routes(&self) {
    let names = route_list(self.route_names());
    self.routes.send_if_modified(|routes| {
      let changed = *routes != names;
      *routes = names;
      changed
    });
  }

  /// What the run's actor boots of its image.
  pub fn boot(&self) -> Boot {
    lock(&self.boot).clone()
  }

  /// Sets what the run's actor boots, before the actor asks for its
  /// configuration.
  pub(crate) fn set_boot(&self, boot: Boot) {
    *lock(&self.boot) = boot;
  }

  /// Records how the actor's driving program ended.
  pub fn set_actor_exit(&self, exit: Exit) {
    *lock(&self.actor_exit) = Some(exit);
  }

  /// How the actor's driving program ended, once its init reported it.
  pub fn actor_exit(&self) -> Option<Exit> {
    lock(&self.actor_exit).clone()
  }

  /// Fails the run for `reason`, unless it already ended, and records
  /// the reason as `run.fail`.
  pub fn fail(&self, reason: String) {
    // The reason is in place before the state says `failed`.
    *lock(&self.failure) = Some(reason.clone());
    match self.state.advance(RunState::Failed) {
      Ok(_) => self.emit(&Event::RunFail(RunFail { reason })),
      Err(refused) => {
        tracing::debug!("run {}: {refused}", self.id);
        *lock(&self.failure) = None;
      }
    }
  }

  /// The run as `state.db` keeps it, at `now`.
  fn record(&self, now: i64) -> RunRecord {
    RunRecord {
      id: self.id.clone(),
      name: self.name.clone(),
      group: self.group.clone(),
      profile_name: self.profile_name.clone(),
      profile_yaml: self.profile_yaml.clone(),
      state: self.state.get(),
      created_ms: self.created_ms,
      updated_ms: now.max(self.last_activity_ms()),
      actor_exit: self.actor_exit(),
      failure: lock(&self.failure).clone(),
      actor_runner: lock(&self.actor_runner).clone(),
      snapshot: self.boot().snapshot.map(|s| s.digest.to_string()),
    }
  }

  pub fn info(&self) -> RunInfo {
    RunInfo {
      id: self.id.clone(),
      name: self.name.clone(),
      group: self.group.clone(),
      state: self.state.get(),
      executors: executor_refs(&self.executors()),
      released: lock(&self.released).clone(),
      lost: Vec::new(),
      created_ms: self.created_ms,
      last_activity_ms: self.last_activity_ms(),
      profile: self.profile_name.clone(),
      // NOTICE: an actor whose VM ended before init reported the driving
      // program's exit has none; `actor.vm.exit` in the trace has the VM's.
      actor_exit: lock(&self.actor_exit).clone(),
      failure: lock(&self.failure).clone(),
      tty: self.tty.is_some(),
      actor: self.actor.get(),
      workspace: crate::workspace::describe(&self.profile),
      snapshot: self.boot().snapshot.map(|s| s.digest.to_string()),
      commit_rebased: self.boot().commit_rebased,
      resolved_features: self.boot().resolved_features,
    }
  }

  /// Binds this run's remote actor to `runner` on control-stream generation
  /// `link_id` for Node Authorizer verification.
  pub(crate) fn bind_actor_runner(&self, runner: String, link_id: u64) {
    *lock(&self.actor_runner) = Some(runner);
    *lock(&self.actor_runner_link) = Some(link_id);
  }

  /// Returns `(runner_name, link_id)` if this run's actor is bound to a remote
  /// actor runner.
  pub(crate) fn actor_runner_binding(&self) -> Option<(String, u64)> {
    let runner = lock(&self.actor_runner).clone()?;
    let link_id = (*lock(&self.actor_runner_link))?;
    Some((runner, link_id))
  }

  /// True when this run's actor runs on a remote runner over `GuestService.Bridge`.
  pub(crate) fn is_remote_actor(&self) -> bool {
    lock(&self.actor_runner_link).is_some()
  }

  /// Where a remote actor's gateway runs, once its bridge attached.
  pub(crate) fn remote_gateway(&self) -> Option<GatewaySite> {
    *lock(&self.remote_gateway)
  }

  /// Detaches any remote gateway registered for this run and cancels active
  /// gateway connections.
  pub(crate) fn close_gateway(&self) {
    if let Some(gateway) = lock(&self.gateway).take() {
      gateway.cancel();
    }
  }

  fn lock_executors(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Instance>>> {
    lock(&self.executors)
  }
}

/// Where the gateway of a remote actor runs, which decides where its net
/// faults take effect and where its `net.*` events come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatewaySite {
  /// The daemon's shared gateway listener, which an older runner proxies
  /// the actor's gateway channel to.
  Control,
  /// The actor runner, next to the actor; it forwards what it records over
  /// the bridge (`BridgeEvents`).
  Runner,
}

/// How often a followed console is read again for what the actor wrote.
// NOTICE: polling, not a file watcher: the console is one file that
// Firecracker appends to, and a quarter second is as quick as a person
// reading `run logs -f` needs; a watcher (`notify`) would add a dependency
// and a platform backend for no visible gain.
const FOLLOW_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// The console at `path` from its start, then what the actor writes
/// next, until `run` is no longer running or the caller leaves.
fn follow_console(run: Arc<Run>, path: PathBuf) -> Logs {
  use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
  let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, ControlError>>(16);
  let cancel = run.cancel.clone();
  let tasks = run.tasks.clone();
  tasks.spawn(async move {
    let mut offset = 0u64;
    loop {
      // The state is read before the file, so the read after the run
      // stopped running is the last and catches everything it wrote.
      let running = run.state.get() == RunState::Running && !cancel.is_cancelled();
      let read = async {
        let mut file = tokio::fs::File::open(&path).await?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).await?;
        Ok::<_, std::io::Error>(bytes)
      };
      match read.await {
        Ok(bytes) if !bytes.is_empty() => {
          offset += bytes.len() as u64;
          if tx.send(Ok(bytes)).await.is_err() {
            return;
          }
        }
        Ok(_) => {}
        // The VM has not created its console yet.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
          // The caller may be gone; there is nobody else to tell.
          let _ = tx.send(Err(ControlError::Internal(format!("cannot read {}: {e}", path.display())))).await;
          return;
        }
      }
      if !running {
        return;
      }
      tokio::select! {
        () = tokio::time::sleep(FOLLOW_POLL) => {}
        () = cancel.cancelled() => {}
        () = tx.closed() => return,
      }
    }
  });
  Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
}

/// The trace events of `run` in `trace.db`, as a control error.
async fn load_trace(db: &Path, run: &str) -> Result<needy_trace::sink::sqlite::Loaded, ControlError> {
  needy_trace::sink::sqlite::load(db, run).await.map_err(|e| match e {
    needy_trace::Error::NoRun(_) | needy_trace::Error::NoDatabase(_) => ControlError::NotFound(format!("no trace of a run matching {run}")),
    needy_trace::Error::AmbiguousRun { prefix, candidates } => {
      ControlError::Invalid(format!("run {prefix} is ambiguous: {} runs match", candidates.len())).with_diagnostic(
        "run.ambiguous",
        [
          ("run".into(), prefix),
          ("candidates".into(), candidates.join(", ")),
        ],
      )
    }
    e => {
      ControlError::Internal(format!("{}: {e}", db.display())).with_diagnostic("state.read_failed", [("store".into(), "trace.db".into())])
    }
  })
}

pub fn emit(trace: &Dispatch, event: &Event) {
  trace.emit(event.kind().as_str(), event.raw());
}

fn executor_refs(executors: &BTreeMap<String, Arc<Instance>>) -> Vec<ExecutorRef> {
  executors
    .iter()
    .map(|(name, instance)| ExecutorRef {
      name: name.clone(),
      driver: instance.handle.driver.into(),
      instance: instance.handle.id.clone(),
    })
    .collect()
}

// ------------------------------------------------------------- registry

/// Live runs in the order they were created; ended runs are read from
/// `state.db`.
pub struct Registry {
  live: Mutex<Vec<Arc<Run>>>,
  store: store::Store,
}

impl Registry {
  pub fn new(store: store::Store) -> Self {
    Self {
      live: Mutex::default(),
      store,
    }
  }

  pub fn live(&self) -> Vec<Arc<Run>> {
    lock(&self.live).clone()
  }

  /// The live run `id` names.
  pub fn find(&self, id: &str) -> Result<Arc<Run>, ControlError> {
    pick(id, &lock(&self.live), |s| (&s.id, &s.name))?.ok_or_else(no_such_run)
  }

  /// The live run whose ID is exactly `id`.
  pub fn exact(&self, id: &str) -> Option<Arc<Run>> {
    lock(&self.live).iter().find(|run| run.id == id).cloned()
  }

  /// The run `id` names, for a new command: one being created or
  /// running. A run that finished, stopped or failed is an error that
  /// says so, with its state.
  pub async fn find_open(&self, id: &str) -> Result<Arc<Run>, ControlError> {
    let info = match self.find(id) {
      Ok(run) => match run.state.get() {
        RunState::Creating | RunState::Running => return Ok(run),
        _ => run.info(),
      },
      Err(ControlError::NotFound(_)) => self.find_info(id).await?,
      Err(e) => return Err(e),
    };
    Err(ControlError::NotFound(format!("run {} has ended: {}", info.id, info.state)).with_diagnostic(
      "run.ended",
      [
        ("run".into(), info.id),
        ("state".into(), info.state.to_string()),
      ],
    ))
  }

  /// The live or ended run `id` names; live runs are looked at
  /// first.
  async fn find_info(&self, id: &str) -> Result<RunInfo, ControlError> {
    if let Some(run) = pick(id, &lock(&self.live), |s| (&s.id, &s.name))? {
      return Ok(run.info());
    }
    let record = match self.store.run(id).await.map_err(stored)? {
      Some(exact) => exact,
      None => {
        let stored = self.store.runs().await.map_err(stored)?;
        pick(id, &stored, |r| (&r.id, &r.name))?.ok_or_else(no_such_run)?
      }
    };
    self.stored_info(record).await
  }

  /// Every run, live and ended, oldest first.
  async fn list(&self) -> Result<Vec<RunInfo>, ControlError> {
    let live = self.live();
    let mut runs: Vec<RunInfo> = live.iter().map(|run| run.info()).collect();
    for record in self.store.runs().await.map_err(stored)? {
      if !live.iter().any(|run| run.id == record.id) {
        runs.push(self.stored_info(record).await?);
      }
    }
    runs.sort_by_key(|s| s.created_ms);
    Ok(runs)
  }

  /// An ended run as `state.db` has it, with its executors by the state of
  /// its hold on them.
  async fn stored_info(&self, record: RunRecord) -> Result<RunInfo, ControlError> {
    let instances = self.store.instances_of(&record.id).await.map_err(stored)?;
    let (mut executors, mut released, mut lost) = (Vec::new(), Vec::new(), Vec::new());
    for instance in instances.into_iter().filter(|i| i.kind == InstanceKind::Executor) {
      let reference = ExecutorRef {
        name: instance.name,
        driver: instance.driver,
        instance: instance.handle,
      };
      match instance.state {
        InstanceState::Running => executors.push(reference),
        InstanceState::Released | InstanceState::Ended => released.push(reference),
        InstanceState::Lost => lost.push(reference),
      }
    }
    Ok(RunInfo {
      id: record.id,
      name: record.name,
      group: record.group,
      state: record.state,
      executors,
      released,
      lost,
      created_ms: record.created_ms,
      last_activity_ms: record.updated_ms,
      profile: record.profile_name,
      actor_exit: record.actor_exit,
      failure: record.failure,
      // NOTICE: `state.db` does not keep whether the driving program had a
      // terminal; an ended run cannot be attached anyway.
      tty: false,
      // NOTICE: `state.db` does not keep the actor's state either: an ended
      // run's actor exited, and a reconciled run's was lost.
      actor: None,
      // NOTICE: nor its workspace, which a client reads when it creates
      // the run.
      workspace: None,
      snapshot: record.snapshot,
      commit_rebased: false,
      resolved_features: BTreeMap::new(),
    })
  }

  pub(crate) fn insert(&self, run: Arc<Run>) {
    lock(&self.live).push(run);
  }

  /// Removes run `id` from the live runs; `state.db` keeps it.
  fn end(&self, id: &str) {
    lock(&self.live).retain(|s| s.id != id);
  }
}

/// A failure to read `state.db`, for the caller.
fn stored(error: store::Error) -> ControlError {
  tracing::error!("state.db: {error:#}");
  ControlError::Internal(format!("cannot read the runs: {error}"))
}

/// What a run's actor boots of its image: the snapshot's layers over needy's
/// base, the materialized layer disks for the VM drivers, the image's `PATH`,
/// its `env` (without `PATH`), and the session the actor is. The default
/// boots the base alone, as a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Boot {
  /// `None` boots the base alone.
  pub snapshot: Option<Snapshot>,
  /// The digest of the base `snapshot` was built on (`Plan::root`): a
  /// remote actor runner refuses to stack the snapshot on another base.
  pub root: Option<Digest>,
  /// The materialized layer disks of `snapshot`, lowest first
  /// (`needy_core_actor::image::store::Store::materialize`), passed to a VM
  /// driver's `Start::layer_disks`. Empty for container drivers.
  pub layer_disks: Vec<LayerDisk>,
  /// The assembled OCI image tag of `snapshot` loaded into the container
  /// engine or Apple's store (`needy_core_actor::image::store::snapshot_tag`),
  /// passed to a container driver's `Start::snapshot_image`. `None` for VM
  /// drivers or runs without an image definition.
  pub snapshot_image: Option<String>,
  /// The image's `PATH` (`needy_core::image::Plan::path`); empty for none.
  pub path: String,
  /// The image's environment (`needy_core::image::Plan::env`), without `PATH`;
  /// `profile.actor.env` overrides it.
  pub env: BTreeMap<String, String>,
  pub session: GuestSession,
  /// True when the lockfile's commit layer was applied on a changed base.
  pub commit_rebased: bool,
  /// Resolved feature digests (`canonical_ref -> sha256:<hex>`) for the CLI
  /// to record in the image's lockfile.
  pub resolved_features: BTreeMap<String, String>,
  /// Lifecycle `start` hooks (`needy_core::image::Plan::hooks.start`).
  pub start_hooks: Vec<String>,
  /// Lifecycle `stop` hooks (`needy_core::image::Plan::hooks.stop`).
  pub stop_hooks: Vec<String>,
  /// Sync mappings declared by features (`customizations.needy.files`) in
  /// resolved layer order, backed by `<daemon.data_dir>/files/<store>`.
  pub sync_files: Vec<needy_core::image::FeatureSyncFile>,
}

fn no_such_run() -> ControlError {
  ControlError::NotFound("no such run".into())
}

/// The one item `id` names: the one whose ID is `id`, else the only one whose
/// ID starts with `id` or whose name is `id`. An empty `id` names none, and a
/// prefix or name that fits several is an error.
fn pick<T: Clone>(id: &str, items: &[T], names: impl Fn(&T) -> (&str, &str)) -> Result<Option<T>, ControlError> {
  if id.is_empty() {
    return Ok(None);
  }
  if let Some(exact) = items.iter().find(|item| names(item).0 == id) {
    return Ok(Some(exact.clone()));
  }
  let matches: Vec<&T> = items
    .iter()
    .filter(|item| {
      let (item_id, name) = names(item);
      item_id.starts_with(id) || name == id
    })
    .collect();
  match matches.as_slice() {
    [] => Ok(None),
    [one] => Ok(Some((*one).clone())),
    _ => Err(
      ControlError::Invalid(format!("run {id} is ambiguous: {} runs match", matches.len()))
        .with_diagnostic("run.ambiguous", [("run".into(), id.into())]),
    ),
  }
}

// ------------------------------------------------------------ lifecycle

impl Daemon {
  /// Creates a run; a failure is kept as a failed run and recorded
  /// as `run.fail`.
  async fn create_run(&self, request: NewRun) -> Result<Arc<Run>> {
    let id = if request.client_execution.is_empty() {
      uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
    } else {
      let invocation = self.state.client_execution_invocation(&request.client_execution).await?;
      self.state.bind_client_execution(&request.client_execution, &invocation, now_ms()).await?;
      invocation
    };
    let created_ms = now_ms();
    // The run's directory is private; the trace's JSONL sink would
    // otherwise create it first.
    let dir = self.run_dir(&id);
    if let Err(e) = needy_api_server::create_private_dir(&dir) {
      tracing::warn!("run {id}: cannot create {}: {e}", dir.display());
    }
    let loaded = load_profile(&id, &request);
    let trace = self.run_trace(&id, loaded.as_ref().ok().map(|profile| &profile.trace));
    let prepared = loaded.and_then(|profile| self.prepare(&id, &request, profile, created_ms, trace.clone()));
    let run = match prepared {
      Ok(prepared) => prepared,
      Err(error) => {
        self.record_failure(&id, &request, created_ms, &trace, &error, None).await;
        return Err(error);
      }
    };
    self.runs.insert(run.clone());
    self.save_run(&run).await;
    let bound = async {
      let client_selected = run.profile.executors.values().any(|e| matches!(e.runner, Some(needy_config::profile::RunnerSelector::Client)));
      if client_selected {
        if request.client_execution.is_empty() {
          bail!("client execution capability is required");
        }
      } else if !request.client_execution.is_empty() {
        bail!("a client execution capability was supplied but no executor selects the creating client");
      }
      self.provision(&run, request.wait_for_runner_ms).await
    }
    .await;
    let provisioned = bound.and_then(|()| unwinding(&run));
    if let Err(error) = provisioned {
      self.rollback(&run, &request, &error).await;
      return Err(error);
    }
    // An actor that exited already has finished its run.
    if let Err(refused) = run.state.advance(RunState::Running) {
      tracing::debug!("run {id}: {refused}");
    }
    self.save_run(&run).await;
    // `needy report` right after the create must find the run and its
    // `run.create`.
    run.trace.flush().await;
    Ok(run)
  }

  /// The run before it acquires anything: its directory, profile and
  /// recipe.
  pub(crate) fn prepare(&self, id: &str, request: &NewRun, profile: Profile, created_ms: i64, trace: Dispatch) -> Result<Arc<Run>> {
    let dir = self.run_dir(id);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    std::fs::write(dir.join("profile.yaml"), &request.profile_yaml)?;
    let or_id = |value: &str| {
      if value.is_empty() {
        id.to_string()
      } else {
        value.to_string()
      }
    };
    let recipe = match &profile.actor.recipe {
      Some(reference) => {
        // The client sends a recipe file's content; the daemon reads only
        // its built-in recipes.
        let source = match Source::reference(reference, Path::new("")) {
          builtin @ Source::Builtin(_) => builtin,
          _ if request.recipe_yaml.is_empty() => bail!("recipe {reference} was not sent with the profile"),
          _ => Source::text(request.recipe_yaml.clone(), PathBuf::new()),
        };
        let recipe = needy_config::recipe::load(&source)?;
        let host = needy_core_actor::driver::linux_firecracker::kvm::detect().unwrap_or_else(|e| {
          tracing::warn!("run {id}: cannot read this machine's CPU; the recipe skips host checks: {e}");
          Default::default()
        });
        let seed = match &profile.actor.seed {
          Some(needy_config::profile::Seed::Int(n)) => *n,
          Some(needy_config::profile::Seed::String(s)) => needy_common::seed::from_str(s),
          None => u64::from_str_radix(&id[..8], 16).unwrap_or(0),
        };
        let compiled = needy_core::recipe::compile(&recipe, &host, &PerRun::at(seed, created_ms));
        for finding in &compiled.findings {
          tracing::warn!("run {id}: recipe {finding}");
        }
        Some(compiled)
      }
      None => None,
    };
    // NOTICE: arguments extend the profile's driving program and never
    // replace it (owner decision, 2026-11-12); a profile that `extends`
    // another sets a different `actor.command`.
    let actor_command: Vec<String> = profile.actor.command.iter().chain(&request.actor_args).cloned().collect();
    let cancel = self.cancel.child_token();
    let routes = tokio::sync::watch::Sender::new(route_list(needy_core::rules::route_names(&profile)));
    Ok(Arc::new(Run {
      id: id.to_string(),
      name: or_id(&request.name),
      group: or_id(&request.group),
      profile_name: request.profile_name.clone(),
      injector: Arc::new(Injector::new(&profile.chaos)),
      routes,
      profile,
      profile_yaml: request.profile_yaml.clone(),
      created_ms,
      last_activity_ms: AtomicI64::new(created_ms),
      dir,
      state: State::new(),
      actor_command,
      tty: request.tty,
      wait_for_attach: request.wait_for_attach,
      terminal: tokio::sync::OnceCell::new(),
      bridged_terminal: std::sync::OnceLock::new(),
      actor: Default::default(),
      stop_request: Default::default(),
      stop_complete: Default::default(),
      recipe,
      trace,
      executors: Mutex::new(BTreeMap::new()),
      released: Mutex::new(Vec::new()),
      actor_exit: Mutex::new(None),
      failure: Mutex::new(None),
      actor_runner: Mutex::new(None),
      actor_runner_link: Mutex::new(None),
      created_by: request.by.clone(),
      boot: Mutex::default(),
      image_commit: request.image_commit.clone(),
      pinned_features: request.pinned_features.clone(),
      gateway: Mutex::new(None),
      remote_gateway: Mutex::new(None),
      bridge: Mutex::new(crate::bridge::Slot::Idle),
      remote_layers: tokio::sync::watch::Sender::new(None),
      remote_started: tokio::sync::watch::Sender::new(false),
      tasks: TaskTracker::new(),
      cancel,
    }))
  }

  /// Places the run's actor and executors on their hosts, acquires the
  /// executors, copies files in and starts the actor.
  /// A cancelled run token ends it before its next step.
  // NOTICE: a step in progress, such as a driver creating a container or
  // pulling its image, runs to its end: the drivers are not safe to drop
  // midway (a container created before the drop would be left behind).
  // TODO(shutdown): pass the run's token into `Driver::create` once
  // the drivers can unwind a create themselves, so shutdown need not wait
  // for the step; not needed while each step is bounded (`connect` waits
  // 10 s at most) and a second termination signal forces exit.
  async fn provision(&self, run: &Arc<Run>, wait_for_runner_ms: u64) -> Result<()> {
    let host_files = files::HostFilesPolicy::from_config(&self.config);
    files::check_host_paths(run, &host_files)?;
    unwinding(run)?;
    let client_holder = self.state.client_execution_for_run(&run.id).await?;
    // NOTICE: this bounds initial helper startup only. A bound executor's
    // disconnection deadline during commands belongs to the exec policy.
    // Run the holder wait concurrently with placement, `actor::check_host`,
    // `image::prepare`, and `sync::check`, none of which require the client
    // runner link to be connected yet.
    let wait_holder = async {
      if let Some(holder) = &client_holder
        && self.links.connected(holder, std::time::Duration::from_secs(10)).await.is_none()
      {
        bail!("client execution holder is not connected; no control-host fallback is allowed");
      }
      Ok::<(), anyhow::Error>(())
    };
    let prepare_run = async {
      // Where everything goes (both actor and executors) is decided before
      // anything is acquired, so a selector that names no runner fails the
      // create at once (or waits up to `wait_for_runner_ms` for runners to connect).
      let wait_deadline =
        (wait_for_runner_ms > 0).then(|| tokio::time::Instant::now() + std::time::Duration::from_millis(wait_for_runner_ms));
      let (actor_placement, sites) = loop {
        let runners = self.candidates().await?;
        let mut retryable = None;
        let actor_placement =
          match schedule::placement(run.profile.actor.runner.as_ref(), schedule::Need::Actor(run.profile.actor.driver), &runners) {
            Ok(placement) => Some(placement),
            Err(err) => {
              if wait_deadline.is_some_and(|deadline| tokio::time::Instant::now() < deadline) {
                retryable = Some(anyhow::Error::from(err).context("actor"));
                None
              } else {
                return Err(anyhow::Error::from(err).context("actor"));
              }
            }
          };
        let mut resolved = Vec::new();
        if retryable.is_none() {
          for (exec_name, config) in &run.profile.executors {
            let placement = if matches!(config.runner, Some(needy_config::profile::RunnerSelector::Client)) {
              if config.driver != needy_config::profile::ExecutorDriver::Native {
                bail!("executor {exec_name}: client execution supports native executors; remote container creation is not supported");
              }
              Placement::Runner(client_holder.clone().context("client execution capability is required")?)
            } else {
              match schedule::placement(config.runner.as_ref(), schedule::Need::Executor(config.driver), &runners) {
                Ok(placement) => placement,
                Err(err) => {
                  if wait_deadline.is_some_and(|deadline| tokio::time::Instant::now() < deadline) {
                    retryable = Some(anyhow::Error::from(err).context(format!("executor {exec_name}")));
                    break;
                  }
                  return Err(anyhow::Error::from(err).context(format!("executor {exec_name}")));
                }
              }
            };
            let site = match self.site(&placement, config.driver) {
              Ok(site) => site,
              Err(err) => {
                if wait_deadline.is_some_and(|deadline| tokio::time::Instant::now() < deadline) {
                  retryable = Some(anyhow::anyhow!("executor {exec_name}: {err}"));
                  break;
                }
                return Err(anyhow::anyhow!("executor {exec_name}: {err}"));
              }
            };
            resolved.push(site);
          }
        }
        if let Some(err) = retryable {
          let deadline = wait_deadline.expect("retryable set only when wait_deadline is Some");
          let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
          if remaining.is_zero() {
            return Err(err);
          }
          unwinding(run)?;
          let notified = self.links.notified();
          tokio::select! {
            () = run.cancel.cancelled() => bail!("the daemon shut down while the run was being created"),
            () = notified => {}
            () = tokio::time::sleep(remaining.min(std::time::Duration::from_millis(50))) => {}
          }
          continue;
        }
        break (actor_placement.expect("set when retryable is None"), resolved);
      };
      let remote_actor_runner = match &actor_placement {
        Placement::Runner(name) if !self.is_local(name) => Some(name.clone()),
        _ => None,
      };
      *lock(&run.actor_runner) = match &actor_placement {
        Placement::Runner(name) => Some(name.clone()),
        Placement::ControlHost => None,
      };
      if remote_actor_runner.is_none() {
        actor::check_host(self, run).await?;
        unwinding(run)?;
        crate::image::prepare(self, run).await?;
      } else {
        // The runner checks its own host when it starts the actor; this host
        // only plans the image and holds its layers, which needs no KVM
        // unless a layer must be built.
        crate::image::prepare_remote(self, run).await?;
      }
      // Ensure stores for profile- and feature-declared sync mappings
      // (`<data_dir>/files/<store>`) exist before seeding (must run after
      // `image::prepare`, which populates feature-declared `sync_files`).
      crate::sync::check(self, run)?;
      Ok((remote_actor_runner, sites))
    };
    let ((), (remote_actor_runner, sites)) = tokio::try_join!(wait_holder, prepare_run)?;
    // Executors present the actor's hostname, so `uname -n` agrees on both sides.
    let hostname = run.recipe.as_ref().and_then(|r| r.hostname.clone());
    for ((exec_name, config), site) in run.profile.executors.iter().zip(sites) {
      let key = config.key.render(&[
        ("run", &run.id),
        ("group", &run.group),
        ("profile", &run.profile_name),
        ("rule", exec_name),
      ]);
      let spec = Spec {
        name: exec_name.clone(),
        // A creation capability is an account binding, so a profile/group
        // key cannot share its instance with another creation's holder.
        key: match (&config.runner, &client_holder) {
          (Some(needy_config::profile::RunnerSelector::Client), Some(holder)) => format!("{exec_name}@{key}@{holder}"),
          _ => format!("{exec_name}@{key}"),
        },
        run: run.id.clone(),
        config: config.clone(),
        base: run.profile.base_dir.clone(),
        user: run.profile.user.clone(),
        hostname: hostname.clone(),
      };
      unwinding(run)?;
      let instance = self.pool.acquire(spec, &site).await.with_context(|| format!("executor {exec_name}"))?;
      self.start_instance(&executor_record(run, &instance, &site)).await;
      run.lock_executors().insert(exec_name.clone(), instance);
    }
    run.emit(&Event::RunCreate(RunCreate {
      name: run.name.clone(),
      group: run.group.clone(),
      profile: run.profile_name.clone(),
      executors: executor_refs(&run.executors()),
      by: run.created_by.clone(),
      recipe_time: run.recipe.as_ref().map(|recipe| recipe.time.clone()),
      snapshot: run.boot().snapshot.map(|s| s.digest.to_string()),
    }));
    unwinding(run)?;
    files::copy_in(run, &host_files).await?;
    unwinding(run)?;
    crate::sync::seed(self, run).await?;
    unwinding(run)?;
    if let Some(runner_name) = remote_actor_runner {
      let link =
        self.links.get(&runner_name).ok_or_else(|| anyhow::anyhow!("actor runner {runner_name} disconnected before actor start"))?;
      run.bind_actor_runner(runner_name.clone(), link.id);
      actor::start_remote(self, run);
      link
        .start_actor(&run.id, run.profile.actor.driver.as_str())
        .await
        .with_context(|| format!("cannot dispatch StartActor to runner {runner_name}"))?;
    } else {
      actor::start(self, run).await?;
    }
    Ok(())
  }

  /// Unwinds a create that failed after the run was registered.
  async fn rollback(&self, run: &Arc<Run>, request: &NewRun, error: &anyhow::Error) {
    run.close_gateway();
    if let Err(refused) = run.state.advance(RunState::Failed) {
      tracing::debug!("run {}: {refused}", run.id);
    }
    // The actor's tasks and VM, if it started, stop.
    run.cancel.cancel();
    run.tasks.close();
    run.tasks.wait().await;
    self.release_executors(run).await;
    crate::sync::end(self, run).await;
    actor::remove_sockets(self, &run.profile.actor, &run.dir);
    self.runs.end(&run.id);
    self.evict_run_processes(&run.id);
    let actor_runner = lock(&run.actor_runner).clone();
    self.record_failure(&run.id, request, run.created_ms, &run.trace, error, actor_runner).await;
  }

  /// Keeps a failed create as a failed run in `state.db`, and records
  /// why.
  async fn record_failure(
    &self,
    id: &str,
    request: &NewRun,
    created_ms: i64,
    trace: &Dispatch,
    error: &anyhow::Error,
    actor_runner: Option<String>,
  ) {
    tracing::warn!("run {id} failed: {error:#}");
    let or_id = |value: &str| {
      if value.is_empty() {
        id.to_string()
      } else {
        value.to_string()
      }
    };
    let record = RunRecord {
      id: id.to_string(),
      name: or_id(&request.name),
      group: or_id(&request.group),
      profile_name: request.profile_name.clone(),
      profile_yaml: request.profile_yaml.clone(),
      state: RunState::Failed,
      created_ms,
      updated_ms: now_ms(),
      actor_exit: None,
      failure: Some(format!("{error:#}")),
      actor_runner,
      snapshot: None,
    };
    if let Err(e) = self.state.save_run(&record).await {
      tracing::warn!("run {id}: cannot write it to state.db: {e:#}");
    }
    emit(
      trace,
      &Event::RunFail(RunFail {
        reason: format!("{error:#}"),
      }),
    );
    // `needy report` right after the failed create must find the reason.
    trace.flush().await;
  }

  /// Gives back what a run whose actor exited holds: it mirrors out,
  /// releases its executors and removes the actor's sockets. The run
  /// stays listed as finished or failed until it is stopped, which then has
  /// nothing left to release.
  pub(crate) async fn finish_run(&self, run: &Run) {
    run.close_gateway();
    self.save_run(run).await;
    files::mirror_out(run, &files::HostFilesPolicy::from_config(&self.config)).await;
    self.release_executors(run).await;
    crate::sync::end(self, run).await;
    actor::remove_sockets(self, &run.profile.actor, &run.dir);
    self.evict_run_processes(&run.id);
  }

  /// Stops a running or finished run: its actor as `mode` says, then its
  /// tasks, mirror-out, its executors, its trace. `by` is who asked; `None`
  /// when the control plane stops it on its own, as at shutdown. Returns how
  /// the stop ended a running actor.
  /// [`Runs::stop`] enters here; [`Self::complete_stop`] persists the result
  /// and releases resources once, while overlapping callers wait.
  pub(crate) async fn stop_run(&self, run: &Arc<Run>, by: Option<Principal>, mode: StopMode) -> Result<Option<ActorStop>, ControlError> {
    // The caller may disappear at any await, including halfway through
    // releasing an executor. Keep admitted cleanup on the daemon's tracker.
    let daemon = self.clone();
    let run = run.clone();
    self
      .tasks
      .spawn(async move { daemon.stop_owned(&run, by, mode).await })
      .await
      .map_err(|error| ControlError::Failed(format!("stop task failed: {error}")))?
  }

  /// The daemon-owned stop task serializes cleanup with other callers and recovery.
  async fn stop_owned(&self, run: &Arc<Run>, by: Option<Principal>, mode: StopMode) -> Result<Option<ActorStop>, ControlError> {
    // Hold ownership through persistence and executor release, not just the
    // state transition. A waiter may retain an Arc after runs.end removes it.
    // TODO: Escalating an in-progress graceful stop with --now needs separate
    // stop-intent coordination; revisit when the owner requests that slice.
    let mut complete = run.stop_complete.lock().await;
    if *complete {
      return Ok(None);
    }
    let stopping = match run.state.advance(RunState::Stopping) {
      Ok(_) => true,
      Err(Refused {
        from: RunState::Stopped,
        ..
      }) => false,
      // No other stop owns the lock. Continue any accepted cleanup checkpoint
      // instead of reopening work (recovery normally uses resume_stop).
      Err(Refused {
        from: RunState::Stopping,
        ..
      }) => true,
      // The actor finished or failed first and that state stays; ending
      // released its executors already.
      Err(Refused {
        from: RunState::Finished | RunState::Failed,
        ..
      }) => false,
      Err(refused) => return Err(ControlError::Failed(format!("run {}: {refused}", run.id))),
    };
    if stopping {
      self.save_run(run).await;
    }
    let result = self.complete_stop(run, by, mode, stopping).await;
    *complete = result.is_ok();
    result
  }

  /// Completes a stop admitted by an earlier control instance. Its durable
  /// `stopping` state remains authoritative throughout recovery; this path
  /// never reopens the invocation to work or attempts a running transition.
  pub(crate) async fn resume_stop(&self, run: &Arc<Run>) -> Result<Option<ActorStop>, ControlError> {
    let mut complete = run.stop_complete.lock().await;
    if *complete {
      return Ok(None);
    }
    if run.state.get() != RunState::Stopping {
      return Err(ControlError::Failed(format!("run {} has no accepted stop to resume", run.id)));
    }
    let result = self.complete_stop(run, None, StopMode::Now, true).await;
    *complete = result.is_ok();
    result
  }

  /// The common completion after fresh stop admission or restored intent.
  async fn complete_stop(
    &self,
    run: &Arc<Run>,
    by: Option<Principal>,
    mode: StopMode,
    stopping: bool,
  ) -> Result<Option<ActorStop>, ControlError> {
    let actor = if stopping {
      self.end_actor(run, mode).await
    } else {
      None
    };
    // The relays of the run's commands and its actor's tasks stop, and an
    // actor still running is killed.
    run.cancel.cancel();
    run.close_gateway();
    run.tasks.close();
    run.tasks.wait().await;
    files::mirror_out(run, &files::HostFilesPolicy::from_config(&self.config)).await;
    if stopping && let Err(refused) = run.state.advance(RunState::Stopped) {
      tracing::warn!("run {}: {refused}", run.id);
    }
    self.release_executors(run).await;
    crate::sync::end(self, run).await;
    run.emit(&Event::RunStop(RunStop {
      ended: stopping,
      by,
      actor: actor.clone(),
    }));
    // `needy report` right after the stop must see it, and the timing
    // summary is written now.
    run.trace.flush().await;
    actor::remove_sockets(self, &run.profile.actor, &run.dir);
    self.save_run(run).await;
    self.runs.end(&run.id);
    self.evict_run_processes(&run.id);
    Ok(actor)
  }

  /// Ends the running actor of a run being stopped, as `mode` says, and
  /// returns how; `None` when it had none or it had exited already.
  /// Gracefully, the guest that waits for it on its control stream
  /// (`GuestControl::Stop`) signals the
  /// driving program, mirrors out and ends, which the stop waits for up to
  /// the grace period and [`Config::mirror_out_wait`](crate::Config). An
  /// actor that does not end by then, or whose guest does not wait, is left
  /// to the stop's kill.
  async fn end_actor(&self, run: &Run, mode: StopMode) -> Option<ActorStop> {
    if matches!(run.actor.get(), None | Some(ActorState::Exited)) {
      return None;
    }
    let grace = match mode {
      StopMode::Now => {
        return Some(ActorStop::Forced {
          reason: "asked to stop at once".into(),
        });
      }
      StopMode::Graceful { grace } => grace,
    };
    if !run.stop_request.ask(grace) {
      let reason =
        "the actor's guest was not waiting for a stop: it had not finished starting, or its guest needy is older than graceful stops";
      tracing::warn!("run {}: {reason}; killing the actor", run.id);
      return Some(ActorStop::Forced {
        reason: reason.into(),
      });
    }
    let bound = grace + self.config.mirror_out_wait;
    match tokio::time::timeout(bound, run.actor.exited()).await {
      Ok(()) => Some(ActorStop::Graceful),
      Err(_) => {
        let reason = format!(
          "the actor did not end within {:.1} s (the grace period and {:.1} s for its mirror-out)",
          bound.as_secs_f64(),
          self.config.mirror_out_wait.as_secs_f64()
        );
        tracing::warn!("run {}: {reason}; killing the actor", run.id);
        Some(ActorStop::Forced { reason })
      }
    }
  }

  /// Ends the processes the run started on its executors, such as
  /// detached commands and a workspace mount's `sftp-server`, then gives
  /// the executors back. A runner ends the run's processes itself when told
  /// the run ended (`EndRun`); the control host's executors are asked
  /// process by process.
  async fn release_executors(&self, run: &Run) {
    let instances = run.take_executors();
    // Instances that share an executor run the same processes.
    let mut asked: Vec<(&'static str, &str)> = Vec::new();
    for instance in instances.values() {
      let executor = (instance.handle.driver, instance.handle.id.as_str());
      if asked.contains(&executor) {
        continue;
      }
      asked.push(executor);
      match instance.on_runner() {
        Some(runner) => self.end_on_runner(&run.id, runner).await,
        None => {
          self.end_on_control_host(&run.id, instance).await;
        }
      }
    }
    // Closing this private link makes an online holder reconnect and learn
    // its invocation ended, even when no user processes remain on it.
    match self.state.client_execution_for_run(&run.id).await {
      Ok(Some(holder)) => self.links.close(&holder),
      Ok(None) => {}
      Err(error) => tracing::warn!("run {}: cannot read its client holder for cleanup: {error}", run.id),
    }
    for instance in instances.values() {
      self.advance_instance(&run.id, &store::executor_instance(&run.id, &instance.name), InstanceState::Released, now_ms()).await;
      self.pool.release(instance).await;
    }
  }

  /// Kills the run's processes on an executor of the control host, which
  /// does not know runs: by listing them and killing each. Returns whether
  /// admission closure and every requested process cleanup succeeded.
  pub(crate) async fn end_on_control_host(&self, run: &str, instance: &Instance) -> bool {
    let mut completed = true;
    if instance.handle.driver == "native"
      && let Err(error) = self.holder.end_run(run).await
    {
      tracing::warn!("run {}: cannot close native process admission: {error:#}", run);
      completed = false;
    }
    let request = ListProcessesRequest {
      run_id: run.to_owned(),
      ..Default::default()
    };
    let processes = match instance.handle.executor.list_processes(request).await {
      Ok(list) => list.processes,
      Err(status) => {
        tracing::warn!("run {}: cannot list its processes on executor {}: {}", run, instance.name, status.message());
        return false;
      }
    };
    let mut ended = Vec::new();
    for process in processes.iter().filter(|p| p.running) {
      // NOTICE: SIGKILL, as the executors' own shutdown uses: the run
      // is over, and a process that ignores SIGTERM would stay.
      let kill = KillProcessRequest {
        process_id: process.process_id.clone(),
        signal: "SIGKILL".into(),
      };
      match instance.handle.executor.kill_process(kill).await {
        Ok(()) => ended.push(process.process_id.clone()),
        Err(status) => {
          completed = false;
          tracing::warn!("run {}: cannot end process {} on executor {}: {}", run, process.process_id, instance.name, status.message())
        }
      }
    }
    self.record_ended(&processes, &ended).await;
    completed
  }

  /// Writes run `run` as it stands now to `state.db`.
  pub(crate) async fn save_run(&self, run: &Run) {
    if let Err(e) = self.state.save_run(&run.record(now_ms())).await {
      tracing::warn!("run {}: cannot write it to state.db: {e:#}", run.id);
    }
  }

  /// Records in `state.db` a run's new hold on an instance.
  pub(crate) async fn start_instance(&self, record: &InstanceRecord) {
    if let Err(e) = self.state.start_instance(record).await {
      tracing::warn!("run {}: cannot write instance {} to state.db: {e:#}", record.run, record.id);
    }
  }

  /// Node Authorizer: returns the active run `run_id` when `runner` is its
  /// bound remote actor runner AND `runner`'s current control-stream
  /// generation matches the binding.
  pub(crate) fn authorized_actor_run(&self, runner: &str, run_id: &str) -> Option<Arc<Run>> {
    let run = self.runs.exact(run_id)?;
    if matches!(run.state.get(), RunState::Finished | RunState::Stopped | RunState::Failed) {
      return None;
    }
    let (bound_runner, bound_link_id) = run.actor_runner_binding()?;
    if bound_runner != runner {
      return None;
    }
    let current_link_id = self.links.current_id(runner)?;
    (current_link_id == bound_link_id).then_some(run)
  }

  pub(crate) fn run_dir(&self, id: &str) -> PathBuf {
    self.config.state_dir.join("runs").join(id)
  }

  /// Where the host-side workspace mounts of run `id` go
  /// (`needy_core_actor::driver::Start::mounts_dir`): the runtime
  /// directory, private to the daemon's account, and not the run's
  /// directory, which a workspace often contains.
  // NOTICE: the default workspace is the folder `run create` runs in, and
  // from `$HOME` that folder contains the state directory
  // (`~/.local/state/needy`); a mount point there contains itself, and any
  // walk of the workspace recursed through `mounts/0/...` without end.
  // `$XDG_RUNTIME_DIR` is outside the user's tree; where there is none
  // (macOS, a session without logind) the runtime directory is the state
  // directory and `workspace::warn_contains_mounts` says so. Nothing here
  // is a socket, so the path's length does not matter.
  pub(crate) fn run_mounts_dir(&self, id: &str) -> PathBuf {
    self.config.runtime_dir.join("mounts").join(id)
  }

  /// Starts the trace of run `id` with the sinks `config` selects; the
  /// default sinks when the profile could not be read.
  pub(crate) fn run_trace(&self, id: &str, config: Option<&needy_config::profile::Trace>) -> Dispatch {
    self.run_trace_at(id, config, 0)
  }

  pub(crate) fn run_trace_at(&self, id: &str, config: Option<&needy_config::profile::Trace>, next_seq: u64) -> Dispatch {
    let default = needy_config::profile::Trace::default();
    let config = config.unwrap_or(&default);
    let mut sinks: Vec<Box<dyn Sink>> = Vec::new();
    // A sink listed twice is written once.
    let selected: BTreeSet<TraceSink> = config.sinks.iter().copied().collect();
    for sink in selected {
      match sink {
        TraceSink::Sqlite => sinks.push(Box::new(self.traces.sink())),
        TraceSink::Jsonl => {
          let path = self.run_dir(id).join("trace.jsonl");
          match Jsonl::create(&path) {
            Ok(jsonl) => sinks.push(Box::new(jsonl)),
            Err(e) => tracing::warn!("run {id}: the trace goes without JSONL: {e}"),
          }
        }
      }
    }
    Dispatch::resume(
      id,
      sinks,
      needy_trace::Options {
        capacity: TRACE_QUEUE,
        version: event::SCHEMA_VERSION,
        timing: config.timing,
      },
      next_seq,
    )
  }
}

/// The row of `run`'s hold on the executor `instance` created at `site`.
fn executor_record(run: &Run, instance: &Instance, site: &Site) -> InstanceRecord {
  InstanceRecord {
    id: store::executor_instance(&run.id, &instance.name),
    run: run.id.clone(),
    name: instance.name.clone(),
    kind: InstanceKind::Executor,
    runner: match site {
      Site::Runner { name, .. } => Some(name.clone()),
      Site::ControlHost => None,
    },
    driver: instance.handle.driver.to_string(),
    handle: instance.handle.id.clone(),
    pid: None,
    state: InstanceState::Running,
    created_ms: now_ms(),
    ended_ms: None,
  }
}

/// Fails a create whose run's token was cancelled, which only the
/// daemon's shutdown does while a run is created.
fn unwinding(run: &Run) -> Result<()> {
  if run.cancel.is_cancelled() {
    bail!("the daemon shut down while the run was being created");
  }
  Ok(())
}

/// Reads and checks the profile of a run about to be created. The
/// client resolved it, so it names no file to read.
// NOTICE: a profile with relative paths, which a client did not resolve,
// would have them resolve against the daemon's working directory; no base
// directory is set, so they stay relative and fail visibly.
fn load_profile(id: &str, request: &NewRun) -> Result<Profile> {
  let source = Source::text(request.profile_yaml.clone(), PathBuf::new());
  let mut profile = needy_config::profile::load(&source)?;
  crate::workspace::default(&mut profile, &request.client_dir, request.on_control_host, &source)?;
  let findings = validate::profile(&profile);
  for finding in findings.iter().filter(|f| f.severity == Severity::Warning) {
    tracing::warn!("run {id}: profile {finding}");
  }
  let errors: Vec<&str> = findings.iter().filter(|f| f.severity == Severity::Error).map(|f| f.message.as_str()).collect();
  if !errors.is_empty() {
    bail!("invalid profile: {}", errors.join("; "));
  }
  Ok(profile)
}

// ------------------------------------------------------------------ API

#[async_trait::async_trait]
impl Runs for Daemon {
  async fn prepare_client_execution(
    &self,
    host: needy_api_server::control::RunnerHost,
  ) -> Result<needy_api_server::control::ClientExecution, ControlError> {
    self.admit_work()?;
    let (holder, run, capability) = self.state.prepare_client_execution(now_ms()).await.map_err(|e| failed(e.into()))?;
    lock(&self.runner_hosts).insert(holder.clone(), host);
    Ok(needy_api_server::control::ClientExecution {
      run,
      holder,
      capability: capability.into_string(),
    })
  }

  async fn create(&self, request: NewRun) -> Result<RunInfo, ControlError> {
    // Shutdown waits for creates in progress to end or unwind.
    let run = self
      .creates
      .track_future(async {
        self.admit_work()?;
        self.create_run(request).await.map_err(failed)
      })
      .await?;
    Ok(run.info())
  }

  async fn get(&self, id: &str) -> Result<RunInfo, ControlError> {
    self.runs.find_info(id).await
  }

  async fn list(&self) -> Result<Vec<RunInfo>, ControlError> {
    self.runs.list().await
  }

  async fn stop(&self, id: &str, by: Principal, mode: StopMode) -> Result<Option<ActorStop>, ControlError> {
    let run = match self.runs.find(id) {
      Ok(run) => run,
      // A stop removes the run from the live runs, but `run ls` still lists
      // it from `state.db`: stopping it again has nothing left to end.
      Err(ControlError::NotFound(_)) => {
        let info = self.runs.find_info(id).await?;
        if matches!(info.state, RunState::Stopped | RunState::Finished | RunState::Failed) {
          return Ok(None);
        }
        return Err(no_such_run());
      }
      Err(e) => return Err(e),
    };
    self.stop_run(&run, Some(by), mode).await
  }

  async fn logs(&self, id: &str, follow: bool) -> Result<Logs, ControlError> {
    let info = self.runs.find_info(id).await?;
    // The actor's driver writes its console here (Firecracker: the guest's
    // serial console).
    let path = driver::log(&self.run_dir(&info.id));
    let live = self.runs.exact(&info.id).filter(|run| follow && run.state.get() == RunState::Running);
    let Some(run) = live else {
      // The output so far: a run that ended writes nothing more.
      return match tokio::fs::read(&path).await {
        Ok(bytes) => Ok(Box::pin(tokio_stream::iter([Ok(bytes)]))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(
          ControlError::NotFound(format!("run {id} has no actor console")).with_diagnostic("run.no_console", [("run".into(), id.into())]),
        ),
        Err(e) => Err(ControlError::Internal(format!("cannot read {}: {e}", path.display()))),
      };
    };
    Ok(follow_console(run, path))
  }

  async fn events(&self, run: &str) -> Result<RunEvents, ControlError> {
    let db = self.config.state_dir.join("trace.db");
    let mut loaded = load_trace(&db, run).await?;
    // A live run's last events may still be queued for the sinks.
    if let Some(live) = self.runs.exact(&loaded.run) {
      live.trace.flush().await;
      loaded = load_trace(&db, &loaded.run).await?;
    }
    let events = loaded
      .events
      .into_iter()
      .map(|event| StoredEvent {
        seq: event.seq,
        time_ms: event.time_ms,
        kind: event.kind,
        version: event.version,
        payload: event.payload.get().to_string(),
      })
      .collect();
    Ok(RunEvents {
      run: loaded.run,
      events,
    })
  }

  async fn decide(&self, run: &str, ctx: ExecContext) -> Result<Route, ControlError> {
    let run = self.runs.find(run)?;
    run.touch_activity();
    Ok(routing::route(&run, ctx).await)
  }

  async fn check(&self, profile: ProfileToCheck) -> Result<ProfileCheck, ControlError> {
    self.check_profile(profile).await
  }

  async fn add_fault(&self, run: &str, name: &str, fault_yaml: &str, by: Principal) -> Result<FaultAdded, ControlError> {
    Daemon::add_fault(self, run, name, fault_yaml, by).await
  }

  async fn faults(&self, run: &str) -> Result<RunFaults, ControlError> {
    Daemon::faults(self, run).await
  }

  async fn remove_fault(&self, run: &str, name: &str, by: Principal) -> Result<String, ControlError> {
    Daemon::remove_fault(self, run, name, by).await
  }

  async fn authorize_actor_runner(&self, runner: &str, run_id: &str) -> Result<bool, ControlError> {
    Ok(self.authorized_actor_run(runner, run_id).is_some())
  }
}

/// A route list as init is told it: the names, or `*` for every exec.
pub fn route_list(names: Option<Vec<String>>) -> Vec<String> {
  names.unwrap_or_else(|| vec!["*".into()])
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
