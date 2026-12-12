//! The executor instance pool: instances by key, their reference counts, and
//! their slots.
//!
//! Runs whose executor key renders equal share one instance. The pool
//! creates an instance through its executor driver on the first
//! [`Pool::acquire`] and destroys it when the last holder releases it. An
//! instance with `max_procs` has that many slots; a command takes one for as
//! long as it runs, and `on_full` decides what a command does when none is
//! free.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use needy_api_server::control::ControlError;
use needy_common::sync::lock;
use needy_config::profile::{self, OnFull};
use needy_core_executor::driver::{self, Driver, LinuxContainer, Native, Spec, sftp_command};
use tokio::sync::OnceCell;

use crate::link::{Links, RunnerExecutor};

/// One executor instance and what the daemon knows about it.
pub struct Instance {
  /// The executor's name in the profile.
  pub name: String,
  /// The pool key; empty for this machine's own instance.
  pub key: String,
  pub handle: driver::Instance,
  /// The driver that created the instance and destroys it; `None` for a
  /// runner's machine, which nothing creates.
  driver: Option<Arc<dyn Driver>>,
  /// Actor path prefix to executor path prefix, with a leading `~` of each
  /// executor path expanded to [`Instance::home`].
  pub path_map: BTreeMap<String, String>,
  /// The home directory on the executor's side, which a leading `~` in its
  /// paths names: the profile user's home in a `linux-container` executor,
  /// the home of the user the daemon or runner runs as for a `native` one.
  /// Empty when unknown, and `~` then stays as written.
  pub home: String,
  max_procs: Option<u32>,
  on_full: OnFull,
  refs: AtomicUsize,
}

/// A control instance's saved view of a held executor. Restoration reconnects
/// the saved handle; it does not create a replacement execution environment.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Saved {
  pub name: String,
  pub key: String,
  pub driver: String,
  pub id: String,
  pub sftp: Vec<String>,
  pub workspace: String,
  pub path_map: BTreeMap<String, String>,
  pub home: String,
  /// The first acquisition's resolved policy, independent of restore order.
  pub max_procs: Option<u32>,
  pub on_full: OnFull,
}

impl Instance {
  /// This machine, through the daemon's in-process executor. It is never
  /// pooled and never destroyed.
  pub fn machine(native: &Arc<Native>) -> Arc<Self> {
    Arc::new(Self {
      name: "local".into(),
      key: String::new(),
      handle: native.machine(),
      driver: Some(native.clone()),
      path_map: BTreeMap::new(),
      home: String::new(),
      max_procs: None,
      on_full: OnFull::Wait,
      refs: AtomicUsize::new(1),
    })
  }

  /// A connected runner's own machine, for commands outside any run
  /// (`needy proc exec --runner`). It is never pooled and never destroyed.
  pub fn runner(runner: &str, links: &Arc<Links>) -> Arc<Self> {
    Arc::new(Self {
      name: runner.to_string(),
      key: String::new(),
      // No run mounts a workspace from it.
      handle: runner_handle(runner, links, Vec::new(), String::new(), std::time::Duration::ZERO),
      driver: None,
      path_map: BTreeMap::new(),
      home: String::new(),
      max_procs: None,
      on_full: OnFull::Wait,
      refs: AtomicUsize::new(1),
    })
  }

  /// The process service a run's actor serves for its driving program on a
  /// terminal. It is never pooled; the actor's VM ends it.
  pub fn actor(run: &str, executor: Arc<dyn needy_api_client::Executor>) -> Arc<Self> {
    Arc::new(Self {
      name: "actor".into(),
      key: String::new(),
      handle: driver::Instance {
        driver: "actor",
        id: run.to_string(),
        executor,
        sftp: Vec::new(),
        workspace: String::new(),
      },
      driver: None,
      path_map: BTreeMap::new(),
      home: String::new(),
      max_procs: None,
      on_full: OnFull::Wait,
      refs: AtomicUsize::new(1),
    })
  }

  pub(crate) fn saved(&self) -> Saved {
    Saved {
      name: self.name.clone(),
      key: self.key.clone(),
      driver: self.handle.driver.into(),
      id: self.handle.id.clone(),
      sftp: self.handle.sftp.clone(),
      workspace: self.handle.workspace.clone(),
      path_map: self.path_map.clone(),
      home: self.home.clone(),
      max_procs: self.max_procs,
      on_full: self.on_full,
    }
  }

  /// `path`, a path on the executor's side, with a leading `~` expanded to
  /// the executor's home.
  pub fn expand_home(&self, path: &str) -> String {
    driver::expand_home(path, &self.home)
  }

  /// The runner whose own process space the instance is, which owns its
  /// processes; `None` on the control host.
  pub fn on_runner(&self) -> Option<&str> {
    (self.handle.driver == RUNNER).then_some(self.handle.id.as_str())
  }

  /// Only the resolved instance supplies capacity to an executor service.
  /// The process owner keeps its permits through stream/control loss, so
  /// recovery reconnects to occupancy rather than recreating a semaphore.
  pub(crate) fn capacity(&self) -> Option<needy_api_client::proto::v1::ExecutorCapacity> {
    use needy_api_client::proto::v1::{CapacityOnFull, ExecutorCapacity};
    self.max_procs.map(|max_procs| ExecutorCapacity {
      key: self.key.clone(),
      max_procs,
      on_full: match self.on_full {
        OnFull::Wait => CapacityOnFull::Wait,
        OnFull::Reject => CapacityOnFull::Reject,
      }
      .into(),
    })
  }
}

/// What a runner's own process space has for its driver: no driver creates it.
const RUNNER: &str = "runner";

/// A runner's own process space, reached over its streams.
fn runner_handle(
  runner: &str,
  links: &Arc<Links>,
  sftp: Vec<String>,
  workspace: String,
  unavailable_timeout: std::time::Duration,
) -> driver::Instance {
  let executor = RunnerExecutor {
    runner: runner.to_string(),
    links: links.clone(),
    unavailable_timeout,
  };
  driver::Instance {
    driver: RUNNER,
    id: runner.to_string(),
    executor: Arc::new(executor),
    sftp,
    workspace,
  }
}

/// What an executor endpoint's own process space has for its driver.
const ENDPOINT: &str = "endpoint";

/// An executor endpoint's machine: the session is made here, so an endpoint
/// that cannot be reached fails the run's start. Probes the endpoint's `$HOME`
/// over RBEP `exec` so `~` expands in workspace, `path_map`, and `host_fs`
/// `DEFAULT_EXCLUDES`.
async fn endpoint_handle(spec: &Spec) -> Result<(driver::Instance, String)> {
  use needy_api_client::endpoint::EndpointExecutor;
  let address = spec.config.endpoint.as_deref().context("the executor names no endpoint")?;
  let executor = EndpointExecutor::from_address(spec.name.clone(), address)?;
  executor.session().await.map_err(|status| anyhow::anyhow!("cannot reach the endpoint of executor {}: {}", spec.name, status.message()))?;
  let home = match executor.probe_home().await {
    Some(home) => home,
    None => {
      tracing::warn!(
        executor = %spec.name,
        "endpoint did not report a home directory; ~ in executor paths and host_fs excludes will not expand"
      );
      String::new()
    }
  };
  let workspace = driver::expand_home(&spec.config.workspace.clone().unwrap_or_default(), &home);
  Ok((
    driver::Instance {
      driver: ENDPOINT,
      id: spec.key.clone(),
      executor: Arc::new(executor),
      // Files reach the actor through the endpoint's file streams, never SFTP.
      sftp: Vec::new(),
      workspace,
    },
    home,
  ))
}

/// Where the pool creates an instance, as the scheduler placed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Site {
  /// This host: the daemon's own process space or its engine. A container
  /// executor on the control host's own runner is created here too.
  ControlHost,
  /// A runner's own process space, reached over its streams; `os` is its
  /// operating system as it reported it, which picks the SFTP server of a
  /// workspace mount; `home` is the home directory it reported, which a
  /// `~` in its native executors' paths names.
  Runner {
    name: String,
    os: String,
    home: String,
  },
}

/// One key's instance: created once by the first acquire, which the others
/// of that key wait for.
type KeyCell = Arc<OnceCell<Arc<Instance>>>;

/// The instances of every run, by key, and the drivers that create
/// them.
pub struct Pool {
  /// The lock covers only the map and the reference counts; instances are
  /// created outside it.
  instances: Mutex<HashMap<String, KeyCell>>,
  native: Arc<Native>,
  /// `None` when the Docker client could not be set up (a bad `DOCKER_HOST`).
  container: Option<Arc<LinuxContainer>>,
  /// The runners whose control streams are open, for instances on them.
  links: Arc<Links>,
}

impl Pool {
  pub fn new(native: Arc<Native>, container: Option<LinuxContainer>, links: Arc<Links>) -> Self {
    Self {
      instances: Mutex::new(HashMap::new()),
      native,
      container: container.map(Arc::new),
      links,
    }
  }

  /// The instance for the spec's key at `site`, created through the
  /// executor's driver when no run holds one yet. Acquires of one key
  /// share one creation; a failed creation leaves the key free for the next
  /// acquire.
  pub async fn acquire(&self, spec: Spec, site: &Site) -> Result<Arc<Instance>> {
    loop {
      let cell = lock(&self.instances).entry(spec.key.clone()).or_default().clone();
      let created = cell.get_or_try_init(|| self.create(&spec, site)).await;
      let mut instances = lock(&self.instances);
      let current = instances.get(&spec.key).is_some_and(|c| Arc::ptr_eq(c, &cell));
      match created {
        Ok(instance) if current => {
          instance.refs.fetch_add(1, Ordering::SeqCst);
          return Ok(instance.clone());
        }
        // The last holder released the instance after it was created and
        // before this acquire counted itself; create another.
        Ok(_) => continue,
        Err(e) => {
          if current && !cell.initialized() {
            instances.remove(&spec.key);
          }
          return Err(e);
        }
      }
    }
  }

  /// Creates the instance of `spec` at `site` through its driver.
  async fn create(&self, spec: &Spec, site: &Site) -> Result<Arc<Instance>> {
    let (handle, driver, home): (driver::Instance, Option<Arc<dyn Driver>>, String) = match (spec.config.driver, site) {
      // An endpoint's machine outlives its runs, as a runner's does. Its home
      // is probed over RBEP `exec` when the session opens so `~` expands in
      // workspace, `path_map`, and `host_fs` `DEFAULT_EXCLUDES`.
      (profile::ExecutorDriver::Native, Site::ControlHost) if spec.config.endpoint.is_some() => {
        let (handle, home) = endpoint_handle(spec).await?;
        (handle, None, home)
      }
      (profile::ExecutorDriver::Native, Site::ControlHost) => (self.native.create(spec).await?, Some(self.native.clone()), driver::home()),
      // The container's user is the profile's.
      (kind @ profile::ExecutorDriver::LinuxContainer, Site::ControlHost) => {
        let driver = self.driver(kind).context("no Docker-compatible engine is available on this machine")?;
        (driver.create(spec).await?, Some(driver), spec.user.home())
      }
      // The runner's machine outlives its runs; nothing creates or
      // destroys it. Its workspace is a path on that machine, with `~` the
      // home of the user the runner runs as.
      (profile::ExecutorDriver::Native, Site::Runner { name, os, home }) => {
        let workspace = driver::expand_home(&spec.config.workspace.clone().unwrap_or_default(), home);
        (runner_handle(name, &self.links, sftp_command(os), workspace, spec.config.unavailable_timeout.into()), None, home.clone())
      }
      // TODO(runner-docker): a runner creating containers itself (create and
      // destroy tasks on its control stream, execs relayed to the
      // container) is deferred; the scheduler places linux-container executors on
      // the control host, including those on its own runner, and refuses
      // other runners before this point.
      (profile::ExecutorDriver::LinuxContainer, Site::Runner { name, .. }) => {
        bail!("runner {name} cannot create linux-container executors yet")
      }
    };
    Ok(Arc::new(Instance {
      name: spec.name.clone(),
      key: spec.key.clone(),
      handle,
      driver,
      path_map: spec.config.path_map.iter().map(|(from, to)| (from.clone(), driver::expand_home(to, &home))).collect(),
      home,
      max_procs: spec.config.max_procs,
      on_full: spec.config.on_full,
      // Each acquire counts itself under the pool's lock.
      refs: AtomicUsize::new(0),
    }))
  }

  /// Restores one invocation's hold while retaining key sharing and reference
  /// counts. A missing service fails recovery instead of starting replacement work.
  pub(crate) async fn restore(&self, saved: Saved, config: &profile::Executor) -> Result<Arc<Instance>> {
    loop {
      let cell = lock(&self.instances).entry(saved.key.clone()).or_default().clone();
      let restored = cell
        .get_or_try_init(|| async {
          let (mut handle, driver): (driver::Instance, Option<Arc<dyn Driver>>) = match saved.driver.as_str() {
            "native" => (self.native.machine(), Some(self.native.clone())),
            "runner" => {
              (runner_handle(&saved.id, &self.links, saved.sftp.clone(), saved.workspace.clone(), config.unavailable_timeout.into()), None)
            }
            "linux-container" => {
              let driver = self.container.as_ref().context("the original container executor's engine is unavailable")?;
              (driver.reconnect(&saved.id, saved.sftp.clone(), saved.workspace.clone()).await?, Some(driver.clone()))
            }
            // TODO(endpoint-restore): an endpoint's processes end with the
            // session, so a restarted daemon has nothing to restore; reconnect
            // once `exec.hold` lets it attach to them again.
            ENDPOINT => bail!("executor {} was served by an endpoint; its processes ended with the daemon", saved.name),
            _ => bail!("executor {} has an unknown saved driver", saved.name),
          };
          if handle.id != saved.id {
            bail!("executor {} changed identity", saved.name);
          }
          handle.workspace = saved.workspace.clone();
          handle.sftp = saved.sftp.clone();
          Ok::<_, anyhow::Error>(Arc::new(Instance {
            name: saved.name.clone(),
            key: saved.key.clone(),
            handle,
            driver,
            path_map: saved.path_map.clone(),
            home: saved.home.clone(),
            max_procs: saved.max_procs,
            on_full: saved.on_full,
            refs: AtomicUsize::new(0),
          }))
        })
        .await;
      let mut instances = lock(&self.instances);
      let current = instances.get(&saved.key).is_some_and(|c| Arc::ptr_eq(c, &cell));
      match restored {
        Ok(instance) if current => {
          if instance.handle.id != saved.id || instance.handle.driver != saved.driver {
            bail!("executor pool key names a different surviving instance");
          }
          if instance.max_procs != saved.max_procs || instance.on_full != saved.on_full {
            bail!("executor pool key has inconsistent saved capacity policy");
          }
          instance.refs.fetch_add(1, Ordering::SeqCst);
          return Ok(instance.clone());
        }
        // Released between `get_or_try_init` and taking the lock; retry so we
        // never hand out an already-destroyed instance.
        Ok(_) => continue,
        Err(e) => {
          if current && !cell.initialized() {
            instances.remove(&saved.key);
          }
          return Err(e);
        }
      }
    }
  }

  /// Gives back one hold on `instance`; the last one destroys it.
  pub async fn release(&self, instance: &Arc<Instance>) {
    {
      let mut instances = lock(&self.instances);
      let prev = instance.refs.try_update(Ordering::SeqCst, Ordering::SeqCst, |r| r.checked_sub(1));
      match prev {
        // Still held by other runs, or already at 0 (defensive guard against
        // double-release underflow and double-destroy).
        Ok(n) if n > 1 => return,
        Err(_) => return,
        Ok(_) => {}
      }
      instances.retain(|_, cell| !cell.get().is_some_and(|v| Arc::ptr_eq(v, instance)));
    }
    if let Some(driver) = &instance.driver
      && let Err(e) = driver.destroy(&instance.handle).await
    {
      tracing::warn!("executor {}: cannot destroy {}: {e}", instance.name, instance.handle.id);
    }
  }

  /// The control host's executor driver `kind`, when it could be set up
  /// (a bad `DOCKER_HOST` leaves `linux-container` out).
  pub fn driver(&self, kind: profile::ExecutorDriver) -> Option<Arc<dyn Driver>> {
    match kind {
      profile::ExecutorDriver::Native => Some(self.native.clone()),
      profile::ExecutorDriver::LinuxContainer => self.container.clone().map(|c| c as Arc<dyn Driver>),
    }
  }

  /// Every pooled instance.
  pub async fn instances(&self) -> Vec<Arc<Instance>> {
    lock(&self.instances).values().filter_map(|cell| cell.get().cloned()).collect()
  }

  /// The one pooled instance of the executor `name`, for a command outside
  /// any run. Instances of the same executor under different keys make
  /// the name ambiguous.
  pub async fn named(&self, name: &str) -> Result<Arc<Instance>, ControlError> {
    let instances = lock(&self.instances);
    let mut matches: Vec<_> = instances.values().filter_map(|cell| cell.get()).filter(|i| i.name == name).collect();
    match matches.len() {
      0 => Err(ControlError::NotFound("no such executor".into())),
      1 => Ok(matches[0].clone()),
      n => {
        matches.sort_by(|a, b| a.key.cmp(&b.key));
        let keys: Vec<&str> = matches.iter().map(|i| i.key.as_str()).collect();
        Err(ControlError::Invalid(format!("executor {name} is ambiguous: {n} instances ({}); name the run instead", keys.join(", "))))
      }
    }
  }
}

#[cfg(test)]
#[path = "pool_test.rs"]
mod tests;
