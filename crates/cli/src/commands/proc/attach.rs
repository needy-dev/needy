//! `needy attach`: reconnect to a process: a terminal's current screen, or
//! the recent output of pipes, then what follows.

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use clap::ValueEnum;
use needy_api_client::exec::ExecStream;
use needy_api_client::proto::v1::ExecAttach;
use needy_core_executor::relay::{self, ClipboardMode};

use crate::cli::Context;
use crate::connection::Resolved;
use crate::output;

/// Minimum backoff delay before the first reconnect attempt after a live
/// stream drops.
const RECONNECT_MIN: Duration = Duration::from_millis(500);

/// Maximum backoff delay between consecutive reconnect attempts.
const RECONNECT_MAX: Duration = Duration::from_secs(10);

/// Tick interval while waiting out a reconnect backoff delay so countdowns,
/// `Ctrl-C`, `SIGCONT`, and OS sleep/wake clock jumps are noticed promptly.
const WAIT_TICK: Duration = Duration::from_millis(250);

/// If wall-clock time advances more than this beyond monotonic time between
/// ticks, assume the host resumed from sleep and reconnect immediately.
const SLEEP_JUMP_THRESHOLD: Duration = Duration::from_secs(2);

/// CLI value for `--clipboard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ClipboardArg {
  /// Answer `image/*` clipboard reads within 5 s of a local `Ctrl+V`.
  #[default]
  Images,
  /// Answer `image/*` and `text/*` clipboard reads within 5 s of a local `Ctrl+V`.
  All,
  /// Disable the clipboard bridge completely.
  Off,
}

impl From<ClipboardArg> for ClipboardMode {
  fn from(value: ClipboardArg) -> Self {
    match value {
      ClipboardArg::Images => Self::Images,
      ClipboardArg::All => Self::All,
      ClipboardArg::Off => Self::Off,
    }
  }
}

#[derive(clap::Args)]
pub struct Args {
  /// Process ID to attach to.
  process_id: String,
  /// Do not replay buffered output or draw the current screen.
  #[arg(long)]
  no_replay: bool,
  /// Watch only: input is not sent, and the window size stays another
  /// client's.
  #[arg(long)]
  read_only: bool,
  /// Keys that leave the process running, as Docker writes them
  /// (`ctrl-p,ctrl-q`); empty turns detaching off.
  #[arg(long, default_value = relay::DEFAULT_DETACH_KEYS)]
  detach_keys: String,
}

/// Interactive terminal attachment options passed to [`relay`].
pub(crate) struct RelayOptions<'a> {
  pub detach_keys: &'a str,
  pub clipboard: ClipboardMode,
  pub paste_files: bool,
}

pub async fn run(args: Args, ctx: &Context) -> Result<i32> {
  let selection = crate::connection::resolve(ctx)?;
  let attach = ExecAttach {
    process_id: args.process_id,
    replay: !args.no_replay,
    read_only: args.read_only,
    ..Default::default()
  };
  let options = RelayOptions {
    detach_keys: &args.detach_keys,
    clipboard: ClipboardMode::Off,
    paste_files: false,
  };
  relay(&selection, attach, options, ctx).await
}

/// Attaches this terminal to a process or run until it exits or the user types
/// `detach_keys`; the exit code as `needy exec` returns it.
///
/// On transport loss after the initial attachment opens, automatically
/// reconnects with capped exponential backoff until the user presses `Ctrl-C`
/// (which detaches cleanly without stopping the remote run/process) or the
/// server returns a terminal error (e.g. `NotFound`, `Unauthenticated`, or an
/// explicit terminal `ExecEnded` reason). A structured control restart also
/// reopens the attachment. Never retries `Start` or replays user input.
pub(crate) async fn relay(selection: &Resolved, mut attach: ExecAttach, opts: RelayOptions<'_>, ctx: &Context) -> Result<i32> {
  let resume = resume_command(selection, &attach, &opts, ctx)?;
  let result = relay_attached(selection, &mut attach, opts, &resume, &output::command(&resume), ctx).await;
  match result {
    Err(error) => {
      let ended = error.downcast_ref::<relay::Error>().is_some_and(relay::Error::ended);
      let error = crate::diagnostics::Resume::new(error, resume).into();
      if ended {
        crate::diagnostics::render_in(&error, ctx.diagnostic_format, Some(ctx));
        Ok(needy_core_executor::signals::ENDED)
      } else {
        Err(error)
      }
    }
    outcome => outcome,
  }
}

/// A manual recovery command reopens only the original attachment. It carries
/// credential references rather than bearer values and deliberately requests
/// replay, just like automatic reconnection.
/// A read-only viewer must stay read-only on resume.
fn resume_command(selection: &Resolved, attach: &ExecAttach, opts: &RelayOptions<'_>, ctx: &Context) -> Result<Vec<String>> {
  let run = !attach.run_id.is_empty();
  let mut argv = vec!["needy".into()];
  argv.extend(selection.config_selection());
  argv.extend([
    if run { "run" } else { "proc" }.into(),
    "attach".into(),
    if run {
      &attach.run_id
    } else {
      &attach.process_id
    }
    .clone(),
  ]);
  argv.extend(selection.remote_selection(ctx));
  if attach.read_only {
    argv.push("--read-only".into());
  }
  if opts.detach_keys != relay::DEFAULT_DETACH_KEYS {
    argv.extend(["--detach-keys".into(), opts.detach_keys.into()]);
  }
  if run {
    let clipboard = match opts.clipboard {
      ClipboardMode::Images => "images",
      ClipboardMode::All => "all",
      ClipboardMode::Off => "off",
    };
    argv.extend(["--clipboard".into(), clipboard.into()]);
    if !opts.paste_files {
      argv.push("--no-paste-files".into());
    }
  }
  if selection.context.is_none() && selection.address.is_none() {
    // An inherited connector without a saved context has no --address form.
    // Its existing non-secret execution ABI pins the connector instead of
    // falling back to whichever context becomes the default later.
    let execution =
      selection.execution(None)?.ok_or_else(|| anyhow::anyhow!("the selected connector has no reusable configuration reference"))?;
    argv.splice(
      0..0,
      [
        "env".into(),
        format!("{}={execution}", crate::connection::EXECUTION_CONTEXT),
      ],
    );
  }
  Ok(argv)
}

async fn relay_attached(
  selection: &Resolved,
  attach: &mut ExecAttach,
  opts: RelayOptions<'_>,
  resume_argv: &[String],
  reattach_hint: &str,
  ctx: &Context,
) -> Result<i32> {
  let detach_keys = relay::DetachKeys::parse(opts.detach_keys)?;
  let tty = relay::interactive();
  let mut osc7577 = super::osc7577::Reporter::from_env(tty);
  let osc7577_cwd = std::env::current_dir().ok();
  let read_only = attach.read_only;
  let clipboard = if tty && !read_only {
    opts.clipboard
  } else {
    ClipboardMode::Off
  };
  let paste_files = tty && !read_only && opts.paste_files;
  attach.clipboard = clipboard.enabled();

  let run_id = attach.run_id.clone();
  let target_label = if !run_id.is_empty() {
    format!("run {run_id}")
  } else {
    format!("process {}", attach.process_id)
  };
  // SIGKILL cannot run cleanup or print a final hint. Publish the existing
  // target before entering the relay, while stderr is outside raw mode.
  if !matches!(ctx.diagnostic_format, crate::diagnostics::Format::Json) {
    output::message(format!("resume: {reattach_hint}"));
  }

  // Establish initial kept-alive connection and attachment stream.
  let progress = output::Progress::new(ctx.connection_feedback(), "Opening attachment stream");
  let initial_client = selection.connect_kept_alive().await?;
  attach.window = tty.then(relay::window);
  let mut stream = ExecStream::attach(&initial_client, attach.clone()).await?;
  progress.finish();

  let mut attempt: u32 = 0;

  loop {
    osc7577.report(resume_argv, osc7577_cwd.as_deref());
    let started_flag = Arc::new(AtomicBool::new(false));
    let options = relay::Options {
      tty,
      stdin: true,
      read_only,
      detach_keys: detach_keys.clone().filter(|_| tty),
      clipboard,
      paste_files,
      started: Some(started_flag.clone()),
      before_output: None,
    };

    match relay::run(stream, options).await {
      Ok(relay::Ended::Detached { .. }) => {
        osc7577.clear();
        crate::output::after_terminal(format!("detached from {target_label}; resume: {reattach_hint}"));
        return Ok(0);
      }
      Ok(ended) => {
        osc7577.clear();
        return super::exec::status(Ok(ended), ctx);
      }
      Err(relay::Error::Client(ref err)) if err.is_attachment_reconnectable() => {
        tracing::debug!("attach stream to {target_label} lost transport: {err}");
        if !matches!(ctx.diagnostic_format, crate::diagnostics::Format::Json) {
          crate::output::after_terminal(format!("connection lost; resume: {reattach_hint}"));
        }
        // Only reset backoff when the previous attachment actually became
        // active (received `ExecStarted`), so fast-failing handshakes back off.
        if started_flag.load(Ordering::Acquire) {
          attempt = 0;
        }
      }
      Err(err @ relay::Error::Terminated(_)) => {
        crate::output::after_terminal(format!("left {target_label}; `{reattach_hint}` returns to it"));
        return super::exec::status(Err(err), ctx);
      }
      Err(err) => return Err(err.into()),
    }

    // Reconnect loop: runs until reattached, cancelled by user (`Ctrl-C`), or
    // the server rejects the attachment with a terminal error.
    let mut status = StatusLine::new(tty, !ctx.quiet && !matches!(ctx.diagnostic_format, crate::diagnostics::Format::Json));
    let mut cancel = CancelSignals::new();
    stream = loop {
      attempt = attempt.saturating_add(1);
      let delay = reconnect_delay(attempt, jitter_seed());

      match wait_backoff_or_cancel(delay, &mut status, &mut cancel, &target_label, attempt).await {
        WaitOutcome::Proceed => {}
        WaitOutcome::Cancelled => {
          status.clear();
          osc7577.clear();
          crate::output::after_terminal(format!("detached from {target_label}; resume: {reattach_hint}"));
          return Ok(0);
        }
      }

      status.update(&format!("needy: reconnecting to {target_label} (attempt {attempt})... Ctrl-C to leave"));

      let next_client = tokio::select! {
        biased;
        () = cancel.recv() => {
          status.clear();
          osc7577.clear();
          crate::output::after_terminal(format!("detached from {target_label}; resume: {reattach_hint}"));
          return Ok(0);
        }
        res = selection.reconnect_attachment() => res,
      };

      let client = match next_client {
        Ok(client) => client,
        Err(err) if is_reconnectable_connect_error(&err) => {
          tracing::debug!("reconnect attempt {attempt} to {target_label} failed (connect): {err:#}");
          continue;
        }
        Err(err) => {
          status.clear();
          return Err(err);
        }
      };

      // Always request screen/buffer replay and fresh terminal dimensions on
      // reconnect so full-screen TUIs redraw cleanly.
      let mut reattach = attach.clone();
      reattach.replay = true;
      reattach.window = tty.then(relay::window);

      let next_stream = tokio::select! {
        biased;
        () = cancel.recv() => {
          status.clear();
          osc7577.clear();
          crate::output::after_terminal(format!("detached from {target_label}; resume: {reattach_hint}"));
          return Ok(0);
        }
        res = ExecStream::attach(&client, reattach) => res,
      };

      match next_stream {
        Ok(next) => {
          status.clear();
          break next;
        }
        Err(err) if err.is_attachment_reconnectable() => {
          tracing::debug!("reconnect attempt {attempt} to {target_label} failed (attach): {err}");
          continue;
        }
        Err(err) => {
          status.clear();
          return Err(err.into());
        }
      }
    };
  }
}

enum WaitOutcome {
  Proceed,
  Cancelled,
}

/// Waits for `delay` while updating the status line, returning early on
/// `Ctrl-C`/termination, `SIGCONT`, or a detected OS sleep/wake clock jump.
async fn wait_backoff_or_cancel(
  delay: Duration,
  status: &mut StatusLine,
  cancel: &mut CancelSignals,
  target: &str,
  attempt: u32,
) -> WaitOutcome {
  let deadline = Instant::now() + delay;
  let mut last_mono = Instant::now();
  let mut last_wall = SystemTime::now();
  let mut last_rendered_secs: Option<u64> = None;

  #[cfg(unix)]
  let mut sigcont = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(libc::SIGCONT)).ok();

  loop {
    let now_mono = Instant::now();
    let remaining = deadline.saturating_duration_since(now_mono);
    if remaining.is_zero() {
      return WaitOutcome::Proceed;
    }

    let secs = remaining.as_secs().max(1);
    if last_rendered_secs != Some(secs) {
      last_rendered_secs = Some(secs);
      let msg = if delay < Duration::from_secs(1) {
        format!("needy: connection lost — reconnecting to {target} (attempt {attempt})... Ctrl-C to leave")
      } else {
        format!("needy: connection lost — reconnecting to {target} (attempt {attempt}, retry in {secs}s)... Ctrl-C to leave")
      };
      status.update(&msg);
    }

    let step = remaining.min(WAIT_TICK);
    #[cfg(unix)]
    let cont_fut = async {
      match sigcont.as_mut() {
        Some(sig) => {
          sig.recv().await;
        }
        None => std::future::pending::<()>().await,
      }
    };
    #[cfg(not(unix))]
    let cont_fut = std::future::pending::<()>();

    tokio::select! {
      biased;
      () = cancel.recv() => return WaitOutcome::Cancelled,
      () = cont_fut => return WaitOutcome::Proceed,
      () = tokio::time::sleep(step) => {}
    }

    let after_mono = Instant::now();
    let after_wall = SystemTime::now();
    let wall_elapsed = after_wall.duration_since(last_wall).ok();
    let mono_elapsed = after_mono.saturating_duration_since(last_mono);
    last_mono = after_mono;
    last_wall = after_wall;

    if detected_clock_jump(wall_elapsed, mono_elapsed) {
      tracing::debug!("attach reconnect: detected host wake clock jump, retrying immediately");
      return WaitOutcome::Proceed;
    }
  }
}

/// Persistent signal listeners kept across the entire reconnect loop so a
/// `Ctrl-C` / `SIGTERM` / `SIGHUP` arriving between backoff ticks is never lost.
struct CancelSignals {
  #[cfg(unix)]
  int: Option<tokio::signal::unix::Signal>,
  #[cfg(unix)]
  term: Option<tokio::signal::unix::Signal>,
  #[cfg(unix)]
  hup: Option<tokio::signal::unix::Signal>,
}

impl CancelSignals {
  fn new() -> Self {
    #[cfg(unix)]
    {
      use tokio::signal::unix::{SignalKind, signal};
      Self {
        int: signal(SignalKind::interrupt()).ok(),
        term: signal(SignalKind::terminate()).ok(),
        hup: signal(SignalKind::hangup()).ok(),
      }
    }
    #[cfg(not(unix))]
    {
      Self {}
    }
  }

  async fn recv(&mut self) {
    #[cfg(unix)]
    {
      let int_fut = async {
        match self.int.as_mut() {
          Some(s) => {
            s.recv().await;
          }
          None => std::future::pending::<()>().await,
        }
      };
      let term_fut = async {
        match self.term.as_mut() {
          Some(s) => {
            s.recv().await;
          }
          None => std::future::pending::<()>().await,
        }
      };
      let hup_fut = async {
        match self.hup.as_mut() {
          Some(s) => {
            s.recv().await;
          }
          None => std::future::pending::<()>().await,
        }
      };
      tokio::select! {
        () = int_fut => {}
        () = term_fut => {}
        () = hup_fut => {}
      }
    }
    #[cfg(not(unix))]
    {
      let _ = tokio::signal::ctrl_c().await;
    }
  }
}

/// Single-line in-place status indicator on stderr when attached to a TTY, or
/// plain lines when stderr is redirected.
struct StatusLine {
  tty: bool,
  enabled: bool,
  active: bool,
}

impl StatusLine {
  fn new(tty: bool, enabled: bool) -> Self {
    Self {
      tty,
      enabled,
      active: false,
    }
  }

  fn update(&mut self, message: &str) {
    if !self.enabled {
      return;
    }
    let mut stderr = std::io::stderr().lock();
    if self.tty {
      let _ = write!(stderr, "\r\x1b[2K{message}");
      let _ = stderr.flush();
    } else if !self.active {
      let _ = writeln!(stderr, "{message}");
      let _ = stderr.flush();
    }
    self.active = true;
  }

  fn clear(&mut self) {
    if self.tty && self.active {
      let mut stderr = std::io::stderr().lock();
      let _ = write!(stderr, "\r\x1b[2K");
      let _ = stderr.flush();
    }
    self.active = false;
  }
}

impl Drop for StatusLine {
  fn drop(&mut self) {
    self.clear();
  }
}

/// Exponential backoff (`0.5s -> 1s -> 2s -> 4s -> 8s -> 10s`) with ±10%
/// jitter derived from `jitter_seed`.
pub(crate) fn reconnect_delay(attempt: u32, jitter_seed: u64) -> Duration {
  let shift = attempt.saturating_sub(1).min(8);
  let base_ms = RECONNECT_MIN.as_millis() as u64;
  let max_ms = RECONNECT_MAX.as_millis() as u64;
  let exp_ms = base_ms.saturating_mul(1u64 << shift).min(max_ms);
  // Map jitter_seed into [-10%, +10%] of exp_ms.
  let span = (exp_ms / 10).max(1);
  let offset = (jitter_seed % (span * 2 + 1)) as i64 - span as i64;
  let jittered = (exp_ms as i64 + offset).max(1) as u64;
  Duration::from_millis(jittered)
}

fn jitter_seed() -> u64 {
  SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos() as u64).unwrap_or(0)
}

/// Returns `true` when wall-clock time jumped significantly ahead of monotonic
/// time, indicating the machine resumed from sleep.
pub(crate) fn detected_clock_jump(wall_elapsed: Option<Duration>, mono_elapsed: Duration) -> bool {
  wall_elapsed.is_some_and(|wall| wall.saturating_sub(mono_elapsed) >= SLEEP_JUMP_THRESHOLD)
}

/// Classifies whether an error from `Resolved::connect_kept_alive()` is a
/// transient transport/connector failure safe to retry during attach recovery.
pub(crate) fn is_reconnectable_connect_error(error: &anyhow::Error) -> bool {
  for cause in error.chain() {
    #[cfg(unix)]
    if let Some(discovery) = cause.downcast_ref::<needy_daemon::discovery::Error>() {
      return discovery.reason() == "discovery.not_found";
    }
    if let Some(api) = cause.downcast_ref::<needy_api_client::Error>() {
      return api.is_transport_loss();
    }
    if let Some(diag) = cause.downcast_ref::<crate::diagnostics::Error>() {
      return matches!(diag.reason(), "connection.unreachable" | "connection.timeout") || diag.reason().starts_with("connector.");
    }
  }
  false
}

#[cfg(test)]
#[path = "attach_test.rs"]
mod tests;
