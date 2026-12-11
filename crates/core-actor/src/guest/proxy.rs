//! The proxy for a routed exec. It asks the daemon where the command runs,
//! then either `execve`s the real program here or relays it to an executor,
//! keeping the parent's view of a child: its exit status or signal death.
//!
//! What the proxy writes to stderr is the routed command's own error output,
//! so the proxy installs no log subscriber.

use std::collections::HashMap;
use std::ffi::CString;
use std::io::IsTerminal;
use std::path::Path;

use anyhow::Result;
use needy_api_client::Kind;
use needy_api_client::exec::ExecStream;
use needy_api_proto::v1::{Ancestor, DecideRequest, ExecFault, ExecStart, Origin};
use needy_core_executor::{relay, signals};
use nix::sys::signal::{SigHandler, Signal};

use super::capture::shim::TRAMPOLINE_DIR;
use super::init::STUB_DIR;

/// Environment the actor passes to routed commands when rules do not.
const PASS_ENV: &[&str] = &[
  "TERM",
  "LANG",
  "LC_ALL",
  "LC_CTYPE",
  "COLORTERM",
  "NO_COLOR",
];

/// One exec the proxy decides: what the executor is told, and what runs
/// when the decision keeps it in the actor.
pub(super) struct Invocation {
  /// The program as the executor sees it: the path the original `execve`
  /// named (see [`command`]).
  pub path: String,
  /// The original argv.
  pub args: Vec<String>,
  pub local: Local,
}

/// What runs in the actor when the daemon keeps an exec there.
pub(super) enum Local {
  /// This program, with the original argv.
  Program(String),
  /// Nothing: a route stub stands for a program the actor does not have.
  Missing,
}

/// The proxy as `binfmt_needy` (in a VM) or a route stub (in a container)
/// starts it, through the shim stub at `/.needy/proxy`. `path` is the path
/// the original `execve` named, which the stub passed on: argv[0] is the
/// command's own and this process is the guest needy, so only the stub's
/// auxiliary vector had it (`AT_EXECFN`).
pub(super) fn main(path: String) -> ! {
  let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
  let path = if path.is_empty() {
    args.first().cloned().unwrap_or_default()
  } else {
    path
  };
  // In a VM the kernel runs a stub's empty file only through the proxy; in
  // a container the stub is a link to the proxy itself. Either way a stub
  // has no program to run here.
  let local = if Path::new(&path).starts_with(STUB_DIR) {
    Local::Missing
  } else {
    Local::Program(path.clone())
  };
  run(Invocation { path, args, local })
}

/// Startup workers must enter routing explicitly: the kernel deliberately
/// bypasses captures for execs issued by the guest needy itself. Actor-local
/// decisions need no preexecution because this cache covers executor queries.
pub(super) fn preexecute(args: Vec<String>) -> ! {
  let path = args.first().cloned().unwrap_or_default();
  run(Invocation {
    path,
    args,
    local: Local::Missing,
  })
}

/// Decides `invocation` with the daemon and runs it; exits with its status.
pub(super) fn run(invocation: Invocation) -> ! {
  let code = super::proxy_runtime().block_on(proxy(invocation)).unwrap_or_else(|e| {
    message(format_args!("{e:#}"));
    126
  });
  std::process::exit(code)
}

/// Prints a message as the routed command's error output, worded like
/// `needy exec`'s.
fn message(message: impl std::fmt::Display) {
  target_message("needy", message);
}

/// Only Needy's diagnostics gain a target prefix. The process relay copies
/// the target program's stderr unchanged.
fn target_message(target: &str, message: impl std::fmt::Display) {
  eprintln!("{target}: {message}");
}

async fn proxy(invocation: Invocation) -> Result<i32> {
  let Invocation { path, args, local } = invocation;
  let argv = command(&path, &args);
  let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
  let env: HashMap<String, String> = std::env::vars().collect();
  let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
  let client = super::daemon_direct().await?;
  let ancestors = super::ancestry::ancestors(std::path::Path::new("/proc"), std::process::id() as i32);
  let decision = client
    .runs()
    .decide(DecideRequest {
      run_id: String::new(),
      argv: argv.clone(),
      cwd: cwd.clone(),
      env: env.clone(),
      tty,
      ancestors: ancestors.into_iter().map(|argv| Ancestor { argv }).collect(),
    })
    .await
    .map_err(needy_api_client::Error::from)?
    .into_inner();
  if !decision.deny.is_empty() {
    message(&decision.deny);
    return Ok(126);
  }
  if let Some(fault) = decision.fault {
    return Ok(fault_exit(fault).await);
  }
  if decision.target == "actor" || decision.target.is_empty() {
    match local {
      Local::Program(program) => exec_local(&program, &args),
      Local::Missing => {
        message(format_args!("{}: command not found", argv.first().map(String::as_str).unwrap_or_default()));
        return Ok(127);
      }
    }
  }
  let mut pass: HashMap<String, String> = PASS_ENV.iter().filter_map(|k| env.get(*k).map(|v| (k.to_string(), v.clone()))).collect();
  pass.extend(decision.env);
  let target = decision.target.clone();
  let effective_cwd = if decision.cwd.is_empty() {
    cwd
  } else {
    decision.cwd
  };
  let start = ExecStart {
    argv: if decision.argv.is_empty() {
      args
    } else {
      decision.argv
    },
    cwd: effective_cwd.clone(),
    env: pass,
    clear_env: decision.clear_env,
    tty: tty.then(relay::window),
    detach: false,
    run_id: String::new(),
    executor: decision.target,
    runner: String::new(),
    no_stdin: false,
    origin: Origin::ActorProxy.into(),
    search_path_if_missing: decision.search_path_if_missing,
  };
  // Policy is evaluated on every invocation, including hits. The configuration
  // is an explicit user declaration of read-only exact argv, never a heuristic.
  let cache = std::env::var("NEEDY_QUERY_CACHE_DIR").ok().zip(std::env::var("NEEDY_QUERY_CACHE").ok()).and_then(|(dir, raw)| {
    serde_json::from_str::<crate::query_cache::Settings>(&raw)
      .ok()
      .filter(|s| s.valid())
      .map(|s| crate::query_cache::Cache::new(Path::new(&dir), s))
  });
  let settings = std::env::var("NEEDY_QUERY_CACHE").ok().and_then(|raw| serde_json::from_str::<crate::query_cache::Settings>(&raw).ok());
  let matches_query = settings.as_ref().is_some_and(|s| s.matches(&argv));
  let eligible = matches_query && input_is_eof(0) && !std::io::stdout().is_terminal();
  if matches_query && !eligible {
    crate::query_cache::diagnostic("bypass_input_or_tty", std::time::Duration::ZERO);
  }
  let started = std::time::Instant::now();
  let cache_key = crate::query_cache::key(&start);
  let lease = if eligible {
    if let Some(cache) = &cache {
      let mut lease = cache.acquire(&cache_key);
      while lease.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
        && started.elapsed() < std::time::Duration::from_millis(500)
      {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        lease = cache.acquire(&cache_key);
      }
      lease.ok()
    } else {
      None
    }
  } else {
    if let Some(cache) = &cache {
      let _ = cache.invalidate();
    }
    None
  };
  if let Some(record) = lease.as_ref().and_then(|lease| lease.hit()) {
    use std::io::Write;
    for chunk in &record.chunks {
      match chunk {
        crate::query_cache::Chunk::Stdout(bytes) => {
          std::io::stdout().write_all(bytes)?;
          std::io::stdout().flush()?;
        }
        crate::query_cache::Chunk::Stderr(bytes) => {
          std::io::stderr().write_all(bytes)?;
          std::io::stderr().flush()?;
        }
      }
    }
    crate::query_cache::diagnostic("hit", started.elapsed());
    return Ok(record.code);
  }
  if eligible {
    crate::query_cache::diagnostic(if lease.is_some() { "miss" } else { "bypass" }, started.elapsed());
  }
  let deadline = std::env::var("NEEDY_QUERY_PREEXEC_DEADLINE_MS").ok().and_then(|raw| raw.parse::<u64>().ok());
  if deadline.is_some_and(|deadline| deadline <= crate::query_cache::now_ms()) {
    return Ok(124);
  }
  let stream = match ExecStream::start(&client, start).await {
    Ok(stream) => stream,
    Err(error) => match refused(&error) {
      Some(code) => {
        target_message(&target, &error);
        if code == signals::ENDED {
          target_message(&target, "the command outcome is unknown; it was not retried");
        }
        return Ok(code);
      }
      None => {
        target_message(&target, &error);
        return Ok(126);
      }
    },
  };
  // Detach belongs to the outer run client. A routed child must report its
  // command's exit to its parent, so it never consumes detach keys itself.
  let options = relay::Options {
    tty,
    stdin: true,
    ..Default::default()
  };
  let capture = std::sync::Arc::new(std::sync::Mutex::new(crate::query_cache::Capture::default()));
  let stream = if lease.is_some() {
    let observer = capture.clone();
    let limit = settings.as_ref().unwrap().max_output_bytes;
    stream.observe(move |event| observer.lock().unwrap().observe(event, limit))
  } else {
    stream
  };
  let input = stream.input();
  let relaying = relay::run(stream, options);
  let result = if let Some(deadline) = deadline {
    let delay = std::time::Duration::from_millis(deadline.saturating_sub(crate::query_cache::now_ms()));
    match crate::query_cache::with_deadline(relaying, delay, async move {
      let _ = input.signal("SIGKILL").await;
    })
    .await
    {
      Some(result) => result,
      None => {
        crate::query_cache::diagnostic("preexecute_exit_unknown", started.elapsed());
        return Ok(124);
      }
    }
  } else {
    relaying.await
  };
  if matches!(&result, Ok(relay::Ended::Exited(exit)) if exit.signal.is_empty()) {
    if let Some(lease) = &lease
      && let Some(record) = capture.lock().unwrap().finish()
    {
      let _ = lease.store(&record);
    }
  }
  if !eligible && let Some(cache) = &cache {
    let _ = cache.invalidate();
  }
  if eligible {
    crate::query_cache::diagnostic("executed", started.elapsed());
  }
  // A routed command may have modified files on the executor (e.g. `git`,
  // formatters, build tools); record `(executor, cwd)` so only overlapping
  // writable FUSE3 mounts invalidate their read-through caches, leaving
  // unrelated mounts (such as mounted plugin/config dirs) warm.
  crate::fs::record_exec_epoch(&target, &effective_cwd);
  let exit = match result {
    Ok(relay::Ended::Exited(exit)) => exit,
    Ok(relay::Ended::Detached { .. }) => {
      target_message(&target, "the routed command detached without a detach request; the command outcome is unknown");
      return Ok(signals::ENDED);
    }
    // The command's status is unknown; the parent sees 255, not success.
    Err(error) if error.ended() => {
      target_message(&target, &error);
      return Ok(signals::ENDED);
    }
    // A second SIGTERM or SIGHUP: the proxy leaves like a shell's child.
    Err(relay::Error::Terminated(signal)) => return Ok(128 + signals::number(signal).unwrap_or(1)),
    Err(relay::Error::Client(error)) if matches!(error.kind(), Kind::Unavailable | Kind::Other) => {
      target_message(&target, &error);
      target_message(&target, "the command outcome is unknown; it was not retried");
      return Ok(signals::ENDED);
    }
    Err(error) => {
      target_message(&target, &error);
      return Ok(126);
    }
  };
  if let Some(code) = signals::unrepresentable(&exit) {
    target_message(&target, signals::out_of_range_message(code));
  }
  if exit.code.is_some() {
    return Ok(signals::shell_code(&exit));
  }
  // Die of the same signal so the parent's wait sees signal death.
  if let Some(signal) = signals::number(&exit.signal).and_then(|n| Signal::try_from(n).ok()) {
    // When either call fails the process lives on, and the shell's exit
    // code for the signal below stands in for the death.
    // SAFETY: the default disposition installs no handler.
    let _ = unsafe { nix::sys::signal::signal(signal, SigHandler::SigDfl) };
    let _ = nix::sys::signal::raise(signal);
  }
  Ok(signals::shell_code(&exit))
}

/// Ends the command as the chaos fault `fault` says, in place of running
/// it: its `stderr` first, then the exit code, death by the signal, or a
/// hang that lasts until the caller kills the proxy. A signal the proxy
/// cannot die of exits with the shell's status for it instead.
async fn fault_exit(fault: ExecFault) -> i32 {
  if !fault.stderr.is_empty() {
    use std::io::Write;
    let mut stderr = std::io::stderr();
    // The command's own stderr; a closed one leaves nothing to tell.
    let _ = stderr.write_all(fault.stderr.as_bytes()).and_then(|()| stderr.flush());
  }
  if fault.hang {
    std::future::pending::<()>().await;
  }
  if let Some(code) = fault.exit_code {
    return code;
  }
  let number = signals::number(&fault.signal);
  if let Some(signal) = number.and_then(|n| Signal::try_from(n).ok()) {
    // When either call fails the process lives on, and the shell's exit
    // code for the signal below stands in for the death.
    // SAFETY: the default disposition installs no handler.
    let _ = unsafe { nix::sys::signal::signal(signal, SigHandler::SigDfl) };
    let _ = nix::sys::signal::raise(signal);
  }
  128 + number.unwrap_or(1)
}

/// The command the actor asked for: `args` with argv[0] replaced by the path
/// the original `execve` named, so the executor can run the same program.
/// A route stub stands for a program the actor does not have, and a
/// trampoline is only reached through a `PATH` lookup; their paths mean
/// nothing elsewhere, so the command keeps the bare name, as the user typed
/// it, and the executor finds the program on its own PATH.
fn command(path: &str, args: &[String]) -> Vec<String> {
  let bare =
    [STUB_DIR, TRAMPOLINE_DIR].iter().find_map(|dir| Path::new(path).strip_prefix(dir).ok().filter(|name| name.components().count() == 1));
  let program = match bare {
    Some(name) => name.to_string_lossy().into_owned(),
    None => path.to_string(),
  };
  let mut argv = args.to_vec();
  if let Some(first) = argv.first_mut() {
    *first = program;
  }
  argv
}

/// The exit code for a start the daemon refused, like `needy exec`'s and a
/// shell's: 126 for a policy refusal, 127 for a program start failure, 125
/// for confirmed no-start, and 255 for an uncertain transport outcome.
fn refused(error: &needy_api_client::Error) -> Option<i32> {
  if error.not_started() {
    return Some(125);
  }
  match error.kind() {
    Kind::Denied => Some(126),
    Kind::Failed => Some(127),
    // A transport failure after dispatch may have lost only the response.
    Kind::Unavailable | Kind::Ended | Kind::Other => Some(signals::ENDED),
    _ => None,
  }
}

/// Runs the real program here. The kernel does not route execs made by the
/// proxy, and in a container `path` is the real program, not its shim.
fn exec_local(path: &str, args: &[String]) -> ! {
  // NOTICE: a path or argument from `execve` cannot hold a NUL byte.
  let program = CString::new(path).unwrap_or_default();
  let argv: Vec<CString> = args.iter().map(|a| CString::new(a.as_str()).unwrap_or_default()).collect();
  let Err(errno) = nix::unistd::execv(&program, &argv);
  message(format_args!("cannot run {path}: {}", std::io::Error::from(errno)));
  std::process::exit(127)
}

/// Only proven EOF can skip a real execution. A pipe with buffered data,
/// a terminal, sockets and ordinary files conservatively bypass the cache.
fn input_is_eof(input: i32) -> bool {
  use std::os::unix::fs::{FileTypeExt, MetadataExt};
  let Ok(meta) = std::fs::metadata(format!("/proc/self/fd/{input}")) else {
    return false;
  };
  if meta.file_type().is_char_device() && meta.rdev() == libc::makedev(1, 3) {
    return true;
  }
  let mut fd = libc::pollfd {
    fd: input,
    events: libc::POLLIN,
    revents: 0,
  };
  // SAFETY: fd points to one initialized pollfd and poll never reads stdin.
  let ready = unsafe { libc::poll(&mut fd, 1, 0) };
  ready == 1 && fd.revents & libc::POLLHUP != 0 && fd.revents & libc::POLLIN == 0
}

#[cfg(test)]
#[path = "proxy_test.rs"]
mod tests;
