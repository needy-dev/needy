//! `needy proc ls`: list processes of a run, of a runner, or of every executor
//! and connected runner. Needy's
//! own processes (file transfers and workspace mounts) are hidden unless
//! `--all` asks for them.

use anyhow::Result;
use needy_api_client::proto::v1::{self, ListProcessesRequest, ProcessInfo};
use needy_core::types::Origin;
use serde::Serialize;

use crate::cli::Context;
use crate::output::{self, OutputFormat, Row};

#[derive(clap::Args)]
pub struct Args {
  /// Only this run's processes: an ID, an ID prefix, a name or `latest`.
  /// Without a run or runner filter, list all visible processes.
  #[arg(long)]
  run: Option<String>,
  /// Only this runner's processes.
  #[arg(
    long,
    default_value = "",
    hide_default_value = true,
    conflicts_with = "run"
  )]
  runner: String,
  /// Also list needy's own processes: file transfers and workspace mounts.
  #[arg(short = 'a', long)]
  all: bool,
  /// Output format.
  #[arg(short = 'o', long, value_enum, default_value_t)]
  output: OutputFormat,
}

/// Where a process is in its life, as a small fixed set; how it ended is
/// in `exit_code` or `signal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
  Running,
  Exited,
  /// A signal ended it.
  Killed,
}

impl State {
  fn as_str(self) -> &'static str {
    match self {
      Self::Running => "running",
      Self::Exited => "exited",
      Self::Killed => "killed",
    }
  }
}

/// Structured OSC 7501 program status record serialized in `needy proc ls -o json`.
///
/// Reference: <https://www.superlogical.com/rex/docs/build/program-status>
#[derive(Serialize)]
struct ProgramStatus {
  #[serde(skip_serializing_if = "Option::is_none")]
  id: Option<String>,
  state: &'static str,
  #[serde(skip_serializing_if = "Option::is_none")]
  kind: Option<&'static str>,
  #[serde(skip_serializing_if = "Option::is_none")]
  progress: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  app: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  title: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  msg: Option<String>,
}

impl ProgramStatus {
  fn from_proto(status: v1::ProgramStatus) -> Option<Self> {
    let state = match v1::ProgramState::try_from(status.state).ok()? {
      v1::ProgramState::Unspecified => return None,
      v1::ProgramState::Idle => "idle",
      v1::ProgramState::Working => "working",
      v1::ProgramState::Done => "done",
      v1::ProgramState::Blocked => "blocked",
      v1::ProgramState::Error => "error",
    };
    let kind = match v1::BlockedKind::try_from(status.kind).ok() {
      Some(v1::BlockedKind::Permission) => Some("permission"),
      Some(v1::BlockedKind::Question) => Some("question"),
      Some(v1::BlockedKind::Auth) => Some("auth"),
      Some(v1::BlockedKind::Unspecified) | None => None,
    };
    Some(Self {
      id: status.id,
      state,
      kind,
      progress: status.progress,
      app: status.app,
      title: status.title,
      msg: status.msg,
    })
  }
}

#[derive(Serialize)]
struct Process {
  id: String,
  /// Empty for a process outside any run.
  run: String,
  /// `None` when the daemon did not start the process.
  origin: Option<Origin>,
  executor: String,
  pid: i64,
  state: State,
  /// Present when the process exited normally.
  exit_code: Option<i32>,
  /// The signal that ended the process.
  signal: Option<String>,
  tty: bool,
  argv: Vec<String>,
  /// Active OSC 7501 program status records, omitted when empty.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  program_status: Vec<ProgramStatus>,
}

impl Row for Process {
  const HEADER: &'static [&'static str] = &[
    "ID", "RUN", "ORIGIN", "EXECUTOR", "PID", "STATE", "EXIT", "TTY", "COMMAND",
  ];

  fn cells(&self) -> Vec<String> {
    vec![
      self.id.clone(),
      or_dash(&self.run),
      self.origin.map_or("-", Origin::as_str).into(),
      self.executor.clone(),
      self.pid.to_string(),
      self.state.as_str().into(),
      // Empty while the process runs.
      self.exit_code.map(|code| code.to_string()).or_else(|| self.signal.clone()).unwrap_or_default(),
      if self.tty { "yes" } else { "no" }.into(),
      self.argv.join(" "),
    ]
  }
}

fn or_dash(value: &str) -> String {
  if value.is_empty() {
    "-".into()
  } else {
    value.into()
  }
}

/// The origin a `ProcessInfo` names; unspecified, or a value this build does
/// not know, is unknown.
fn origin(value: i32) -> Option<Origin> {
  match v1::Origin::try_from(value).ok()? {
    v1::Origin::Unspecified => None,
    v1::Origin::Cli => Some(Origin::Cli),
    v1::Origin::Fs => Some(Origin::Fs),
    v1::Origin::Files => Some(Origin::Files),
    v1::Origin::ActorProxy => Some(Origin::ActorProxy),
    v1::Origin::ActorMount => Some(Origin::ActorMount),
  }
}

impl From<ProcessInfo> for Process {
  fn from(p: ProcessInfo) -> Self {
    let (state, exit_code, signal) = match (p.running, p.exited) {
      (true, _) => (State::Running, None, None),
      (false, Some(exit)) if exit.code.is_none() && !exit.signal.is_empty() => (State::Killed, None, Some(exit.signal)),
      (false, Some(exit)) => (State::Exited, exit.code, None),
      // An executor that reported no exit for a process that is not running.
      (false, None) => (State::Exited, None, None),
    };
    Self {
      id: p.process_id,
      run: p.run_id,
      origin: origin(p.origin),
      executor: p.executor,
      pid: p.pid,
      state,
      exit_code,
      signal,
      tty: p.tty,
      argv: p.argv,
      program_status: p.program_status.into_iter().filter_map(ProgramStatus::from_proto).collect(),
    }
  }
}

pub async fn run(args: Args, ctx: &Context) -> Result<i32> {
  let progress =
    output::Progress::new(matches!(args.output, output::OutputFormat::Table) && ctx.connection_feedback(), "Fetching processes...");
  let connection = ctx.connect().await?;
  // Runner processes are outside any run, independent of inherited run selection.
  let run = if args.runner.is_empty() {
    match args.run {
      Some(run) => crate::runs::select(&connection, Some(run), ctx).await?,
      None => String::new(),
    }
  } else {
    String::new()
  };
  let list = connection
    .processes()
    .list_processes(ListProcessesRequest {
      run_id: run,
      runner: args.runner,
    })
    .await
    .map_err(needy_api_client::Error::from)?
    .into_inner();
  progress.finish();
  let rows: Vec<Process> =
    list.processes.into_iter().map(Process::from).filter(|p| args.all || !p.origin.is_some_and(Origin::is_internal)).collect();
  output::print(args.output, &rows)?;
  Ok(0)
}
