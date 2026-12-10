//! Interactive discovery of existing Needy terminal attachments.

mod discovery;
mod model;
mod panel;

use anyhow::Result;
use needy_api_client::proto::v1::{ExecAttach, terminal_info::Target};
use needy_core_executor::relay;

use crate::cli::{ConnectionArgs, Context};

#[derive(clap::Args)]
pub struct Args {
  #[command(flatten)]
  pub(crate) connection: ConnectionArgs,
  #[command(flatten)]
  pub options: Options,
}

#[derive(clap::Args)]
pub(crate) struct Options {
  /// Do not draw the terminal's current screen before streaming output.
  #[arg(long)]
  pub no_replay: bool,
  /// Watch without sending input, signals or window changes.
  #[arg(long)]
  pub read_only: bool,
  /// Keys that detach while leaving the terminal running; empty disables them.
  #[arg(long, default_value = relay::DEFAULT_DETACH_KEYS)]
  pub detach_keys: String,
  /// Clipboard bridge mode; always off with --read-only.
  #[arg(long, value_enum, default_value_t)]
  pub clipboard: super::proc::attach::ClipboardArg,
  /// Disable automatic staging of dragged local image files.
  #[arg(long)]
  pub no_paste_files: bool,
}

pub async fn run(args: Args, ctx: &Context) -> Result<i32> {
  open(args.options, ctx, false).await
}

pub(crate) async fn run_for_runs(options: Options, ctx: &Context) -> Result<i32> {
  open(options, ctx, true).await
}

async fn open(options: Options, ctx: &Context, runs_only: bool) -> Result<i32> {
  if !relay::interactive() {
    return Err(
      crate::diagnostics::Error::new("terminal.tty_required", "Terminal selection requires interactive stdin and stdout")
        .check("Open needy resume in a terminal, or attach directly with a run or process ID.")
        .into(),
    );
  }
  relay::DetachKeys::parse(&options.detach_keys)?;
  let sources = discovery::sources(ctx, runs_only)?;
  let mut model = model::Model::default();
  let mut stopped = panel::stop_signals()?;
  let mut error = None;
  loop {
    let Some((selection, target)) = panel::pick(&sources, &mut model, runs_only, error.take(), &mut stopped).await? else {
      return Ok(0);
    };
    let mut attach = ExecAttach {
      replay: !options.no_replay,
      read_only: options.read_only,
      ..Default::default()
    };
    match target {
      Target::RunId(id) => attach.run_id = id,
      Target::ProcessId(id) => attach.process_id = id,
    }
    let relay_options = super::proc::attach::RelayOptions {
      detach_keys: &options.detach_keys,
      clipboard: options.clipboard.into(),
      paste_files: !options.no_paste_files,
    };
    let result = tokio::select! {
      () = stopped.as_mut() => { relay::restore(); return Ok(0); }
      result = super::proc::attach::relay(&selection, attach, relay_options, ctx) => result,
    };
    match result {
      Ok(code) => return Ok(code),
      Err(cause) => error = Some(cause.to_string()),
    }
  }
}
