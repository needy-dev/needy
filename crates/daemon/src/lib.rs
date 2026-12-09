//! The daemon: the control plane's policy, and the executor role. It decides
//! when to do what for which run; `core-actor` and `core-executor` are
//! the mechanisms. Listening, authentication and the wire are
//! `needy-api-server`'s; the daemon implements its domain traits.
//!
//! - `run`: runs (create, get, list, stop) and their states.
//! - `pool`: executor instances by key, their reference counts and slots.
//! - `routing`: the `exec.decide` chain and the executors' path maps.
//! - `relay`: exec streams between a caller and an instance, through the
//!   stream filters installed for the run.
//! - `files`: copy-in and mirror-out on the run's side.
//! - `actor`: wires a run to its actor: the VM, the guest listener and
//!   the gateway.
//! - `guest`: the actor's side of its run (`GuestService`).
//! - `runners`: the runner registry (`RunnerService`) over `store`.
//! - `clients`: the client registry (`ClientService`) over `store`:
//!   pairing codes and the clients' own tokens.
//! - `schedule`: which runner a profile's `runner:` selector names, and
//!   where an actor or executor of a run is created.
//! - `check`: `profile check` through the control plane.
//! - `link`: runners' control streams and task streams, and the executor
//!   that reaches a connected runner's machine through them.
//! - `store`: `state.db`, the control plane's own state: the runner and
//!   client registries, and runs with their instances and processes.
//! - `reconcile`: who ends a run's instances and processes, and what the
//!   control plane does with the runs it finds open at start and with a
//!   runner's report when it connects.
//! - [`executor`]: the executor role.
//!
//! Every long-lived task has an owner: the daemon or a run (whose actor
//! runs under a child token). An owner spawns its tasks into its
//! `TaskTracker` under its `CancellationToken`; stopping the owner cancels
//! them and waits for them.
//

pub mod capabilities;
#[cfg(unix)]
pub mod discovery;
pub mod executor;
#[cfg(unix)]
pub mod holder;
pub mod runner;

#[cfg(unix)]
mod actor;
#[cfg(unix)]
mod actor_runner;
#[cfg(unix)]
mod bridge;
#[cfg(unix)]
mod chaos;
#[cfg(unix)]
mod check;
#[cfg(unix)]
mod clients;
#[cfg(unix)]
mod files;
#[cfg(unix)]
mod fs;
#[cfg(unix)]
pub mod gateway_tcp;
#[cfg(unix)]
mod guest;
#[cfg(unix)]
mod host_fs;
#[cfg(unix)]
mod image;
#[cfg(unix)]
mod link;
#[cfg(unix)]
mod pool;
#[cfg(unix)]
mod reconcile;
#[cfg(unix)]
mod relay;
#[cfg(unix)]
mod routing;
#[cfg(unix)]
mod run;
#[cfg(unix)]
mod runners;
#[cfg(unix)]
mod schedule;
#[cfg(unix)]
mod static_clients;
#[cfg(unix)]
mod static_file;
#[cfg(unix)]
mod static_runners;
#[cfg(unix)]
mod store;
#[cfg(unix)]
mod sync;
#[cfg(unix)]
mod workspace;

#[cfg(all(test, unix))]
mod testing;

#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use anyhow::{Context, Result, bail};
#[cfg(unix)]
use needy_api_server::control::{Caller, ControlError, RunnerHost};
#[cfg(unix)]
use needy_api_server::{Health, Listen, Server, create_private_dir};
#[cfg(unix)]
use needy_core::types::RunState;
#[cfg(unix)]
use needy_core_executor::driver::{self, LinuxContainer, Native};
#[cfg(unix)]
use needy_trace::sink::sqlite::Store;
#[cfg(unix)]
use tokio_util::sync::CancellationToken;
#[cfg(unix)]
use tokio_util::task::TaskTracker;

#[cfg(unix)]
use crate::pool::{Instance, Pool};
#[cfg(unix)]
use crate::run::Registry;

#[cfg(unix)]
/// Where the control daemon keeps its state and finds its images.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Config {
  /// Executable that implements the local `daemon holder` entry point.
  /// The composition layer supplies it; an embedding process need not be the CLI.
  pub holder_executable: PathBuf,
  /// `state.db`, `trace.db` and the runs' directories.
  pub state_dir: PathBuf,
  /// The local executor's socket.
  pub runtime_dir: PathBuf,
  /// needy's data directory (`$XDG_DATA_HOME/needy`): sync mappings'
  /// per-run copies, their seeds and the run copies of conflicts, the
  /// stores needy's features name by convention under `files/`, and
  /// image commit layers and histories.
  pub data_dir: PathBuf,
  /// needy's cache directory (`$XDG_CACHE_HOME/needy`): built image layers,
  /// snapshot records, materialized SquashFS disks, and cache-key mappings.
  pub cache_dir: PathBuf,
  /// The base VM image a VM driver boots for a profile without
  /// `actor.image`: `vmlinux`, `rootfs.ext4` and `firecracker`, or the
  /// `macos-vz` files, with their `manifest.json` (`needy image pull`;
  /// `needy_core_actor::image::vm::base_dir`).
  pub actor_image: PathBuf,
  /// The KVM device an actor's Firecracker opens:
  /// `needy_core_actor::driver::linux_firecracker::KVM` outside tests.
  pub kvm: PathBuf,
  /// The guest needy the operator named (`--guest-needy`), which every
  /// actor gets; `None` looks for one next to this daemon's executable
  /// (`needy_core_actor::image::guest::find`).
  pub guest_needy: Option<PathBuf>,
  /// Where the VM drivers keep the guest disks they make from it.
  pub guest_disks: PathBuf,
  /// The image of `linux-container` executors that name none.
  pub executor_image: String,
  /// How often runners send a heartbeat; told to them in every join and
  /// heartbeat response.
  pub heartbeat_interval: Duration,
  /// The runner that runs on this host, as the operator says
  /// (`--local-runner`). An actor placed on it, and its linux-container executors,
  /// are created by the control plane itself; `None` when no runner runs
  /// here.
  // TODO(runner-actor): actors on other runners need the actor role over
  // dial-out (the VM's lifecycle and its guest channel relayed through the
  // runner); until then only this runner hosts placed actors.
  pub local_runner: Option<String>,
  /// How long a restarted control plane waits for runners to report the
  /// instances of the runs it left open: [`REPORT_WAIT`] outside tests.
  pub report_wait: Duration,
  /// How long a graceful stop waits, after the driving program's grace
  /// period, for the actor to mirror out and end before it is killed:
  /// [`MIRROR_OUT_WAIT`] outside tests.
  pub mirror_out_wait: Duration,
  /// How long a merge driver session may run before it is cancelled and
  /// reported as a conflict: [`MERGE_DRIVER_TIMEOUT`] outside tests.
  #[serde(default = "default_merge_driver_timeout")]
  pub merge_driver_timeout: Duration,
  /// Optional YAML/JSON file containing pre-provisioned static runner
  /// credentials, hot-reloaded on mtime/inode change without restarting the
  /// daemon.
  #[serde(default)]
  pub runners_file: Option<PathBuf>,
  /// Optional YAML file declaring static control-plane clients and their
  /// tokens (or token hashes), hot-reloaded like `runners_file`, so a client
  /// can be provisioned before the daemon starts instead of pairing.
  #[serde(default)]
  pub clients_file: Option<PathBuf>,
  /// Reject all `host:` file mappings (copy-in, mirror-out, sync, and host workspaces).
  #[serde(default)]
  pub disable_host_files: bool,
  /// Restrict `host:` file mappings to canonical paths inside this directory.
  #[serde(default)]
  pub host_files_root: Option<PathBuf>,
  /// Optional shared TCP address (`HOST:PORT`) for the authenticated remote
  /// actor HTTP/CONNECT gateway.
  #[serde(default)]
  pub gateway_listen: Option<String>,
  /// Additional CIDR blocks (e.g. `10.0.0.0/8`, `192.168.0.0/16`) rejected by
  /// the actor gateway's egress policy for non-service targets.
  #[serde(default)]
  pub gateway_blocked_cidrs: Vec<String>,
  /// The upstream SOCKS5 proxy the actor gateways this daemon runs connect
  /// through (`--gateway-upstream`, `socks5h://HOST:PORT` or
  /// `socks5://HOST:PORT`); direct when unset. Not sent to runners.
  #[serde(default)]
  pub gateway_upstream: Option<String>,
  /// A file of `USERNAME:PASSWORD` for `gateway_upstream`
  /// (`--gateway-upstream-credentials-file`), read again for each
  /// connection.
  #[serde(default)]
  pub gateway_upstream_credentials_file: Option<PathBuf>,
  /// The layer registry repository (`daemon.layer_registry`,
  /// `--layer-registry`): `[http://]HOST[:PORT]/PATH`, read and written.
  /// Built image steps are pushed to it and a step this host misses is
  /// pulled from it before it is built.
  #[serde(default)]
  pub layer_registry: Option<String>,
  /// Registry hosts whose TLS certificates are not verified
  /// (`daemon.insecure_registries`, `--insecure-registry`), for every OCI
  /// client of this daemon (features, the layer registry).
  #[serde(default)]
  pub insecure_registries: Vec<String>,
}

#[cfg(unix)]
fn default_merge_driver_timeout() -> Duration {
  MERGE_DRIVER_TIMEOUT
}

/// The upstream the actor gateways of a daemon of `config` connect
/// through, its credentials file checked now so a broken one fails the
/// start rather than every connection.
#[cfg(unix)]
async fn gateway_upstream(config: &Config) -> Result<needy_core_actor::sidecar::gateway::Upstream> {
  use needy_core_actor::sidecar::gateway::Upstream;
  let upstream = match &config.gateway_upstream {
    Some(url) => Upstream::socks5(url, config.gateway_upstream_credentials_file.clone())?,
    None if config.gateway_upstream_credentials_file.is_some() => {
      anyhow::bail!("gateway_upstream_credentials_file is set without gateway_upstream")
    }
    None => return Ok(Upstream::Direct),
  };
  upstream.check().await?;
  if let Some(via) = upstream.via() {
    tracing::info!("actor gateways on this daemon connect through the upstream proxy {via}");
  }
  Ok(upstream)
}

#[cfg(unix)]
pub use reconcile::REPORT_WAIT;
#[cfg(unix)]
pub use run::MIRROR_OUT_WAIT;
#[cfg(unix)]
pub use sync::MERGE_DRIVER_TIMEOUT;

/// The guest needy a control daemon of `config` brings into its actors, or
/// why it has none: the one `config` names, else `needy-linux-<arch>` next
/// to this executable, else on Linux this executable when it is a static
/// build (`needy_core_actor::image::guest::find`). Every actor start looks
/// it up again.
#[cfg(unix)]
pub fn guest_needy(config: &Config) -> anyhow::Result<PathBuf> {
  actor::guest_needy(config)
}

/// Normal cleanup did not complete within the shutdown budget or returned an
/// error. Retained state belongs to reconciliation, not to automatic deletion.
#[cfg(unix)]
#[derive(Debug, thiserror::Error)]
#[error("controlled daemon shutdown did not complete; inspect retained run state and daemon logs")]
pub struct IncompleteShutdown {
  pub runs: Vec<String>,
}

#[cfg(unix)]
/// The control daemon. Clones share it.
#[derive(Clone)]
pub struct Daemon {
  pub(crate) config: Arc<Config>,
  /// Parsed operator-configured CIDR blocks rejected by local and remote actor gateways.
  pub(crate) gateway_blocked_cidrs: Vec<needy_core_actor::sidecar::gateway::IpCidr>,
  /// How the actor gateways this daemon runs reach their upstreams.
  pub(crate) gateway_upstream: needy_core_actor::sidecar::gateway::Upstream,
  instance_id: String,
  discovery: Arc<discovery::Publisher>,
  /// `trace.db`, shared by the runs' SQLite sinks.
  pub(crate) traces: Store,
  /// `state.db`: the runner registry, and runs with their instances and
  /// processes.
  pub(crate) state: store::Store,
  /// Image layer store, cache-key index, and single-flight build table.
  pub(crate) images: Arc<image::Images>,
  pub(crate) runs: Arc<Registry>,
  pub(crate) pool: Arc<Pool>,
  /// The runners whose control streams are open.
  pub(crate) links: Arc<link::Links>,
  /// Statically configured runners hot-reloaded from `config.runners_file`.
  pub(crate) static_runners: Arc<static_runners::StaticRunners>,
  /// Statically configured clients hot-reloaded from `config.clients_file`.
  pub(crate) static_clients: Arc<static_clients::StaticClients>,
  /// Each runner's machine as its last heartbeat reported it.
  // NOTICE: kept in memory: a runner reports it in every heartbeat, so a
  // control plane that restarts knows it again within one heartbeat.
  pub(crate) runner_hosts: Arc<Mutex<HashMap<String, RunnerHost>>>,
  /// This machine, always available as the `local` executor.
  pub(crate) local: Arc<Instance>,
  /// The protected local process and actor owner.
  pub(crate) holder: holder::Client,
  /// Control cancellation must not be interpreted as an explicit run stop.
  pub(crate) suspending: Arc<AtomicBool>,
  /// The instance each process the daemon has seen runs on, for `attach`
  /// and `kill`, and who started it, for `ps`.
  // TODO(persistence): standalone processes outside runs remain in this map
  // until the daemon exits; `state.db` records only runs' processes, and
  // pruning standalone entries waits for an owner decision. Run-scoped
  // entries are evicted when their run completes cleanup
  // (`Daemon::evict_run_processes`).
  pub(crate) processes: Arc<Mutex<HashMap<String, relay::Known>>>,
  /// The daemon's own tasks: the local executor and the relays of commands
  /// outside any run.
  pub(crate) tasks: TaskTracker,
  /// Run creates in progress, which shutdown waits for.
  pub(crate) creates: TaskTracker,
  pub(crate) cancel: CancellationToken,
  /// Child of `cancel` that also cancels when the last `Daemon` clone drops,
  /// so background runner-maintenance tasks never leak file descriptors.
  pub(crate) maintenance_cancel: CancellationToken,
  _maintenance_guard: Arc<tokio_util::sync::DropGuard>,
  /// Ends the exec streams of commands outside any run. A child of
  /// `cancel`, cancelled with the runs when a shutdown begins, so those
  /// streams end while the server still serves, as a run's do.
  pub(crate) outside_runs: CancellationToken,
  /// Set when [`Daemon::shutdown`] begins, so a stream it ends says why.
  shutting_down: Arc<AtomicBool>,
  /// Set once the runs are stopped for a shutdown: serving starts it, and
  /// [`Daemon::shutdown`] waits for the same stop instead of starting
  /// another.
  runs_stopped: Arc<tokio::sync::OnceCell<()>>,
  cleanup_incomplete: Arc<AtomicBool>,
  shutdown_started: Arc<std::sync::OnceLock<std::time::Instant>>,
}

#[cfg(unix)]
impl Daemon {
  /// Opens `state.db` and the trace store, starts the in-process local
  /// executor, and reconciles the runs a previous control plane left open
  /// (`reconcile`).
  pub async fn start(config: Config) -> Result<Self> {
    Self::start_with_backends(config, holder::ContainerBackends::default()).await
  }

  pub(crate) async fn start_with_backends(config: Config, backends: holder::ContainerBackends) -> Result<Self> {
    let gateway_blocked_cidrs = config
      .gateway_blocked_cidrs
      .iter()
      .map(|raw| {
        raw
          .parse::<needy_core_actor::sidecar::gateway::IpCidr>()
          .map_err(|e| anyhow::anyhow!("invalid gateway_blocked_cidrs entry {raw:?}: {e}"))
      })
      .collect::<Result<Vec<_>>>()?;
    let gateway_upstream = gateway_upstream(&config).await?;
    let access = oci_registry::Access::standard()
      .with_insecure_registries(&config.insecure_registries)
      .context("invalid daemon.insecure_registries")?;
    for host in access.insecure_registries() {
      tracing::warn!("TLS certificates of registry {host} are not verified (insecure registry)");
    }
    let layer_registry = config
      .layer_registry
      .as_deref()
      .map(|text| {
        needy_core_actor::image::store::registry::Repository::parse(text)
          .map(|repository| needy_core_actor::image::store::registry::Registry::new(repository, access.clone()))
          .context("invalid daemon.layer_registry")
      })
      .transpose()?;
    if let Some(registry) = &layer_registry {
      tracing::info!("image steps are shared through the layer registry {}", registry.repository());
    }
    for dir in [&config.state_dir, &config.runtime_dir] {
      warn_if_shared(dir);
    }
    let instance_id = uuid::Uuid::new_v4().to_string();
    let discovery = Arc::new(discovery::Publisher::acquire(&config.runtime_dir, &instance_id)?);
    let runs_dir = config.state_dir.join("runs");
    create_private_dir(&runs_dir).with_context(|| format!("cannot create {}", runs_dir.display()))?;
    let trace_db = config.state_dir.join("trace.db");
    let traces = Store::open(&trace_db).await.with_context(|| format!("cannot open {}", trace_db.display()))?;
    let state_db = config.state_dir.join("state.db");
    let state = store::Store::open(&state_db).await.with_context(|| format!("cannot open {}", state_db.display()))?;
    let tasks = TaskTracker::new();
    let cancel = CancellationToken::new();

    // The holder, rather than this control instance, owns the native host.
    let holder = holder::Client::connect_with_backends(&config, backends.clone()).await?;
    let local_sock = config.runtime_dir.join("local.sock");
    let local_client = driver::connect(&format!("unix:{}", local_sock.display())).await?;
    let native = Arc::new(Native::new(local_client));
    let container = match LinuxContainer::new(driver::linux_container::Options {
      image: config.executor_image.clone(),
      state_dir: config.state_dir.clone(),
      allow: Vec::new(),
    }) {
      Ok(container) => Some(container),
      Err(e) => {
        tracing::warn!("linux-container executors are unavailable: {e}");
        None
      }
    };
    let links: Arc<link::Links> = Arc::default();
    let static_runners = Arc::new(static_runners::StaticRunners::new(config.runners_file.clone()));
    static_runners.reload(&links);
    let static_clients = Arc::new(static_clients::StaticClients::new(config.clients_file.clone()));
    static_clients.reload();
    let maintenance_cancel = cancel.child_token();
    let maintenance_guard = Arc::new(maintenance_cancel.clone().drop_guard());
    let images = Arc::new(image::Images::with_backends(&config.cache_dir, &config.data_dir, backends, access, layer_registry));
    let daemon = Self {
      local: Instance::machine(&native),
      pool: Arc::new(Pool::new(native, container, links.clone())),
      config: Arc::new(config),
      gateway_blocked_cidrs,
      gateway_upstream,
      instance_id,
      discovery,
      traces,
      images,
      runs: Arc::new(Registry::new(state.clone())),
      state,
      links,
      static_runners,
      static_clients,
      runner_hosts: Arc::default(),
      holder,
      suspending: Arc::default(),
      processes: Arc::default(),
      tasks,
      creates: TaskTracker::new(),
      outside_runs: cancel.child_token(),
      maintenance_cancel,
      _maintenance_guard: maintenance_guard,
      cancel,
      shutting_down: Arc::default(),
      runs_stopped: Arc::default(),
      cleanup_incomplete: Arc::default(),
      shutdown_started: Arc::default(),
    };
    if let Err(error) = daemon.reconcile_open_runs().await {
      // A failed activation can already own guest listeners and watches.
      // Stop only this control instance, preserving the original holder and
      // durable stop intent before releasing discovery for another retry.
      daemon.suspend_control().await;
      return Err(error.context("cannot reconcile the runs in state.db"));
    }
    // After reconciling, so every run a previous daemon left is ended or
    // listed again.
    sync::drain(&daemon).await;
    daemon.spawn_runner_maintenance();
    Ok(daemon)
  }

  /// Serves the control API on every address in `listen` until a
  /// termination signal, then detaches control with [`Daemon::suspend_control`]
  /// (also when serving failed) while the holder keeps surviving runs alive;
  /// embedders that want full teardown call [`Daemon::shutdown`] instead. A
  /// second termination signal ends the detach where it is and fails, naming
  /// the live runs; the caller should then exit.
  pub async fn serve(&self, listen: &[String], token: Option<String>) -> Result<()> {
    let termination = needy_api_server::termination::Termination::listen().context("cannot handle termination signals")?;
    let ended = termination
      .unless_forced(async {
        let served = self.serve_until(listen, token, termination.stop()).await;
        if self.cleanup_incomplete.load(Ordering::SeqCst) {
          return Err(
            IncompleteShutdown {
              runs: self.runs.live().iter().map(|run| run.id.clone()).collect(),
            }
            .into(),
          );
        }
        served
      })
      .await;
    match ended {
      Some(served) => served,
      None => {
        let left: Vec<String> = self.runs.live().iter().map(|s| s.id.clone()).collect();
        // NOTICE: the runs' executors, VMs and sockets stay behind until the
        // next control daemon on this state directory reconciles them at
        // start, and runners end their processes after their grace period.
        let message = if left.is_empty() {
          "exited at a second termination signal before the shutdown ended".to_string()
        } else {
          format!("exited at a second termination signal; these runs were not cleaned up: {}", left.join(", "))
        };
        // The protected holder and its native socket still own the surviving
        // work. Even a forced control exit must not unlink their listener.
        self.discovery.retract();
        tracing::error!("{message}");
        bail!(message)
      }
    }
  }

  async fn serve_until(&self, listen: &[String], token: Option<String>, stop: CancellationToken) -> Result<()> {
    let result = self.serve_listeners(listen, token, stop).await;
    // `serve_listeners` suspends control before stopping the server on a
    // termination signal so open exec streams drain cleanly; if serving failed
    // or ended early, detach control here once.
    if !self.suspending.load(Ordering::SeqCst) {
      self.suspend_control().await;
    }
    result
  }

  async fn serve_listeners(&self, listen: &[String], token: Option<String>, stop: CancellationToken) -> Result<()> {
    let management = self.config.runtime_dir.join("daemon.sock");
    let mut listen: Vec<Listen> = listen.iter().map(|l| Listen::parse(l)).collect();
    if !listen.iter().any(|address| matches!(address, Listen::Unix(path) if path == &management)) {
      listen.insert(0, Listen::Unix(management.clone()));
    }
    // SAFETY: geteuid has no preconditions and does not mutate process state.
    let owner = unsafe { libc::geteuid() };
    let server = self.server(token).management_socket(management.clone(), owner).bind(&listen).await?;
    for address in server.addresses() {
      tracing::info!("control daemon listening on {address}");
    }
    // Keep control/runner streams available until normal run cleanup has
    // finished. Cancelling the listeners first would cut off mirror-out.
    let server_stop = CancellationToken::new();
    if let Some(gateway_address) = &self.config.gateway_listen {
      let bound = self.bind_gateway_tcp(gateway_address).await?;
      if let Ok(local) = bound.local_addr() {
        tracing::info!("shared actor gateway listening on tcp://{local}");
      }
      // The accept loop runs in `self.tasks`, which `suspend_control` drains,
      // so it must stop with control (`self.cancel`), not only with the
      // server after that drain: otherwise every stop waited out the drain
      // and ended in `cleanup_incomplete`.
      self.tasks.spawn(bound.serve(self.cancel.child_token()));
    }
    let serving = server.serve(server_stop.clone());
    tokio::pin!(serving);
    let address = format!("unix:{}", management.display());
    let ready = needy_api_client::ready::wait_expected(&address, Duration::from_secs(30), "control", &self.instance_id);
    tokio::pin!(ready);
    tokio::select! {
      result = &mut serving => { result?; return Ok(()); }
      result = &mut ready => { result?; self.discovery.publish(&address)?; }
      () = stop.cancelled() => {}
    }
    tokio::select! {
      result = &mut serving => result?,
      () = stop.cancelled() => {
        self.suspend_control().await;
        self.links.close_all();
        server_stop.cancel();
        serving.await?;
      }
    }
    Ok(())
  }

  /// The control API: runs, processes and the runner and client
  /// registries, for the operator holding `token` (the bootstrap and admin
  /// credential), for paired clients holding their own tokens, and for
  /// runners holding their credentials.
  pub(crate) fn server(&self, token: Option<String>) -> Server {
    let api = Arc::new(self.clone());
    let health = Health {
      instance_id: self.instance_id.clone(),
      role: "control",
    };
    Server::new(health, Caller::Operator)
      .token(token)
      .runs(api.clone())
      .images(api.clone())
      .processes(api.clone())
      .fs(api.clone())
      .guest(api.clone())
      .runners(api.clone())
      .clients(api)
  }

  /// Stops management without ending admitted invocations. The holder keeps
  /// their processes and driver channels; the next control adopts its verified
  /// identity. `shutdown` remains the explicit full teardown for embedders.
  pub async fn suspend_control(&self) {
    if self.suspending.swap(true, Ordering::SeqCst) {
      return;
    }
    self.shutting_down.store(true, Ordering::SeqCst);
    self.creates.close();
    // Let an admitted create finish before closing its control-side services.
    // A crash during creation is reconciled from the holder and snapshot.
    self.creates.wait().await;
    for run in self.runs.live() {
      if let Err(error) = self.snapshot_run(&run).await {
        tracing::warn!("cannot snapshot run {}: {error:#}", run.id);
      }
      run.trace.flush().await;
    }
    self.cancel.cancel();
    self.holder.disconnect();
    self.links.close_all();
    self.tasks.close();
    for run in self.runs.live() {
      run.tasks.close();
    }
    // A server's graceful drain is bounded: a vanished viewer must not hold
    // a management restart forever. Tasks own no held OS runtime resources.
    let drained = async {
      for run in self.runs.live() {
        run.tasks.wait().await;
      }
      self.tasks.wait().await;
    };
    if tokio::time::timeout(Duration::from_secs(10), drained).await.is_err() {
      self.cleanup_incomplete.store(true, Ordering::SeqCst);
      tracing::warn!("control task drain exceeded 10s; runtime resources remain held");
    }
    // Drain the events emitted while relays and services ended before a new
    // control instance reads the next durable sequence.
    for run in self.runs.live() {
      run.trace.flush().await;
    }
    if let Err(error) = self.discovery.finish(!self.cleanup_incomplete.load(Ordering::SeqCst)) {
      self.cleanup_incomplete.store(true, Ordering::SeqCst);
      tracing::error!("cannot close control discovery: {error:#}");
    }
  }

  /// Unwinds the runs being created, stops every other run in the
  /// order they were created, then the daemon's own tasks and the local
  /// executor's processes, and waits for them.
  pub async fn shutdown(&self) {
    self.stop_runs().await;
    self.cancel.cancel();
    self.tasks.close();
    // Run cleanup and the control stream drain share this total deadline
    // with executor/task cleanup, rather than each resetting a stop budget.
    let elapsed = self.shutdown_started.get_or_init(std::time::Instant::now).elapsed();
    let remaining = Duration::from_secs(60).saturating_sub(elapsed);
    if tokio::time::timeout(remaining, async {
      if let Err(error) = self.holder.shutdown().await {
        tracing::warn!("cannot stop the runtime holder: {error:#}");
      }
      self.tasks.wait().await;
    })
    .await
    .is_err()
    {
      self.cleanup_incomplete.store(true, Ordering::SeqCst);
      tracing::error!("executor cleanup exceeded the shutdown budget");
    }
    if let Err(error) = self.discovery.finish(!self.cleanup_incomplete.load(Ordering::SeqCst)) {
      self.cleanup_incomplete.store(true, Ordering::SeqCst);
      tracing::error!("cannot record the daemon cleanup outcome: {error:#}");
    }
  }

  /// The first part of [`Daemon::shutdown`]: unwinds the runs being
  /// created and stops every other run. Serving calls it before it ends the
  /// runners' control streams, so the runners hear that the runs ended.
  async fn stop_runs(&self) {
    self
      .runs_stopped
      .get_or_init(|| async {
        if tokio::time::timeout(Duration::from_secs(55), self.stop_every_run()).await.is_err() {
          self.cleanup_incomplete.store(true, Ordering::SeqCst);
          self.outside_runs.cancel();
          tracing::error!("run cleanup exceeded 55s; remaining cleanup is incomplete");
        }
      })
      .await;
  }

  async fn stop_every_run(&self) {
    self.shutdown_started.get_or_init(std::time::Instant::now);
    self.shutting_down.store(true, Ordering::SeqCst);
    // A create sees its cancelled token before its next step and unwinds
    // through its rollback. A create that finished meanwhile is running
    // and is stopped below.
    for run in self.runs.live() {
      if run.state.get() == RunState::Creating {
        run.cancel.cancel();
      }
    }
    self.creates.close();
    self.creates.wait().await;
    for run in self.runs.live() {
      if let Err(e) = self.stop_run(&run, None, needy_api_server::control::StopMode::default()).await {
        self.cleanup_incomplete.store(true, Ordering::SeqCst);
        tracing::warn!("run {}: {e}", run.id);
      }
    }
    // The streams outside any run end now, while serving drains them, not
    // after the server's grace period, when their reason may not reach the
    // client before the process exits.
    self.outside_runs.cancel();
  }
}

#[cfg(unix)]
impl Daemon {
  /// New work is refused during the API drain; guest cleanup and existing
  /// streams keep their own channels until the normal run stop completes.
  pub(crate) fn admit_work(&self) -> Result<(), ControlError> {
    if self.shutting_down.load(Ordering::SeqCst) {
      return Err(ControlError::Unavailable("the control daemon is shutting down".into()).with_diagnostic("daemon.shutting_down", []));
    }
    Ok(())
  }

  /// Why the daemon ends an open exec stream: its run stopped, or the
  /// daemon, which stops every run first, is shutting down.
  pub(crate) fn end_reason(&self) -> &'static str {
    if self.shutting_down.load(Ordering::SeqCst) {
      "daemon shutting down"
    } else {
      "run stopped"
    }
  }

  /// A graceful control detach preserves runtime ownership. Only that
  /// boundary tells a viewer it may reopen its attachment; full teardown
  /// retains a terminal end even though its human-readable reason is equal.
  pub(crate) fn ended_stream(&self, run: Option<&run::Run>) -> needy_api_server::control::ExecOutput {
    let run_ended =
      run.is_some_and(|run| matches!(run.state.get(), RunState::Stopping | RunState::Stopped | RunState::Finished | RunState::Failed));
    let suspending = self.suspending.load(Ordering::SeqCst);
    needy_api_server::control::ExecOutput::Ended {
      reason: if suspending && run_ended {
        "run stopped"
      } else {
        self.end_reason()
      }
      .into(),
      diagnostic: (suspending && !run_ended).then(|| needy_api_server::control::Diagnostic {
        reason: "connection.control_restarting".into(),
        facts: Default::default(),
      }),
    }
  }
}

#[cfg(unix)]
/// Warns about a state or runtime directory that other users can enter. The
/// daemon creates its directories 0700, but leaves the mode of one that
/// exists, which may be shared.
fn warn_if_shared(dir: &std::path::Path) {
  use std::os::unix::fs::PermissionsExt;
  if let Ok(metadata) = std::fs::metadata(dir)
    && metadata.permissions().mode() & 0o077 != 0
  {
    tracing::warn!(
      "{} is open to other users (mode {:o}); its sockets are not; consider chmod 700",
      dir.display(),
      metadata.permissions().mode() & 0o777
    );
  }
}

#[cfg(unix)]
/// A failure of the daemon's own work, such as an invalid profile or a
/// copy-in that cannot be packed.
pub(crate) fn failed(e: anyhow::Error) -> ControlError {
  let error = ControlError::Failed(format!("{e:#}"));
  match e.downcast_ref::<schedule::Unschedulable>() {
    Some(cause) => ControlError::Diagnostic {
      error: Box::new(error),
      diagnostic: cause.diagnostic(),
    },
    None => error,
  }
}

#[cfg(all(test, unix))]
#[path = "lib_test.rs"]
mod tests;
