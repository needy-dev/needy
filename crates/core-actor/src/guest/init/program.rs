//! The driving program: started as the user, in its own session, with the
//! gateway as its HTTP proxy and the route stubs on its `PATH`.
//!
//! Without a terminal it runs with stdin `/dev/null` and its output on the
//! console. On a terminal it runs through the same process host as an
//! executor's commands, on a PTY that is its controlling terminal, and the
//! guest serves `ProcessService` for it on a vsock port, so a client
//! attaches as to any process: the current screen drawn from the terminal
//! model, resize, signals, detach. Init itself is the process's first
//! client: it copies the output to the console, so `needy run logs` and the
//! trace keep working while no client is attached.

use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use needy_api_proto::v1::GetConfigResponse;
use needy_api_proto::v1::process_service_server::ProcessServiceServer;
use needy_common::process::Exit;
use needy_core_executor::process::{Host, Input, Output, Spec, Subscriber};
use needy_core_executor::service::ExecutorService;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::terminal::{AttachmentStore, CLIPBOARD_SOCKET, ClipboardHub, PASTE_DIR, TerminalService, clipboard};

use super::identity;
use super::network::GATEWAY_LISTEN;

/// Runs the driving program until it exits, or a graceful stop ends it.
// NOTICE: startup prewarming currently belongs to independent actor programs
// and terminal entries through as_user. Initial nonterminal entries are outside
// this slice; integrate their user/environment boundary when that is requested.
pub(super) async fn run(stops: &super::stop::Stops, config: &GetConfigResponse, home: &str) -> Result<ExitStatus> {
  if config.command.is_empty() {
    bail!("no driving program configured");
  }
  let user = config.user.clone().unwrap_or_default();
  identity::offset_uptime(config.uptime_offset_secs);
  let search = super::stubs::search_path(&config.image_path);
  // In a container the program's file may be a shim; its real file starts
  // it, so the driving program itself is never routed.
  let mut command = match crate::guest::capture::shim::resolve(&config.command[0], &search) {
    Some(real) => {
      let mut command = tokio::process::Command::new(real);
      command.arg0(&config.command[0]);
      command
    }
    None => tokio::process::Command::new(&config.command[0]),
  };
  command
    .args(&config.command[1..])
    .env_clear()
    .envs(environment(config, home))
    // The daemon sends the default working directory; the home directory
    // is the one that always exists.
    .current_dir(if config.cwd.is_empty() {
      home.to_string()
    } else {
      config.cwd.clone()
    })
    .stdin(Stdio::null());
  // NOTICE: the user is switched to in `pre_exec`, not with `Command::uid`
  // and `gid`: std clears the supplementary groups when it drops from root
  // and runs `pre_exec` only after `setuid`, when they can no longer be set.
  let (uid, gid) = (nix::unistd::Uid::from_raw(user.uid), nix::unistd::Gid::from_raw(user.gid));
  let groups = user_groups(&user);
  // SAFETY: `switch_user` and `setsid` are async-signal-safe and allocate
  // nothing; `groups` was built before the fork.
  unsafe {
    command.pre_exec(move || {
      switch_user(uid, gid, &groups)?;
      nix::unistd::setsid()?;
      Ok(())
    });
  }
  let mut child = command.spawn().context("cannot start the driving program")?;
  // `setsid` made the program the leader of its own process group.
  let group = child.id().unwrap_or(0);
  let _stop = super::stop::watch(stops, move |signal| super::stop::signal_group(group, signal));
  Ok(child.wait().await?)
}

/// Runs one lifecycle hook (`sh -c <script>`) as the run's user in `cwd` with
/// the actor's environment and `PATH`.
async fn run_hook(stops: Option<&super::stop::Stops>, config: &GetConfigResponse, home: &str, script: &str) -> Result<ExitStatus> {
  let user = config.user.clone().unwrap_or_default();
  let search = super::stubs::search_path(&config.image_path);
  let mut command = match crate::guest::capture::shim::resolve("/bin/sh", &search) {
    Some(real) => {
      let mut command = tokio::process::Command::new(real);
      command.arg0("/bin/sh");
      command
    }
    None => tokio::process::Command::new("/bin/sh"),
  };
  command
    .args(["-c", script])
    .env_clear()
    .envs(environment(config, home))
    .current_dir(if config.cwd.is_empty() {
      home.to_string()
    } else {
      config.cwd.clone()
    })
    .stdin(Stdio::null());
  let (uid, gid) = (nix::unistd::Uid::from_raw(user.uid), nix::unistd::Gid::from_raw(user.gid));
  let groups = user_groups(&user);
  // SAFETY: `switch_user` and `setsid` are async-signal-safe and allocate
  // nothing; `groups` was built before the fork.
  unsafe {
    command.pre_exec(move || {
      switch_user(uid, gid, &groups)?;
      nix::unistd::setsid()?;
      Ok(())
    });
  }
  let mut child = command.spawn().with_context(|| format!("cannot start hook `{script}`"))?;
  let group = child.id().unwrap_or(0);
  let _stop = stops.map(|stops| super::stop::watch(stops, move |signal| super::stop::signal_group(group, signal)));
  Ok(child.wait().await?)
}

/// Runs `config.start_hooks` in order before the driving program starts.
/// Returns an error on the first hook that fails to start or exits non-zero,
/// failing the run before the driving program starts.
pub(super) async fn run_start_hooks(stops: &super::stop::Stops, config: &GetConfigResponse, home: &str) -> Result<()> {
  for hook in &config.start_hooks {
    tracing::info!("running start hook: {hook}");
    let status = run_hook(Some(stops), config, home, hook).await.with_context(|| format!("start hook `{hook}` failed"))?;
    if !status.success() {
      bail!("start hook `{hook}` failed ({status})");
    }
  }
  Ok(())
}

/// Runs `config.stop_hooks` in order after the driving program exits (or on
/// graceful stop), before mirror-out and sync merges. A failing hook is logged
/// as a warning so remaining stop hooks and cleanup still proceed.
pub(super) async fn run_stop_hooks(config: &GetConfigResponse, home: &str) {
  for hook in &config.stop_hooks {
    tracing::info!("running stop hook: {hook}");
    match run_hook(None, config, home, hook).await {
      Ok(status) if status.success() => {}
      Ok(status) => tracing::warn!("stop hook `{hook}` failed ({status})"),
      Err(e) => tracing::warn!("stop hook `{hook}` failed: {e:#}"),
    }
  }
}

/// Actor-local temporary directory on tmpfs, used as the fallback `TMPDIR`
/// when no hybrid `/tmp` mount is configured.
pub(super) const ACTOR_TMPDIR: &str = "/run/needy/tmp";

/// Default `TMPDIR` for the driving program and hooks.
///
/// When a hybrid `/tmp` mount is configured, use its mount target (typically
/// `/tmp`) so files created via `$TMPDIR` (such as Claude Code's
/// `claude-*-cwd` working-directory tracker) are visible to both the actor and
/// routed executors, while `HybridTmpOverlay` keeps sockets, FIFOs, `.bun-*`,
/// and extracted `*.so`/`*.node` libraries actor-local. Without a hybrid `/tmp`
/// mount, fall back to [`ACTOR_TMPDIR`] on actor-local tmpfs.
fn default_tmpdir(config: &GetConfigResponse) -> &str {
  config.mounts.iter().find(|m| m.hybrid_tmp && !m.target.is_empty()).map(|m| m.target.as_str()).unwrap_or(ACTOR_TMPDIR)
}

/// Ensures [`ACTOR_TMPDIR`] exists with sticky world-writable permissions
/// (`01777`, matching `/tmp`) so the unprivileged run user can write to it.
pub(super) fn prepare_tmpdir() {
  use std::os::unix::fs::PermissionsExt;
  let path = std::path::Path::new(ACTOR_TMPDIR);
  if let Err(e) = std::fs::create_dir_all(path) {
    tracing::warn!("cannot create actor tmpdir {ACTOR_TMPDIR}: {e}");
    return;
  }
  if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o1777)) {
    tracing::warn!("cannot chmod actor tmpdir {ACTOR_TMPDIR}: {e}");
  }
}

/// The driving program's environment, shared by [`run`], [`run_hook`], and
/// [`run_on_terminal`].
fn environment(config: &GetConfigResponse, home: &str) -> Vec<(String, String)> {
  let user = config.user.clone().unwrap_or_default();
  let proxy = format!("http://{GATEWAY_LISTEN}");
  let mut env: Vec<(String, String)> = [
    ("HOME", home.to_string()),
    ("TMPDIR", default_tmpdir(config).into()),
    ("USER", user.name.clone()),
    ("LOGNAME", user.name.clone()),
    ("SHELL", "/bin/bash".into()),
    ("PATH", super::stubs::search_path(&config.image_path)),
    // The program draws for the terminal model, not for each client's
    // terminal (see the terminal note's G10).
    ("TERM", "xterm-256color".into()),
    // The model keeps 24-bit colors and draws them again for a client that
    // attaches; without COLORTERM, programs that pick their palette from it
    // (pi, opencode) draw in 256 colors. herdr sets the same
    // for each pane it runs.
    // Source: https://github.com/herdrdev/herdr/blob/ee5bfb5041bb3e4a49d591c72308aae3c81ecdde/src/pane.rs#L100-L108
    // (`apply_pane_terminal_env`: TERM=xterm-256color, COLORTERM=truecolor).
    // Reference: the TUI fidelity evidence,
    // `docs/ai/references/cli/2026-11-13-tui-fidelity-evidence.md`.
    ("COLORTERM", "truecolor".into()),
    ("LANG", "C.UTF-8".into()),
    ("HTTP_PROXY", proxy.clone()),
    ("HTTPS_PROXY", proxy.clone()),
    ("http_proxy", proxy.clone()),
    ("https_proxy", proxy),
    ("NO_PROXY", "localhost,127.0.0.1".into()),
    ("no_proxy", "localhost,127.0.0.1".into()),
  ]
  .into_iter()
  .map(|(k, v)| (k.to_string(), v))
  .collect();
  env.extend(config.env.iter().map(|(k, v)| (k.clone(), v.clone())));
  env
}

/// Where init serves the driving program's process service.
pub(super) enum Terminal {
  /// A vsock port (a VM's), which the host connects to.
  Vsock(u32),
  /// A Unix socket in the bind-mounted channels (a container's).
  Unix(std::path::PathBuf),
}

/// Runs the driving program on a terminal of `rows` by `cols` until it
/// exits, serving `ProcessService` for it on `terminal`.
pub(super) async fn run_on_terminal(
  stops: &super::stop::Stops,
  config: &GetConfigResponse,
  home: &str,
  (rows, cols): (u16, u16),
  terminal: Terminal,
) -> Result<Exit> {
  if config.command.is_empty() {
    bail!("no driving program configured");
  }
  let user = config.user.clone().unwrap_or_default();
  // Install guest clipboard shims (`wl-paste`, `xclip`) before computing the
  // driving program's `PATH` so `/run/needy/tools` is included.
  super::stubs::install_clipboard_tools();
  let init = std::env::current_exe().context("cannot find init's own path")?;
  // A separate socket gates startup, leaving the PTY's input entirely to
  // the user. Only an immediately attached create waits; `-t` without
  // `-i` starts normally even when no client ever attaches.
  let gate = if config.wait_for_attach {
    // Keep init's own gate socket under `/run/needy` rather than `/tmp` so a
    // hybrid `/tmp` FUSE mount never interacts with it.
    let dir = std::path::Path::new("/run/needy");
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(format!("driver-{}.sock", std::process::id()));
    let listener = tokio::net::UnixListener::bind(&path).context("cannot bind the driving program's start gate")?;
    Some((path, listener))
  } else {
    None
  };
  let gate_path = gate.as_ref().map(|(path, _)| path.to_string_lossy().into_owned()).unwrap_or_default();
  // Init, started again as a plain process, switches to the user and runs
  // the program (see `as_user`): the process host starts programs as
  // itself, and the terminal must be the program's controlling terminal.
  let mut argv = spec_wrapper(&init, &user);
  argv.extend([gate_path, "--".into()]);
  argv.extend(config.command.iter().cloned());
  let spec = Spec {
    argv,
    cwd: if config.cwd.is_empty() {
      home.to_string()
    } else {
      config.cwd.clone()
    },
    env: environment(config, home),
    clear_env: true,
    tty: Some((rows.max(1), cols.max(1))),
    no_stdin: false,
    run_id: config.run_id.clone(),
    search_path_if_missing: false,
  };
  let host = Host::default();
  // The time namespace's offset applies to the next process this thread
  // starts; nothing awaits between the two.
  identity::offset_uptime(config.uptime_offset_secs);
  let proc = host.spawn(spec).context("cannot start the driving program")?;
  // Subscribed before anything else runs, with the replay buffer, so the
  // console gets the output from its first byte. As the process's owner,
  // init holds it back rather than lose console output.
  let mut console = proc.subscribe(true, Subscriber::Owner);
  // Through the process host, which records the signal for the exit it
  // reports, as a client's signal is.
  let signalled = proc.clone();
  let _stop = super::stop::watch(stops, move |signal| signalled.send(Input::Signal(signal.into())));
  let start = Arc::new(Notify::new());
  if let Some((path, listener)) = gate {
    let start = start.clone();
    // Like the process service, this task belongs to the VM's lifetime.
    tokio::spawn(async move {
      let release = async {
        let (mut stream, _) = listener.accept().await?;
        start.notified().await;
        stream.write_all(&[1]).await
      }
      .await;
      if let Err(e) = release {
        tracing::error!("cannot release the driving program's start gate: {e}");
      }
      if let Err(e) = std::fs::remove_file(path) {
        tracing::debug!("cannot remove the driving program's start gate: {e}");
      }
    });
  }
  let stop = CancellationToken::new();
  let clipboard_hub = Arc::new(ClipboardHub::default());
  let attachments = Arc::new(AttachmentStore::new(std::path::PathBuf::from(PASTE_DIR), Some((user.uid, user.gid))));
  match clipboard::bind_socket(std::path::Path::new(CLIPBOARD_SOCKET), Some((user.uid, user.gid))) {
    Ok(listener) => {
      tokio::spawn(clipboard::serve_socket(listener, clipboard_hub.clone(), stop.clone()));
    }
    Err(e) => {
      tracing::warn!("cannot start guest clipboard bridge: {e:#}");
    }
  }
  let service = TerminalService {
    sessions: crate::terminal::sessions::Sessions::new("/run/needy/sessions".into(), PASTE_DIR.into(), Some((user.uid, user.gid))),
    programs: Some(crate::terminal::programs::Programs {
      wrapper: {
        let mut wrapper = spec_wrapper(&init, &user);
        wrapper.push(String::new());
        wrapper.push("--".into());
        wrapper
      },
      env: environment(config, home).into_iter().collect(),
      cwd: if config.cwd.is_empty() {
        home.into()
      } else {
        config.cwd.clone()
      },
    }),
    processes: ExecutorService {
      host: host.clone(),
      name: "actor".into(),
    },
    start,
    clipboard: clipboard_hub,
    attachments,
  };
  let shutdown = stop.clone();
  let process_server = ProcessServiceServer::new(service).max_decoding_message_size(usize::MAX).max_encoding_message_size(usize::MAX);
  let router = tonic::transport::Server::builder().add_service(process_server);
  let mut server = match terminal {
    Terminal::Vsock(port) => {
      let listener = tokio_vsock::VsockListener::bind(tokio_vsock::VsockAddr::new(libc::VMADDR_CID_ANY, port))
        .with_context(|| format!("cannot listen on vsock port {port}"))?;
      tokio::spawn(async move {
        if let Err(e) = router.serve_with_incoming_shutdown(listener.incoming(), shutdown.cancelled_owned()).await {
          tracing::error!("the driving program's process service: {e}");
        }
      })
    }
    Terminal::Unix(path) => {
      let listener = bind_for_daemon(&path, config.daemon_uid, config.daemon_gid)?;
      let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
      tokio::spawn(async move {
        if let Err(e) = router.serve_with_incoming_shutdown(incoming, shutdown.cancelled_owned()).await {
          tracing::error!("the driving program's process service: {e}");
        }
      })
    }
  };
  let mut stdout = tokio::io::stdout();
  let mut events: std::collections::VecDeque<Output> = std::mem::take(&mut console.past).into();
  let exit = loop {
    let event = match events.pop_front() {
      Some(event) => event,
      None => match console.live.recv().await {
        Some(event) => event,
        None => break proc.wait().await,
      },
    };
    match event {
      Output::Stdout(bytes) | Output::Stderr(bytes) => {
        // The console is the log; a write it refuses loses only the log.
        if let Err(e) = stdout.write_all(&bytes).await {
          tracing::debug!("console: {e}");
        }
      }
      Output::Exit(exit) => break exit,
    }
  };
  if let Err(e) = stdout.flush().await {
    tracing::debug!("console: {e}");
  }
  // Drain active gRPC streams before init reports the exit and reboots.
  // NOTICE: 3 s bounds abandoned clients; they must not keep an exited
  // driving program's VM alive indefinitely.
  stop.cancel();
  match tokio::time::timeout(Duration::from_secs(3), &mut server).await {
    Ok(Ok(())) => {}
    Ok(Err(e)) => tracing::warn!("the driving program's terminal server failed: {e}"),
    Err(_) => {
      tracing::debug!("the driving program's terminal clients did not drain within 3 s");
      server.abort();
    }
  }
  host.shutdown().await;
  Ok(exit)
}

/// Binds the process service's Unix socket at `path`, which the daemon
/// connects to through the bind-mounted channels, and gives it to the
/// daemon's user `uid` and group `gid`, mode 0600: connecting to a Unix
/// socket needs write permission on it, and only the daemon may connect.
/// The run's directory around the channels is private on the host already.
// NOTICE: the IDs are the daemon's on the host, which are the container's
// own while the engine maps no user namespace (`userns-remap`, rootless
// Docker); with one, the socket would need the mapped IDs.
fn bind_for_daemon(path: &std::path::Path, uid: u32, gid: u32) -> Result<tokio::net::UnixListener> {
  use std::os::unix::fs::PermissionsExt;
  // A socket left by an earlier start of this container would make bind
  // fail.
  if let Err(e) = std::fs::remove_file(path)
    && e.kind() != std::io::ErrorKind::NotFound
  {
    tracing::warn!("cannot remove {}: {e}", path.display());
  }
  let listener = tokio::net::UnixListener::bind(path).with_context(|| format!("cannot listen on {}", path.display()))?;
  std::os::unix::fs::chown(path, Some(uid), Some(gid)).with_context(|| format!("cannot give {} to {uid}:{gid}", path.display()))?;
  std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("cannot restrict {}", path.display()))?;
  Ok(listener)
}

/// The argument that makes init, started as a plain process, switch to a
/// user and run a program: `init --as-user UID GID GROUPS GATE -- PROGRAM
/// ARGS…`, `GROUPS` the supplementary group IDs, comma-separated.
pub(super) const AS_USER: &str = "--as-user";

fn spec_wrapper(init: &std::path::Path, user: &needy_api_proto::v1::GuestUser) -> Vec<String> {
  vec![
    init.display().to_string(),
    crate::contract::INIT_ARG.into(),
    AS_USER.into(),
    user.uid.to_string(),
    user.gid.to_string(),
    user_groups(user).iter().map(|g| g.to_string()).collect::<Vec<_>>().join(","),
  ]
}

/// The supplementary groups of the run's user, from the group file init
/// already wrote for it (`account::apply`); none when it cannot be read.
fn user_groups(user: &needy_api_proto::v1::GuestUser) -> Vec<nix::unistd::Gid> {
  let account = needy_common::account::Account {
    name: &user.name,
    uid: user.uid,
    gid: user.gid,
  };
  match std::fs::read_to_string("/etc/group") {
    Ok(text) => needy_common::account::supplementary_groups(&text, &account).into_iter().map(nix::unistd::Gid::from_raw).collect(),
    Err(e) => {
      tracing::warn!("cannot read /etc/group; the program gets no supplementary groups: {e}");
      Vec::new()
    }
  }
}

/// Switches this process to `uid` with its group `gid` and the
/// supplementary `groups`. The order matters: the groups and the group while
/// still root, then the user. Only async-signal-safe calls, so it may run
/// in `pre_exec`.
fn switch_user(uid: nix::unistd::Uid, gid: nix::unistd::Gid, groups: &[nix::unistd::Gid]) -> nix::Result<()> {
  nix::unistd::setgroups(groups)?;
  nix::unistd::setgid(gid)?;
  nix::unistd::setuid(uid)
}

/// `init --as-user`'s arguments after `--as-user`.
#[derive(Debug)]
struct AsUser<'a> {
  uid: nix::unistd::Uid,
  gid: nix::unistd::Gid,
  groups: Vec<nix::unistd::Gid>,
  gate: &'a str,
  program: &'a str,
  /// The program's argv, its name first.
  argv: &'a [String],
}

fn parse_as_user(args: &[String]) -> Result<AsUser<'_>> {
  let usage = || anyhow::anyhow!("usage: init {AS_USER} UID GID GROUPS GATE -- PROGRAM [ARGS]");
  let [uid, gid, groups, gate, dashes, program, ..] = args else {
    return Err(usage());
  };
  if dashes != "--" {
    return Err(usage());
  }
  let groups = groups
    .split(',')
    .filter(|g| !g.is_empty())
    .map(|g| g.parse().map(nix::unistd::Gid::from_raw).context("a supplementary group"))
    .collect::<Result<_>>()?;
  Ok(AsUser {
    uid: nix::unistd::Uid::from_raw(uid.parse().context("uid")?),
    gid: nix::unistd::Gid::from_raw(gid.parse().context("gid")?),
    groups,
    gate,
    program,
    argv: &args[5..],
  })
}

/// Switches to the user `args` name and runs the program after `--`; it
/// returns only when that fails.
pub(super) fn as_user(args: &[String]) -> anyhow::Error {
  let switch = || -> Result<std::convert::Infallible> {
    let parsed = parse_as_user(args)?;
    if !parsed.gate.is_empty() {
      use std::io::Read;
      let mut gate = std::os::unix::net::UnixStream::connect(parsed.gate).context("cannot connect to the start gate")?;
      let mut ready = [0];
      gate.read_exact(&mut ready).context("the start gate ended before an attach subscribed")?;
    }
    switch_user(parsed.uid, parsed.gid, &parsed.groups).context("cannot switch to the user")?;
    if let Some(cwd) = std::env::var_os(crate::terminal::programs::CWD_ENV) {
      std::env::set_current_dir(cwd).context("cannot enter the actor program's directory as its user")?;
    }
    if crate::startup::launch().is_err() {
      // Optional work must not prevent entry when its private tmpfs is full or
      // unavailable. The launcher validates user settings before opening a VM.
      eprintln!("needy: startup warmup unavailable; continuing");
    }
    let argv: Vec<std::ffi::CString> = parsed.argv.iter().map(|a| std::ffi::CString::new(a.as_str())).collect::<Result<_, _>>()?;
    // In a container the program's file may be a shim; its real file
    // starts it, so the driving program itself is never routed.
    let search = std::env::var("PATH").unwrap_or_default();
    if let Some(real) = crate::guest::capture::shim::resolve(parsed.program, &search) {
      use std::os::unix::ffi::OsStrExt;
      let real = std::ffi::CString::new(real.as_os_str().as_bytes())?;
      return Ok(nix::unistd::execv(&real, &argv)?);
    }
    let program = std::ffi::CString::new(parsed.program)?;
    Ok(nix::unistd::execvp(&program, &argv)?)
  };
  match switch() {
    Ok(never) => match never {},
    Err(e) => e,
  }
}

#[cfg(test)]
#[path = "program_test.rs"]
mod tests;
