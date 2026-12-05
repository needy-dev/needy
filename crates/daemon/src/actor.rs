//! Wires a run to its actor: the guest listener the actor's init and
//! proxy call, the gateway its network goes through, and the actor its
//! profile's actor driver starts.
//!
//! The actor's tasks belong to its run and run under a child of the
//! run's token, which the actor's exit also cancels: the guest listener and
//! the gateway stop when the actor exits or its run stops.
//!
//! The actor's lifecycle is [`state`]: this module and the guest API
//! advance it, the same way for every driver.

pub mod state;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use needy_api_server::control::{Caller, ControlError};
use needy_api_server::{Health, Listen, Server};
use needy_config::profile::{FaultDomain, FileMode, Side as FileSide};
use needy_core::event::{ActorReady, ActorStart, ActorVmExit, Event};
use needy_core::types::{ActorState, Effect, Fired, Network, RunState};
use needy_core_actor::driver::{self, Channels, Driver, Facets, HostMount, Running, Side, Terminal};
use needy_core_actor::image::guest;
use needy_core_actor::sidecar::gateway;
use tokio_util::sync::CancellationToken;

use crate::Daemon;
use crate::pool::Instance;
use crate::run::Run;
use crate::store::{self, InstanceKind, InstanceRecord, InstanceState};

// NOTICE: the guest's state is not kept, so the actor gets a short time to
// exit on `SIGTERM` before it is killed; a run's stop waits this long at
// most for its actor.
pub(crate) const VM_STOP_GRACE: Duration = Duration::from_secs(3);

/// What this host gives every actor driver: the actor image, the KVM
/// device and where guest disks go, as the daemon was configured.
pub fn host(daemon: &Daemon) -> driver::Host {
  driver::Host {
    image: daemon.config.actor_image.clone(),
    kvm: daemon.config.kvm.clone(),
    guest_disks: daemon.config.guest_disks.clone(),
  }
}

/// The guest needy this daemon brings into its actors: the one the
/// operator named, else one next to this daemon's executable, else on
/// Linux this executable itself; checked to be a static Linux build for the
/// actors' architecture.
pub fn guest_needy(config: &crate::Config) -> Result<std::path::PathBuf> {
  let exe = std::env::current_exe().context("cannot find this daemon's own executable")?;
  Ok(guest::find(config.guest_needy.as_deref(), &exe, guest::arch())?)
}

/// The driver that runs this host's actors as `actor` (a profile's
/// `actor:`) says: the only place the daemon picks an actor driver, through
/// the drivers' table (`needy_core_actor::driver::new`), injecting the
/// daemon's container runtime boundaries for container drivers.
pub fn driver_for(daemon: &Daemon, actor: &needy_config::profile::Actor) -> Result<Box<dyn Driver>> {
  Ok(crate::holder::driver_with_backends(&host(daemon), actor, daemon.images.backends())?)
}

/// Where the daemon and `run`'s actor meet, as its driver names them.
pub fn channels(daemon: &Daemon, run: &Run) -> Result<Channels> {
  Ok(driver_for(daemon, &run.profile.actor)?.channels(&run.dir))
}

/// What `run`'s actor driver presents and how it is reached.
pub fn facets(run: &Run) -> Facets {
  driver::facets(run.profile.actor.driver)
}

/// Fails unless this host can run `run`'s actor. A create checks this
/// before it acquires anything, so a host without KVM, or without the
/// container's OCI runtime or image, fails at once.
pub async fn check_host(daemon: &Daemon, run: &Run) -> Result<()> {
  let driver = driver_for(daemon, &run.profile.actor)?;
  driver.check_host().await?;
  guest_needy(&daemon.config)?;
  let mut required = Vec::new();
  for (is_error, message) in identity_findings(driver.as_ref(), run.recipe.as_ref()) {
    if is_error {
      required.push(message);
    } else {
      tracing::info!("run {}: {message}", run.id);
    }
  }
  if !required.is_empty() {
    bail!("{}", required.join("; "));
  }
  Ok(())
}

/// What of `recipe` (or of a plain machine) `driver` does not present, as
/// findings: an error, `true`, for a field the recipe requires, a warning
/// otherwise.
pub fn identity_findings(driver: &dyn Driver, recipe: Option<&needy_core::recipe::CompiledRecipe>) -> Vec<(bool, String)> {
  driver
    .identity_gaps(recipe)
    .into_iter()
    .map(|gap| match gap.field {
      Some(field) if recipe.is_some_and(|r| r.required.contains(&field)) => {
        (true, format!("the recipe requires {}, which a {} actor does not present: {}", field.as_str(), driver.name(), gap.message))
      }
      Some(field) => (false, format!("{} ({}): {}", field.as_str(), driver.name(), gap.message)),
      None => (false, format!("{}: {}", driver.name(), gap.message)),
    })
    .collect()
}

/// The explicit mounts of `run`: executor directories or files presented
/// inside the actor.
pub fn mounts(run: &Run) -> Vec<HostMount> {
  let mut mounts = Vec::new();
  for (name, mapping) in &run.profile.files.mappings {
    if !crate::files::selected(run, name) || mapping.mode != FileMode::Mount {
      continue;
    }
    let (FileSide::Executor { name: exec, path }, FileSide::Actor(target)) = (&mapping.from, &mapping.to) else {
      continue;
    };
    let Some(instance) = run.executor(exec) else {
      continue;
    };
    mounts.push(HostMount {
      target: target.clone(),
      executor: exec.clone(),
      // The executor's home: a native runner's user's, or the profile
      // user's in a container.
      source: instance.expand_home(path),
      writable: mapping.writable,
      sftp_command: instance.handle.sftp.clone(),
      lazy: false,
      hybrid_tmp: false,
    });
  }
  mounts
}

/// Mount parents before children, including `host_fs` projections and Feature
/// sync directories. A file inside a sync directory or an explicit `files:`
/// override under a `host_fs` root must overlay the parent mount, rather than
/// be hidden when the parent is mounted later. Both host and guest mounts use
/// this.
pub(crate) fn mounts_with_sync(daemon: &Daemon, run: &Run) -> Vec<HostMount> {
  let mut mounts: Vec<_> = crate::host_fs::mounts(run).into_iter().chain(mounts(run)).chain(crate::sync::mounts(daemon, run)).collect();
  mounts.sort_by_key(|m| std::path::Path::new(&m.target).components().count());
  mounts
}

/// Starts the actor of `run`: its guest listener, its gateway, then the
/// actor itself.
pub async fn start(daemon: &Daemon, run: &Arc<Run>) -> Result<()> {
  let driver = driver_for(daemon, &run.profile.actor)?;
  let facets = facets(run);
  let actor = run.cancel.child_token();
  advance(run, ActorState::Starting);
  if let Err(e) = serve_guest(daemon, run, &actor).await {
    actor.cancel();
    advance(run, ActorState::Exited);
    return Err(e);
  }
  if let Err(e) = serve_gateway(daemon, run, &actor) {
    actor.cancel();
    advance(run, ActorState::Exited);
    return Err(e);
  }
  // Looked up again, not kept from the create's check: an operator may
  // have put a rebuilt one in place since.
  let guest = match guest_needy(&daemon.config) {
    Ok(guest) => guest,
    Err(e) => {
      actor.cancel();
      advance(run, ActorState::Exited);
      return Err(e);
    }
  };
  // A driver that sets the actor up from the host mounts the workspace
  // itself; a VM's init, or an Apple `container` actor's, does it inside.
  let mounts_dir = daemon.run_mounts_dir(&run.id);
  let mounts = match facets.workspace {
    Side::Guest => Vec::new(),
    Side::Host => {
      crate::workspace::warn_contains_mounts(&run.id, &run.profile, &mounts_dir);
      mounts_with_sync(daemon, run)
    }
  };
  let boot = run.boot();
  let layer_disks = boot.layer_disks.into_iter().map(|disk| disk.path).collect();
  daemon.snapshot_run(run).await?;
  let vm = match daemon
    .holder
    .start(crate::holder::Actor {
      run: run.id.clone(),
      dir: run.dir.clone(),
      host: host(daemon),
      profile_yaml: run.profile_yaml.clone(),
      recipe: run.recipe.clone(),
      mounts,
      mounts_dir,
      guest,
      layer_disks,
      snapshot_image: boot.snapshot_image,
    })
    .await
  {
    Ok(vm) => vm,
    Err(e) => {
      actor.cancel();
      advance(run, ActorState::Exited);
      return Err(e);
    }
  };
  run.emit(&Event::ActorStart(ActorStart {
    pid: vm.pid(),
    vcpus: vm.vcpus(),
    mem_mib: vm.mem_mib(),
    driver: Some(driver.label()),
    capture: Some(facets.capture),
  }));
  // Recovery proves the holder identity from the protected snapshot. The
  // PID is diagnostic metadata, never ownership or liveness evidence.
  let record = InstanceRecord {
    id: store::actor_instance(&run.id),
    run: run.id.clone(),
    name: "actor".into(),
    kind: InstanceKind::Actor,
    // The control plane runs it, also when placed on its own runner.
    runner: None,
    driver: driver.name().into(),
    handle: run.dir.display().to_string(),
    pid: Some(i64::from(vm.pid())),
    state: InstanceState::Running,
    created_ms: needy_common::time::now_ms(),
    ended_ms: None,
  };
  daemon.start_instance(&record).await;
  let name = driver.name();
  // Where the actor has no sensors (Apple's `container`), `profile check`
  // says so, and the faults are not recorded as fired.
  if facets.identity.hwmon == Some(Side::Host) {
    schedule_sensor_faults(run, Arc::from(driver), &actor, Duration::ZERO, &Default::default());
  }
  // Only a driving program on a terminal has a process service to answer.
  if run.tty.is_some() {
    run.tasks.spawn(await_ready(daemon.clone(), run.clone(), actor.clone()));
  }
  run.tasks.spawn(watch(daemon.clone(), run.clone(), name, vm, actor));
  Ok(())
}

/// Moves `run`'s actor to `to`, and says whether it did. A transition its
/// lifecycle refuses, such as a guest that fetches its configuration twice,
/// changes nothing.
pub(crate) fn advance(run: &Run, to: ActorState) -> bool {
  match run.actor.advance(to) {
    Ok(_) => {
      tracing::debug!("run {}: the actor is {to}", run.id);
      true
    }
    Err(refused) => {
      tracing::debug!("run {}: {refused}", run.id);
      false
    }
  }
}

/// Connects to the actor's process service as soon as it answers, so the
/// actor is ready without waiting for a first attach, which then reuses the
/// connection. Gives up when the actor exits, or as an attach does.
async fn await_ready(daemon: Daemon, run: Arc<Run>, actor: CancellationToken) {
  tokio::select! {
    () = actor.cancelled() => {}
    connected = run.terminal.get_or_try_init(|| terminal(&daemon, &run)) => {
      if let Err(e) = connected {
        tracing::warn!("run {}: the actor is not ready: {e}", run.id);
      }
    }
  }
}

/// Schedules the run's sensor faults on an actor whose driver presents its
/// sensors from the host: each sets the sensors at its time after the
/// actor started, and is recorded in the run's trace as a VM's init records
/// it.
// TODO(chaos-sensor): a sensor fault `needy chaos add` adds later is
// refused (its `at` counts from the actor's start, which has passed, and a
// VM's init schedules sensor faults once, at boot); applying one at once
// waits for the owner to approve a guest call for it.
fn schedule_sensor_faults(
  run: &Arc<Run>,
  driver: Arc<dyn Driver>,
  actor: &CancellationToken,
  elapsed: Duration,
  applied: &std::collections::BTreeSet<String>,
) {
  for (name, fault) in run.injector.faults(FaultDomain::Sensor) {
    if applied.contains(&name) {
      continue;
    }
    let at = fault.at.map(Duration::from).unwrap_or_default().saturating_sub(elapsed);
    let temp_mc = needy_core::chaos::sensor_temp_mc(&fault);
    let (task_run, driver, actor) = (run.clone(), driver.clone(), actor.clone());
    run.tasks.spawn(async move {
      let run = task_run;
      tokio::select! {
        () = actor.cancelled() => return,
        () = tokio::time::sleep(at) => {}
      }
      if let Err(e) = driver.overheat(&run.dir, temp_mc) {
        tracing::warn!("run {}: cannot apply the sensor fault {name}: {e}", run.id);
        return;
      }
      run.emit(&Event::FaultInjected(Fired {
        name,
        domain: FaultDomain::Sensor,
        target: "coretemp".into(),
        effect: Effect {
          temp_mc: Some(temp_mc),
          ..Effect::default()
        },
      }));
    });
  }
}

/// Restores control-side services for the existing actor. Sensor deadlines
/// retain their original origin; changes already recorded are not injected
/// twice, and a deadline crossed during the gap runs as soon as control returns.
pub(crate) fn resume_services(daemon: &Daemon, run: &Arc<Run>, actor: &CancellationToken, events: &[needy_trace::Event]) -> Result<()> {
  if facets(run).identity.hwmon == Some(Side::Host) {
    let started = events.iter().find(|event| event.kind == "actor.start").map_or(run.created_ms, |event| event.time_ms);
    let elapsed = Duration::from_millis(needy_common::time::now_ms().saturating_sub(started).max(0) as u64);
    let applied = events
      .iter()
      .filter(|event| event.kind == "fault.injected")
      .filter_map(|event| {
        let fired: needy_core::types::Fired = serde_json::from_str(event.payload.get()).ok()?;
        (fired.domain == FaultDomain::Sensor).then_some(fired.name)
      })
      .collect();
    // NOTICE: if a crash follows a sensor write but precedes its queued trace
    // record, the idempotent temperature write can be repeated on adoption.
    schedule_sensor_faults(run, Arc::from(driver_for(daemon, &run.profile.actor)?), actor, elapsed, &applied);
  }
  if run.tty.is_some() {
    run.tasks.spawn(await_ready(daemon.clone(), run.clone(), actor.clone()));
  }
  Ok(())
}

/// How long an attach waits for the actor's process service: the guest
/// serves it once it started the driving program, after boot and setup.
// NOTICE: setup includes workspace mounts and copy-in, which take seconds on
// a large workspace; a minute covers them, and an attach to a run whose
// actor never serves its terminal fails then.
const TERMINAL_WAIT: Duration = Duration::from_secs(60);

/// The process service of `run`'s actor for its driving program on a
/// terminal, reached the way its driver says (the VM's vsock device under
/// Firecracker), once it answers ([`answers`]). Waits for the actor to serve
/// it while the run runs. The actor is ready from then on.
pub async fn terminal(daemon: &Daemon, run: &Arc<Run>) -> Result<Arc<Instance>, ControlError> {
  if run.is_remote_actor() {
    // Remote actor bridges register `run.bridged_terminal` when the guest's
    // terminal process service answers (`BridgeTerminalReady`). Wait until it
    // arrives or the run stops.
    // NOTICE: the terminal wait counts from the runner's `BridgeStarted`, as
    // a local actor's counts from its boot: before it, the runner fetches the
    // image layers, which takes minutes for a few hundred megabytes. That
    // part is bounded by the run itself: a runner that fails reports
    // `BridgeExit`, and a bridge that drops ends the actor.
    let mut started = run.remote_started.subscribe();
    tokio::select! {
      () = run.cancel.cancelled() => return Err(ControlError::Unavailable(format!("run {} stopped while waiting for its terminal", run.id))),
      () = run.actor.exited() => return Err(ControlError::Unavailable(format!("run {} stopped while waiting for its terminal", run.id))),
      _ = started.wait_for(|started| *started) => {}
    }
    let deadline = tokio::time::Instant::now() + TERMINAL_WAIT;
    loop {
      if let Some(instance) = run.bridged_terminal.get() {
        return Ok(instance.clone());
      }
      if run.cancel.is_cancelled() || run.actor.get() == Some(ActorState::Exited) {
        return Err(ControlError::Unavailable(format!("run {} stopped while waiting for its terminal", run.id)));
      }
      if tokio::time::Instant::now() >= deadline {
        return Err(ControlError::Unavailable(format!("timed out waiting for the terminal of run {}", run.id)));
      }
      tokio::select! {
        () = run.cancel.cancelled() => return Err(ControlError::Unavailable(format!("run {} stopped while waiting for its terminal", run.id))),
        () = run.actor.exited() => return Err(ControlError::Unavailable(format!("run {} stopped while waiting for its terminal", run.id))),
        () = tokio::time::sleep(Duration::from_millis(50)) => {}
      }
    }
  }
  let channels = channels(daemon, run).map_err(|e| ControlError::Failed(format!("run {}: {e:#}", run.id)))?;
  let client = connect_terminal(&channels, &run.cancel, &format!("run {}", run.id)).await?;
  if advance(run, ActorState::Ready) {
    run.emit(&Event::ActorReady(ActorReady {}));
  }
  Ok(Instance::actor(&run.id, Arc::new(client)))
}

/// Connects to an actor's process service on `channels.terminal`, waiting
/// until it answers ([`answers`]) or `cancel` fires. Shared by runs and
/// interactive image edit sessions.
pub(crate) async fn connect_terminal(
  channels: &Channels,
  cancel: &CancellationToken,
  label: &str,
) -> Result<needy_api_client::Client, ControlError> {
  let deadline = tokio::time::Instant::now() + TERMINAL_WAIT;
  let mut backoff = Duration::from_millis(10);
  loop {
    type Connecting<'a> =
      std::pin::Pin<Box<dyn std::future::Future<Output = Result<needy_api_client::Client, needy_api_client::Error>> + Send + 'a>>;
    let connect: Connecting<'_> = match &channels.terminal {
      Terminal::HybridVsock { device, port } => Box::pin(needy_api_client::Client::connect_firecracker_vsock(device, *port)),
      Terminal::Unix(path) => {
        let url = format!("unix:{}", path.display());
        Box::pin(async move { needy_api_client::Client::connect(&url).await })
      }
    };
    let connect = async move { answers(connect.await?).await };
    // Bound the connection itself, including the Firecracker handshake and
    // the first answer: a peer that accepts but never answers must not hold
    // `run attach`.
    let connected = tokio::select! {
      () = cancel.cancelled() => return Err(ControlError::Unavailable(format!("{label} stopped while waiting for its terminal"))),
      connected = tokio::time::timeout_at(deadline, connect) => {
        connected.map_err(|_| ControlError::Unavailable(format!("timed out waiting for the terminal of {label}")))?
      }
    };
    let error = match connected {
      Ok(client) => return Ok(client),
      Err(e) => e,
    };
    if tokio::time::Instant::now() >= deadline || cancel.is_cancelled() {
      return Err(ControlError::Unavailable(format!("the actor of {label} does not serve its terminal: {error}")));
    }
    tracing::debug!("{label}: the actor's terminal is not served yet: {error}");
    tokio::time::sleep(backoff).await;
    backoff = (backoff * 2).min(Duration::from_millis(200));
  }
}

/// `client` once the actor's process service behind it answers a request:
/// the one definition of an actor that is ready, for every driver and
/// transport.
// NOTICE: a relay can accept before the actor serves: vfkit's `connect`
// socket of a macos-vz actor accepts and only then dials the guest's vsock port,
// closing the connection when nothing listens there yet, so the first call
// failed with "transport error" (seen 2026-11-12 with `run create -it`). A
// health check waits for the service: the process service has no health
// service and answers `Unimplemented`; the closed relay fails the call with
// `Unknown` ("transport error"), not `Unavailable`. A socket Apple's
// `container` publishes (`--publish-socket`, an macos-apple-container actor's
// process socket) accepts on the host in the same way, seen the same day
// with `container` 1.7.1, see
// `docs/ai/references/architecture/2026-11-12-macos-apple-container-actor-evidence.md`.
// Firecracker's hybrid vsock answers `OK` to its handshake only when the
// guest listens, but asking it too keeps one definition (drivers design,
// "Lifecycles").
async fn answers(client: needy_api_client::Client) -> Result<needy_api_client::Client, needy_api_client::Error> {
  match client.health().check(needy_api_client::proto::v1::CheckRequest {}).await {
    Ok(_) => Ok(client),
    Err(status) if status.code() == tonic::Code::Unimplemented => Ok(client),
    Err(status) => Err(needy_api_client::Error::Status(status)),
  }
}

/// Serves the run's API to the actor on its guest channel, as
/// `Caller::Actor` bound to the run, until `actor` is cancelled.
pub(crate) async fn serve_guest(daemon: &Daemon, run: &Run, actor: &CancellationToken) -> Result<()> {
  let api = Arc::new(daemon.clone());
  let health = Health {
    instance_id: uuid::Uuid::new_v4().to_string(),
    role: "control",
  };
  let caller = Caller::Actor {
    run: run.id.clone(),
  };
  let listener = Server::new(health, caller)
    .runs(api.clone())
    .processes(api.clone())
    .fs(api.clone())
    .guest(api)
    .bind(&[Listen::Unix(run.dir.join("cu.sock"))])
    .await?;
  // A socket mounted into the actor keeps its file mode there, and the
  // driving program's proxy runs as the profile's user.
  // Only the holder dials this backend; the actor-facing socket is opened
  // by the holder, inside the private run directory.
  let id = run.id.clone();
  let stop = actor.clone();
  run.tasks.spawn(async move {
    if let Err(e) = listener.serve(stop).await {
      tracing::error!("run {id}: guest listener: {e:#}");
    }
  });
  Ok(())
}

/// Serves the actor's gateway on its gateway channel until `actor` is
/// cancelled.
pub(crate) fn serve_gateway(daemon: &Daemon, run: &Arc<Run>, actor: &CancellationToken) -> Result<()> {
  let path = &run.dir.join("cg.sock");
  // TODO(mitm): the gateway adds no headers (header injection was removed
  // on 2026-11-12); on HTTPS it needs a separate MITM infrastructure (its
  // own CA, opt-in, per host), deferred until that exists and the owner
  // approves it.
  let gateway = run_gateway(daemon, run, actor.clone());
  // A socket left by an earlier daemon would make bind fail.
  if let Err(e) = std::fs::remove_file(path)
    && e.kind() != std::io::ErrorKind::NotFound
  {
    tracing::warn!("cannot remove {}: {e}", path.display());
  }
  let listener = tokio::net::UnixListener::bind(path).with_context(|| format!("cannot listen on {}", path.display()))?;
  {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("cannot restrict {}", path.display()))?;
  }
  run.tasks.spawn(gateway.run(tokio_stream::wrappers::UnixListenerStream::new(listener)));
  Ok(())
}

/// Prepares a remote actor run without starting a local VM: advances the actor
/// state to `Starting` and registers its per-run [`Gateway`] for the shared
/// TCP gateway listener (authenticated by the Node Authorizer).
// NOTICE: a runner that runs the actor's gateway itself
// (`BridgeAttach.local_gateway`) makes the bridge close this one when it
// attaches (`bridge::attach_bridge`), so exactly one gateway enforces the
// run's network; an older runner proxies to this one, as before.
pub(crate) fn start_remote(daemon: &Daemon, run: &Arc<Run>) {
  advance(run, ActorState::Starting);
  run.set_gateway(run_gateway(daemon, run, run.cancel.child_token()));
}

/// The gateway of `run`'s actor on this daemon: its profile's network and
/// faults, the daemon's blocked CIDRs, recording in the run's trace and
/// advancing its activity, until `cancel`.
fn run_gateway(daemon: &Daemon, run: &Arc<Run>, cancel: CancellationToken) -> Arc<gateway::Gateway> {
  let activity_run = run.clone();
  gateway(
    &run.profile.actor.network,
    run.trace.clone(),
    run.injector.clone(),
    daemon.gateway_blocked_cidrs.clone(),
    daemon.gateway_upstream.clone(),
    cancel,
    Arc::new(move || activity_run.touch_activity()),
  )
}

/// An actor's gateway: the allowlist and services of the profile's
/// `actor.network`, the faults in `injector`, never connecting to
/// `blocked_cidrs` (the daemon's `--gateway-block-cidr`), leaving through
/// `upstream` (`--gateway-upstream`; services always directly), recording in
/// `trace` and calling `on_activity` on each request, until `cancel`. The
/// one place an actor's gateway is built: by the daemon for an actor it
/// runs or whose runner proxies to it, and by an actor runner for the actor
/// it hosts (`actor_runner`), so the two enforce the same policy.
// NOTICE: `upstream` is the builder's own: the daemon's for a gateway it
// runs, the runner's for one a runner runs. A daemon's upstream is not sent
// to its runners: its credentials file is on the daemon's host, and a
// per-actor proxy is the runner Pod's to name (runner gateway design,
// "Upstream proxy").
pub(crate) fn gateway(
  network: &needy_config::profile::ActorNetwork,
  trace: needy_trace::Dispatch,
  injector: Arc<needy_core::chaos::Injector>,
  blocked_cidrs: Vec<gateway::IpCidr>,
  upstream: gateway::Upstream,
  cancel: CancellationToken,
  on_activity: Arc<dyn Fn() + Send + Sync>,
) -> Arc<gateway::Gateway> {
  let policy = needy_core::network::Policy::actor(network);
  let egress = gateway::EgressPolicy::default().with_blocked_cidrs(blocked_cidrs);
  let options = gateway::GatewayOptions::default().with_egress(egress).with_upstream(upstream).with_on_activity(on_activity);
  Arc::new(gateway::Gateway::with_options(policy, trace, Network::Actor, Some(injector), cancel, options))
}

/// Removes the sockets of an actor of kind `kind` from the run's directory
/// `dir`: the driver's channels and the control backends behind the holder.
/// Only a completed invocation removes these; control suspend preserves them.
pub fn remove_sockets(daemon: &Daemon, actor: &needy_config::profile::Actor, dir: &Path) {
  let driver = match driver_for(daemon, actor) {
    Ok(driver) => driver,
    // An actor whose driver this daemon lacks never started and left none.
    Err(e) => {
      tracing::debug!("no actor sockets to remove from {}: {e:#}", dir.display());
      return;
    }
  };
  for path in driver.channels(dir).sockets.into_iter().chain([dir.join("cu.sock"), dir.join("cg.sock")]) {
    if let Err(e) = std::fs::remove_file(&path)
      && e.kind() != std::io::ErrorKind::NotFound
    {
      tracing::warn!("cannot remove {}: {e}", path.display());
    }
  }
}

/// Waits for the actor to exit, which a VM does when the guest reboots after
/// the driving program, then stops the actor's tasks and finishes the run.
/// An actor that exits before the driving program reported its exit fails
/// the run instead, with the actor's exit and the end of its log as the
/// reason. `name` is the actor's driver.
pub(crate) async fn watch(daemon: Daemon, run: Arc<Run>, name: &'static str, mut vm: Box<dyn Running>, actor: CancellationToken) {
  let waited = tokio::select! {
    waited = vm.wait() => waited,
    () = actor.cancelled() => {
      if daemon.suspending.load(std::sync::atomic::Ordering::SeqCst) {
        // Only control ended. Dropping this remote wait leaves the original
        // driver handle and actor owned by the protected holder.
        return;
      }
      // The run stopped: its VM stops with it.
      if let Err(e) = vm.stop(VM_STOP_GRACE).await {
        tracing::warn!("run {}: cannot stop {name} {}: {e}", run.id, vm.pid());
      }
      advance(&run, ActorState::Exited);
      release_actor(&daemon, &run).await;
      return;
    }
  };
  advance(&run, ActorState::Exited);
  if waited.is_err() {
    daemon.advance_instance(&run.id, &store::actor_instance(&run.id), InstanceState::Lost, needy_common::time::now_ms()).await;
  } else {
    release_actor(&daemon, &run).await;
  }
  let exit = match waited {
    Ok(status) => {
      use std::os::unix::process::ExitStatusExt;
      ActorVmExit {
        code: status.code(),
        signal: status.signal().map(needy_core_executor::signals::name),
        error: None,
      }
    }
    Err(e) => ActorVmExit {
      code: None,
      signal: None,
      error: Some(e.to_string()),
    },
  };
  actor.cancel();
  run.emit(&Event::ActorVmExit(exit.clone()));
  if run.state.get() == RunState::Stopping {
    // A graceful stop asked the actor to end and waits for this exit; the
    // stop mirrors out the executors, releases them and records the end.
    return;
  }
  if run.actor_exit().is_some() {
    if let Err(refused) = run.state.advance(RunState::Finished) {
      tracing::debug!("run {}: {refused}", run.id);
    }
  } else {
    let reason = vm_failure(name, &exit, &driver::log(&run.dir));
    tracing::warn!("run {} failed: {reason}", run.id);
    run.fail(reason);
  }
  daemon.finish_run(&run).await;
  // `needy report` right after the end must see it.
  run.trace.flush().await;
}

/// Records in `state.db` that run `run`'s actor ended.
pub(crate) async fn release_actor(daemon: &Daemon, run: &Run) {
  daemon.advance_instance(&run.id, &store::actor_instance(&run.id), InstanceState::Released, needy_common::time::now_ms()).await;
}

/// How many of the last lines of the VM's log a failure quotes.
const FAILURE_LOG_LINES: usize = 5;

/// Why a run whose VM exited before its driving program did failed: the
/// VM's exit and the last lines of the log Firecracker and the guest's
/// console share, on one line. `name` is the actor's driver.
pub(crate) fn vm_failure(name: &str, exit: &ActorVmExit, log: &Path) -> String {
  let status = match exit {
    ActorVmExit {
      error: Some(error), ..
    } => format!("waiting for {name} failed: {error}"),
    ActorVmExit {
      code: Some(code), ..
    } => format!("{name} exited with code {code}"),
    ActorVmExit {
      signal: Some(signal),
      ..
    } => format!("{name} was killed by {signal}"),
    ActorVmExit { .. } => format!("{name} exited"),
  };
  let mut reason = format!("the actor exited before its driving program did: {status}");
  match std::fs::read(log) {
    Ok(bytes) => {
      let text = String::from_utf8_lossy(&bytes);
      let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
      let tail = &lines[lines.len().saturating_sub(FAILURE_LOG_LINES)..];
      if !tail.is_empty() {
        reason.push_str("; its log ends: ");
        reason.push_str(&tail.join(" | "));
      }
    }
    Err(e) => reason.push_str(&format!("; cannot read {}: {e}", log.display())),
  }
  reason
}

#[cfg(test)]
#[path = "actor_test.rs"]
mod tests;
