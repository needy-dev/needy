//! `needy attach`: reconnect to a process: a terminal's current screen, or
//! the recent output of pipes, then what follows.

use anyhow::Result;
use clap::ValueEnum;
use needy_api_client::exec::ExecStream;
use needy_api_client::proto::v1::ExecAttach;
use needy_core_executor::relay::{self, ClipboardMode};

use crate::cli::Context;
use crate::output;

/// CLI value for `--clipboard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ClipboardArg {
  /// Answer `image/*` clipboard reads within 3 s of a local `Ctrl+V`.
  #[default]
  Images,
  /// Answer `image/*` and `text/*` clipboard reads within 3 s of a local `Ctrl+V`.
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
  let progress = output::Progress::new(ctx.connection_feedback(), "Connecting for process attachment");
  let connection = ctx.connect().await?;
  progress.finish();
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
  relay(&connection, attach, options, ctx).await
}

/// Attaches this terminal to a process or run until it exits or the user types
/// `detach_keys`; the exit code as `needy exec` returns it.
pub(crate) async fn relay(
  connection: &needy_api_client::Client,
  mut attach: ExecAttach,
  opts: RelayOptions<'_>,
  ctx: &Context,
) -> Result<i32> {
  let detach_keys = relay::DetachKeys::parse(opts.detach_keys)?;
  let tty = relay::interactive();
  // The process's terminal takes this client's size, so a full-screen
  // program redraws for it, unless the client only watches.
  attach.window = tty.then(relay::window);
  let read_only = attach.read_only;
  let clipboard = if tty && !read_only {
    opts.clipboard
  } else {
    ClipboardMode::Off
  };
  let paste_files = tty && !read_only && opts.paste_files;
  attach.clipboard = clipboard.enabled();
  let run = attach.run_id.clone();
  let progress = output::Progress::new(ctx.connection_feedback(), "Opening attachment stream");
  let stream = ExecStream::attach(connection, attach).await?;
  progress.finish();
  // TODO(viewer-reconnect): transport loss currently returns to the caller.
  // Automatic recovery needs a separate attachment-only slice: preserve the
  // existing run/process, never retry Start or replay previously sent input.
  let options = relay::Options {
    tty,
    stdin: true,
    read_only,
    detach_keys: detach_keys.filter(|_| tty),
    clipboard,
    paste_files,
  };
  match relay::run(stream, options).await {
    Ok(relay::Ended::Detached { .. }) if !run.is_empty() => {
      crate::output::after_terminal(format!("detached from run {run}; `needy run attach {run}` returns to it"));
      Ok(0)
    }
    ended => super::exec::status(ended, ctx),
  }
}
