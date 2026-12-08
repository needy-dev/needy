//! The runner role: a machine that joined a control plane. On its first
//! start it joins with a join token and keeps the credential it gets in
//! `runner.json` in its state directory (mode 0600); later starts reuse
//! that credential. It sends heartbeats while it runs, and dials the
//! control plane for work: it keeps one control stream open, connecting
//! again with backoff when it drops, and opens a task stream for each exec
//! the control plane announces (see the daemon's `link` module for the
//! control plane's side). It never listens.
//!
//! Every process a run starts here carries the run's ID. The runner reports
//! those still running whenever it connects, and ends a run's processes
//! when the control plane says the run ended. While it cannot reach the
//! control plane it keeps them for [`DISCONNECT_GRACE`], then ends them
//! itself.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, bail};
use backon::BackoffBuilder as _;
use futures_util::StreamExt as _;
use needy_api_client::proto::v1::process_service_server::ProcessService as _;
use needy_api_client::proto::v1::{
  ControlRequest, EndRunResponse, FsTaskRequest, HeartbeatRequest, JoinRequest, KillProcessResponse, ListProcessesRequest, ProcessInfo,
  RunnerReport, SessionRequest, SessionResponse, TaskError, TaskRequest, TaskResult, control_request, control_response, fs_task_request,
  runner_task, task_request, task_result,
};
use needy_api_client::{Client, Kind};
use needy_api_server::control::{ControlError, RunnerHost};
use needy_api_server::protocol::domain::{proto_capabilities, proto_runner_host};
use needy_core::types::{Capabilities, RunnerRole};
use needy_core_executor::process::{Host, Input};
use needy_core_executor::service::ExecutorService;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Where a runner keeps its credential, in its state directory.
const ENROLLMENT: &str = "runner.json";

// NOTICE: how long a runner waits to try again when the control plane does
// not answer a heartbeat. Shorter than the control plane's interval (15 s by
// default), so a runner shows as online soon after the control plane or a
// tunnel comes back; one small call every 5 s per waiting runner costs
// nothing.
const RETRY: Duration = Duration::from_secs(5);

// NOTICE: how a runner whose control stream dropped connects again: soon
// after a restart of the control plane or a tunnel (0.5 s, doubling, with
// jitter), and at most every 15 s while it stays away, the heartbeat
// interval's default, so a runner is back within one interval of the
// control plane.
const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(15);

// NOTICE: results of list and kill tasks queued for the control stream; they
// are small and answered as they come.
const RESULTS: usize = 64;

/// How long a runner that lost the control plane keeps the processes of
/// runs before it ends them itself.
// NOTICE: 2 minutes is eight reconnect attempts at the 15 s backoff cap
// (`RECONNECT_MAX`): enough for a control plane or a tunnel that restarts to
// come back and decide (claim the processes of live runs, end the others),
// while a control plane that is gone for good, such as one killed on another
// machine, leaves a run's processes and a workspace mount's SFTP server
// running for minutes, not hours. A restarted control plane fails the runs
// whose actors it lost anyway, so waiting longer keeps nothing useful alive.
pub const DISCONNECT_GRACE: Duration = Duration::from_secs(120);

// NOTICE: how long ending a run waits for its killed processes to exit, so
// the answer lists their exits. `SIGKILL` cannot be caught; a process still
// running after 5 s is stuck in the kernel and is reported running.
const END_WAIT: Duration = Duration::from_secs(5);

/// Default minimum interval between consecutive `--activity-hook` invocations.
pub const DEFAULT_ACTIVITY_HOOK_INTERVAL: Duration = Duration::from_secs(15);

/// Configuration for `--activity-hook`: a shell command invoked asynchronously
/// at most once per `interval` while routed exec or SFTP streams are active.
#[derive(Debug, Clone)]
pub struct ActivityHookConfig {
  pub command: String,
  pub interval: Duration,
}

/// Extracts the runner name `<name>` from a runner credential shaped like
/// `needy-runner.<name>.<hex>`.
pub fn credential_name(credential: &str) -> Option<&str> {
  let mut parts = credential.splitn(3, '.');
  let (prefix, name, secret) = (parts.next()?, parts.next()?, parts.next()?);
  (prefix == "needy-runner" && !name.is_empty() && !secret.is_empty()).then_some(name)
}

/// Host-side configuration used when a runner accepts `StartActor` tasks.
#[cfg(unix)]
pub use crate::actor_runner::ActorConfig;

/// The layer store under `cache_dir` and `data_dir` (a runner's, or the
/// CLI's, XDG cache and data directories), laid out as a control daemon
/// keeps its own, so a runner, the CLI and a daemon on one host share their
/// layers.
pub fn layer_store(cache_dir: &Path, data_dir: &Path) -> needy_core_actor::image::store::Store {
  needy_core_actor::image::store::Store::new(cache_dir.join("image-store"), data_dir.join("image-store"))
}

/// How a runner starts.
#[derive(Debug, Clone)]
pub struct Config {
  /// `runner.json`. Unused when `credential` is `Some`.
  pub state_dir: PathBuf,
  /// The control plane's endpoint; the one stored at the join when `None`.
  pub control: Option<String>,
  /// Needed on the first start only.
  pub join_token: Option<String>,
  /// Pre-provisioned read-only runner credential (e.g. from `--credential-env`
  /// or `--credential-file`). When `Some`, `runner.json` is never read or
  /// written.
  pub credential: Option<String>,
  pub name: String,
  /// What it reports it can host: detected at start and restricted by
  /// `--roles` (`crate::capabilities::of_this_machine`).
  pub capabilities: Capabilities,
  pub labels: BTreeMap<String, String>,
  /// How long it keeps the processes of runs while it cannot reach the
  /// control plane: [`DISCONNECT_GRACE`] outside tests.
  pub grace: Duration,
  /// Optional throttled shell hook triggered on active exec / SFTP streams.
  pub activity_hook: Option<ActivityHookConfig>,
  /// When true, exit cleanly after serving a single actor run (or a single
  /// `EndRun` in executor-only mode).
  pub ephemeral: bool,
  /// Host-side actor configuration used when accepting `StartActor` tasks.
  #[cfg(unix)]
  pub actor: Option<ActorConfig>,
}

/// Runtime selections saved at enrollment. Role/image serve overrides are
/// transient; explicitly accepted label overrides update the saved settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
  pub roles: Option<BTreeSet<RunnerRole>>,
  pub labels: BTreeMap<String, String>,
  pub actor_image: Option<PathBuf>,
}

/// The saved runner name and non-secret runtime settings.
pub fn enrollment(state_dir: &Path) -> Result<(String, Settings)> {
  let enrollment = load(&state_dir.join(ENROLLMENT))?.context("this runner has not joined yet; run needy runner join NAME")?;
  Ok((enrollment.name, enrollment.settings))
}

/// Joins once and stores the credential/settings, without starting work streams.
pub async fn enroll(config: Config, mut settings: Settings) -> Result<()> {
  if load(&config.state_dir.join(ENROLLMENT))?.is_some() {
    bail!("this runner already joined; use needy runner serve");
  }
  if settings.roles.is_none() {
    let mut roles = BTreeSet::new();
    if !config.capabilities.actor.is_empty() {
      roles.insert(RunnerRole::Actor);
    }
    if !config.capabilities.executor.is_empty() {
      roles.insert(RunnerRole::Executor);
    }
    settings.roles = Some(roles);
  }
  let mut runner = Runner::start(config).await?;
  runner.enrollment.settings = settings;
  store(&runner.path, &runner.enrollment)
}

/// What a runner keeps between starts.
#[derive(Serialize, Deserialize)]
struct Enrollment {
  /// The endpoint it joined through.
  control: String,
  name: String,
  credential: String,
  #[serde(default)]
  settings: Settings,
}

/// Throttled async runner for `--activity-hook`.
struct ActivityHook {
  command: String,
  interval: Duration,
  last_fired: Mutex<Option<std::time::Instant>>,
}

impl ActivityHook {
  fn new(config: ActivityHookConfig) -> Arc<Self> {
    Arc::new(Self {
      command: config.command,
      interval: config.interval,
      last_fired: Mutex::new(None),
    })
  }

  /// Triggers the hook asynchronously if at least `interval` has elapsed since
  /// the last invocation. Spawn or exit failures are logged as warnings and
  /// never interrupt active tasks.
  fn trigger(self: &Arc<Self>) {
    let should_fire = {
      let mut last = needy_common::sync::lock(&self.last_fired);
      let now = std::time::Instant::now();
      if last.is_none_or(|prev| now.duration_since(prev) >= self.interval) {
        *last = Some(now);
        true
      } else {
        false
      }
    };
    if !should_fire {
      return;
    }
    let command = self.command.clone();
    tokio::spawn(async move {
      #[cfg(unix)]
      let mut cmd = {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(&command);
        cmd
      };
      #[cfg(not(unix))]
      let mut cmd = {
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.arg("/C").arg(&command);
        cmd
      };
      cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
      match cmd.output().await {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
          let stderr = String::from_utf8_lossy(&output.stderr);
          tracing::warn!("activity hook exited with {}: {}", output.status, stderr.trim());
        }
        Err(e) => {
          tracing::warn!("activity hook failed to execute: {e}");
        }
      }
    });
  }
}

/// A runner that joined or started with a pre-provisioned credential.
pub struct Runner {
  path: PathBuf,
  read_only: bool,
  control: String,
  enrollment: Enrollment,
  capabilities: Capabilities,
  labels: BTreeMap<String, String>,
  /// This machine, read once at start and reported in every heartbeat.
  host: RunnerHost,
  /// Connected on the first heartbeat, so a control plane that is not up
  /// yet only delays heartbeats.
  client: Option<Client>,
  /// The current credential, shared with the dialer, which presents it on
  /// every stream it opens.
  credential: Arc<Mutex<String>>,
  /// As the control plane last said; `None` until it said.
  interval: Option<Duration>,
  grace: Duration,
  activity_hook: Option<Arc<ActivityHook>>,
  ephemeral: bool,
  #[cfg(unix)]
  actor: Option<ActorConfig>,
}

impl Runner {
  /// Loads the stored credential, uses the pre-provisioned credential without
  /// touching `runner.json`, or joins with the join token when there is none.
  pub async fn start(config: Config) -> Result<Self> {
    let path = config.state_dir.join(ENROLLMENT);
    let (enrollment, interval, read_only) = if let Some(credential) = config.credential {
      let Some(control) = config.control.clone() else {
        bail!("--address is required when starting a runner with a pre-provisioned credential");
      };
      let enrollment = Enrollment {
        control,
        name: config.name,
        credential,
        settings: Settings::default(),
      };
      (enrollment, None, true)
    } else {
      let (enrollment, interval) = match load(&path)? {
        Some(stored) => {
          if stored.name != config.name {
            bail!(
              "this runner joined as {}, not {}; pass --name {} or delete {} to join again",
              stored.name,
              config.name,
              stored.name,
              path.display()
            );
          }
          (stored, None)
        }
        None => {
          let Some(join_token) = &config.join_token else {
            bail!("this runner has not joined yet: give it a join token with --join-token-env or --join-token-file");
          };
          let Some(control) = &config.control else {
            bail!("this runner has not joined yet: give it the control plane's endpoint with --join");
          };
          join(&config, control, join_token, &path).await?
        }
      };
      (enrollment, interval, false)
    };
    let control = config.control.clone().unwrap_or_else(|| enrollment.control.clone());
    Ok(Self {
      path,
      read_only,
      control,
      credential: Arc::new(Mutex::new(enrollment.credential.clone())),
      enrollment,
      capabilities: config.capabilities,
      labels: config.labels,
      host: host(),
      client: None,
      interval,
      grace: config.grace,
      activity_hook: config.activity_hook.map(ActivityHook::new),
      ephemeral: config.ephemeral,
      #[cfg(unix)]
      actor: config.actor,
    })
  }

  /// The runner's name.
  pub fn name(&self) -> &str {
    &self.enrollment.name
  }

  /// Sends one heartbeat. A rotated credential in the answer is stored
  /// first, then used from the next call on.
  pub async fn beat(&mut self) -> Result<()> {
    let client = match &self.client {
      Some(client) => client.clone(),
      None => {
        let client = Client::connect(&self.control).await.with_context(|| format!("cannot reach the control plane at {}", self.control))?;
        let client = client.with_token(&self.enrollment.credential)?;
        self.client = Some(client.clone());
        client
      }
    };
    let request = HeartbeatRequest {
      labels: self.labels.clone().into_iter().collect(),
      host: Some(proto_runner_host(&self.host)),
      capabilities: Some(proto_capabilities(&self.capabilities)),
    };
    let beat = client.runners().heartbeat(request).await.map_err(needy_api_client::Error::from)?.into_inner();
    self.interval = interval(beat.heartbeat_interval_ms);
    if !beat.credential.is_empty() {
      self.enrollment.credential = beat.credential;
      if !self.read_only {
        store(&self.path, &self.enrollment)?;
      }
      self.client = Some(client.with_token(&self.enrollment.credential)?);
      *needy_common::sync::lock(&self.credential) = self.enrollment.credential.clone();
      tracing::info!("runner {}: accepted a rotated credential", self.enrollment.name);
    }
    Ok(())
  }

  /// Sends heartbeats until `stop`, at the interval the control plane
  /// asks for. Fails when the control plane refuses the credential: the
  /// runner was removed, or its credential rotated away.
  pub async fn run(mut self, stop: CancellationToken) -> Result<()> {
    loop {
      let before = self.enrollment.credential.clone();
      let wait = match self.beat().await {
        // A rotated credential is used at once, which retires the old one
        // instead of leaving both valid for an interval.
        Ok(()) if self.enrollment.credential != before => Duration::ZERO,
        Ok(()) => self.interval.unwrap_or(RETRY),
        // Keep the typed refusal: an invocation holder treats its normal
        // credential revocation as completion, while a persistent runner
        // still reports the enrollment guidance to its operator.
        Err(e) if refused(&e) => return Err(e.context(refusal(&self.path, self.read_only))),
        Err(e) => {
          tracing::warn!("runner {}: heartbeat: {e:#}", self.enrollment.name);
          // The connection is made again for the next heartbeat.
          self.client = None;
          RETRY
        }
      };
      tokio::select! {
        () = stop.cancelled() => return Ok(()),
        () = tokio::time::sleep(wait) => {}
      }
    }
  }
}

/// This machine: its platform, and its CPU and KVM for the control plane's
/// recipe checks.
fn host() -> RunnerHost {
  let cpu = needy_core_actor::driver::linux_firecracker::kvm::detect().unwrap_or_else(|e| {
    tracing::warn!("cannot read this machine's CPU; the control plane skips recipe checks against it: {e}");
    Default::default()
  });
  RunnerHost {
    os: std::env::consts::OS.into(),
    arch: std::env::consts::ARCH.into(),
    cpu,
    home: needy_core_executor::driver::home(),
  }
}

/// The error a runner ends with once the control plane refuses its
/// credential.
fn refusal(path: &Path, read_only: bool) -> anyhow::Error {
  if read_only {
    anyhow::anyhow!(
      "the control plane refused this runner's credential: the credential was revoked, expired, or removed from static configuration"
    )
  } else {
    anyhow::anyhow!(
      "the control plane refused this runner's credential: the runner was removed or its credential replaced; \
       delete {} and join again with a new join token",
      path.display()
    )
  }
}

/// Whether the control plane refused the runner's credential, rather than
/// being unreachable.
fn refused(error: &anyhow::Error) -> bool {
  error.downcast_ref::<needy_api_client::Error>().is_some_and(|e| e.kind() == Kind::Unauthenticated)
}

/// Joins the control plane and stores the credential before anything
/// else, so a runner that stops right after does not lose it.
async fn join(config: &Config, control: &str, join_token: &str, path: &Path) -> Result<(Enrollment, Option<Duration>)> {
  let client = Client::connect(control).await.with_context(|| format!("cannot reach the control plane at {control}"))?;
  let request = JoinRequest {
    join_token: join_token.to_string(),
    name: config.name.clone(),
    labels: config.labels.clone().into_iter().collect(),
    capabilities: Some(proto_capabilities(&config.capabilities)),
  };
  let joined = client.runners().join(request).await.map_err(needy_api_client::Error::from).context("cannot join the control plane")?;
  let joined = joined.into_inner();
  let enrollment = Enrollment {
    control: control.to_string(),
    name: config.name.clone(),
    credential: joined.credential,
    settings: Settings::default(),
  };
  store(path, &enrollment)?;
  tracing::info!("joined the control plane at {control} as runner {}", config.name);
  Ok((enrollment, interval(joined.heartbeat_interval_ms)))
}

/// The heartbeat interval the control plane asked for; none for a zero or
/// negative one, which would send heartbeats without pause.
fn interval(ms: i64) -> Option<Duration> {
  u64::try_from(ms).ok().filter(|&ms| ms > 0).map(Duration::from_millis)
}

fn load(path: &Path) -> Result<Option<Enrollment>> {
  match std::fs::read_to_string(path) {
    Ok(text) => Ok(Some(serde_json::from_str(&text).with_context(|| format!("cannot read {}", path.display()))?)),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
  }
}

/// Writes `enrollment` to a temporary file readable by this user only, then
/// renames it over `path`, so a crash leaves the old credential or the new
/// one, never half of one.
fn store(path: &Path, enrollment: &Enrollment) -> Result<()> {
  let dir = path.parent().context("the enrollment has no directory")?;
  #[cfg(unix)]
  needy_api_server::create_private_dir(dir).with_context(|| format!("cannot create {}", dir.display()))?;
  #[cfg(not(unix))]
  std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
  // TODO(windows): the file keeps the directory's ACL on Windows; a runner
  // there relies on its state directory being private to the user.
  let bytes = serde_json::to_vec_pretty(enrollment).with_context(|| format!("cannot write {}", path.display()))?;
  needy_common::fs::write_atomic(path, &bytes, Some(0o600)).with_context(|| format!("cannot write {}", path.display()))
}

impl Runner {
  /// Sends heartbeats and takes tasks from the control plane until `stop`,
  /// then kills the processes it started. Ends with an error when the
  /// control plane refuses the runner's credential.
  pub async fn serve(self, stop: CancellationToken) -> Result<()> {
    let ending = stop.child_token();
    let service = ExecutorService {
      host: Host::default(),
      name: self.name().to_string(),
    };
    let host = service.host.clone();
    let dialer = Dialer {
      control: self.control.clone(),
      command: None,
      headers: std::collections::BTreeMap::new(),
      bound_run: None,
      ended: Arc::new(AtomicBool::new(false)),
      ephemeral: self.ephemeral,
      ephemeral_claimed: Arc::new(AtomicBool::new(false)),
      name: self.name().to_string(),
      path: self.path.clone(),
      read_only: self.read_only,
      credential: self.credential.clone(),
      service,
      tasks: TaskTracker::new(),
      grace: self.grace,
      orphaned: Mutex::default(),
      activity_hook: self.activity_hook.clone(),
      active_client: None,
      #[cfg(unix)]
      actor: self.actor.clone(),
    };
    let tasks = dialer.tasks.clone();
    let dialing = {
      let ending = ending.clone();
      tokio::spawn(async move {
        let dialed = dialer.run(ending.clone()).await;
        ending.cancel();
        dialed
      })
    };
    let beaten = self.run(ending.clone()).await;
    ending.cancel();
    let dialed = dialing.await.context("the dialer failed")?;
    host.shutdown().await;
    tasks.close();
    tasks.wait().await;
    beaten.and(dialed)
  }
}

/// The runner's side of its control stream and task streams.
struct Dialer {
  control: String,
  command: Option<Vec<String>>,
  headers: std::collections::BTreeMap<String, String>,
  /// Private client holders accept tasks for this invocation only and keep
  /// its processes through an arbitrarily long control disconnection.
  bound_run: Option<String>,
  ended: Arc<AtomicBool>,
  ephemeral: bool,
  ephemeral_claimed: Arc<AtomicBool>,
  name: String,
  /// `runner.json`, named when the credential is refused.
  path: PathBuf,
  read_only: bool,
  credential: Arc<Mutex<String>>,
  service: ExecutorService,
  /// The tasks the control plane asked for; they end with `stop`.
  tasks: TaskTracker,
  /// How long the processes of runs outlive a lost control plane.
  grace: Duration,
  /// Set while the control plane is unreachable: cancelling it keeps the
  /// processes of runs that the grace period would end.
  orphaned: Mutex<Option<CancellationToken>>,
  activity_hook: Option<Arc<ActivityHook>>,
  /// Shared active HTTP/2 channel published while [`Self::session`] is connected
  /// so sibling loops (such as client execution holder heartbeats) reuse the
  /// same transport instead of spawning a second connector process.
  active_client: Option<tokio::sync::watch::Sender<Option<Client>>>,
  #[cfg(unix)]
  actor: Option<ActorConfig>,
}

impl Dialer {
  /// Keeps the control stream open until `stop`, connecting again with
  /// backoff whenever it ends. Fails when the control plane refuses the
  /// credential.
  async fn run(&self, stop: CancellationToken) -> Result<()> {
    let backoff = || {
      backon::ExponentialBuilder::default()
        .with_min_delay(RECONNECT_MIN)
        .with_max_delay(RECONNECT_MAX)
        .with_jitter()
        .without_max_times()
        .build()
    };
    let mut delays = backoff();
    loop {
      let mut connected = false;
      let ended = tokio::select! {
        ended = self.session(&stop, &mut connected) => ended,
        () = stop.cancelled() => return Ok(()),
      };
      // The processes of runs wait for the control plane to come back.
      if connected && self.bound_run.is_none() {
        self.orphan(&stop);
      }
      match ended {
        Err(e) if refused(&e) => return Err(e.context(refusal(&self.path, self.read_only))),
        Err(e) => tracing::warn!("runner {}: control stream: {e:#}", self.name),
        Ok(()) => tracing::info!("runner {}: the control plane ended the control stream", self.name),
      }
      // A stream that was open starts the backoff over.
      if connected {
        delays = backoff();
      }
      let delay = delays.next().unwrap_or(RECONNECT_MAX);
      tokio::select! {
        () = tokio::time::sleep(delay) => {}
        () = stop.cancelled() => return Ok(()),
      }
    }
  }

  /// Starts the grace period of the processes of runs, unless one is
  /// running: they end when it passes before a control stream opens.
  fn orphan(&self, stop: &CancellationToken) {
    let mut orphaned = needy_common::sync::lock(&self.orphaned);
    if orphaned.is_some() {
      return;
    }
    let claimed = CancellationToken::new();
    *orphaned = Some(claimed.clone());
    let (service, name, grace, stop) = (self.service.clone(), self.name.clone(), self.grace, stop.clone());
    self.tasks.spawn(async move {
      tokio::select! {
        () = tokio::time::sleep(grace) => {}
        () = claimed.cancelled() => return,
        () = stop.cancelled() => return,
      }
      let runs: BTreeSet<String> = run_processes(&service).await.into_iter().map(|p| p.run_id).collect();
      if runs.is_empty() {
        return;
      }
      tracing::warn!(
        "runner {name}: the control plane did not come back within {grace:?}; ending the processes of runs {}",
        runs.iter().cloned().collect::<Vec<_>>().join(", ")
      );
      for run in runs {
        end_run(&service, &run).await;
      }
    });
  }

  /// A control stream opened: the control plane decides about the
  /// processes of runs from the report, so the grace period stops.
  fn reconnected(&self) {
    let orphaned = needy_common::sync::lock(&self.orphaned).take();
    if let Some(claimed) = orphaned {
      claimed.cancel();
    }
  }

  /// A client presenting the current credential and configured headers.
  fn authenticated(&self, client: &Client) -> Result<Client> {
    let credential = needy_common::sync::lock(&self.credential).clone();
    Ok(client.clone().with_headers(&self.headers)?.with_token(&credential)?)
  }

  /// One control stream, from connecting until it ends.
  async fn session(&self, stop: &CancellationToken, connected: &mut bool) -> Result<()> {
    let client = match &self.command {
      Some(command) => Client::connect_command(command.clone()).await?,
      None => {
        Client::connect_kept_alive(&self.control).await.with_context(|| format!("cannot reach the control plane at {}", self.control))?
      }
    };
    struct ActiveClientGuard<'a>(Option<&'a tokio::sync::watch::Sender<Option<Client>>>);
    impl Drop for ActiveClientGuard<'_> {
      fn drop(&mut self) {
        if let Some(tx) = self.0 {
          // Receiver may already be dropped on shutdown.
          let _ = tx.send(None);
        }
      }
    }
    if let Some(tx) = &self.active_client {
      // Receiver may already be dropped on shutdown.
      let _ = tx.send(Some(client.clone()));
    }
    let _active_guard = ActiveClientGuard(self.active_client.as_ref());
    let (results, rx) = mpsc::channel(RESULTS);
    // The first message says what the runner still runs for runs.
    let report = ControlRequest {
      payload: Some(control_request::Payload::Report(RunnerReport {
        processes: run_processes(&self.service).await,
      })),
    };
    results.send(report).await.context("the control stream closed")?;
    let mut tasks =
      self.authenticated(&client)?.runners().control(ReceiverStream::new(rx)).await.map_err(needy_api_client::Error::from)?.into_inner();
    *connected = true;
    self.reconnected();
    tracing::info!("runner {}: connected to the control plane at {}", self.name, self.control);
    while let Some(message) = tasks.message().await.map_err(needy_api_client::Error::from)? {
      let Some(control_response::Payload::Task(task)) = message.payload else {
        continue;
      };
      let Some(mut kind) = task.kind else {
        continue;
      };
      let id = task.id;
      if let Some(run) = &self.bound_run {
        // A private holder is never an unrestricted shared process host.
        let allowed = match &mut kind {
          runner_task::Kind::ListProcesses(request) => {
            let allowed = request.run_id.is_empty() || request.run_id == *run;
            request.run_id = run.clone();
            allowed
          }
          runner_task::Kind::EndRun(request) => {
            if request.run_id == *run {
              self.ended.store(true, Ordering::SeqCst);
              true
            } else {
              false
            }
          }
          runner_task::Kind::KillProcess(request) => self.service.host.list().iter().any(|p| p.id == request.process_id && p.run_id == *run),
          runner_task::Kind::Exec(_) => true, // The first ExecRequest is checked below.
          runner_task::Kind::Fs(_) => true,
          runner_task::Kind::StartActor(_) => false,
        };
        if !allowed {
          let error = ControlError::denied("task does not belong to this client execution invocation");
          results
            .send(ControlRequest {
              payload: Some(control_request::Payload::Result(TaskResult {
                task_id: id,
                result: Some(task_result::Result::Error(task_error(&error.into()))),
              })),
            })
            .await
            .context("control stream ended before task refusal")?;
          continue;
        }
      }
      let service = self.service.clone();
      let stop = stop.clone();
      match kind {
        runner_task::Kind::Exec(exec_task) => {
          if let Some(hook) = &self.activity_hook {
            hook.trigger();
          }
          // A task stream presents the credential current when it opens.
          let client = self.authenticated(&client)?;
          let name = self.name.clone();
          let bound_run = self.bound_run.clone();
          let ended = self.ended.clone();
          let hook = self.activity_hook.clone();
          self.tasks.spawn(async move {
            if let Some(Err(e)) = stop.run_until_cancelled(exec(client, service, id, exec_task.initial, bound_run, ended, hook)).await {
              tracing::warn!("runner {name}: exec task {id}: {e:#}");
            }
          });
        }
        runner_task::Kind::Fs(fs_task_msg) => {
          if let Some(hook) = &self.activity_hook {
            hook.trigger();
          }
          // A task stream presents the credential current when it opens.
          let client = self.authenticated(&client)?;
          let name = self.name.clone();
          let hook = self.activity_hook.clone();
          self.tasks.spawn(async move {
            if let Some(Err(e)) = stop.run_until_cancelled(fs_task(client, id, fs_task_msg.initial, hook)).await {
              tracing::warn!("runner {name}: fs task {id}: {e:#}");
            }
          });
        }
        runner_task::Kind::StartActor(start) => {
          if self.ephemeral && self.ephemeral_claimed.swap(true, Ordering::SeqCst) {
            tracing::warn!("runner {}: ignoring StartActor for run {} because --ephemeral already claimed a run", self.name, start.run_id);
            continue;
          }
          #[cfg(unix)]
          {
            let Some(actor_config) = self.actor.clone() else {
              tracing::warn!("runner {}: received StartActor for run {} without actor configuration", self.name, start.run_id);
              if self.ephemeral {
                stop.cancel();
              }
              continue;
            };
            let control = self.control.clone();
            let credential = needy_common::sync::lock(&self.credential).clone();
            let name = self.name.clone();
            let ephemeral = self.ephemeral;
            let stop = stop.clone();
            self.tasks.spawn(async move {
              if let Err(e) =
                crate::actor_runner::run_actor(&control, &credential, &start.run_id, &start.driver, &actor_config, stop.clone()).await
              {
                tracing::warn!("runner {name}: actor for run {}: {e:#}", start.run_id);
              }
              if ephemeral {
                stop.cancel();
              }
            });
          }
          #[cfg(not(unix))]
          {
            tracing::warn!("runner {}: StartActor for run {} requires Unix", self.name, start.run_id);
            if self.ephemeral {
              stop.cancel();
            }
          }
        }
        kind => {
          let is_end_run = matches!(kind, runner_task::Kind::EndRun(_));
          let results = results.clone();
          let ephemeral = self.ephemeral;
          let ephemeral_claimed = self.ephemeral_claimed.clone();
          self.tasks.spawn(async move {
            let Some(result) = stop.run_until_cancelled(answer(&service, kind)).await else {
              return;
            };
            let message = ControlRequest {
              payload: Some(control_request::Payload::Result(TaskResult {
                task_id: id,
                result: Some(result),
              })),
            };
            // The stream ended; the control plane gave up on the task.
            if results.send(message).await.is_err() {
              tracing::debug!("task {id}: the control stream ended before its result");
            }
            if is_end_run && ephemeral && !ephemeral_claimed.load(Ordering::SeqCst) {
              stop.cancel();
            }
          });
        }
      }
    }
    Ok(())
  }
}

/// Carries out a task answered on the control stream.
async fn answer(service: &ExecutorService, kind: runner_task::Kind) -> task_result::Result {
  let answered = match kind {
    runner_task::Kind::ListProcesses(request) => {
      service.list_processes(tonic::Request::new(request)).await.map(|list| task_result::Result::ListProcesses(list.into_inner()))
    }
    runner_task::Kind::KillProcess(request) => {
      service.kill_process(tonic::Request::new(request)).await.map(|_| task_result::Result::KillProcess(KillProcessResponse {}))
    }
    runner_task::Kind::EndRun(request) => Ok(task_result::Result::EndRun(end_run(service, &request.run_id).await)),
    runner_task::Kind::Exec(_) => Err(tonic::Status::invalid_argument("an exec task has its own stream")),
    runner_task::Kind::Fs(_) => Err(tonic::Status::invalid_argument("an fs task has its own stream")),
    runner_task::Kind::StartActor(_) => Err(tonic::Status::invalid_argument("a start_actor task runs asynchronously")),
  };
  answered.unwrap_or_else(|status| task_result::Result::Error(task_error(&status)))
}

/// The running processes that belong to a run.
async fn run_processes(service: &ExecutorService) -> Vec<ProcessInfo> {
  match service.list_processes(tonic::Request::new(ListProcessesRequest::default())).await {
    Ok(list) => list.into_inner().processes.into_iter().filter(|p| p.running && !p.run_id.is_empty()).collect(),
    // NOTICE: listing this machine's own table does not fail; an error
    // would mean nothing to report.
    Err(status) => {
      tracing::warn!("cannot list this runner's processes: {}", status.message());
      Vec::new()
    }
  }
}

/// Kills the running processes of run `run`, a workspace mount's SFTP
/// server among them, and waits a little for them to exit.
// TODO(runner-docker): a runner creates no containers yet (Docker executors
// run on the control host, which removes them); one that does removes the
// run's containers here too.
async fn end_run(service: &ExecutorService, run: &str) -> EndRunResponse {
  let procs = service.host.end_run(run);
  let mut ended = Vec::new();
  for proc in &procs {
    // NOTICE: SIGKILL, as the executors' own shutdown uses: the run is over,
    // and a process that ignores SIGTERM would stay.
    proc.send(Input::Signal("SIGKILL".into()));
    ended.push(proc.id.clone());
  }
  if !procs.is_empty() {
    tracing::info!("run {run}: ended {} processes", procs.len());
  }
  let exits = futures_util::future::join_all(procs.iter().map(|p| p.wait()));
  if tokio::time::timeout(END_WAIT, exits).await.is_err() {
    tracing::warn!("run {run}: a killed process did not exit within {END_WAIT:?}");
  }
  let request = ListProcessesRequest {
    run_id: run.to_string(),
    ..Default::default()
  };
  let processes = match service.list_processes(tonic::Request::new(request)).await {
    Ok(list) => list.into_inner().processes,
    Err(status) => {
      tracing::warn!("run {run}: cannot list its processes: {}", status.message());
      Vec::new()
    }
  };
  EndRunResponse { processes, ended }
}

fn task_error(status: &tonic::Status) -> TaskError {
  needy_api_client::diagnostic::task_error(status)
}

/// Opens the task stream of exec task `id` and runs the exec on it: the
/// control plane's requests go to this machine's process service, its
/// responses back up. When the control plane leaves the stream, or the
/// connection ends, a persistent runner follows ordinary stream semantics;
/// a private client holder preserves the process under its invocation owner.
fn exec_request_allowed_for_bound_run(
  request: &needy_api_client::proto::v1::ExecRequest,
  run: &str,
  ended: &AtomicBool,
  service: &ExecutorService,
) -> bool {
  use needy_api_client::proto::v1::exec_request::Payload;
  match &request.payload {
    Some(Payload::Start(start)) => !ended.load(Ordering::SeqCst) && start.run_id == run && start.runner.is_empty(),
    Some(Payload::LimitedStart(limited)) => {
      limited.start.as_ref().is_some_and(|start| !ended.load(Ordering::SeqCst) && start.run_id == run && start.runner.is_empty())
    }
    Some(Payload::Attach(attach)) => {
      attach.run_id == run || service.host.list().iter().any(|p| p.id == attach.process_id && p.run_id == run)
    }
    _ => true,
  }
}

/// Opens the task stream for `id`, feeds the control plane's `ExecRequest`s
/// into `service` and sends the resulting `ExecResponse`s (or refusal) back up.
///
/// When `initial` was piggybacked on `ExecTask`, `service.open` begins
/// immediately while the `Task` gRPC stream is still opening so `TaskId` and
/// `Started` (plus fast command output/exit) ride the same initial WAN flight
/// (1 RTT instead of 2).
#[allow(clippy::too_many_arguments)]
async fn exec(
  client: Client,
  service: ExecutorService,
  id: u64,
  initial: Option<needy_api_client::proto::v1::ExecRequest>,
  bound_run: Option<String>,
  ended: Arc<AtomicBool>,
  activity_hook: Option<Arc<ActivityHook>>,
) -> Result<()> {
  let (up, rx) = mpsc::channel::<TaskRequest>(RESULTS);
  let named = TaskRequest {
    payload: Some(task_request::Payload::TaskId(id)),
  };
  up.send(named).await.context("the task stream closed")?;

  let left = CancellationToken::new();
  let (requests, inbound) = mpsc::channel(RESULTS);
  let preserve = bound_run.is_some();

  // If the control plane piggybacked the initial `ExecRequest` on `ExecTask`,
  // validate and enqueue it immediately so `relay` can spawn the process
  // concurrently with `client.runners().task(...)`.
  let had_initial = initial.is_some();
  let mut initial_denied = false;
  if let Some(first) = initial {
    if let Some(run) = &bound_run
      && !exec_request_allowed_for_bound_run(&first, run, &ended, &service)
    {
      let error = ControlError::denied("exec does not belong to this client execution invocation");
      let _ = up
        .send(TaskRequest {
          payload: Some(task_request::Payload::Error(task_error(&error.into()))),
        })
        .await;
      initial_denied = true;
    } else {
      let _ = requests.send(Ok(first)).await;
    }
  }

  // NOTICE: the control plane's side is read until it ends, even after the
  // exec ended or was refused: dropping it would reset the stream, and the
  // reset can overtake the last responses (the refusal, the exit) still on
  // their way up.
  let pump = {
    let left = left.clone();
    let up = up.clone();
    let service = service.clone();
    let activity_hook = activity_hook.clone();
    async move {
      let mut down = match client.runners().task(ReceiverStream::new(rx)).await {
        Ok(resp) => resp.into_inner(),
        Err(status) => {
          left.cancel();
          return Err(anyhow::Error::from(needy_api_client::Error::from(status)));
        }
      };
      if initial_denied {
        while matches!(down.message().await, Ok(Some(_))) {}
        left.cancel();
        return Ok(());
      }
      let mut skip_duplicate_initial = had_initial;
      loop {
        match down.message().await {
          Ok(Some(message)) => {
            if let Some(request) = message.exec {
              if skip_duplicate_initial {
                skip_duplicate_initial = false;
                continue;
              }
              if let Some(hook) = &activity_hook {
                hook.trigger();
              }
              if let Some(run) = &bound_run
                && !exec_request_allowed_for_bound_run(&request, run, &ended, &service)
              {
                let error = ControlError::denied("exec does not belong to this client execution invocation");
                // The remote side may already have closed; a failed refusal
                // delivery has no remaining recipient.
                if up
                  .send(TaskRequest {
                    payload: Some(task_request::Payload::Error(task_error(&error.into()))),
                  })
                  .await
                  .is_err()
                {
                  tracing::debug!("exec task {id}: control left before invocation refusal");
                }
                break;
              }
              if requests.send(Ok(request)).await.is_err() {
                tracing::debug!("exec task {id}: a request after the exec ended");
              }
            }
          }
          Ok(None) => break,
          Err(status) => {
            tracing::debug!("exec task {id}: task stream: {}", status.message());
            break;
          }
        }
      }
      left.cancel();
      Ok(())
    }
  };
  let relay = async move {
    if initial_denied {
      return;
    }
    let error = |status: &tonic::Status| TaskRequest {
      payload: Some(task_request::Payload::Error(task_error(status))),
    };
    let inbound = Box::pin(ReceiverStream::new(inbound));
    let opening = async {
      if preserve {
        service.open_preserving(inbound).await
      } else {
        service.open(inbound).await
      }
    };
    let opened = tokio::select! {
      biased;
      // A capacity waiter owns no process yet. Cancel its admission when
      // control drops the task stream, rather than starting it later.
      () = left.cancelled() => return,
      result = opening => result,
    };
    let mut responses = match opened {
      Ok(responses) => responses,
      Err(status) => {
        // The control plane gave up waiting; nothing to tell it.
        if up.send(error(&status)).await.is_err() {
          tracing::debug!("exec task {id}: the control plane left before the refusal");
        }
        return;
      }
    };
    loop {
      let response = tokio::select! {
        response = responses.next() => response,
        () = left.cancelled() => break,
      };
      let Some(response) = response else {
        break;
      };
      let (message, last) = match response {
        Ok(response) => {
          if let Some(hook) = &activity_hook {
            hook.trigger();
          }
          (
            TaskRequest {
              payload: Some(task_request::Payload::Exec(response)),
            },
            false,
          )
        }
        Err(status) => (error(&status), true),
      };
      if up.send(message).await.is_err() || last {
        break;
      }
    }
  };
  let (pump_res, ()) = tokio::join!(pump, relay);
  pump_res
}

/// Opens the `FsTask` stream for `id` and serves a workspace filesystem
/// session using `HostFs`: the control plane's `SessionRequest`s flow down
/// into `HostFs::serve_stream`, and its `SessionResponse`s flow back up as
/// `FsTaskRequest` frames.
///
/// When `initial` was piggybacked on `FsTask`, `HostFs::serve_stream` begins
/// mounting immediately while the `FsTask` gRPC stream is still opening so
/// `TaskId` and `FsMounted` ride the same initial WAN flight (1 RTT instead of
/// 2).
async fn fs_task(client: Client, id: u64, initial: Option<SessionRequest>, activity_hook: Option<Arc<ActivityHook>>) -> Result<()> {
  let (up, rx) = mpsc::channel::<FsTaskRequest>(RESULTS);
  let named = FsTaskRequest {
    payload: Some(fs_task_request::Payload::TaskId(id)),
  };
  up.send(named).await.context("the fs task stream closed")?;

  let left = CancellationToken::new();
  let (req_tx, req_rx) = mpsc::channel::<std::result::Result<SessionRequest, String>>(RESULTS);
  let (resp_tx, mut resp_rx) = mpsc::channel::<SessionResponse>(RESULTS);

  let had_initial = initial.is_some();
  if let Some(first) = initial {
    let _ = req_tx.send(Ok(first)).await;
  }

  let pump = {
    let left = left.clone();
    let activity_hook = activity_hook.clone();
    async move {
      let response = client.runners().fs_task(ReceiverStream::new(rx)).await;
      let mut down = match response {
        Ok(response) => response.into_inner(),
        Err(status) => {
          tracing::debug!("fs task {id}: open stream: {}", status.message());
          drop(req_tx);
          left.cancel();
          return Err(anyhow::Error::from(status).context(format!("open fs task {id}")));
        }
      };
      let mut skip_first = had_initial;
      loop {
        match down.message().await {
          Ok(Some(message)) => {
            if let Some(request) = message.fs {
              if skip_first {
                // Already queued from `FsTask.initial`; skip the backward-compat duplicate.
                skip_first = false;
                continue;
              }
              if let Some(hook) = &activity_hook {
                hook.trigger();
              }
              if req_tx.send(Ok(request)).await.is_err() {
                tracing::debug!("fs task {id}: a request after the fs session ended");
                break;
              }
            }
          }
          Ok(None) => break,
          Err(status) => {
            tracing::debug!("fs task {id}: fs task stream: {}", status.message());
            break;
          }
        }
      }
      drop(req_tx);
      left.cancel();
      Ok(())
    }
  };

  let serve = async move {
    let incoming = ReceiverStream::new(req_rx);
    needy_core_executor::fs::HostFs::serve_stream(incoming, resp_tx, needy_core_executor::fs::HostFs::open_mount).await;
  };

  let send_up = {
    let left = left.clone();
    async move {
      loop {
        let response = tokio::select! {
          response = resp_rx.recv() => response,
          () = left.cancelled() => break,
        };
        let Some(response) = response else {
          break;
        };
        if let Some(hook) = &activity_hook {
          hook.trigger();
        }
        let message = FsTaskRequest {
          payload: Some(fs_task_request::Payload::Fs(response)),
        };
        if up.send(message).await.is_err() {
          break;
        }
      }
    }
  };

  let (pump_res, (), ()) = tokio::join!(pump, serve, send_up);
  pump_res
}

/// Joins or loads the credential, then sends heartbeats and takes tasks
/// from the control plane until a termination signal; the processes it
/// started are killed then. A second termination signal ends that where it
/// is and fails, naming the processes still running. Ends with an error when
/// the control plane refuses the runner's credential.
pub async fn serve(config: Config) -> Result<()> {
  serve_with_labels(config, false).await
}

/// Serves an enrolled runner. Explicit labels are persisted only after the
/// control plane accepts their syntax and invitation-imposed constraints.
pub async fn serve_with_labels(config: Config, persist_labels: bool) -> Result<()> {
  // Listening before the join: a signal during it lets the join end and
  // the credential be stored, which the control plane has already issued
  // and counted against the join token, before the runner stops.
  let termination = needy_api_server::termination::Termination::listen().context("cannot handle termination signals")?;
  let served = async {
    let mut runner = Runner::start(config).await?;
    if persist_labels && !runner.read_only {
      runner.beat().await.context("runner label overrides were not accepted; saved settings are unchanged")?;
      runner.enrollment.settings.labels = runner.labels.clone();
      store(&runner.path, &runner.enrollment)?;
    }
    tracing::info!("runner {} dialing the control plane at {}", runner.name(), runner.control);
    runner.serve(termination.stop()).await
  };
  match termination.unless_forced(served).await {
    Some(served) => served,
    None => {
      let message = "exited at a second termination signal before the runner's processes were killed";
      tracing::error!("{message}");
      bail!(message)
    }
  }
}

#[cfg(all(test, unix))]
#[path = "runner_test.rs"]
mod tests;

/// Private, same-account helper startup data. The CLI hands this through a
/// protected file, never argv or the environment. It contains no control token.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientExecutionConfig {
  pub control: Option<String>,
  pub command: Option<Vec<String>>,
  #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
  pub headers: std::collections::BTreeMap<String, String>,
  pub holder: String,
  pub capability: String,
  pub run: String,
  pub directory: PathBuf,
}

/// Serves exactly one client's reserved invocation, across viewer loss and
/// control restarts. The control plane's run state, rather than viewer or
/// connection lifetime, decides when its capability stops being accepted.
pub async fn serve_client_execution(config: ClientExecutionConfig) -> Result<()> {
  let termination = needy_api_server::termination::Termination::listen().context("cannot handle execution holder signals")?;
  let stop = termination.stop();
  let service = ExecutorService {
    host: Host::default(),
    name: config.holder.clone(),
  };
  let host = service.host.clone();
  let dialer = Dialer {
    control: config.control.clone().unwrap_or_default(),
    command: config.command.clone(),
    headers: config.headers.clone(),
    bound_run: Some(config.run),
    ended: Arc::new(AtomicBool::new(false)),
    ephemeral: false,
    ephemeral_claimed: Arc::new(AtomicBool::new(false)),
    name: config.holder.clone(),
    path: config.directory.clone(),
    read_only: true,
    credential: Arc::new(Mutex::new(config.capability.clone())),
    service,
    tasks: TaskTracker::new(),
    grace: DISCONNECT_GRACE,
    orphaned: Mutex::default(),
    activity_hook: None,
    active_client: None,
    #[cfg(unix)]
    actor: None,
  };
  let (client_tx, mut client_rx) = tokio::sync::watch::channel::<Option<Client>>(None);
  let mut dialer = dialer;
  dialer.active_client = Some(client_tx);
  let tasks = dialer.tasks.clone();
  let heartbeats = async {
    loop {
      // Wait until the primary dialer has an established HTTP/2 channel rather
      // than spawning a duplicate connector command (e.g. a second cloudflared)
      // just for heartbeats.
      let base_client = loop {
        if let Some(c) = client_rx.borrow().clone() {
          break c;
        }
        tokio::select! {
          () = stop.cancelled() => return Ok::<_, anyhow::Error>(()),
          changed = client_rx.changed() => {
            if changed.is_err() {
              return Ok(());
            }
          }
        }
      };
      let beat = async {
        let client = base_client.with_headers(&config.headers)?.with_token(&config.capability)?;
        client
          .runners()
          .heartbeat(HeartbeatRequest {
            capabilities: Some(proto_capabilities(&Capabilities {
              actor: Default::default(),
              executor: [needy_config::profile::ExecutorDriver::Native].into(),
            })),
            host: Some(proto_runner_host(&self::host())),
            labels: Default::default(),
          })
          .await
          .map_err(needy_api_client::Error::from)?;
        Ok::<_, anyhow::Error>(())
      }
      .await;
      match beat {
        Err(error) if refused(&error) => return Ok::<_, anyhow::Error>(()),
        Err(error) => tracing::debug!("client execution holder heartbeat: {error:#}"),
        Ok(()) => {}
      }
      tokio::select! { () = stop.cancelled() => return Ok(()), () = tokio::time::sleep(RETRY) => {} }
    }
  };
  let served = async {
    tokio::select! {
      ended = dialer.run(stop.clone()) => match ended {
        Err(error) if refused(&error) => Ok(()),
        result => result,
      },
      ended = heartbeats => ended,
    }
  };
  let result = termination.unless_forced(served).await.context("execution holder was forced to stop")?;
  stop.cancel();
  host.shutdown().await;
  tasks.close();
  tasks.wait().await;
  result
}
