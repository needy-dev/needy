//! The exec relay, through `api-server`'s `Processes` trait: places a
//! command, forwards its resolved capacity policy, opens the upstream exec stream
//! there, and relays both ways through the stream filters installed for the
//! run. A run's relays are its tasks and stop with it; a relay
//! outside any run is the daemon's.

mod filter;
mod terminals;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use needy_api_client::exec::{self as client_exec, ExecStream};
use needy_api_client::proto::v1::{ExecAttach, KillProcessRequest, ListProcessesRequest};
use needy_api_server::control::{ControlError, ExecFault, ExecInput, ExecOpen, ExecOutput, Inputs, Outputs, ProcessInfo, Processes};
use needy_api_server::protocol::domain;
use needy_common::time::now_ms;
use needy_core::event::{Event, ExecExit, ExecKill, ExecStart, TermFallback};
use needy_core::intercept::file::{Later, StreamFilter};
use needy_core::types::{Origin, Principal};
use needy_trace::Dispatch;
use tokio::sync::mpsc;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::pool::Instance;
use crate::run::{self, Run};
use crate::{Daemon, actor};
use crate::{routing, store};

type Sender = mpsc::Sender<Result<ExecOutput, ControlError>>;

/// Where a filtered stream's held bytes wait: tasks of the run, which end
/// with it.
#[derive(Clone)]
struct Timers {
  tasks: TaskTracker,
  cancel: CancellationToken,
}

impl Timers {
  /// Sends `later`'s bytes to the caller after its delay; at once, in
  /// order, when it has none.
  async fn send(&self, out_tx: &Sender, later: Later) -> bool {
    if later.after.is_zero() {
      return out_tx.send(Ok(ExecOutput::Stdout(later.bytes))).await.is_ok();
    }
    let out_tx = out_tx.clone();
    self.tasks.spawn(self.cancel.clone().run_until_cancelled_owned(async move {
      tokio::time::sleep(later.after).await;
      // A caller that left waits for nothing.
      if out_tx.send(Ok(ExecOutput::Stdout(later.bytes))).await.is_err() {
        tracing::debug!("exec relay: the client left before a delayed reply");
      }
    }));
    true
  }
}

/// An executor's error, relayed with the same meaning.
fn relayed(e: needy_api_client::Error) -> ControlError {
  use needy_api_client::Kind;
  let message = e.to_string();
  let diagnostic = if e.kind() == Kind::Unauthenticated {
    Some(needy_api_server::control::Diagnostic {
      reason: "executor.authentication_failed".into(),
      facts: Default::default(),
    })
  } else {
    e.diagnostic().and_then(domain::diagnostic)
  };
  let error = match e.kind() {
    Kind::Denied => ControlError::Denied {
      message,
      events: e
        .refusal()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|event| needy_core::event::Event::decode(&event.kind, needy_core::event::SCHEMA_VERSION, &event.payload).ok())
        .collect(),
    },
    // The executor refused the daemon's own token; to the daemon's caller
    // the executor is unavailable, not the command refused.
    Kind::Unauthenticated => ControlError::Unavailable(message),
    Kind::NotFound => ControlError::NotFound(message),
    Kind::Invalid => ControlError::Invalid(message),
    Kind::Failed => ControlError::Failed(message),
    Kind::Exhausted => ControlError::Exhausted(message),
    // The executor's stream ended before the process exited.
    Kind::Unavailable | Kind::Ended => ControlError::Unavailable(message),
    Kind::Other => ControlError::Internal(message),
  };
  match diagnostic {
    Some(diagnostic) => ControlError::Diagnostic {
      error: Box::new(error),
      diagnostic,
    },
    None => error,
  }
}

/// A process the daemon has seen: where it runs, and who started it.
// NOTICE: executors do not keep a process's origin, so the daemon that
// relayed the start is the only one that knows it, in memory and, for a
// run's process, in `state.db`. A process this daemon only listed, such as
// one on a remote executor another daemon started, has no origin.
#[derive(Clone)]
pub(crate) struct Known {
  instance: Arc<Instance>,
  /// The executor it is listed under: the instance's name, or the
  /// executor `state.db` recorded for a run's process this daemon did not
  /// relay in this life, which a runner's machine lists.
  name: String,
  origin: Option<Origin>,
  /// The run whose trace records signals sent to it; `None` outside runs.
  run: Option<String>,
}

/// What the relay asks the instance for.
enum Upstream {
  Start(needy_api_server::control::ExecSpec),
  ActorStart(needy_api_server::control::ExecSpec),
  Attach {
    process: String,
    replay: bool,
    window: Option<needy_api_server::control::WindowSize>,
    read_only: bool,
    clipboard: bool,
  },
}

/// One relayed stream's output side.
struct Relay {
  instance: Arc<Instance>,
  /// The run's trace; an exec without a run has no profile, so no
  /// chaos and no trace.
  trace: Option<Dispatch>,
  /// `None` for an attach, which records nothing.
  origin: Option<Origin>,
  /// The run whose executor runs the process, which `state.db` records it
  /// under; `None` outside a run and for an attach.
  run: Option<String>,
  /// Who asked for the command; `None` for an attach and for the control
  /// plane's own.
  by: Option<Principal>,
  argv: Vec<String>,
  /// The process keeps running when the caller leaves: it started detached,
  /// or the caller sent `detach`.
  detach: Arc<AtomicBool>,
  filter: Option<Arc<dyn StreamFilter>>,
  /// Where the filter's held bytes wait; set with `filter`.
  timers: Option<Timers>,
  /// Live run whose `last_activity_ms` is refreshed on process output.
  activity: Option<Arc<Run>>,
  requested: Instant,
}

impl Daemon {
  /// The instance where a command outside any run executes: the runner
  /// `runner`'s machine, this machine, or the one pooled instance of
  /// executor `name`.
  async fn outside_run(&self, name: &str, runner: &str) -> Result<Arc<Instance>, ControlError> {
    if !runner.is_empty() {
      if !name.is_empty() {
        return Err(ControlError::Invalid("name an executor or a runner, not both".into()));
      }
      return self.runner_instance(runner).await;
    }
    match name {
      "" | "local" => Ok(self.local.clone()),
      name => {
        let instance = self.pool.named(name).await?;
        if let Some(runner) = instance.on_runner() {
          self.require_shared_runner(runner).await?;
        }
        Ok(instance)
      }
    }
  }

  /// Private client holders are selected by their invocation's binding,
  /// never by a transport name supplied to a standalone command.
  async fn require_shared_runner(&self, runner: &str) -> Result<(), ControlError> {
    if self.state.client_execution(runner).await.map_err(|error| crate::runners::control_error(error, false))?.is_some() {
      return Err(ControlError::Invalid("client execution holders are available only through their bound run".into()));
    }
    Ok(())
  }

  /// A connected runner's machine. A runner that is online (`runner ls`)
  /// but whose control stream is not open, as right after it joined or
  /// while it connects again, is waited for up to one heartbeat interval,
  /// within which an online runner dials; any other that is not connected
  /// fails at once.
  async fn runner_instance(&self, runner: &str) -> Result<Arc<Instance>, ControlError> {
    self.require_shared_runner(runner).await?;
    if self.links.get(runner).is_none()
      && !(self.runner_online(runner).await && self.links.connected(runner, self.config.heartbeat_interval).await.is_some())
    {
      return Err(
        ControlError::Unavailable(crate::link::not_connected(runner))
          .with_diagnostic("runner.not_connected", [("runner".into(), runner.into())]),
      );
    }
    Ok(Instance::runner(runner, &self.links))
  }

  /// The driving program of run `id`'s actor, on its terminal: the
  /// process the actor's process service runs. Also resolves active image
  /// edit sessions by their session ID.
  async fn driving_program(&self, id: &str) -> Result<(String, Known), ControlError> {
    if let Some(session) = self.images.edit_session(id) {
      let instance = session.terminal().await?;
      let listed = instance.handle.executor.list_processes(ListProcessesRequest::default()).await.map_err(|s| relayed(s.into()))?;
      let Some(process) = listed.processes.into_iter().find(|p| p.tty) else {
        return Err(ControlError::Unavailable(format!("edit session {id} serves no terminal")));
      };
      let known = self.sighted(&process.process_id, &instance, None, None).await;
      return Ok((process.process_id, known));
    }
    let run = self.runs.find_open(id).await?;
    if run.tty.is_none() {
      return Err(
        ControlError::Failed(format!("the driving program of run {} has no terminal; create the run with `needy run create -t`", run.id))
          .with_diagnostic("run.no_terminal", [("run".into(), run.id.clone())]),
      );
    }
    let instance = run.terminal.get_or_try_init(|| actor::terminal(self, &run)).await?.clone();
    let listed = instance.handle.executor.list_processes(ListProcessesRequest::default()).await.map_err(|s| relayed(s.into()))?;
    let Some(process) = listed.processes.into_iter().find(|p| p.tty) else {
      return Err(ControlError::Unavailable(format!("the actor of run {} serves no terminal", run.id)));
    };
    let known = self.sighted(&process.process_id, &instance, None, Some(run.id.clone())).await;
    Ok((process.process_id, known))
  }

  fn process(&self, process: &str) -> Result<Known, ControlError> {
    let processes = needy_common::sync::lock(&self.processes);
    processes.get(process).cloned().ok_or_else(|| {
      ControlError::NotFound("no such process".into()).with_diagnostic("process.not_found", [("process".into(), process.into())])
    })
  }

  /// What the daemon knows of `process`, which `instance` listed: what it
  /// keeps in memory, or else what `state.db` recorded of a run's process
  /// (its executor and origin) or `instance` and `origin`, which are then
  /// kept.
  async fn sighted(&self, process: &str, instance: &Arc<Instance>, origin: Option<Origin>, run: Option<String>) -> Known {
    if let Ok(known) = self.process(process) {
      return known;
    }
    // TODO(process-origin): `state.db` records only runs' processes, so one
    // outside any run is listed without its origin after a restart.
    // Recording those too waits for the owner to want them in `state.db`.
    let recorded = match &run {
      Some(_) => self.recorded(process).await,
      None => None,
    };
    let (name, origin) = match recorded {
      Some((name, recorded)) => (name, recorded.or(origin)),
      None => (instance.name.clone(), origin),
    };
    let mut processes = needy_common::sync::lock(&self.processes);
    processes
      .entry(process.to_string())
      .or_insert_with(|| Known {
        instance: instance.clone(),
        name,
        origin,
        run,
      })
      .clone()
  }

  /// The executor and origin `state.db` recorded for a run's `process`.
  async fn recorded(&self, process: &str) -> Option<(String, Option<Origin>)> {
    let record = match self.state.process(process).await {
      Ok(record) => record?,
      Err(e) => {
        tracing::debug!("state.db: cannot read process {process}: {e:#}");
        return None;
      }
    };
    let instances = match self.state.instances_of(&record.run).await {
      Ok(instances) => instances,
      Err(e) => {
        tracing::debug!("state.db: cannot read the instances of run {}: {e:#}", record.run);
        return None;
      }
    };
    let name = instances.into_iter().find(|i| i.id == record.instance)?.name;
    Some((name, record.origin))
  }

  /// Records the instance of `process` and, when this daemon started it, its
  /// origin; a later sighting without an origin keeps the one recorded.
  pub(crate) fn remember(&self, process: &str, instance: &Arc<Instance>, origin: Option<Origin>, run: Option<String>) {
    let mut processes = needy_common::sync::lock(&self.processes);
    let origin = origin.or_else(|| processes.get(process).and_then(|known| known.origin));
    let run = run.or_else(|| processes.get(process).and_then(|known| known.run.clone()));
    processes.insert(
      process.to_string(),
      Known {
        instance: instance.clone(),
        name: instance.name.clone(),
        origin,
        run,
      },
    );
  }

  /// Removes every remembered process belonging to `run` so `Daemon::processes`
  /// does not retain `Arc<Instance>` handles after the run completes cleanup.
  pub(crate) fn evict_run_processes(&self, run: &str) {
    let mut processes = needy_common::sync::lock(&self.processes);
    processes.retain(|_, known| known.run.as_deref() != Some(run));
  }
}

#[async_trait::async_trait]
impl Processes for Daemon {
  async fn exec(&self, open: ExecOpen, input: Inputs) -> Result<Outputs, ControlError> {
    let requested = Instant::now();
    let actor_start = matches!(&open, ExecOpen::ActorStart(_));
    let (run, relay, decided, upstream) = match open {
      ExecOpen::Start(mut spec) | ExecOpen::ActorStart(mut spec) => {
        self.admit_work()?;
        if actor_start && (spec.run.is_empty() || !spec.executor.is_empty() || !spec.runner.is_empty() || spec.origin != Origin::Cli) {
          return Err(ControlError::Invalid("an actor program requires a run, CLI origin, and no executor or runner".into()));
        }
        let origin = spec.origin;
        // The run comes from the start request, never from a lookup by
        // an empty ID.
        let run: Option<Arc<Run>> = match spec.run.as_str() {
          "" => None,
          _ if !spec.runner.is_empty() => {
            return Err(ControlError::Invalid("a command in a run is placed by the run's rules; name a run or a runner, not both".into()));
          }
          id => Some(self.runs.find_open(id).await?),
        };
        let mount = run.as_ref().and_then(|run| crate::sync::mount_instance(self, run, &spec));
        let synced = mount.is_some();
        let (instance, decided) = match &run {
          Some(run) if actor_start => {
            if run.tty.is_none() {
              return Err(ControlError::Failed("actor programs require a run created with -t".into()));
            }
            let instance = run.terminal.get_or_try_init(|| actor::terminal(self, run)).await?.clone();
            (instance, Vec::new())
          }
          // A mount of a per-run copy runs on this machine, not on one of
          // the run's executors.
          Some(_) if let Some(instance) = mount => (instance?, Vec::new()),
          Some(run) => match routing::place(run, &mut spec).await? {
            (routing::Placed::Run(instance), decided) => (instance, decided),
            (routing::Placed::Fault(fault), decided) => return Ok(faulted(run, fault, decided)),
          },
          None => (self.outside_run(&spec.executor, &spec.runner).await?, Vec::new()),
        };
        if spec.cwd.is_empty() && !instance.handle.workspace.is_empty() {
          spec.cwd = instance.handle.workspace.clone();
        }
        spec.run = run.as_ref().map(|s| s.id.clone()).unwrap_or_default();
        let relay = Relay {
          instance,
          trace: run.as_ref().map(|s| s.trace.clone()),
          origin: Some(origin),
          run: run.as_ref().map(|r| r.id.clone()),
          by: spec.by.clone(),
          argv: spec.argv.clone(),
          detach: Arc::new(AtomicBool::new(spec.detach)),
          filter: if actor_start {
            None
          } else if synced {
            // The control host's `sftp-server` serves every path this
            // daemon's account can reach; the jail keeps the mount in its
            // per-run copy.
            Some(Arc::new(needy_core::intercept::file::jail::Jail::new(&spec.cwd)) as Arc<dyn StreamFilter>)
          } else {
            run.as_ref().and_then(|s| filter::install(s, origin, &spec.cwd))
          },
          timers: run.as_ref().map(|run| Timers {
            tasks: run.tasks.clone(),
            cancel: run.cancel.clone(),
          }),
          activity: run.clone(),
          requested,
        };
        if let Some(run) = &run {
          run.touch_activity();
        }
        let upstream = if actor_start {
          Upstream::ActorStart(spec)
        } else {
          Upstream::Start(spec)
        };
        (run, relay, decided, upstream)
      }
      ExecOpen::Attach {
        process,
        run,
        replay,
        window,
        read_only,
        clipboard,
      } => {
        let (process, known) = match (process.as_str(), run.as_str()) {
          ("", "") => return Err(ControlError::Invalid("name a process or a run".into())),
          ("", run) => self.driving_program(run).await?,
          (process, "") => (process.to_string(), self.process(process)?),
          _ => return Err(ControlError::Invalid("name a process or a run, not both".into())),
        };
        // An attach forwards the caller's input: keystrokes in an SFTP or tar
        // stream corrupt it, and its output is binary.
        if let Some(origin) = known.origin.filter(|o| o.is_internal()) {
          return Err(
            ControlError::denied(format!("process {process} is needy's own (origin {origin}); it cannot be attached")).with_diagnostic(
              "process.internal_attach_denied",
              [
                ("process".into(), process.clone()),
                ("origin".into(), origin.to_string()),
              ],
            ),
          );
        }
        // An attach shares the process's run lifetime even though it adds
        // no second exec record to that run's trace or state.db.
        let owner = known.run.as_deref().and_then(|id| self.runs.exact(id));
        if let Some(run) = &owner {
          run.touch_activity();
        }
        let relay = Relay {
          instance: known.instance,
          trace: None,
          origin: None,
          run: None,
          by: None,
          argv: Vec::new(),
          detach: Arc::new(AtomicBool::new(false)),
          filter: None,
          timers: None,
          activity: owner.clone(),
          requested,
        };
        (
          owner,
          relay,
          Vec::new(),
          Upstream::Attach {
            process,
            replay,
            window,
            read_only,
            clipboard: clipboard && !read_only,
          },
        )
      }
    };
    let (out_tx, out_rx) = mpsc::channel(64);
    for event in decided {
      out_tx.send(Ok(ExecOutput::Trace(event))).await.map_err(|_| ControlError::Internal("exec output channel closed".into()))?;
    }
    let executor = &*relay.instance.handle.executor;
    // A run's command that no path map (nor `host_fs` identity projection)
    // covers keeps the actor's directory.
    let unmapped_cwd = match (&run, &upstream) {
      (Some(run), Upstream::Start(spec))
        if routing::unmapped(&relay.instance, &spec.cwd) && !crate::host_fs::covers_path(run, &relay.instance.name, &spec.cwd) =>
      {
        Some(spec.cwd.clone())
      }
      _ => None,
    };
    let read_only = matches!(
      upstream,
      Upstream::Attach {
        read_only: true,
        ..
      }
    );
    let open = async {
      match upstream {
        Upstream::ActorStart(spec) => ExecStream::start_actor(executor, domain::proto_exec_start(spec)).await,
        Upstream::Start(spec) => {
          let start = domain::proto_exec_start(spec);
          match relay.instance.capacity() {
            Some(capacity) => {
              ExecStream::start_limited(
                executor,
                needy_api_client::proto::v1::LimitedExecStart {
                  start: Some(start),
                  capacity: Some(capacity),
                },
              )
              .await
            }
            None => ExecStream::start(executor, start).await,
          }
        }
        Upstream::Attach {
          process,
          replay,
          window,
          read_only,
          clipboard,
        } => {
          let attach = ExecAttach {
            process_id: process,
            replay,
            window: window.map(domain::proto_window),
            read_only,
            run_id: String::new(),
            clipboard,
          };
          ExecStream::attach(executor, attach).await
        }
      }
    };
    let upstream = match &run {
      Some(run) => tokio::select! {
        biased;
        () = run.cancel.cancelled() => Err(needy_api_client::Error::Ended { reason: Some("run stopped while opening its executor stream".into()), diagnostic: None }),
        result = open => result,
      },
      None => open.await,
    }
    .map_err(relayed)
    .map_err(|error| match error {
      ControlError::Diagnostic {
        mut error,
        mut diagnostic,
      } => {
        diagnostic.facts.insert("executor".into(), relay.instance.name.clone());
        if let Some(runner) = relay.instance.on_runner() {
          diagnostic.facts.insert("runner".into(), runner.into());
        }
        if diagnostic.reason == "process.cwd_invalid" && unmapped_cwd.as_ref() == diagnostic.facts.get("cwd") {
          diagnostic.facts.insert("path_map".into(), "unmapped".into());
          if let ControlError::Failed(message) = &mut *error {
            *message =
              format!("{message}; executor {} has no path_map entry for it, so the command kept the actor's directory", relay.instance.name);
          }
        }
        ControlError::Diagnostic { error, diagnostic }
      }
      error => error,
    })?;
    // A run's relays stop with the run; the others when the daemon begins
    // to shut down.
    let (tasks, cancel) = match &run {
      Some(run) => (&run.tasks, &run.cancel),
      None => (&self.tasks, &self.outside_runs),
    };
    tasks.spawn(cancel.clone().run_until_cancelled_owned(forward_input(
      input,
      upstream.input(),
      relay.filter.clone(),
      relay.timers.clone(),
      relay.detach.clone(),
      relay.activity.clone(),
      read_only,
      out_tx.clone(),
    )));
    let daemon = self.clone();
    let cancel = cancel.clone();
    let owner = run.clone();
    tasks.spawn(async move {
      let ended = out_tx.clone();
      if cancel.run_until_cancelled(relay.run(daemon.clone(), upstream, out_tx)).await.is_none() {
        // The run stopped or the daemon is shutting down before the
        // process exited; the caller learns why before the stream closes.
        // NOTICE: `try_send`, so a caller that reads nothing cannot hold up
        // the stop, which waits for this task; it then sees the stream
        // close without the reason.
        if let Err(e) = ended.try_send(Ok(daemon.ended_stream(owner.as_deref()))) {
          tracing::debug!("exec relay: cannot say why the stream ends: {e}");
        }
      }
    });
    Ok(Box::pin(ReceiverStream::new(out_rx)))
  }

  async fn list(&self, run: &str, runner: &str) -> Result<Vec<ProcessInfo>, ControlError> {
    // An empty or unknown run lists every executor and connected runner;
    // the executors keep only the run's processes.
    let mut instances: Vec<Arc<Instance>> = if !runner.is_empty() {
      if !run.is_empty() {
        return Err(ControlError::Invalid("name a run or a runner, not both".into()));
      }
      vec![self.runner_instance(runner).await?]
    } else {
      match self.runs.find(run) {
        Ok(run) => run.executors().into_values().collect(),
        Err(_) => {
          let mut all = vec![self.local.clone()];
          all.extend(self.pool.instances().await);
          for runner in self.links.names() {
            if self.state.client_execution(&runner).await.map_err(|error| crate::runners::control_error(error, false))?.is_none() {
              all.push(Instance::runner(&runner, &self.links));
            }
          }
          all
        }
      }
    };
    if runner.is_empty() {
      for active in self.runs.live().into_iter().filter(|active| run.is_empty() || active.id == run) {
        if let Some(terminal) = active.terminal.get() {
          instances.push(terminal.clone());
        }
      }
    }
    let request = ListProcessesRequest {
      run_id: run.to_string(),
      ..Default::default()
    };
    let mut processes = Vec::new();
    // Instances that share one executor, such as this machine's `local` and
    // every native executor, list the same processes; each executor is
    // asked once.
    let mut asked: Vec<(&'static str, String)> = Vec::new();
    for instance in instances {
      let executor = (instance.handle.driver, instance.handle.id.clone());
      if asked.contains(&executor) {
        continue;
      }
      asked.push(executor);
      // An executor that does not answer has nothing to list, unless it
      // is the runner the caller named.
      match instance.handle.executor.list_processes(request.clone()).await {
        Ok(list) => {
          for p in list.processes {
            let mut p = domain::process_info(p);
            // A process is named by the instance it was started through;
            // one this daemon did not start, by the first that listed it.
            let known = self.sighted(&p.process, &instance, p.origin, Some(p.run.clone()).filter(|run| !run.is_empty())).await;
            p.executor = known.name.clone();
            p.origin = known.origin;
            processes.push(p);
          }
        }
        Err(status) if !runner.is_empty() => return Err(relayed(status.into())),
        Err(status) => tracing::debug!("executor {}: cannot list processes: {}", instance.name, status.message()),
      }
    }
    processes.sort_by_key(|p| p.started_ms);
    Ok(processes)
  }

  async fn terminals(&self) -> Result<needy_api_server::control::TerminalList, ControlError> {
    self.discover_terminals().await
  }

  async fn kill(&self, process: &str, signal: &str, by: Principal) -> Result<(), ControlError> {
    let known = self.process(process)?;
    let request = KillProcessRequest {
      process_id: process.to_string(),
      signal: signal.to_string(),
    };
    known.instance.handle.executor.kill_process(request).await.map_err(|s| relayed(s.into()))?;
    // A run that ended has closed its trace; its processes were ended with
    // it.
    if let Some(run) = known.run.as_deref().and_then(|run| self.runs.exact(run)) {
      run.emit(&Event::ExecKill(ExecKill {
        process: process.to_string(),
        executor: known.name.clone(),
        signal: signal.to_string(),
        by: Some(by),
      }));
    }
    Ok(())
  }
}

/// The stream of a command a chaos fault ends in place of running it, as
/// the caller would see a process that did so: the decision's events, the
/// fault's stderr, then its exit or death by its signal, or nothing until
/// the caller leaves or the run ends, for a hang.
fn faulted(run: &Arc<Run>, fault: ExecFault, decided: Vec<needy_core::event::Event>) -> Outputs {
  let (out_tx, out_rx) = mpsc::channel(decided.len() + 2);
  let cancel = run.cancel.clone();
  run.tasks.spawn(async move {
    let mut outputs: Vec<ExecOutput> = decided.into_iter().map(ExecOutput::Trace).collect();
    if !fault.stderr.is_empty() {
      outputs.push(ExecOutput::Stderr(fault.stderr.into_bytes()));
    }
    for output in outputs {
      if out_tx.send(Ok(output)).await.is_err() {
        return;
      }
    }
    let exit = if fault.hang {
      tokio::select! {
        () = out_tx.closed() => return,
        () = cancel.cancelled() => {
          // NOTICE: as for a relay the run ends, `try_send`, so the stop
          // does not wait for a caller that reads nothing.
          let ended = out_tx.try_send(Ok(ExecOutput::Ended { reason: "the run stopped".into(), diagnostic: None }));
          if let Err(e) = ended {
            tracing::debug!("exec relay: cannot say why the stream ends: {e}");
          }
          return;
        }
      }
    } else {
      needy_common::process::Exit {
        code: fault.exit,
        signal: fault.signal.unwrap_or_default(),
      }
    };
    if out_tx.send(Ok(ExecOutput::Exited(exit))).await.is_err() {
      tracing::debug!("exec relay: the client left before a fault's exit");
    }
  });
  Box::pin(ReceiverStream::new(out_rx))
}

/// Relays the caller's input to the process, through the stream's filter.
#[allow(clippy::too_many_arguments)]
async fn forward_input(
  mut input: Inputs,
  upstream: client_exec::Input,
  filter: Option<Arc<dyn StreamFilter>>,
  timers: Option<Timers>,
  detach: Arc<AtomicBool>,
  activity: Option<Arc<Run>>,
  read_only: bool,
  out_tx: Sender,
) {
  loop {
    // A caller that left sends nothing more, even when its input never
    // ended; the executor's stream closes without waiting for it.
    let next = tokio::select! {
      next = input.next() => next,
      () = out_tx.closed() => None,
    };
    let Some(mut message) = next else {
      break;
    };
    if let Some(run) = &activity
      && matches!(message, ExecInput::Stdin(_) | ExecInput::Signal(_) | ExecInput::Resize(_) | ExecInput::StageFile(_))
    {
      run.touch_activity();
    }
    if let (Some(filter), ExecInput::Stdin(bytes)) = (&filter, &message) {
      let filtered = filter.inbound(bytes);
      if let Some(run) = &activity {
        for fired in filtered.fired {
          run.emit(&Event::FaultInjected(fired));
        }
      }
      for reply in filtered.replies {
        let sent = match &timers {
          Some(timers) => timers.send(&out_tx, reply).await,
          None => out_tx.send(Ok(ExecOutput::Stdout(reply.bytes))).await.is_ok(),
        };
        // The client is gone; the input loop ends on its next read.
        if !sent {
          break;
        }
      }
      if filtered.forward.is_empty() {
        continue;
      }
      message = ExecInput::Stdin(filtered.forward);
    }
    let sent = match message {
      ExecInput::Stdin(bytes) => upstream.stdin(bytes).await,
      ExecInput::Eof => upstream.eof().await,
      ExecInput::Signal(name) => upstream.signal(&name).await,
      ExecInput::Resize(size) => upstream.resize(domain::proto_window(size)).await,
      ExecInput::Detach => {
        // Set before the executor hears it, so the relay drains the stream
        // once the caller is gone instead of dropping it.
        detach.store(true, Ordering::SeqCst);
        upstream.detach().await
      }
      ExecInput::ClipboardResponse(_) if read_only => Ok(()),
      ExecInput::ClipboardResponse(response) => upstream.clipboard_response(domain::proto_clipboard_response(response)).await,
      ExecInput::StageFile(request) if read_only => {
        let refused = ExecOutput::StageFileResponse(needy_api_server::control::StageFileResponse {
          id: request.id,
          path: String::new(),
          error: "read-only clients cannot stage files".into(),
        });
        if out_tx.send(Ok(refused)).await.is_err() {
          break;
        }
        Ok(())
      }
      ExecInput::StageFile(request) => upstream.stage_file(domain::proto_stage_file_request(request)).await,
    };
    if sent.is_err() {
      break;
    }
  }
}

impl Relay {
  /// Records in `state.db` that a run's process started.
  async fn record_start(&self, daemon: &Daemon, process: &str, started_ms: i64) {
    let Some(run) = &self.run else {
      return;
    };
    let record = store::ProcessRecord {
      id: process.to_string(),
      run: run.clone(),
      instance: if self.instance.handle.driver == "actor" {
        store::actor_instance(run)
      } else {
        store::executor_instance(run, &self.instance.name)
      },
      origin: self.origin,
      state: store::ProcessState::Running,
      exit: None,
      started_ms,
      ended_ms: None,
    };
    daemon.start_process(&record).await;
  }

  /// Records in `state.db` how a run's process exited.
  async fn record_exit(&self, daemon: &Daemon, process: &str, exit: &needy_common::process::Exit) {
    let Some(run) = &self.run else {
      return;
    };
    daemon.advance_process(run, process, store::ProcessState::Exited, Some(exit.clone()), now_ms()).await;
  }

  /// Relays output while a viewer remains, or drains a detached process.
  /// Its execution capacity belongs to the process host, not this stream.
  async fn run(self, daemon: Daemon, mut upstream: ExecStream, out_tx: Sender) {
    let started_ms = now_ms();
    let mut process_id = String::new();
    let mut client_gone = false;
    loop {
      // A caller that leaves closes its stream. Without a detach, the
      // executor's stream is dropped then, so the executor hangs the process
      // up even if it writes nothing more; with one, the stream is drained.
      let next = tokio::select! {
        next = upstream.next() => next,
        () = out_tx.closed(), if !client_gone => {
          if !self.detach.load(Ordering::SeqCst) {
            break;
          }
          client_gone = true;
          continue;
        }
      };
      let output = match next {
        Ok(Some(event)) => event,
        Ok(None) => break,
        // The executor reported an error instead of an exit; the stream
        // goes on.
        Err(needy_api_client::Error::RemoteDiagnostic {
          message,
          diagnostic,
        }) => {
          if !client_gone
            && out_tx
              .send(Ok(ExecOutput::DiagnosticError {
                message,
                diagnostic: match domain::diagnostic(diagnostic) {
                  Some(value) => value,
                  None => continue,
                },
              }))
              .await
              .is_err()
          {
            if !self.detach.load(Ordering::SeqCst) {
              break;
            }
            client_gone = true;
          }
          continue;
        }
        Err(needy_api_client::Error::Remote(message)) => {
          if !client_gone && out_tx.send(Ok(ExecOutput::Error(message))).await.is_err() {
            if !self.detach.load(Ordering::SeqCst) {
              break;
            }
            client_gone = true;
          }
          continue;
        }
        // The executor's stream ended before the process exited, such as
        // a runner's connection; the caller learns why, as when the
        // daemon ends a stream.
        Err(needy_api_client::Error::Ended { reason, diagnostic }) => {
          let reason = reason.unwrap_or_else(|| format!("the stream from executor {} ended", self.instance.name));
          if out_tx
            .send(Ok(ExecOutput::Ended {
              reason,
              diagnostic: diagnostic.and_then(domain::diagnostic),
            }))
            .await
            .is_err()
          {
            tracing::debug!("exec relay: the client left before the stream ended");
          }
          break;
        }
        Err(e) => {
          if out_tx.send(Err(relayed(e))).await.is_err() {
            tracing::debug!("exec relay: the client left before the upstream error");
          }
          break;
        }
      };
      let mut done = false;
      if let Some(run) = &self.activity {
        run.touch_activity();
      }
      let output = match output {
        client_exec::Event::Started(started) => {
          process_id = started.process_id.clone();
          daemon.remember(&started.process_id, &self.instance, self.origin, self.run.clone());
          self.record_start(&daemon, &process_id, started_ms).await;
          if let (Some(origin), Some(trace)) = (self.origin, &self.trace) {
            // From the request to the process running, placement and a
            // wait for the executor's slot included.
            trace.time("exec.start", self.requested.elapsed());
            run::emit(
              trace,
              &Event::ExecStart(ExecStart {
                process: process_id.clone(),
                executor: self.instance.name.clone(),
                argv: self.argv.clone(),
                origin,
                term_fallback: started.term_fallback.as_ref().map(|f| TermFallback {
                  requested: f.requested.clone(),
                  used: f.used.clone(),
                }),
                by: self.by.clone(),
              }),
            );
          }
          ExecOutput::Started(domain::started(started))
        }
        client_exec::Event::Stdout(mut bytes) => {
          if let Some(filter) = &self.filter {
            let outbound = filter.outbound(&bytes);
            if let Some(timers) = &self.timers {
              for later in outbound.later {
                timers.send(&out_tx, later).await;
              }
            }
            bytes = outbound.now;
            if bytes.is_empty() {
              continue;
            }
          }
          ExecOutput::Stdout(bytes)
        }
        client_exec::Event::Stderr(bytes) => ExecOutput::Stderr(bytes),
        client_exec::Event::Exited(exit) => {
          self.record_exit(&daemon, &process_id, &exit).await;
          if let (Some(origin), Some(trace)) = (self.origin, &self.trace) {
            run::emit(
              trace,
              &Event::ExecExit(ExecExit {
                process: process_id.clone(),
                executor: self.instance.name.clone(),
                argv: self.argv.clone(),
                origin,
                code: exit.code,
                signal: (!exit.signal.is_empty()).then(|| exit.signal.clone()),
                ms: (now_ms() - started_ms).max(0) as u64,
              }),
            );
          }
          done = true;
          ExecOutput::Exited(exit)
        }
        client_exec::Event::Detached => ExecOutput::Detached,
        client_exec::Event::ClipboardRequest(request) => ExecOutput::ClipboardRequest(domain::clipboard_request(request)),
        client_exec::Event::StageFileResponse(response) => ExecOutput::StageFileResponse(domain::stage_file_response(response)),
        // Executors place nothing, so they send no trace events.
        client_exec::Event::Trace(_) => continue,
      };
      if done {
        if out_tx.send(Ok(output)).await.is_err() {
          tracing::debug!("exec relay: the client left before the exit");
        }
        break;
      }
      if !client_gone && out_tx.send(Ok(output)).await.is_err() {
        if !self.detach.load(Ordering::SeqCst) {
          break;
        }
        client_gone = true;
      }
    }
  }
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
