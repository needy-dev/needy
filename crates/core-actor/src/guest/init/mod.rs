//! The actor's init: the boot sequence, in order. It mounts the system, asks
//! the daemon for the run's configuration, gives the account files the
//! profile's user (`account`), sets up the identity, the workspace mounts, the gateway forwarder, route stubs and copy-in, turns
//! routing on (`super::capture`), runs the driving program, mirrors out, reports its exit and
//! reboots, which ends the VM.
//!
//! In a container (see [`super::in_container`]) the runtime made the system
//! mounts, the home directory, the hostname, the identity files and the
//! workspace mounts from the host, so init skips them, reaches the gateway
//! and serves the terminal on the bind-mounted sockets, turns routing on
//! for the shims (making the trampolines first), and exits instead of
//! rebooting, which ends the container.
//!
//! Init logs to the console (the VM's serial port, the container's stderr),
//! which `needy run logs` prints.
//!
//! NOTICE: the tasks init spawns (the forwarder, sshfs bridges, scheduled
//! faults, the control stream that updates the route list) are owned by the actor: they end when init reboots the VM or
//! exits the container.

mod account;
mod control;
mod files;
mod identity;
mod layers;
mod mounts;
mod network;
mod program;
mod stop;
mod stubs;
#[cfg(test)]
mod testing;

pub(super) use stubs::STUB_DIR;

use std::time::Duration;

use anyhow::Result;
use needy_api_proto::v1::{GetConfigRequest, GetConfigResponse, ReportExitRequest, UpperLayer};

/// Resolved session settings from `GetConfigResponse.session`. An unset
/// session is a normal run: disposable upper layer, routing enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Session {
  keep_upper: bool,
  routing: bool,
}

impl Session {
  fn from_config(config: &GetConfigResponse) -> Self {
    match config.session {
      Some(session) => Self {
        keep_upper: session.upper() == UpperLayer::Kept,
        routing: session.routing,
      },
      None => Self {
        keep_upper: false,
        routing: true,
      },
    }
  }
}

pub(super) fn main() -> ! {
  // Init started again by itself as a plain process (not PID 1) only
  // switches to the user and runs the driving program on its terminal. Its
  // arguments follow `/.needy/needy init`.
  let args: Vec<String> = std::env::args().skip(2).collect();
  if std::process::id() != 1 && args.first().map(String::as_str) == Some(program::AS_USER) {
    let error = program::as_user(&args[1..]);
    eprintln!("needy init: cannot run the driving program: {error:#}");
    std::process::exit(127);
  }
  if std::process::id() != 1 && matches!(args.first().map(String::as_str), Some("--startup-worker" | "--metadata-worker")) {
    let result = args
      .get(1)
      .ok_or_else(|| anyhow::anyhow!("missing startup workspace"))
      .and_then(|path| crate::startup::worker(std::path::Path::new(path), args[0] == "--metadata-worker"));
    std::process::exit(if result.is_ok() { 0 } else { 1 });
  }
  if std::process::id() != 1 && args.first().map(String::as_str) == Some("--preexecute-query") {
    super::proxy::preexecute(args[1..].to_vec());
  }
  console_logging();
  let container = super::in_container();
  let booted = super::runtime().block_on(boot(container));
  if let Err(e) = &booted {
    tracing::error!("{e:#}");
  }
  if container {
    // The container ends with its PID 1; a failed boot says so in the
    // status the daemon reports.
    std::process::exit(if booted.is_ok() { 0 } else { 1 });
  }
  nix::unistd::sync();
  // NOTICE: how a guest ends its VM differs by architecture. On x86_64,
  // Firecracker ends on a reboot (`reboot=k` on the kernel command line,
  // https://github.com/firecracker-microvm/firecracker/blob/95f868c8e345b1cc8faccd1a3c910b4989dc3f58/FAQ.md#L181-L204)
  // and has no ACPI power-off. On arm64 a reboot is PSCI SYSTEM_RESET, which
  // Virtualization.framework answers by restarting the guest (init then
  // booted again and again in a macos-vz actor, seen 2026-11-12 with vfkit 0.6.4),
  // and a power-off is PSCI SYSTEM_OFF, which stops the VM and ends vfkit:
  // https://github.com/torvalds/linux/blob/v6.18/drivers/firmware/psci/psci.c#L309-L335
  let mode = if cfg!(target_arch = "aarch64") {
    nix::sys::reboot::RebootMode::RB_POWER_OFF
  } else {
    nix::sys::reboot::RebootMode::RB_AUTOBOOT
  };
  // `reboot` returns only when it fails.
  let Err(e) = nix::sys::reboot::reboot(mode);
  tracing::error!("cannot end the VM ({mode:?}): {e}");
  loop {
    std::thread::sleep(Duration::from_secs(60));
  }
}

/// Logs to init's stderr, the console. `NEEDY_LOG` on the kernel command
/// line takes `tracing` directives; the default is `info`.
fn console_logging() {
  let filter = tracing_subscriber::EnvFilter::try_from_env("NEEDY_LOG").unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
  let installed = tracing_subscriber::fmt()
    .with_writer(std::io::stderr)
    .with_ansi(false)
    .with_target(false)
    .with_timer(tracing_subscriber::fmt::time::uptime())
    .with_env_filter(filter)
    .try_init();
  if let Err(e) = installed {
    // Nothing else installs one in init; without it init runs unlogged.
    eprintln!("needy init: no console log: {e}");
  }
}

/// Writes a kernel parameter or sysfs value. A value the kernel lacks is
/// logged and skipped; the actor still boots.
fn write_param(path: &str, value: &str) {
  if let Err(e) = std::fs::write(path, value) {
    tracing::warn!("cannot write {path}: {e}");
  }
}

/// Fails unless the image records the base ABI this guest needy speaks. The
/// daemon refuses an image of another version before it starts the actor,
/// so this fails only for a guest needy of another version than the daemon
/// (`--guest-needy`).
fn check_base_abi() -> Result<()> {
  let found = std::fs::read_to_string(crate::contract::BASE_ABI).ok();
  crate::image::base::check(crate::contract::BASE_ABI, found.as_deref(), "use a base image of the daemon's base ABI")
    .map_err(|e| anyhow::anyhow!("{e}; this guest needy is not of the daemon's needy version (see --guest-needy)"))
}

async fn boot(container: bool) -> Result<()> {
  check_base_abi()?;
  // A container's runtime mounted the system and brought `lo` up, and its
  // `/proc/sys` is read-only.
  // TODO(container-actor): `vm.memfd_noexec` is not set in a container
  // actor, so its programs may execute code from a memfd. The setting is
  // per PID namespace, but init may not write `/proc/sys` there and Docker's
  // `sysctls` option is limited to the namespaced sysctls Docker validates;
  // setting it waits for a way the owner accepts (a privileged helper, or
  // a runtime that allows it), see the container actor runtime design.
  if !container {
    mounts::system();
    if let Err(e) = network::loopback_up() {
      tracing::warn!("cannot bring the loopback interface up: {e}");
    }
    // Programs may not execute code from a memfd.
    // Source: https://github.com/torvalds/linux/blob/v6.18/include/linux/pid_namespace.h#L21-L23
    // (2 = MEMFD_NOEXEC_SCOPE_NOEXEC_ENFORCED) and https://github.com/torvalds/linux/blob/v6.18/mm/memfd.c#L345-L366
    // (a `memfd_create` without flags gets MFD_NOEXEC_SEAL; MFD_EXEC fails with
    // EACCES).
    // Reference: https://github.com/torvalds/linux/blob/v6.18/Documentation/userspace-api/mfd_noexec.rst?plain=1#L54-L80
    write_param("/proc/sys/vm/memfd_noexec", "2");
  }

  let client = super::daemon().await?;
  let config = client.guest().get_config(GetConfigRequest {}).await.map_err(needy_api_client::Error::from)?.into_inner();
  let session = Session::from_config(&config);
  // Stack layer disks (or a writable overlay over the base alone when the
  // session keeps its upper layer) before setting up home, account, and
  // identity so they apply to the new root.
  let stacked = if !container && (!config.layers.is_empty() || session.keep_upper) {
    Some(layers::stack(&config.layers)?)
  } else {
    None
  };
  if !config.image_path.is_empty()
    && let Err(e) = super::capture::shim::write_path(&config.image_path)
  {
    tracing::warn!("cannot write {}: {e}", super::capture::shim::PATH_FILE);
  }
  let user = config.user.clone().unwrap_or_default();
  let is_root = user.uid == 0 && user.name == "root";
  let home = if is_root {
    "/root".to_string()
  } else {
    format!("/home/{}", user.name)
  };
  // A container's home is a tmpfs its runtime mounted; the daemon sends a
  // container no hostname, sensors or mounts, which its runtime set up.
  // A root session (such as an image build step) keeps `/root` and `/etc`
  // on the overlayfs upper layer without tmpfs/bind-mount overrides so
  // package managers can update `/etc/passwd` and `/etc/group`.
  if !container && !is_root {
    mounts::home(&home, user.uid, user.gid);
  } else if container && !is_root {
    mounts::chown_home_ancestors(&home, user.uid, user.gid);
  }
  // Before anything runs as the user, so every program sees the same name.
  if !is_root {
    account::apply(&needy_common::account::Account {
      name: &user.name,
      uid: user.uid,
      gid: user.gid,
    });
  }
  identity::apply(&config);
  // Mount parents before children via a true ancestor-prefix DAG: each mount
  // waits only for its own strict ancestor mounts (not unrelated mounts at
  // shallower depths), maximizing concurrency across WAN round-trips.
  // Start the gateway forwarder and guest-local setup (route stubs, container
  // trampolines, actor TMPDIR, and shared FUSE exec-epoch marker) concurrently
  // with workspace mounts so local I/O overlaps with remote mount WAN RTTs.
  let gateway = if container {
    network::Gateway::Unix(super::gateway_socket())
  } else {
    network::Gateway::Vsock(config.gateway_port)
  };
  tokio::spawn(network::forward_gateway(gateway));

  let local_setup = {
    let routing = session.routing;
    let route_names = config.route_names.clone();
    let image_path = config.image_path.clone();
    tokio::task::spawn_blocking(move || {
      if routing {
        stubs::create(&route_names, &image_path, container);
        if container {
          match super::capture::shim::trampolines() {
            Ok(made) => tracing::debug!("{made} trampolines in {}", super::capture::shim::TRAMPOLINE_DIR),
            Err(e) => tracing::warn!("cannot make the trampolines; programs other than the in-place shims are not routed: {e}"),
          }
        }
      }
      // Ensure actor-local `TMPDIR` and the shared FUSE exec-epoch marker exist
      // before hooks or the driving program run.
      program::prepare_tmpdir();
      crate::fs::init_exec_epoch();
    })
  };

  let (mount_results, setup_res) = tokio::join!(
    mount_dag_concurrent(
      &config.mounts,
      |m| m.target.as_str(),
      |m| {
        let client = &client;
        let mount = crate::sshfs::Mount {
          target: m.target.clone(),
          executor: m.executor.clone(),
          source: m.source.clone(),
          writable: m.writable,
          sftp_command: m.sftp_command.clone(),
          lazy: m.lazy,
          hybrid_tmp: m.hybrid_tmp,
          hybrid_tmp_dir: None,
        };
        async move { crate::fs::mount_workspace(client, &mount, user.uid, user.gid).await }
      },
    ),
    local_setup,
  );
  if let Err(e) = setup_res {
    tracing::warn!("local guest setup task panicked: {e}");
  }
  for (m, result) in config.mounts.iter().zip(mount_results) {
    if let Err(e) = result {
      if m.lazy && crate::fs::is_absent_remote_mount(&e) {
        tracing::debug!("skipping absent optional host_fs mount {}: {e:#}", m.target);
      } else if m.lazy {
        tracing::warn!("host_fs mount {} failed: {e:#}", m.target);
      } else {
        tracing::warn!("mount {}: {e:#}", m.target);
      }
    }
  }
  let copy_futs = config.copy_in.iter().map(|copy| {
    let client = &client;
    let home = &home;
    async move {
      if let Err(e) = files::copy_in(client, &copy.name, &copy.path, home, user.uid, user.gid).await {
        tracing::warn!("copy-in {}: {e:#}", copy.name);
      }
    }
  });
  futures_util::future::join_all(copy_futs).await;
  // A workspace no mount or copy-in provides is a fresh directory.
  files::working_directory(&config.cwd, &home, user.uid, user.gid);
  identity::schedule_faults(&client, &config);

  // `needy chaos add` and `rm` may change the route list while the program
  // runs, and `run stop` may ask for a graceful stop.
  let (stop, stops) = tokio::sync::watch::channel(None);

  // Lifecycle `start` hooks (e.g. devcontainer feature setup scripts) run after
  // workspace/sync mounts and copy-in, but BEFORE user command routing is
  // enabled so catch-all rules like `match: "**"` never hijack image hooks.
  if let Err(e) = program::run_start_hooks(&stops, &config, &home).await {
    mounts::detach(config.mounts.iter().rev().map(|m| m.target.as_str()));
    return Err(e);
  }

  // Route only after setup and start hooks so init's and image features' own
  // helpers stay local.
  if session.routing {
    let route = super::capture::Route {
      uid: user.uid,
      names: config.route_names.clone(),
    };
    super::capture::enable(&route, container);
  }
  tokio::spawn(control::follow(client.clone(), user.uid, config.image_path.clone(), session.routing, container, stop));

  let driven = match &config.tty {
    Some(window) => {
      let size = (u16::try_from(window.rows).unwrap_or(u16::MAX), u16::try_from(window.cols).unwrap_or(u16::MAX));
      let terminal = if container {
        program::Terminal::Unix(super::process_socket())
      } else {
        program::Terminal::Vsock(config.process_port)
      };
      program::run_on_terminal(&stops, &config, &home, size, terminal).await.map(|exit| (exit.code, exit.signal))
    }
    None => program::run(&stops, &config, &home).await.map(|status| {
      use std::os::unix::process::ExitStatusExt;
      (status.code(), status.signal().map(needy_core_executor::signals::name).unwrap_or_default())
    }),
  };
  let (code, signal) = match driven {
    Ok((code, signal)) => {
      tracing::info!("the driving program exited: code {code:?}, signal {signal:?}");
      (code, signal)
    }
    Err(e) => {
      tracing::error!("driving program: {e:#}");
      (Some(127), String::new())
    }
  };
  // Lifecycle `stop` hooks run after the driving program ends (or on graceful
  // stop) and before mirror-out and host sync merges.
  program::run_stop_hooks(&config, &home).await;
  for copy in &config.mirror_out {
    if let Err(e) = files::mirror_out(&client, &copy.name, &copy.path).await {
      tracing::warn!("mirror-out {}: {e:#}", copy.name);
    }
  }
  if session.keep_upper
    && let Some(stacked) = &stacked
  {
    stacked.push(&client).await?;
  }
  // Reporting an exit is idempotent and never executes the program again.
  // Keep its real result in init until replacement control acknowledges it.
  loop {
    match client
      .guest()
      .report_exit(ReportExitRequest {
        code,
        signal: signal.clone(),
      })
      .await
    {
      Ok(_) => break,
      Err(status) if matches!(status.code(), tonic::Code::Unavailable | tonic::Code::Unknown | tonic::Code::Cancelled) => {
        tracing::debug!("control is unavailable; retaining the program's exit: {}", status.message());
        tokio::time::sleep(Duration::from_millis(200)).await;
      }
      Err(status) => {
        tracing::warn!("cannot report the driving program's exit: {}", status.message());
        break;
      }
    }
  }
  // Detach FUSE mounts before the streams behind them close. A container
  // has none; its runtime detaches its host-side mounts.
  mounts::detach(config.mounts.iter().rev().map(|m| m.target.as_str()));
  Ok(())
}

/// True when a lazy `host_fs` mount failed solely because the optional source
/// directory does not exist on the executor (e.g. `/opt/homebrew` on a Mac
/// without Homebrew), as opposed to a local guest mountpoint error (`EROFS`,
/// `EACCES`, or transport failure) that should surface as a warning.
/// Groups consecutive mounts that share the same normalized target path depth
/// so each depth wave can mount concurrently while preserving parent-before-child
/// ordering for nested mount targets.
/// Computes the strict ancestor mount indices for each mount target path.
///
/// Mount `j` is an ancestor of mount `i` iff `path(j)` is a strict path-prefix
/// of `path(i)`. Using component-wise `Path::starts_with` avoids false prefix
/// matches like `/tmp` vs `/tmp2` and handles trailing slashes identically.
fn mount_ancestor_deps<T>(mounts: &[T], target: impl Fn(&T) -> &str) -> Vec<Vec<usize>> {
  let paths: Vec<&std::path::Path> = mounts.iter().map(|m| std::path::Path::new(target(m))).collect();
  let mut deps = vec![Vec::new(); mounts.len()];
  for (i, p_i) in paths.iter().enumerate() {
    for (j, p_j) in paths.iter().enumerate() {
      if i != j && p_i.starts_with(p_j) && p_i != p_j {
        deps[i].push(j);
      }
    }
  }
  deps
}

/// Executes `mount_fn` for every entry in `mounts` concurrently, delaying each
/// mount only until its own strict ancestor mounts have finished.
///
/// Returns results in the same order as `mounts`.
async fn mount_dag_concurrent<'a, T, R, F, Fut>(mounts: &'a [T], target: impl Fn(&T) -> &str, mount_fn: F) -> Vec<R>
where
  F: Fn(&'a T) -> Fut,
  Fut: std::future::Future<Output = R>,
{
  let deps = mount_ancestor_deps(mounts, target);
  let channels: Vec<(tokio::sync::watch::Sender<bool>, tokio::sync::watch::Receiver<bool>)> =
    (0..mounts.len()).map(|_| tokio::sync::watch::channel(false)).collect();
  let rxs: Vec<tokio::sync::watch::Receiver<bool>> = channels.iter().map(|(_, rx)| rx.clone()).collect();
  let txs: Vec<tokio::sync::watch::Sender<bool>> = channels.into_iter().map(|(tx, _)| tx).collect();

  let futs = mounts.iter().enumerate().map(|(i, m)| {
    let mut dep_rxs: Vec<tokio::sync::watch::Receiver<bool>> = deps[i].iter().map(|&j| rxs[j].clone()).collect();
    let tx = txs[i].clone();
    let fut = mount_fn(m);
    async move {
      for rx in &mut dep_rxs {
        let _ = rx.wait_for(|&done| done).await;
      }
      let res = fut.await;
      tx.send_replace(true);
      res
    }
  });
  futures_util::future::join_all(futs).await
}

#[cfg(test)]
mod tests {
  use needy_api_proto::v1::{GetConfigResponse, GuestSession, UpperLayer};

  use super::{Session, mount_ancestor_deps, mount_dag_concurrent};
  use crate::fs::is_absent_remote_mount;

  #[test]
  fn mount_ancestor_deps_tracks_only_true_path_ancestors() {
    let targets = [
      "/Users",
      "/tmp",
      "/tmp2",
      "/home/agent/.claude/",
      "/Users/dev/.config/agent/claude/",
      "/Users/dev/work/project",
      "/Users/dev/.config/agent/claude/skills/",
    ];
    let deps = mount_ancestor_deps(&targets, |t| t);
    assert!(deps[0].is_empty());
    assert!(deps[1].is_empty());
    assert!(deps[2].is_empty(), "/tmp must not be treated as ancestor of /tmp2");
    assert!(deps[3].is_empty(), "/home/agent/.claude/ has no mounted ancestor");
    assert_eq!(deps[4], vec![0]);
    assert_eq!(deps[5], vec![0]);
    assert_eq!(deps[6], vec![0, 4]);
  }

  #[tokio::test]
  async fn mount_dag_runs_unrelated_depths_concurrently_while_preserving_parent_order() {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let targets = [
      "/Users",
      "/home/agent/.claude/",
      "/Users/dev/.config/agent/claude/",
      "/Users/dev/work/project",
      "/Users/dev/.config/agent/claude/skills/",
    ];
    let finished = Arc::new(Mutex::new(Vec::<String>::new()));
    let t0 = Instant::now();
    let results = mount_dag_concurrent(
      &targets,
      |t| t,
      |t| {
        let finished = Arc::clone(&finished);
        let name = (*t).to_string();
        async move {
          tokio::time::sleep(Duration::from_millis(60)).await;
          finished.lock().unwrap().push(name.clone());
          name
        }
      },
    )
    .await;
    let elapsed = t0.elapsed();

    assert_eq!(results.len(), targets.len());
    let order = finished.lock().unwrap();
    let pos = |s: &str| order.iter().position(|x| x == s).unwrap();
    assert!(pos("/Users") < pos("/Users/dev/.config/agent/claude/"));
    assert!(pos("/Users") < pos("/Users/dev/work/project"));
    assert!(pos("/Users/dev/.config/agent/claude/") < pos("/Users/dev/.config/agent/claude/skills/"));
    // Critical path is 3 levels (/Users -> claude -> skills = 180ms), NOT 5
    // serial depth waves (300ms).
    assert!(elapsed < Duration::from_millis(260), "expected DAG concurrency (~180ms critical path), took {elapsed:?}");
  }

  #[test]
  fn absent_remote_mount_distinguishes_remote_enoent_from_local_erofs() {
    assert!(is_absent_remote_mount(&anyhow::anyhow!("FsMount failed with errno 2")));
    assert!(is_absent_remote_mount(&anyhow::anyhow!("FsMount failed (errno 2): No such file or directory")));
    assert!(!is_absent_remote_mount(&anyhow::anyhow!("cannot create /Users: Read-only file system (os error 30)")));
    assert!(!is_absent_remote_mount(&anyhow::anyhow!("FsMount failed with errno 13")));
  }

  #[test]
  fn unset_session_defaults_to_disposable_and_routed() {
    let session = Session::from_config(&GetConfigResponse::default());
    assert!(!session.keep_upper);
    assert!(session.routing);
  }

  #[test]
  fn session_honors_kept_upper_and_disabled_routing() {
    let config = GetConfigResponse {
      session: Some(GuestSession {
        upper: UpperLayer::Kept.into(),
        routing: false,
      }),
      ..GetConfigResponse::default()
    };
    let session = Session::from_config(&config);
    assert!(session.keep_upper);
    assert!(!session.routing);
  }
}
